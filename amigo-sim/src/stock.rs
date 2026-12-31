//! MeshCore's own programs as nodes.

use amigo_proto::{
    Ack, Addressed, Advert, Anon, Control, Group, Multipart, Packet, PayloadType, PublicKey, Trace,
};
use amigo_radio::airtime::preamble_symbols;
use amigo_radio::{Access, Db, Dbm, Duration, Hertz, Instant, LoraParams, RadioConfig};
use amigo_stock::{Files, Program, RadioFault, RadioSettings, Run, StockLib, StockNode, Version};

use crate::checks::{Check, Identity, Role, Rules};
use crate::fault::{Fault, Player};
use crate::millis;
use crate::node::{AirEvent, Boot, ChannelView, Link, NodeOut, OUTGOING, SimNode, TxTag};

/// How many packets MeshCore remembers having seen (`src/helpers/SimpleMeshTables.h`).
const REMEMBERS: usize = 160;
/// The app's request for the next waiting message, and the companion's word that there is one.
const NEXT_MESSAGE: u8 = 10;
const MESSAGE_WAITS: u8 = 0x83;
/// Messages as the companion hands them out.
const MESSAGES: [u8; 3] = [7, 8, 27];

/// An unchanged MeshCore program: a repeater, sensor, room server or companion.
///
/// Its loop runs in steps, of 1 ms unless [`Stock::step`] says otherwise. The step is part of a scenario:
/// another one gives another run. Its calculations take no time.
///
/// It gets only frames that `amigo-proto` accepts, packet and payload. Others arrive as damaged, and the
/// log says so.
///
/// [`crate::World::input`] writes to its USB port: a frame of the phone app for a companion, which then
/// also fetches waiting messages by itself; characters for the others.
///
/// Its flash is its own: [`Boot::disk`] is not used, and a save cannot fail or be interrupted.
pub struct Stock {
    lib: StockLib,
    files: Files,
    node: Option<StockNode>, // empty only before the first start and during one
    step: Duration,
    booted: Instant,
    /// The time of day at the start.
    clock: u32,
    next: Instant,
    view: Option<ChannelView>,
    settings: Option<RadioSettings>,
    serial: Vec<u8>,
    frames: u64,
    /// The time by which the program gives up on the frame it is sending.
    sending: Option<Instant>,
    /// Packets free and waiting, and error flags, as last reported.
    queue: Option<amigo_stock::Queue>,
}

impl Stock {
    /// Panics with the command that builds the library, if it is missing.
    pub fn new(version: Version, program: Program) -> Stock {
        let lib = StockLib::open(version, program).unwrap_or_else(|error| panic!("{error}"));
        Stock {
            lib,
            files: Files::new(),
            node: None,
            step: millis(1),
            booted: Instant::from_micros(0),
            clock: 0,
            next: Instant::from_micros(0),
            view: None,
            settings: None,
            serial: Vec::new(),
            frames: 0,
            sending: None,
            queue: None,
        }
    }

    pub fn repeater(version: Version) -> Stock {
        Stock::new(version, Program::Repeater)
    }

    pub fn sensor(version: Version) -> Stock {
        Stock::new(version, Program::Sensor)
    }

    pub fn room(version: Version) -> Stock {
        Stock::new(version, Program::Room)
    }

    pub fn companion(version: Version) -> Stock {
        Stock::new(version, Program::Companion)
    }

    /// The time between two runs of its loop. More than 10 ms is not allowed.
    #[must_use]
    pub fn step(mut self, step: Duration) -> Stock {
        assert!((millis(1)..=millis(10)).contains(&step));
        self.step = step;
        self
    }

    /// What is in its flash when it first starts.
    #[must_use]
    pub fn files(mut self, files: Files) -> Stock {
        self.files = files;
        self
    }

    /// The program itself, to look at. What is done to it here is not in the log.
    pub fn inner(&mut self) -> &mut StockNode {
        self.node.as_mut().expect("it has started")
    }

    pub fn public_key(&mut self) -> PublicKey {
        PublicKey(self.inner().public_key())
    }

    /// How long its step is.
    pub fn step_time(&self) -> Duration {
        self.step
    }

    pub fn program(&self) -> Program {
        self.lib.program()
    }

    fn ms(&self, now: Instant) -> u64 {
        now.since(self.booted).as_millis()
    }

    /// Its loop, once.
    fn turn(&mut self, now: Instant, out: &mut NodeOut) {
        let ms = self.ms(now);
        // The size of the pool that each program's `main.cpp` creates.
        let packets: usize = match self.lib.program() {
            Program::Companion => 16,
            _ => 32,
        };
        let node = self.node.as_mut().expect("it has started");
        let run = node.run(ms);

        let settings = node.radio();
        if self.settings != Some(settings) {
            self.settings = Some(settings);
            out.configure(config(&settings));
        }
        if self.sending.is_some_and(|until| now >= until) {
            // It has given up waiting for the end of its frame, and receives again.
            self.sending = None;
            out.reset_radio();
        }
        if let Some(frame) = node.take_frame() {
            let airtime = Duration::from_micros(node.airtime_us(frame.len()).into());
            self.sending = Some(now + airtime + Duration::from_micros(airtime.as_micros() / 2));
            self.frames += 1;
            out.transmit(Link::Radio, TxTag(self.frames), frame, Access::Force);
            out.with_airtime(airtime);
        }
        let queue = node.queue();
        if self.queue != Some(queue) {
            if self.queue.is_none_or(|q| q.errors != queue.errors) && queue.errors != 0 {
                out.say(format!("error flags {:#b}", queue.errors));
            }
            self.queue = Some(queue);
            out.table("packets", packets.saturating_sub(queue.free), packets);
            out.table(OUTGOING, queue.waiting, packets);
        }

        let written = node.serial_out();
        if !written.is_empty() {
            if self.lib.program() == Program::Companion {
                self.serial.extend(written);
                self.read_frames(out);
            } else {
                out.say(format!("usb: {}", written.escape_ascii()));
                out.app(written);
            }
        }
        if run == Run::Reboot {
            out.reboot();
        }
        self.next = now + self.step;
    }

    fn read_frames(&mut self, out: &mut NodeOut) {
        loop {
            // Text for people comes before the first frame.
            let start = self.serial.iter().position(|b| *b == b'>');
            self.serial.drain(..start.unwrap_or(self.serial.len()));
            let [_, low, high, ..] = self.serial[..] else {
                return;
            };
            let end = 3 + usize::from(u16::from_le_bytes([low, high]));
            if self.serial.len() < end {
                return;
            }
            let frame: Vec<u8> = self.serial.drain(..end).skip(3).collect();
            if let Some(first) = frame.first()
                && (*first == MESSAGE_WAITS || MESSAGES.contains(first))
            {
                self.write_frame(&[NEXT_MESSAGE]);
            }
            out.say(format!("app <- {}", frame.escape_ascii()));
            out.app(frame);
        }
    }

    fn write_frame(&mut self, frame: &[u8]) {
        let len = u16::try_from(frame.len()).expect("a frame for the app is short");
        let bytes = [b"<", &len.to_le_bytes()[..], frame].concat();
        self.inner().serial_in(&bytes);
    }
}

/// What a program asked its radio for.
fn config(settings: &RadioSettings) -> RadioConfig {
    // MeshCore keeps MHz and kHz as `float`.
    let hertz = |value: f32, unit: f64| Hertz((f64::from(value) * unit).round() as u32);
    let lora = LoraParams {
        bandwidth: hertz(settings.bw_khz, 1e3),
        sf: settings.sf,
        cr: settings.cr,
    };
    assert_eq!(
        settings.preamble,
        preamble_symbols(lora.sf),
        "MeshCore and amigo-radio differ in the preamble at SF{}",
        lora.sf
    );
    RadioConfig {
        frequency: hertz(settings.freq_mhz, 1e6),
        lora,
        power: Dbm::from_whole(settings.power_dbm.into()),
        // The program decides for itself when the channel is clear.
        cad: false,
        int_thresh: 0,
        rx_boosted: true,
        fem_rx_gain: true,
        recalibrate_every: None,
    }
}

/// Whether `amigo-proto` accepts a frame, with its payload.
pub(crate) fn is_whole(frame: &[u8]) -> bool {
    let Ok(packet) = Packet::parse(frame) else {
        return false;
    };
    let payload = packet.payload;
    match packet.payload_type {
        PayloadType::Req | PayloadType::Response | PayloadType::TxtMsg | PayloadType::Path => {
            Addressed::parse(payload).is_ok()
        }
        PayloadType::Ack => Ack::parse(payload).is_ok(),
        PayloadType::Advert => Advert::parse(payload).is_ok(),
        PayloadType::GrpTxt | PayloadType::GrpData => Group::parse(payload).is_ok(),
        PayloadType::AnonReq => Anon::parse(payload).is_ok(),
        PayloadType::Trace => packet.trace_snrs().is_some() && Trace::parse(payload).is_ok(),
        PayloadType::Multipart => Multipart::parse(payload)
            .is_ok_and(|m| m.inner_type != PayloadType::Ack || m.ack().is_some()),
        PayloadType::Control => Control::parse(payload).is_ok(),
        PayloadType::Reserved12
        | PayloadType::Reserved13
        | PayloadType::Reserved14
        | PayloadType::RawCustom => true,
    }
}

impl SimNode for Stock {
    fn boot(&mut self, now: Instant, boot: &Boot<'_>, out: &mut NodeOut) {
        let first = self.node.is_none();
        let node = match self.node.take() {
            Some(node) => node.reboot(),
            None => StockNode::boot(
                &self.lib,
                boot.first_seed.0,
                std::mem::take(&mut self.files),
            ),
        };
        let mut node = node.unwrap_or_else(|error| panic!("{}: {error}", boot.name));
        node.set_time(boot.unix_time);
        node.set_radio_fault(RadioFault::None);
        let key = PublicKey(node.public_key());
        self.node = Some(node);
        self.booted = now;
        self.clock = boot.unix_time;
        self.view = None;
        self.settings = None;
        self.sending = None;
        self.queue = None;
        self.serial.clear();
        if first {
            let program = self.lib.program();
            let role = match program {
                Program::Companion => Role::Chat,
                _ => Role::Server,
            };
            out.rules(Rules {
                identities: vec![Identity { key, role }],
                remembers: Some(REMEMBERS),
                version: self.lib.version(),
                ..Rules::default()
            });
            out.say(format!(
                "is a {} {}, key {key}",
                self.lib.version().name(),
                program.name()
            ));
        }
        self.turn(now, out);
    }

    fn on_radio(&mut self, now: Instant, _: Link, event: AirEvent<'_>, out: &mut NodeOut) {
        let node = self.node.as_mut().expect("it has started");
        match event {
            AirEvent::Received {
                frame, snr, rssi, ..
            } => {
                let whole = is_whole(frame);
                if !whole {
                    out.missed("amigo-proto does not accept it");
                }
                if !node.receive(frame, quarters(snr.0), quarters(rssi.0), whole) && whole {
                    out.missed("its receiver is off");
                }
            }
            AirEvent::Damaged { .. } => {
                let Db(snr) = Db::from_whole(-5);
                node.receive(&[], quarters(snr), -120.0, false);
            }
            AirEvent::TxDone(_) => {
                self.sending = None;
                node.send_done();
            }
            // It gives up by itself after a while.
            AirEvent::TxFailed(_) | AirEvent::Reset => {}
            AirEvent::ChannelBusy(_) => unreachable!("it always sends with `Access::Force`"),
        }
        // Now, because the chip holds one frame only.
        self.turn(now, out);
    }

    fn run(&mut self, now: Instant, out: &mut NodeOut) {
        self.turn(now, out);
    }

    fn next_wake(&self) -> Option<Instant> {
        Some(self.next)
    }

    fn channel(&mut self, view: ChannelView) {
        if self.view != Some(view)
            && let Some(node) = &mut self.node
        {
            node.set_channel(view.arriving, view.scan_busy, quarters(view.rssi.0));
            self.view = Some(view);
        }
    }

    fn on_app(&mut self, now: Instant, bytes: &[u8], out: &mut NodeOut) {
        if self.lib.program() == Program::Companion {
            self.write_frame(bytes);
        } else {
            self.inner().serial_in(bytes);
        }
        self.turn(now, out);
    }

    fn on_fault(&mut self, now: Instant, fault: &Fault, _: &mut NodeOut) -> Player {
        let clock = self.clock;
        let since = now.since(self.booted).as_secs();
        let node = self.node.as_mut().expect("it has started");
        match fault {
            Fault::SendsFail => node.set_radio_fault(RadioFault::SendRefused),
            Fault::RadioWorks => {
                node.set_radio_fault(RadioFault::None);
                return Player::World;
            }
            Fault::ClockStep(seconds) => {
                self.clock = clock.saturating_add_signed(*seconds);
                node.set_time(self.clock + since as u32);
            }
            Fault::Battery(millivolts) => node.set_battery(*millivolts),
            // Its flash and its chip cannot fail in these ways here.
            Fault::SavesFail(_) | Fault::RadioReset => return Player::Nobody,
            _ => return Player::World,
        }
        Player::Node
    }

    fn cannot_report(&self) -> &'static [Check] {
        &[
            Check::K1,
            Check::K3,
            Check::K5,
            Check::K8,
            Check::K9,
            Check::K10,
        ]
    }
}

fn quarters(value: i16) -> f32 {
    f32::from(value) / 4.0
}
