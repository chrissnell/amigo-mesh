//! Real nodes with applications: the core, the loop, storage and the radio task, with mock radios
//! that hear each other.
#![allow(dead_code, reason = "each test file uses a part of this")]

use std::cell::RefCell;
use std::future::{Future, pending};
use std::rc::Rc;

use amigo_core::config::{CodeChannel, CodeContact};
use amigo_core::settings::SettingOf;
use amigo_core::{ChannelKeyLen, ContactFlags, IdentitySlot, NodeConfig};
use amigo_flash_mock::MockFlash;
use amigo_mesh::apps::MeshSide;
use amigo_mesh::handle::{AppResources, Applications, NodeType, PublicKey};
use amigo_mesh::rng::ChaCha20Rng;
use amigo_mesh::start::{BoardCell, Boot, ConsolePort, Kept, ResetCause, Resources, Setup, start};
use amigo_mesh::storage::saver::SeedableRng;
use amigo_proto::SharedSecret;
use amigo_radio::airtime::time_on_air;
use amigo_radio::mock::{Arrival, Call, MockControl, MockRadio};
use amigo_radio::{Clock, Db, Dbm, Duration, Frame, Instant};

use crate::node_common::*;
use crate::storage_common::node::{CONFIG, CONTACTS, blank_chip};

/// With room for several messages at once, as on a board.
type Memory = Resources<Driver, CONTACTS, CONTACT_KEYS, 6, 64, 16, 8, 4, 2, 8, 4, 16>;
type NodeBoot =
    Boot<Applications, TestRadio, MeshSide, Driver, TestTime, TestChip, CONTACTS, CONTACT_KEYS>;

pub type AppMemory = AppResources<8, 4, 8, 4>;

/// A node that runs in a [`World`].
pub struct Device {
    pub applications: Option<Applications>,
    pub console: ConsolePort<'static>,
    pub radio: MockControl,
    pub flash: FlashCell,
    pub chip: TestChip,
    pub board: &'static BoardCell,
    /// Nobody hears it, and it hears nobody.
    pub is_away: bool,
}

/// Nodes at the same place, and the air between them.
pub struct World {
    pub executor: Executor,
    pub devices: Vec<Device>,
    /// Every frame and who sent it.
    pub air: Vec<(Instant, usize, Vec<u8>)>,
    /// For the nodes that are added from now on.
    pub image_confirmed: bool,
    next_seed: u64,
}

impl World {
    pub fn new() -> Self {
        Self {
            executor: Executor::new(&TestTime::new()),
            devices: Vec::new(),
            air: Vec::new(),
            image_confirmed: true,
            next_seed: 1,
        }
    }

    /// Starts a node with its own applications. Returns its number.
    pub fn add(&mut self, flash: MockFlash, config: NodeConfig) -> usize {
        let resources: &'static AppMemory = Box::leak(Box::default());
        let cause = (ResetCause::PowerOn, [0; Kept::WORDS]);
        self.add_with(flash, config, cause, resources)
    }

    pub fn add_with<const S: usize, const Q: usize, const N: usize, const R: usize>(
        &mut self,
        flash: MockFlash,
        config: NodeConfig,
        (cause, kept): (ResetCause, [u32; Kept::WORDS]),
        resources: &'static AppResources<S, Q, N, R>,
    ) -> usize {
        // Never the same, or two nodes would have the same key. The same in each world, so that two
        // worlds can be compared.
        let seed = self.next_seed;
        self.next_seed += 1;
        let time = self.executor.time.clone();
        let (radio, control) = MockRadio::new(&time.clock);
        let (flash, driver) = share(flash);
        let chip = TestChip::new(&time, cause, kept);
        let memory: &'static mut Memory = Box::leak(Box::default());
        let boot: NodeBoot = start(
            memory,
            Setup {
                radio: TestRadio(radio),
                calibrated: false,
                flash: driver,
                stores: stores(),
                key_value: KEY_VALUE,
                rng: Ok(ChaCha20Rng::seed_from_u64(seed)),
                time,
                platform: chip.clone(),
                interface: resources,
                image_confirmed: self.image_confirmed,
                config,
            },
        )
        .unwrap();
        let (applications, console, radio, mesh, board) = match boot {
            Boot::Normal(node) => {
                let board = node.board();
                let (applications, console, radio, mesh) = node.split();
                (Some(applications), console, radio, mesh, board)
            }
            Boot::Safe(node) => {
                let board = node.board();
                let (console, radio, mesh) = node.split();
                (None, console, radio, mesh, board)
            }
        };
        self.executor
            .spawn(async move { match radio.run().await {} });
        self.executor
            .spawn(async move { match mesh.run().await {} });
        self.devices.push(Device {
            applications,
            console,
            radio: control,
            flash,
            chip,
            board,
            is_away: false,
        });
        self.devices.len() - 1
    }

    /// The handle for an application that is alone on its node.
    pub fn mesh(&mut self, device: usize) -> amigo_mesh::handle::Mesh {
        let applications = self.devices[device].applications.take();
        let (_, [mesh]) = applications.expect("it is taken already").split();
        mesh
    }

    /// A line on the console of a node.
    pub fn command(&mut self, device: usize, line: &str) {
        let taken = now_or_never(self.devices[device].console.command(line));
        taken.expect("the loop takes each line").unwrap();
    }

    /// What the console has answered.
    pub fn reply(&mut self, device: usize) -> Option<String> {
        let reply = now_or_never(self.devices[device].console.next_reply())?;
        Some(reply.text().into())
    }

    /// Runs an application. Its result is there once it has one.
    pub fn spawn<T: 'static>(
        &mut self,
        app: impl Future<Output = T> + 'static,
    ) -> Rc<RefCell<Option<T>>> {
        let result = Rc::new(RefCell::new(None));
        let end = Rc::clone(&result);
        self.executor.spawn(async move {
            let value = app.await;
            *end.borrow_mut() = Some(value);
            pending::<()>().await;
        });
        result
    }

    /// Runs an application until it ends, for at most this long.
    pub fn finish<T: 'static>(
        &mut self,
        limit: Duration,
        app: impl Future<Output = T> + 'static,
    ) -> T {
        let result = self.spawn(app);
        let end = self.executor.time.now() + limit;
        while result.borrow().is_none() {
            assert!(self.executor.time.now() < end, "it has not ended in time");
            self.advance(ms(20));
        }
        let value = result.borrow_mut().take();
        value.unwrap()
    }

    /// Moves the clock. What one node sends arrives at the others when it has all gone out.
    pub fn advance(&mut self, time: Duration) {
        let end = self.executor.time.now() + time;
        while self.executor.time.now() < end {
            self.executor.advance(ms(5));
            for from in 0..self.devices.len() {
                let calls = self.devices[from].radio.take_calls();
                for (at, call) in calls {
                    let Call::Transmit { frame, .. } = call else {
                        continue;
                    };
                    self.pass_on(from, at, &frame);
                    self.air.push((at, from, frame));
                }
            }
        }
    }

    /// A frame for one node that no node here has sent.
    pub fn hear(&self, device: usize, bytes: &[u8]) {
        let frame = Frame::from_bytes(bytes, Db::from_whole(8), Dbm::from_whole(-90)).unwrap();
        let now = self.executor.time.now();
        let arrival = Arrival::Frame(frame);
        self.devices[device].radio.play_at(now + ms(5), arrival);
    }

    fn pass_on(&self, from: usize, at: Instant, bytes: &[u8]) {
        if self.devices[from].is_away {
            return;
        }
        let frame = Frame::from_bytes(bytes, Db::from_whole(8), Dbm::from_whole(-90)).unwrap();
        let ends = at + time_on_air(&LORA, bytes.len());
        for (to, device) in self.devices.iter().enumerate() {
            if to != from && !device.is_away {
                device.radio.play_at(ends, Arrival::Frame(frame.clone()));
            }
        }
    }
}

/// The ordinary settings of these nodes, with a name that others see.
pub fn named(name: &'static str) -> NodeConfig {
    let settings = vec![
        SettingOf::Radio(RADIO.frequency, LORA),
        SettingOf::Name(IdentitySlot::Endpoint, name),
    ];
    NodeConfig {
        settings: settings.leak(),
        ..CONFIG
    }
}

/// The same, in a channel with this name.
pub fn in_channel(name: &'static str, config: NodeConfig) -> NodeConfig {
    let channel = CodeChannel {
        name,
        secret: SharedSecret([7; 32]),
        key_len: ChannelKeyLen::Bytes32,
    };
    NodeConfig {
        channels: vec![channel].leak(),
        ..config
    }
}

/// Nodes that know each other, with their keys. The first is an admin of all others.
pub fn acquainted<const N: usize>(names: [&'static str; N]) -> (World, [PublicKey; N]) {
    acquainted_with(names, |_, config| config)
}

/// The same, with a change of each node's configuration. It is made before the contacts are added.
pub fn acquainted_with<const N: usize>(
    names: [&'static str; N],
    change: impl Fn(usize, NodeConfig) -> NodeConfig,
) -> (World, [PublicKey; N]) {
    // They get their keys at the first start.
    let mut world = World::new();
    for (device, name) in names.into_iter().enumerate() {
        world.add(blank_chip(), change(device, named(name)));
    }
    let meshes: Vec<_> = (0..N).map(|device| world.mesh(device)).collect();
    world.advance(secs(10));
    let keys: [_; N] = std::array::from_fn(|device| meshes[device].status().key.unwrap());

    let mut second = World {
        next_seed: world.next_seed,
        ..World::new()
    };
    for (device, name) in names.into_iter().enumerate() {
        let others = (0..N).filter(|other| *other != device);
        let contacts: Vec<_> = others
            .map(|other| {
                let flags = ContactFlags::default();
                CodeContact::new(names[other], keys[other], NodeType::SENSOR, flags)
            })
            .collect();
        let config = NodeConfig {
            contacts: contacts.leak(),
            signers: vec![keys[0]].leak(),
            ..named(name)
        };
        let flash = world.devices[device].flash.borrow().clone();
        second.add(flash, change(device, config));
    }
    (second, keys)
}
