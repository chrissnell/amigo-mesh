//! The console on USB with a whole node.

mod node_common;
mod storage_common;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Poll, Waker};

use amigo_core::config::Profile;
use amigo_core::settings::{RelayMode, SettingOf, UsbLog};
use amigo_core::{IdentityKeys, NodeConfig};
use amigo_flash_mock::{MockFlash, Operation};
use amigo_mesh::console::{Console, Input, Log, Output};
use amigo_mesh::crash::{Area, Trace};
use amigo_mesh::mesh_task::LogLine;
use amigo_mesh::rng::ChaCha20Rng;
use amigo_mesh::start::{Boot, Kept, NoInterface, Platform, ResetCause, Resources, Setup, start};
use amigo_mesh::storage::saver::SeedableRng;
use amigo_radio::mock::{Arrival, Call, MockControl, MockRadio};
use amigo_radio::{Db, Dbm, Duration, Frame, Instant};
use node_common::*;
use storage_common::node::{CONFIG, CONTACTS, CORE_A, CORE_B, blank_chip, fail};

const REPEATER: NodeConfig = NodeConfig {
    profile: Profile::Repeater,
    settings: &[
        SettingOf::Radio(RADIO.frequency, LORA),
        SettingOf::Relay(RelayMode::On),
    ],
    ..CONFIG
};

// ---- The host ----

#[derive(Default)]
struct HostState {
    typed: VecDeque<u8>,
    packet: Vec<u8>,
    is_sent: bool,
    shown: Vec<u8>,
    flushes: u32,
    is_stalled: bool,
    wakers: Vec<Waker>,
}

/// It takes packets of 64 bytes, or none while it is stalled.
#[derive(Clone, Default)]
struct Host(Rc<RefCell<HostState>>);

impl HostState {
    fn take_packet(&mut self) {
        if self.is_sent && !self.is_stalled {
            self.shown.append(&mut self.packet);
            self.is_sent = false;
        }
    }
}

impl Host {
    async fn when<R>(&self, mut f: impl FnMut(&mut HostState) -> Option<R>) -> R {
        poll_fn(|cx| {
            let mut host = self.0.borrow_mut();
            f(&mut host).map_or_else(
                || {
                    host.wakers.push(cx.waker().clone());
                    Poll::Pending
                },
                Poll::Ready,
            )
        })
        .await
    }

    fn change(&self, f: impl FnOnce(&mut HostState)) {
        let mut host = self.0.borrow_mut();
        f(&mut host);
        host.take_packet();
        host.wakers.drain(..).for_each(Waker::wake);
    }

    fn type_in(&self, bytes: &[u8]) {
        self.change(|host| host.typed.extend(bytes));
    }

    fn stall(&self, is_stalled: bool) {
        self.change(|host| host.is_stalled = is_stalled);
    }

    fn take_shown(&self) -> String {
        String::from_utf8(std::mem::take(&mut self.0.borrow_mut().shown)).unwrap()
    }
}

impl Input for Host {
    async fn read(&mut self, buffer: &mut [u8]) -> usize {
        self.when(|host| {
            let count = buffer.len().min(host.typed.len());
            for (to, from) in buffer.iter_mut().zip(host.typed.drain(..count)) {
                *to = from;
            }
            (count > 0).then_some(count)
        })
        .await
    }
}

impl Output for Host {
    async fn write(&mut self, bytes: &[u8]) -> usize {
        self.when(|host| {
            let count = bytes.len().min(64 - host.packet.len());
            if host.is_sent {
                return None;
            }
            host.packet.extend(&bytes[..count]);
            host.is_sent = host.packet.len() == 64;
            host.take_packet();
            Some(count)
        })
        .await
    }

    async fn flush(&mut self) {
        self.when(|host| {
            host.flushes += 1;
            assert!(host.flushes < 100_000, "the console goes round for ever");
            host.is_sent |= !host.packet.is_empty();
            host.take_packet();
            host.packet.is_empty().then_some(())
        })
        .await;
    }
}

// ---- The node ----

/// The test chip, whose lines for the log go to the console, as in a program.
struct Chip(TestChip, &'static Log);

impl Platform for Chip {
    fn reset_cause(&self) -> ResetCause {
        self.0.reset_cause()
    }

    fn kept(&self) -> Option<Kept> {
        self.0.kept()
    }

    fn keep(&mut self, kept: Option<Kept>) {
        self.0.keep(kept);
    }

    fn crash(&self) -> Area {
        self.0.crash()
    }

    fn forget_crash(&mut self) {
        self.0.forget_crash();
    }

    fn trace(&self) -> Option<Trace> {
        self.0.trace()
    }

    fn set_trace(&mut self, trace: Trace) {
        self.0.set_trace(trace);
    }

    fn feed_watchdog(&mut self) {
        self.0.feed_watchdog();
    }

    fn pause(&mut self, time: Duration) {
        self.0.pause(time);
    }

    fn restart(&mut self) {
        self.0.restart();
    }

    fn power_off(&mut self) {
        self.0.power_off();
    }

    fn log(&mut self, now: Instant, line: LogLine<'_>) {
        self.1.add(now, &line);
    }
}

struct Bench {
    executor: Executor,
    radio: MockControl,
    chip: TestChip,
    host: Host,
}

/// A running node. Without a host, nothing reads its log.
fn run(config: NodeConfig, flash: MockFlash, with_console: bool) -> Bench {
    type Memory = Resources<Driver, CONTACTS, CONTACT_KEYS, 32, 64, 8, 8, 2, 2, 8, 4, 2>;

    let time = TestTime::new();
    let (radio, control) = MockRadio::new(&time.clock);
    let (_, driver) = share(flash);
    let chip = TestChip::new(&time, ResetCause::PowerOn, [0; Kept::WORDS]);
    let log: &'static Log = Box::leak(Box::new(Log::new(config)));
    let memory: &'static mut Memory = Box::leak(Box::default());
    let boot = start(
        memory,
        Setup {
            radio: TestRadio(radio),
            calibrated: false,
            flash: driver,
            stores: stores(),
            key_value: KEY_VALUE,
            rng: Ok(ChaCha20Rng::seed_from_u64(1)),
            time: time.clone(),
            platform: Chip(chip.clone(), log),
            interface: NoInterface,
            image_confirmed: true,
            config,
        },
    );
    let (port, radio, mesh) = match boot.unwrap() {
        Boot::Normal(node) => {
            let ((), port, radio, mesh) = node.split();
            (port, radio, mesh)
        }
        Boot::Safe(node) => node.split(),
    };
    let host = Host::default();
    let mut executor = Executor::new(&time);
    executor.spawn(async move { match radio.run().await {} });
    executor.spawn(async move { match mesh.run().await {} });
    if with_console {
        let console = Console::new(port, host.clone(), host.clone(), time, log);
        executor.spawn(async move { match console.run().await {} });
    }
    executor.settle();
    Bench {
        executor,
        radio: control,
        chip,
        host,
    }
}

// ---- The mesh does not notice the console ----

/// A flood with this payload, as it was first sent.
fn flood(number: u8) -> Arrival {
    // A text to a channel, with no hops yet.
    let mut frame = vec![0x15, 0x00];
    frame.extend([number; 20]);
    Arrival::Frame(Frame::from_bytes(&frame, Db(20), Dbm(-400)).unwrap())
}

/// Relays for more than ten minutes, and returns everything that the radio was told, and when.
fn relay(mut bench: Bench) -> (Bench, Vec<(Instant, Call)>) {
    bench.executor.advance(secs(30));
    let _ = bench.radio.take_calls();
    for number in 1..=130 {
        bench.radio.play(flood(number));
        if number % 10 == 0 {
            bench.radio.play(Arrival::Damaged { len: 30 });
        }
        if number % 7 == 0 {
            bench.host.type_in(b"ver\rget name\rhalf a line");
        }
        bench.executor.advance(ms(5_000));
    }
    let calls = bench.radio.take_calls();
    let is_transmit = |call: &&(Instant, Call)| matches!(call.1, Call::Transmit { .. });
    let sent = calls.iter().filter(is_transmit).count();
    assert!(sent >= 100, "only {sent} were relayed");
    (bench, calls)
}

#[test]
fn packet_log_changes_no_relay_timing() {
    let (_, without) = relay(run(REPEATER, blank_chip(), false));
    for level in [UsbLog::Warnings, UsbLog::Packets, UsbLog::Details] {
        let settings = [REPEATER.settings, &[SettingOf::UsbLog(level)]].concat();
        let config = NodeConfig {
            settings: settings.leak(),
            ..REPEATER
        };
        let (bench, calls) = relay(run(config, blank_chip(), true));
        assert!(calls == without, "{level:?}");
        let shown = bench.host.take_shown();
        assert_eq!(shown.contains("event=relayed"), level >= UsbLog::Packets);
        assert_eq!(shown.contains("event=summary "), level >= UsbLog::Info);
        for event in ["path", "channel", "waited"] {
            let event = format!("event={event} ");
            assert_eq!(shown.contains(&event), level == UsbLog::Details, "{event}");
        }
        assert!(!shown.contains("lines lost"));
    }
}

/// The host takes nothing for more than ten minutes.
#[test]
fn host_stalled() {
    let (_, without) = relay(run(REPEATER, blank_chip(), false));
    let settings = [REPEATER.settings, &[SettingOf::UsbLog(UsbLog::Packets)]].concat();
    let config = NodeConfig {
        settings: settings.leak(),
        ..REPEATER
    };
    let bench = run(config, blank_chip(), true);
    bench.host.take_shown();
    bench.host.stall(true);
    let (mut bench, calls) = relay(bench);
    assert!(calls == without);
    assert_eq!(bench.host.take_shown(), "");

    bench.host.stall(false);
    bench.host.type_in(b"\r");
    bench.executor.advance(secs(1));
    let shown = bench.host.take_shown();
    assert!(shown.contains(" log lines lost]\r\n@1 "), "{shown}");
    assert!(shown.ends_with("\r\n"), "{shown}");
    bench.host.type_in(b"x");
    bench.executor.settle();
    assert_eq!(bench.host.take_shown(), "x");
    assert!(bench.chip.restarted().is_none());
}

#[test]
fn safe_mode_has_a_console() {
    let mut flash = blank_chip();
    for core in [CORE_A, CORE_B] {
        fail(&mut flash, Operation::Read, core);
    }
    let mut bench = run(REPEATER, flash, true);
    let shown = bench.host.take_shown();
    assert!(shown.contains(" safe=yes\r\n"), "{shown}");
    bench.host.type_in(b"ver\r");
    bench.executor.settle();
    let shown = bench.host.take_shown();
    assert!(shown.starts_with("ver\r\n  -> "), "{shown}");
}

// ---- Real commands ----

impl Bench {
    /// What comes back for this, until the port is silent for a while.
    fn answer(&mut self, typed: &str) -> String {
        self.host.take_shown();
        self.host.type_in(typed.as_bytes());
        self.executor.advance(ms(400));
        self.host.take_shown()
    }
}

/// The config page takes everything up to the first CR LF as the reply.
#[test]
fn multi_line_reply_has_one_crlf() {
    let mut bench = run(REPEATER, blank_chip(), true);
    for name in ["lake", "hill"] {
        let shown = bench.answer(&format!("region put {name}\r"));
        assert!(shown.contains("  -> OK"), "{shown}");
    }
    let shown = bench.answer("region\r");
    let reply = shown.strip_prefix("region\r\n  -> ").unwrap();
    let text = reply.strip_suffix("\r\n").unwrap();
    assert!(text.contains("lake") && text.contains("hill"), "{text}");
    assert!(
        text.trim_end().contains('\n') && !text.contains('\r'),
        "{text:?}"
    );
}

/// The public keys of others, in hex.
fn strangers<const N: usize>() -> [String; N] {
    let mut rng = ChaCha20Rng::seed_from_u64(7);
    std::array::from_fn(|_| {
        let identity = IdentityKeys::try_create(&mut rng, None).unwrap();
        let key = identity.public();
        key.0.iter().map(|byte| format!("{byte:02X}")).collect()
    })
}

/// A list that is too long for one reply arrives as one: nothing is missing or doubled where its
/// parts meet, no line of the log is inside, and the only CR LF is at the end.
#[test]
fn lists_come_in_parts() {
    let mut bench = run(REPEATER, blank_chip(), true);
    let keys: [_; 8] = strangers();
    let mut setup = vec!["set usb.log packets\r".into()];
    for key in &keys {
        setup.push(format!("signer add {key}\r"));
    }
    for key in &keys[..5] {
        setup.push(format!("setperm {key} 3\r"));
    }
    setup.push(format!("signer remove {}\r", keys[7]));
    for line in setup {
        let shown = bench.answer(&line);
        assert!(shown.contains("  -> OK"), "{shown}");
        // For work and saves that begin after the reply.
        bench.executor.advance(secs(2));
    }

    // Each ends with a number that depends on the time.
    let signers = bench.answer("signer\r");
    let signers = signers.strip_prefix("signer\r\n").unwrap();
    let signers = signers.strip_suffix("\r\n").unwrap().to_string();
    let lines: Vec<_> = signers.strip_prefix("  -> ").unwrap().split('\n').collect();
    assert_eq!(lines.len(), 8, "{signers:?}");
    for (key, line) in keys.iter().zip(lines) {
        let state = if *key == keys[7] { " removed" } else { "" };
        let number = line.strip_prefix(&format!("{} operator{state} ", &key[..8]));
        let number: Option<u32> = number.and_then(|number| number.parse().ok());
        assert!(
            number.is_some_and(|number| number > CONFIG.build_time.0),
            "{line:?}"
        );
    }
    bench.executor.advance(secs(1));
    let clients: String = keys[..5].iter().map(|key| format!("\n03 {key}")).collect();
    let clients = format!("ACL:{clients}");
    for (line, list) in [("signer", &signers), ("get acl", &clients)] {
        // One reply has up to 159 bytes.
        assert!(list.len() > 5 + 159);
        let pasted = format!("{line}\rver\r");
        bench.radio.play(Arrival::Damaged { len: 30 });
        let shown = bench.answer(&pasted);
        let rest = shown.strip_prefix(&format!("{line}\r\n{list}\r\n"));
        let rest = rest.unwrap_or_else(|| panic!("{shown:?}"));
        assert!(rest.starts_with("ver\r\n  -> "), "{rest:?}");
        assert!(!rest.contains("event="), "{rest:?}");
        bench.executor.advance(ms(500));
        let log = bench.host.take_shown();
        assert!(log.contains(" event=damaged "), "{log:?}");
    }

    // The host stops in the middle of a list. The rest is lost, and the next command works.
    bench.host.stall(true);
    bench.host.type_in(b"get acl\r");
    bench.executor.advance(secs(20));
    bench.host.stall(false);
    bench.executor.advance(secs(1));
    let shown = bench.answer("signer\r");
    assert_eq!(shown, format!("signer\r\n{signers}\r\n"));
}

#[test]
fn frame_body_not_executed() {
    let mut bench = run(REPEATER, blank_chip(), true);
    bench.host.type_in(b"\xf8\rreboot\r");
    bench.executor.advance(secs(20));
    assert!(bench.chip.restarted().is_none());
    // The same line does restart it when it is typed.
    bench.host.type_in(b"reboot\r");
    bench.executor.advance(secs(20));
    assert!(bench.chip.restarted().is_some());
}

#[test]
fn log_level_by_command() {
    let mut bench = run(REPEATER, blank_chip(), true);
    bench.executor.advance(secs(70));
    assert!(!bench.host.take_shown().contains("event=status"));
    let shown = bench.answer("set usb.log packets\r");
    assert!(shown.contains("  -> OK"), "{shown}");
    bench.executor.advance(secs(70));
    let shown = bench.host.take_shown();
    assert!(shown.contains(" event=status "), "{shown}");
}
