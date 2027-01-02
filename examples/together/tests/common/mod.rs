//! For tests, and not an example. Two nodes with the core and the loop of real firmware: Ann has
//! the messenger, and stores the reports of a sensor. In the field, one node has both the sign and
//! the sensor.

#![allow(dead_code, reason = "each test uses a part of it")]

#[path = "../../../../crates/amigo-mesh/tests/apps_common/mod.rs"]
pub mod apps_common;
#[path = "../../../../crates/amigo-mesh/tests/node_common/mod.rs"]
pub mod node_common;
#[path = "../../../../crates/amigo-mesh/tests/storage_common/mod.rs"]
pub mod storage_common;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Poll, Waker};

use amigo_flash_mock::MockFlash;
use amigo_mesh::fake::FakeKv;
use amigo_mesh::handle::{Filter, Mesh, PublicKey};
use amigo_mesh::radio_task::Time;
use amigo_outbox::{Outbox, ThinOlder};
use amigo_radio::{Clock, Duration};
use apps_common::{World, acquainted_with, in_channel};
use embedded_hal_async::delay::DelayNs;
use messenger::{Input, Line, Screen, State, Terminal};
use node_common::TestTime;
use rgb_sign::{Panel, Style};

const PAGES: u32 = 4;
const FLASH: u32 = PAGES * 4096;

struct Delay(TestTime);

impl DelayNs for Delay {
    async fn delay_ns(&mut self, ns: u32) {
        let end = self.0.now() + Duration::from_micros(u64::from(ns).div_ceil(1000));
        self.0.wait_until(end).await;
    }
}

/// The keys that Ann has pressed, and what her screen shows.
#[derive(Clone, Default)]
pub struct Device {
    input: Rc<RefCell<(VecDeque<Input>, Option<Waker>)>>,
    pub lines: Rc<RefCell<Vec<String>>>,
}

impl Device {
    pub fn press(&self, input: Input) {
        let (inputs, waker) = &mut *self.input.borrow_mut();
        inputs.push_back(input);
        waker.take().into_iter().for_each(Waker::wake);
    }
}

impl Terminal for Device {
    async fn next_input(&mut self) -> Input {
        poll_fn(|cx| {
            let (inputs, waker) = &mut *self.input.borrow_mut();
            *waker = Some(cx.waker().clone());
            inputs.pop_front().map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }

    async fn show(&mut self, screen: &Screen) {
        let lines = screen.lines.iter().flatten().map(|line| match line {
            Line::Received { from, text, .. } => format!("{from}: {text}"),
            Line::Sent { to, text, state } => match state {
                State::Held | State::Waiting(_) | State::WaitingForPeer(_) => {
                    format!("to {}: {text}", to.name())
                }
                State::Ended(outcome) => format!("to {}: {text} ({outcome})", to.name()),
            },
            Line::Missed(count) => format!("{count} missed"),
        });
        *self.lines.borrow_mut() = lines.collect();
    }
}

#[derive(Clone, Default)]
pub struct Lights(pub Rc<RefCell<Option<(String, Style)>>>);

impl Panel for Lights {
    async fn show(&mut self, text: &str, style: Style) {
        *self.0.borrow_mut() = Some((text.to_owned(), style));
    }
}

/// Measures 1000, 1001 and so on, and counts.
struct Distance(Rc<Cell<u32>>);

impl sensor::Probe for Distance {
    async fn measure(&mut self) -> Option<u32> {
        let count = self.0.get();
        self.0.set(count + 1);
        Some(1000 + count)
    }
}

/// Stores the reports of sensors.
async fn store(mesh: Mesh, stored: Rc<RefCell<Vec<u32>>>) {
    let mut reports = mesh.subscribe(Filter::port(sensor::PORT)).unwrap();
    loop {
        let report = reports.next().await;
        let (records, _) = report.bytes().as_chunks::<{ sensor::RECORD }>();
        let distances = records
            .iter()
            .map(|record| u32::from_le_bytes(record[9..].try_into().unwrap()));
        stored.borrow_mut().extend(distances);
        report.reply(sensor::STORED).await.unwrap();
    }
}

/// Everything that runs.
pub struct Together {
    pub world: World,
    pub device: Device,
    pub lights: Lights,
    /// The distances that Ann has.
    pub stored: Rc<RefCell<Vec<u32>>>,
    /// How often the sensor has measured.
    pub measured: Rc<Cell<u32>>,
    /// For Ann, who is the operator of the sign too.
    pub tool: Mesh,
    /// The node with the sign and the sensor.
    pub field: PublicKey,
}

pub fn start() -> Together {
    let (mut world, [ann, field]) = acquainted_with(["Ann", "Field"], |_, config| {
        in_channel(rgb_sign::CHANNEL, config)
    });
    let time = world.executor.time.clone();

    let applications = world.devices[1].applications.take().unwrap();
    let (_sleep, [sign, sensor]) = applications.split();
    let measured = Rc::new(Cell::new(0));
    let count = Rc::clone(&measured);
    let (lights, flash) = (Lights::default(), FakeKv::new());
    let (panel, delay) = (lights.clone(), Delay(time.clone()));
    world.spawn(async move { rgb_sign::run(sign, flash.handle("rgb-sign"), panel, delay).await });
    world.spawn(async move {
        let chip = MockFlash::new(FLASH as usize, 1);
        let outbox = Outbox::<_, _, { PAGES as usize }, 64>::open(chip, 0..FLASH, ThinOlder::new());
        let mut outbox = outbox.await.unwrap();
        let kv = flash.handle("sensor");
        sensor::run(sensor, kv, &mut outbox, Distance(count), Delay(time), ann).await
    });

    let applications = world.devices[0].applications.take().unwrap();
    let (_sleep, [screen, reports, tool]) = applications.split();
    let (device, stored) = (Device::default(), Rc::new(RefCell::new(Vec::new())));
    let (terminal, to) = (device.clone(), Rc::clone(&stored));
    world.spawn(async move { messenger::run(screen, terminal).await });
    world.spawn(store(reports, to));
    Together {
        world,
        device,
        lights,
        stored,
        measured,
        tool,
        field,
    }
}
