//! The console with a host that can stop reading. The test answers the commands itself.

extern crate std;

use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Context, Poll, Waker};
use std::boxed::Box;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::format;
use std::future::poll_fn;
use std::rc::Rc;
use std::string::String;
use std::sync::Arc;
use std::task::Wake;
use std::vec::Vec;

use amigo_core::config::{BoardLimits, EndpointKind, NodeConfig, Profile, StartKind};
use amigo_core::event::{CommandReply, Fate, Note, RebootReason, RecordKey, RevertReason};
use amigo_core::settings::UsbLog;
use amigo_core::{DropReason, EpochSecs, Origin, TrialKind};
use amigo_proto::{PacketHash, PublicKey};
use amigo_radio::{Clock, Db, Dbm, Hertz};
use proptest::prelude::*;

use super::*;
use crate::mesh_task::LogLine;
use crate::start::{ConsoleCell, MAX_LINE, StartReport};
use crate::storage::queue::StorageFault;
use crate::storage::saver::Report;

const CONFIG: NodeConfig = NodeConfig {
    profile: Profile::Combined(EndpointKind::Sensor),
    relay_allowed: true,
    sleeps: false,
    board: BoardLimits {
        min_frequency: Hertz(863_000_000),
        max_frequency: Hertz(928_000_000),
        min_power: Dbm::from_whole(-9),
        max_power: Dbm::from_whole(27),
        default_power: Dbm::from_whole(20),
        fem_rx_gain: true,
        fem_tx_gain: true,
        adc_multiplier: true,
    },
    settings: &[],
    channels: &[],
    signers: &[],
    contacts: &[],
    version: "v1.2",
    board_name: "test",
    build_date: "1 Jan 2027",
    build_time: EpochSecs(1_800_000_000),
};

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

// ---- Time and host ----

#[derive(Default)]
struct Flag(AtomicBool);

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct TimeState {
    micros: Cell<u64>,
    timers: RefCell<Vec<(Instant, Waker)>>,
}

#[derive(Clone, Default)]
struct TestTime(Rc<TimeState>);

impl Clock for TestTime {
    fn now(&self) -> Instant {
        Instant::from_micros(self.0.micros.get())
    }
}

impl Time for TestTime {
    async fn wait_until(&self, at: Instant) {
        poll_fn(|cx| {
            if self.now() >= at {
                return Poll::Ready(());
            }
            self.0.timers.borrow_mut().push((at, cx.waker().clone()));
            Poll::Pending
        })
        .await;
    }
}

/// The port as the chip has it: bytes go out in packets of 64, and the host has to take each
/// before the next one.
struct HostState {
    typed: VecDeque<u8>,
    packet: Vec<u8>,
    is_sent: bool,
    shown: Vec<u8>,
    flushes: u32,
    reads: bool,
    wakers: Vec<Waker>,
}

#[derive(Clone)]
struct Host(Rc<RefCell<HostState>>);

impl HostState {
    fn take_packet(&mut self) {
        if self.reads && self.is_sent {
            self.shown.append(&mut self.packet);
            self.is_sent = false;
        }
    }
}

impl Host {
    async fn when<R>(&self, mut f: impl FnMut(&mut HostState) -> Option<R>) -> R {
        poll_fn(|cx| {
            let mut host = self.0.borrow_mut();
            match f(&mut host) {
                Some(result) => Poll::Ready(result),
                None => {
                    host.wakers.push(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }

    fn change(&self, f: impl FnOnce(&mut HostState)) {
        let mut host = self.0.borrow_mut();
        f(&mut host);
        host.take_packet();
        host.wakers.drain(..).for_each(Waker::wake);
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
        assert!(!bytes.is_empty());
        self.when(|host| {
            if host.is_sent {
                return None;
            }
            let count = bytes.len().min(PACKET - host.packet.len());
            host.packet.extend(&bytes[..count]);
            host.is_sent = host.packet.len() == PACKET;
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

// ---- The bench ----

struct Bench {
    host: Host,
    time: TestTime,
    cell: &'static ConsoleCell,
    log: &'static Log,
    task: Pin<Box<dyn Future<Output = ()>>>,
    flag: Arc<Flag>,
}

impl Bench {
    fn new() -> Self {
        let host = Host(Rc::new(RefCell::new(HostState {
            typed: VecDeque::new(),
            packet: Vec::new(),
            is_sent: false,
            shown: Vec::new(),
            flushes: 0,
            reads: true,
            wakers: Vec::new(),
        })));
        let time = TestTime::default();
        let cell: &'static mut ConsoleCell = Box::leak(Box::default());
        let (cell, port) = cell.port();
        let log: &'static Log = Box::leak(Box::new(Log::new(CONFIG)));
        let console = Console::new(port, host.clone(), host.clone(), time.clone(), log);
        let mut bench = Self {
            host,
            time,
            cell,
            log,
            task: Box::pin(async {
                console.run().await;
            }),
            flag: Arc::new(Flag(AtomicBool::new(true))),
        };
        bench.settle();
        bench
    }

    fn settle(&mut self) {
        let waker = Waker::from(Arc::clone(&self.flag));
        for _ in 0..10_000 {
            if !self.flag.0.swap(false, Ordering::Relaxed) {
                return;
            }
            let polled = self.task.as_mut().poll(&mut Context::from_waker(&waker));
            assert!(polled.is_pending());
        }
        panic!("the console does not come to rest");
    }

    /// Stops at each timer.
    fn advance(&mut self, time: Duration) {
        self.settle();
        let end = self.time.now() + time;
        while self.time.now() < end {
            let mut timers = self.time.0.timers.borrow_mut();
            let next = timers.iter().map(|timer| timer.0).min();
            let to = next.map_or(end, |next| next.min(end).max(self.time.now()));
            self.time.0.micros.set(to.as_micros());
            timers.retain(|(at, waker)| {
                if *at <= to {
                    waker.wake_by_ref();
                }
                *at > to
            });
            drop(timers);
            self.settle();
        }
    }

    fn send(&mut self, bytes: impl AsRef<[u8]>) {
        self.host.change(|host| host.typed.extend(bytes.as_ref()));
        self.settle();
    }

    fn reads(&mut self, reads: bool) {
        self.host.change(|host| host.reads = reads);
        self.settle();
    }

    /// The next line that the node has got.
    fn command(&mut self) -> Option<String> {
        let line = self.cell.take_line();
        self.settle();
        line.map(|line| line.as_str().into())
    }

    fn reply_with(&mut self, text: &str, framed: bool, more: bool) {
        self.cell.put_reply(&CommandReply {
            to: Origin::Usb,
            text,
            framed,
            more,
        });
        self.settle();
    }

    fn reply(&mut self, text: &str) {
        self.reply_with(text, true, false);
    }

    fn warn(&mut self, kind: TrialKind) {
        let note = Note::TrialReverted {
            kind,
            why: RevertReason::TimeOut,
        };
        self.log.add(self.time.now(), &LogLine::Note(note));
        self.settle();
    }

    /// What the host has read since the last time.
    fn shown(&mut self) -> String {
        let shown = std::mem::take(&mut self.host.0.borrow_mut().shown);
        String::from_utf8(shown).unwrap()
    }
}

// ---- Lines ----

/// What MeshCore's loop prints for this input (`examples/simple_repeater/main.cpp:125-166`), if
/// each command is answered with `reply`.
fn stock(input: &[u8], reply: impl Fn(&str) -> String) -> Vec<u8> {
    let (mut shown, mut command) = (Vec::new(), Vec::new());
    for byte in input.iter().copied().filter(|byte| *byte != b'\n') {
        shown.push(byte);
        if byte != b'\r' {
            command.push(byte);
            continue;
        }
        shown.push(b'\n');
        let reply = reply(str::from_utf8(&command).unwrap());
        if !reply.is_empty() {
            shown.extend(format!("  -> {reply}\r\n").bytes());
        }
        command.clear();
    }
    shown
}

#[test]
fn echo_equals_stock() {
    let reply = |line: &str| match line {
        "" => String::new(),
        line => format!("{} bytes", line.len()),
    };
    let long = format!("{}\r", "x".repeat(MAX_LINE));
    for input in [
        "ver\r",
        "ver\r\n",
        "\r",
        "\r\n\r\n",
        "set name \u{e9}\u{1f4e1}\r\nver\r",
        "a\tb\x1b[A\x00\x01\r",
        "1a|get name\r\n",
        " west F\r",
        &long,
    ] {
        // In one piece, and byte for byte.
        for piece in [input.len(), 1] {
            let mut bench = Bench::new();
            for part in input.as_bytes().chunks(piece) {
                bench.send(part);
                while let Some(line) = bench.command() {
                    match reply(&line).as_str() {
                        "" => bench.advance(REPLY_PAUSE),
                        reply => bench.reply(reply),
                    }
                }
            }
            let theirs = String::from_utf8(stock(input.as_bytes(), reply)).unwrap();
            assert_eq!(bench.shown(), theirs, "{input:?}");
        }
    }
}

#[test]
fn backspace_takes_characters_off_the_screen() {
    let mut bench = Bench::new();
    bench.send("\x08vex\u{20ac}\x7f\x08r\r");
    assert_eq!(bench.command().as_deref(), Some("ver"));
    assert_eq!(bench.shown(), "vex\u{20ac}\x08 \x08\x08 \x08r\r\n");
}

#[test]
fn bad_lines_are_refused() {
    let mut bench = Bench::new();
    let long = "x".repeat(1000);
    bench.send(format!("{long}\r"));
    assert_eq!(bench.command(), None);
    let refusal = "  -> Err - line too long\r\n";
    assert_eq!(bench.shown(), format!("{long}\r\n{refusal}"));

    bench.send(b"set name \xff\r");
    assert_eq!(bench.command(), None);
    let shown = std::mem::take(&mut bench.host.0.borrow_mut().shown);
    assert_eq!(shown, b"set name \xff\r\n  -> Err - not UTF-8\r\n");

    bench.send("ver\r");
    assert_eq!(bench.command().as_deref(), Some("ver"));
}

/// Pasted lines go in one after the other, and each reply comes before the next command.
#[test]
fn pasted_lines_keep_their_replies() {
    let mut bench = Bench::new();
    bench.send("one\rtwo\rthree\r");
    for name in ["one", "two", "three"] {
        assert_eq!(bench.command().as_deref(), Some(name));
        assert_eq!(bench.command(), None);
        bench.advance(ms(50));
        bench.reply(name);
    }
    let all = "one\r\n  -> one\r\ntwo\r\n  -> two\r\nthree\r\n  -> three\r\n";
    assert_eq!(bench.shown(), all);
    // Those of `region load` have none.
    bench.send("region load\r west\r\r");
    for line in ["region load", " west", ""] {
        assert_eq!(bench.command().as_deref(), Some(line));
        bench.advance(REPLY_PAUSE);
    }
}

/// The mesh task is slow to take a line. Nothing is lost.
#[test]
fn lines_wait_for_the_mesh_task() {
    let mut bench = Bench::new();
    bench.send("one\r");
    bench.advance(ms(300));
    bench.send("two\r");
    bench.advance(ms(300));
    assert_eq!(bench.command().as_deref(), Some("one"));
    assert_eq!(bench.command().as_deref(), Some("two"));
}

// ---- Control frames ----

#[test]
fn a_frame_is_skipped_until_it_is_silent() {
    let body: &[u8] = b"\xf8\x00\rreboot\r\n\xf8erase confirm\r";
    for piece in [body.len(), 1, 7] {
        let mut bench = Bench::new();
        bench.send("unfinished");
        for part in body.chunks(piece) {
            bench.send(part);
            bench.advance(ms(99));
        }
        bench.send("reboot\r");
        bench.advance(ms(99));
        bench.send("reboot\r");
        bench.advance(ms(100));
        assert_eq!(bench.command(), None);
        assert_eq!(bench.shown(), "unfinished\r\n");
        bench.send("ver\r");
        assert_eq!(bench.command().as_deref(), Some("ver"));
    }
}

/// The console gets no turn for a long time, while the rest of a frame waits in the port.
#[test]
fn a_busy_processor_ends_no_frame() {
    let mut bench = Bench::new();
    bench.send(b"\xf8abc");
    bench.time.0.micros.set(5_000_000);
    bench.flag.0.store(true, Ordering::Relaxed);
    bench.send("\rreboot\r");
    bench.time.0.micros.set(9_000_000);
    bench.flag.0.store(true, Ordering::Relaxed);
    bench.send("\rreboot\r");
    assert_eq!(bench.command(), None);
}

/// A frame right behind a command has to wait with it.
#[test]
fn a_frame_behind_a_command() {
    let mut bench = Bench::new();
    bench.send(b"ver\r\xf8ab");
    assert_eq!(bench.command().as_deref(), Some("ver"));
    bench.advance(REPLY_PAUSE);
    bench.advance(ms(50));
    bench.send("\rreboot\r");
    bench.advance(ms(200));
    assert_eq!(bench.command(), None);
}

/// The pause before the log ends in the middle of a frame.
#[test]
fn another_timer_ends_no_frame() {
    let mut bench = Bench::new();
    bench.send("ver\r");
    bench.command();
    bench.reply("1");
    bench.advance(ms(450));
    bench.send(b"\xf8ab");
    bench.advance(ms(60));
    bench.send("\rreboot\r");
    bench.advance(ms(200));
    assert_eq!(bench.command(), None);
}

/// Other work must not make a frame last for ever.
#[test]
fn a_frame_ends_while_the_log_goes_on() {
    let mut bench = Bench::new();
    bench.send(b"\xf8");
    for _ in 0..10 {
        bench.advance(ms(30));
        bench.warn(TrialKind::Radio);
    }
    bench.send("ver\r");
    assert_eq!(bench.command().as_deref(), Some("ver"));
}

// ---- Replies ----

#[test]
fn long_replies_come_in_parts() {
    let mut bench = Bench::new();
    bench.send("list\r");
    bench.command();
    bench.warn(TrialKind::Radio);
    bench.reply_with("a\nb\n", true, true);
    bench.advance(ms(1000));
    // The next line waits for the end.
    bench.send("ver\r");
    assert_eq!(bench.command(), None);
    bench.reply_with("c", true, false);
    assert_eq!(bench.shown(), "list\r\n  -> a\nb\nc\r\nver\r\n");

    bench.reply_with("> 1", false, true);
    bench.advance(PART_LIMIT);
    assert!(bench.shown().starts_with("> 1\r\n"), "the rest never came");
}

#[test]
fn names_cannot_control_the_terminal() {
    let mut bench = Bench::new();
    bench.reply("> \x1b[2J\u{9b}x\r\nno\n\u{e9}");
    assert_eq!(bench.shown(), "  -> > ?[2J?x?\nno\n\u{e9}\r\n");
}

/// A late reply to one command, while the next is being typed.
#[test]
fn reply_during_typing() {
    let mut bench = Bench::new();
    bench.send("set name a\r");
    bench.command();
    bench.advance(ms(200));
    bench.send("password ab");
    bench.shown();
    bench.reply("OK");
    assert_eq!(bench.shown(), "\r\n  -> OK\r\npassword **");
    bench.send("c\r");
    assert_eq!(bench.command().as_deref(), Some("password abc"));
}

// ---- The log ----

const TIMED_OUT: &str = "warning: trial of Radio ended with the old value: TimeOut\r\n";

#[test]
fn log_never_inside_reply() {
    let mut bench = Bench::new();
    bench.send("get acl\r");
    bench.warn(TrialKind::Radio);
    bench.advance(ms(300));
    bench.command();
    bench.reply_with("first\n", false, true);
    bench.advance(ms(2000));
    bench.warn(TrialKind::Radio);
    bench.reply_with("second", false, false);
    // A program waits for 400 ms of silence.
    bench.advance(ms(499));
    assert_eq!(bench.shown(), "get acl\r\nfirst\nsecond\r\n");
    bench.advance(ms(1));
    let log = format!("[0.000] {TIMED_OUT}[2.300] {TIMED_OUT}");
    assert_eq!(bench.shown(), log);
}

#[test]
fn log_during_typing() {
    let mut bench = Bench::new();
    bench.send("set na");
    bench.warn(TrialKind::Radio);
    bench.advance(ms(9_000));
    bench.send("m");
    bench.advance(ms(9_999));
    assert_eq!(bench.shown(), "set nam");
    bench.advance(ms(1));
    assert_eq!(bench.shown(), format!("\r\n[0.000] {TIMED_OUT}set nam"));
    bench.send("e x\r");
    assert_eq!(bench.command().as_deref(), Some("set name x"));
}

#[test]
fn a_typed_password_is_not_shown_again() {
    let mut bench = Bench::new();
    bench.send("password hunter2");
    bench.shown();
    bench.warn(TrialKind::Radio);
    bench.advance(TYPING_PAUSE);
    let shown = bench.shown();
    assert!(shown.ends_with("\r\npassword *******"), "{shown}");
}

#[test]
fn log_overflow_reports() {
    let mut bench = Bench::new();
    bench.reads(false);
    for _ in 0..1000 {
        bench.warn(TrialKind::Radio);
    }
    bench.advance(ms(300));
    bench.reads(true);
    bench.advance(ms(1000));
    let shown = bench.shown();
    let whole = shown
        .lines()
        .filter(|line| line.ends_with(TIMED_OUT.trim_end()));
    let kept = whole.count();
    assert!(kept > 20 && kept * 65 < LOG_SIZE + 200, "{kept}");
    let lost: usize = shown
        .lines()
        .find_map(|line| line.strip_prefix('[')?.strip_suffix(" log lines lost]"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(kept + lost, 1000, "{shown}");
}

#[test]
fn lines_of_several_writers_stay_whole() {
    const WRITERS: u32 = 3;
    const LINES: u32 = 20_000;
    let log = &Log::new(CONFIG);
    let (mut last, mut kept, mut lost) = ([None; WRITERS as usize], 0, 0);
    let mut read = |text: &str| {
        let count = text.strip_prefix('[').unwrap();
        if let Some(count) = count.strip_suffix(" log lines lost]") {
            lost += count.parse::<u32>().unwrap();
            return;
        }
        let number = count.strip_prefix("0.000] warning: ").unwrap();
        let number = number.strip_suffix(" records were not saved").unwrap();
        let number = number.parse::<u32>().unwrap();
        let (writer, line) = ((number % WRITERS) as usize, Some(number / WRITERS));
        assert!(last[writer] < line, "in order");
        last[writer] = line;
        kept += 1;
    };
    std::thread::scope(|scope| {
        let writers = [0, 1, 2].map(|writer| {
            scope.spawn(move || {
                for line in 0..LINES {
                    let number = line * WRITERS + writer;
                    log.add(Instant::from_micros(0), &LogLine::RecordsGivenUp(number));
                }
            })
        });
        while !writers.iter().all(|writer| writer.is_finished()) {
            if let Some(line) = log.try_next() {
                read(&line);
            }
        }
    });
    while let Some(line) = log.try_next() {
        read(&line);
    }
    assert_eq!(kept + lost, WRITERS * LINES);
}

#[test]
fn levels() {
    let mut bench = Bench::new();
    let radio = LogLine::RadioGaveUp { reboot: true };
    let restart = LogLine::Restarting(RebootReason::Command);
    let packet = LogLine::Note(Note::Damaged { airtime: ms(300) });
    for (level, lines) in [
        (UsbLog::Warnings, 1),
        (UsbLog::Info, 2),
        (UsbLog::Packets, 4),
        (UsbLog::Warnings, 1),
    ] {
        bench.log.set_level(level);
        for line in [&radio, &restart, &packet] {
            bench.log.add(bench.time.now(), line);
        }
        bench.log.add(bench.time.now(), &status(None, None, None));
        bench.settle();
        assert_eq!(bench.shown().lines().count(), lines, "{level:?}");
    }
}

fn status(
    battery_millivolts: Option<u16>,
    noise_floor: Option<Dbm>,
    storage_fault: Option<StorageFault>,
) -> LogLine<'static> {
    LogLine::Status {
        uptime: ms(0),
        battery_millivolts,
        noise_floor,
        radio_faults: 99_999,
        radio_resets: 0,
        storage_fault,
        records_given_up: 99_999,
    }
}

fn heard(fate: Fate) -> LogLine<'static> {
    LogLine::Note(Note::Packet {
        hash: PacketHash([1, 2, 3, 4, 5, 6, 7, 0xAB]),
        header: 0x15,
        hops: 3,
        snr: Some(Db(-13)),
        rssi: Some(Dbm(-365)),
        airtime: ms(370),
        fate,
    })
}

#[test]
fn packet_log_has_no_contents() {
    let mut bench = Bench::new();
    bench.log.set_level(UsbLog::Packets);
    bench.advance(ms(1234));
    let start = "@1 1234 event=";
    let packet = "hash=01020304050607AB type=GrpTxt route=flood hops=3";
    for (line, shown) in [
        (
            heard(Fate::Dropped(DropReason::HopLimit)),
            format!("dropped {packet} snr=-3.25 rssi=-91.25 airtime_ms=370 reason=HopLimit"),
        ),
        (
            heard(Fate::Relayed),
            format!("relayed {packet} snr=-3.25 rssi=-91.25 airtime_ms=370"),
        ),
        (
            LogLine::Note(Note::Packet {
                hash: PacketHash([0; 8]),
                header: 0xFF,
                hops: 0,
                snr: None,
                rssi: None,
                airtime: ms(50),
                fate: Fate::Sent,
            }),
            "sent hash=0000000000000000 type=unknown route=unknown hops=0 airtime_ms=50".into(),
        ),
        (
            LogLine::Note(Note::Damaged { airtime: ms(50) }),
            "damaged airtime_ms=50".into(),
        ),
    ] {
        bench.log.add(bench.time.now(), &line);
        bench.settle();
        assert_eq!(bench.shown(), format!("{start}{shown}\r\n"));
    }
}

#[test]
fn status_line() {
    let mut bench = Bench::new();
    bench.log.set_level(UsbLog::Packets);
    bench.log.add(bench.time.now(), &status(None, None, None));
    bench.settle();
    let faults = "radio_faults=99999 radio_resets=0 storage=ok records_given_up=99999";
    assert_eq!(bench.shown(), format!("@1 0 event=status {faults}\r\n"));

    let noise = Some(Dbm::from_whole(-117));
    let line = status(Some(3987), noise, Some(StorageFault::OneCopy));
    bench.log.set_free_stack("mesh", 1);
    bench.log.set_free_stack("main task", 4096);
    bench.log.set_free_stack("mesh", 22_576);
    bench.log.add(bench.time.now(), &line);
    bench.settle();
    assert_eq!(
        bench.shown(),
        "@1 0 event=status battery_mv=3987 noise_floor=-117.00 radio_faults=99999 \
         radio_resets=0 storage=one_copy records_given_up=99999 free_stack_mesh=22576 free_stack_main_task=4096\r\n"
    );
}

#[test]
fn free_stacks_line() {
    let mut bench = Bench::new();
    bench.log.set_level(UsbLog::Info);
    bench.log.show_free_stacks(bench.time.now());
    bench.settle();
    assert_eq!(bench.shown(), "", "nothing was measured");

    bench.log.set_free_stack("mesh", 22_576);
    bench.log.set_free_stack("main", 120_000);
    bench.log.show_free_stacks(bench.time.now());
    bench.log.set_level(UsbLog::Warnings);
    bench.log.show_free_stacks(bench.time.now());
    bench.settle();
    let stacks = "free_stack_mesh=22576 free_stack_main=120000";
    assert_eq!(bench.shown(), format!("@1 0 event=stacks {stacks}\r\n"));
}

#[test]
fn start_lines() {
    let mut bench = Bench::new();
    let mut report = StartReport {
        kind: StartKind::Crash,
        storage: Report::default(),
        left_out: amigo_core::core::LeftOut::default(),
        random: true,
        has_keys: true,
        public_keys: [Some(PublicKey([0xA5; 32])), Some(PublicKey([0x5A; 32]))],
    };
    report.storage.starts.crashes = 2;
    bench.log.add(bench.time.now(), &LogLine::Started(&report));
    bench.settle();
    let (sensor, repeater) = ("A5".repeat(32), "5A".repeat(32));
    let start = "@1 0 event=start version=v1.2 build=1_Jan_2027 reason=crash \
                 crashes_in_a_row=2 radio_restarts_in_a_row=0";
    assert_eq!(
        bench.shown(),
        format!("Sensor ID: {sensor}\r\nRepeater ID: {repeater}\r\n{start} safe=no\r\n")
    );

    report.storage.safe_mode = true;
    report.has_keys = false;
    report.public_keys = [None; 2];
    bench.log.add(bench.time.now(), &LogLine::Started(&report));
    bench.settle();
    assert_eq!(
        bench.shown(),
        format!(
            "{start} safe=yes\r\n\
             [0.000] warning: safe mode: saved data cannot be read\r\n\
             [0.000] warning: no identity, so nothing is sent\r\n"
        )
    );
}

/// No line is cut, and none looks like a reply.
#[test]
fn longest_lines_fit() {
    let log = Log::new(CONFIG);
    log.set_level(UsbLog::Packets);
    let late = Instant::from_micros(u64::from(u32::MAX) * 1_000_000);
    for task in ["radio", "mesh", "console", "application"] {
        log.set_free_stack(task, 320_000);
    }
    let noise = Some(Dbm(i16::MIN));
    let longest = status(Some(u16::MAX), noise, Some(StorageFault::OneCopy));
    log.add(late, &longest);
    assert!(
        log.try_next()
            .unwrap()
            .ends_with("free_stack_application=320000")
    );
    log.add(late, &heard(Fate::Dropped(DropReason::DuplicateDirect)));
    assert!(log.try_next().unwrap().ends_with("reason=DuplicateDirect"));
    let failed = Note::SaveFailed(RecordKey::Access);
    log.add(late, &LogLine::Note(failed));
    assert!(
        log.try_next()
            .unwrap()
            .ends_with("not saved: passwords and access")
    );
}

// ---- A host that reads nothing ----

#[test]
fn a_stalled_host_gets_whole_lines_afterwards() {
    let mut bench = Bench::new();
    bench.reads(false);
    bench.warn(TrialKind::Radio);
    bench.warn(TrialKind::Power);
    bench.advance(ms(1000));
    // Commands still work, and their replies are lost.
    bench.send("one\r");
    assert_eq!(bench.command().as_deref(), Some("one"));
    bench.reply("lost");
    bench.advance(ms(600_000));
    assert_eq!(bench.shown(), "");

    bench.reads(true);
    bench.advance(ms(1000));
    let shown = bench.shown();
    let (cut, rest) = shown.split_at(PACKET);
    let first = format!("[0.000] {TIMED_OUT}");
    assert!(first.starts_with(cut));
    let second = first.replace("Radio", "Power");
    assert_eq!(rest, format!("\r\n{first}{second}"));

    bench.send("two\r");
    bench.command();
    bench.reply("2");
    assert_eq!(bench.shown(), "two\r\n  -> 2\r\n");
}

/// Each thing to print costs the limit once, and nothing after that.
#[test]
fn a_stalled_host_costs_no_time() {
    let mut bench = Bench::new();
    bench.reads(false);
    bench.send("one\r");
    bench.advance(WRITE_LIMIT);
    for line in ["one", "two", "three"] {
        assert_eq!(bench.command().as_deref(), Some(line));
        bench.reply(line);
        bench.send(match line {
            "one" => "two\r",
            _ => "three\r",
        });
    }
}

/// The host takes a little now and then, which is slow but no stall.
#[test]
fn a_slow_host_loses_nothing() {
    let mut bench = Bench::new();
    bench.reads(false);
    let text = "0123456789".repeat(15);
    bench.reply(&text);
    for _ in 0..8 {
        bench.advance(ms(200));
        bench.reads(true);
        bench.reads(false);
    }
    bench.reads(true);
    assert_eq!(bench.shown(), format!("  -> {text}\r\n"));
}

proptest! {
    /// Whatever comes, in whatever pieces, and however badly the host reads: the console goes on,
    /// prints no start of a frame, and runs the next command.
    #[test]
    fn any_bytes(
        steps in prop::collection::vec(
            (0..6_u8, prop::collection::vec(
                prop_oneof![
                    Just(b'\r'), Just(b'\n'), Just(0x08), Just(0xF8), Just(b'a'), any::<u8>(),
                ], 0..90,
            ), 0..700_u64), 1..30,
        ),
    ) {
        let mut bench = Bench::new();
        for (kind, bytes, time) in steps {
            match kind {
                0 => bench.reads(false),
                1 => bench.reads(true),
                2 => bench.reply_with("a\nb", true, time % 2 == 0),
                3 => bench.warn(TrialKind::Radio),
                _ => bench.send(&bytes),
            }
            bench.advance(ms(time));
            while bench.command().is_some() {}
        }
        bench.reads(true);
        for _ in 0..60 {
            bench.advance(ms(1000));
            while bench.command().is_some() {}
        }
        prop_assert!(!bench.host.0.borrow().shown.contains(&FRAME));
        bench.host.0.borrow_mut().shown.clear();
        bench.send("\r");
        bench.advance(ms(1000));
        while bench.command().is_some() {}
        bench.send("ver\r");
        prop_assert_eq!(bench.command(), Some("ver".into()));
        bench.reply("1");
        prop_assert!(bench.shown().ends_with("ver\r\n  -> 1\r\n"));
    }
}
