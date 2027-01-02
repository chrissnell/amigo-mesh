//! The loop, with a stand-in for the core that does what a test says.

mod node_common;
mod storage_common;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use amigo_core::config::StartKind;
use amigo_core::event::{
    Area, BoardState, CommandReply, Delivery, Outcome, PersistClass, PersistError, Question,
    RebootReason, RecordKey, RecordRef, SystemRequest,
};
use amigo_core::settings::{Rules, Settings, UsbLog};
use amigo_core::{
    Action, Actions, ClockMark, CoreResources, Counters, EpochSecs, Event, Link, LocalOrigin,
    Origin, PersistOwner, PersistToken, QuestionId, ReplySlot, RxSlot, SendToken, TxSlot, TxToken,
};
use amigo_flash_mock::{MockFlash, Operation};
use amigo_mesh::gate::RadioGate;
use amigo_mesh::history::History;
use amigo_mesh::mesh_task::{Logic, MOST_WORK, MeshTask, Parts, RESTART_LIMIT, WORK_PAUSE};
use amigo_mesh::radio_task::{RadioPort, RadioTask, Time};
use amigo_mesh::start::{
    BoardCell, ConsoleCell, ConsolePort, Kept, LineTooLong, MAX_LINE, REPLY_QUEUE, Raw, ResetCause,
};
use amigo_mesh::storage::flash::FlashArbiter;
use amigo_mesh::storage::saver::{ChaCha20Rng, Conditions, MAX_OPEN, Partitions, SeedableRng};
use amigo_mesh::watchdog::{Beats, TIMEOUT};
use amigo_radio::airtime::time_on_air;
use amigo_radio::mock::{Arrival, CallKind, MockControl, MockRadio};
use amigo_radio::{Access, Clock, Db, Dbm, Duration, Frame, Instant, RadioState};
use embassy_futures::block_on;
use embassy_futures::select::select;
use node_common::*;
use storage_common::node::{ALL, CONFIG, CONTACTS, blank_chip, fail, lived_in};

/// What the slots of an action name. It is there only until the next call, as in the core.
struct Said {
    frame: Vec<u8>,
    text: String,
    more: bool,
    to: Origin,
}

type OnEvent = Box<dyn FnMut(&Event<'_>, &mut Actions, &mut Said)>;
type OnWork = Box<dyn FnMut(&mut Actions) -> bool>;

/// What the stand-in does, and what it was told.
struct Script {
    calls: Vec<(Instant, String)>,
    saves: Vec<(PersistToken, Result<(), PersistError>)>,
    on_event: OnEvent,
    on_work: OnWork,
    deadline: Option<Instant>,
    /// The deadline is still there after a tick.
    always_due: bool,
    usb_log: Rc<Cell<UsbLog>>,
    counters: Counters,
}

struct StandIn {
    script: Rc<RefCell<Script>>,
    calls: u8,
    said: Said,
}

impl StandIn {
    /// Everything that was said before is gone.
    fn begin(&mut self, now: Instant, name: String) {
        self.calls = self.calls.wrapping_add(1);
        self.said = Said {
            frame: vec![self.calls; 10],
            text: format!("reply {}", self.calls),
            more: false,
            to: Origin::Usb,
        };
        self.script.borrow_mut().calls.push((now, name));
    }
}

fn name(event: &Event<'_>) -> String {
    match event {
        Event::Command { line, .. } => format!("Command {line}"),
        Event::RadioState(RadioState::Ready { .. }) => "Ready".into(),
        Event::RadioState(state) => format!("{state:?}"),
        event => {
            let text = format!("{event:?}");
            let end = text.find(|c: char| !c.is_alphanumeric());
            text[..end.unwrap_or(text.len())].into()
        }
    }
}

impl Logic for StandIn {
    fn handle(&mut self, now: Instant, event: Event<'_>, out: &mut Actions) {
        assert_eq!(out.iter().count(), 0, "the last actions are still there");
        self.begin(now, name(&event));
        let mut script = self.script.borrow_mut();
        if let Event::Persisted { token, result } = event {
            script.saves.push((token, result));
        }
        if event == Event::Tick && !script.always_due {
            script.deadline = None;
        }
        (script.on_event)(&event, out, &mut self.said);
    }

    fn work(&mut self, now: Instant, out: &mut Actions) -> bool {
        assert_eq!(out.iter().count(), 0);
        let worked = (self.script.borrow_mut().on_work)(out);
        if worked {
            self.begin(now, "work".into());
        }
        worked
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.script.borrow().deadline
    }

    fn frame(&self, _: TxSlot) -> &[u8] {
        &self.said.frame
    }

    fn delivery(&self, _: RxSlot) -> Delivery<'_> {
        Delivery::EMPTY
    }

    fn reply(&self, _: ReplySlot) -> CommandReply<'_> {
        CommandReply {
            to: self.said.to,
            text: &self.said.text,
            framed: true,
            more: self.said.more,
        }
    }

    fn counters(&self) -> Counters {
        self.script.borrow().counters
    }

    fn calendar(&self) -> EpochSecs {
        EpochSecs(1_900_000_000)
    }

    fn has_trial(&self) -> bool {
        false
    }

    fn record(&self, key: RecordKey) -> RecordRef<'_> {
        if key == RecordKey::Settings {
            let mut settings = Settings::new(Rules::new(&CONFIG, true));
            settings.usb_log = self.script.borrow().usb_log.get();
            return RecordRef::Settings(Box::leak(Box::new(settings)));
        }
        assert_eq!(key, RecordKey::ClockMark);
        RecordRef::ClockMark(ClockMark {
            time: EpochSecs(1_900_000_000),
            ..ClockMark::default()
        })
    }
}

/// The task of the radio, and the one of the loop.
const RADIO_TASK: usize = 0;
const MESH_TASK: usize = 1;

struct Bench {
    executor: Executor,
    script: Rc<RefCell<Script>>,
    console: Rc<RefCell<ConsolePort<'static>>>,
    board: &'static BoardCell,
    beats: &'static Beats,
    radio: MockControl,
    flash: FlashCell,
    chip: TestChip,
    apps: TestApps,
}

/// How a test differs from the ordinary.
struct Like {
    safe: bool,
    radio_reboots: u8,
    may_transmit: bool,
    settings: bool,
    flash: fn() -> MockFlash,
}

const ORDINARY: Like = Like {
    safe: false,
    radio_reboots: 0,
    may_transmit: true,
    settings: true,
    flash: blank_chip,
};

fn slot<T>() -> amigo_core::Slot<T> {
    amigo_core::Slot::new(0, 0)
}

fn nothing() -> OnEvent {
    Box::new(|_, _, _| {})
}

impl Bench {
    /// The tasks have not run yet.
    fn new(like: Like, on_event: OnEvent) -> Self {
        let time = TestTime::new();
        let (radio, control) = MockRadio::new(&time.clock);
        let port: &'static mut RadioPort<Raw, TxToken> = Box::leak(Box::default());
        let (mut link, runner, permission) = port.split();
        if like.settings {
            link.configure(RADIO);
        }
        let board: &'static BoardCell = Box::leak(Box::default());
        let beats: &'static Beats = Box::leak(Box::default());
        let (flash, driver) = share((like.flash)());
        let gate = RadioGate::new(permission, board.supply());
        let arbiter: &'static _ = Box::leak(Box::new(FlashArbiter::new(driver, gate)));
        let part = |range| arbiter.partition(range).unwrap();
        let ranges = stores();
        let saver: &'static Saver = Box::leak(Box::new(Saver::new(Partitions {
            core_a: part(ranges.core_a),
            core_b: part(ranges.core_b),
            last_known_good: part(ranges.last_known_good),
            contacts: part(ranges.contacts),
            diagnostics: part(ranges.diagnostics),
            others: ranges.others.into_iter().map(part).collect(),
        })));
        let conditions = Conditions {
            config: CONFIG,
            image_confirmed: true,
            time: None,
            airtime: None,
            radio: RadioState::Starting,
            start: StartKind::PowerOn,
            sleep: None,
            past: None,
            crash: None,
        };
        let mut tables = Box::new(CoreResources::<CONTACTS, 6, 1, 1, 1, 1, 1, 8, 4, 1>::new());
        block_on(saver.start(
            conditions,
            Some(&mut ChaCha20Rng::seed_from_u64(1)),
            &mut |record| tables.restore(record),
            time.now(),
            async || {},
        ));

        let script = Rc::new(RefCell::new(Script {
            calls: Vec::new(),
            saves: Vec::new(),
            on_event,
            on_work: Box::new(|_| false),
            deadline: None,
            always_due: false,
            usb_log: Rc::new(Cell::new(UsbLog::Warnings)),
            counters: Counters::default(),
        }));
        let logic = Box::leak(Box::new(StandIn {
            script: Rc::clone(&script),
            calls: 0,
            said: Said {
                frame: Vec::new(),
                text: String::new(),
                more: false,
                to: Origin::Usb,
            },
        }));
        let console: &'static mut ConsoleCell = Box::leak(Box::default());
        let (console, console_port) = console.port();
        let chip = TestChip::new(&time, ResetCause::PowerOn, [0; Kept::WORDS]);
        let apps = TestApps::default();
        let mut history = History::default();
        history.starts.radio_reboots = like.radio_reboots;
        let mut task = MeshTask::new(Parts {
            logic,
            apps: (!like.safe).then(|| apps.clone()),
            radio: link,
            saver,
            console,
            board,
            beats,
            time: time.clone(),
            platform: chip.clone(),
            start: StartKind::PowerOn,
            may_transmit: like.may_transmit,
            history,
        });
        let mut executor = Executor::new(&time);
        let radio_time = time.clone();
        executor.spawn(async move {
            match RadioTask::new(radio, radio_time, runner, false).run().await {}
        });
        executor.spawn(async move {
            select(task.run(), saver.run(&time)).await;
        });
        Self {
            executor,
            script,
            console: Rc::new(RefCell::new(console_port)),
            board,
            beats,
            radio: control,
            flash,
            chip,
            apps,
        }
    }

    /// With a working radio, and nothing left to do.
    fn ready(like: Like, on_event: OnEvent) -> Self {
        let mut bench = Self::new(like, nothing());
        bench.executor.advance(ms(1100));
        bench.script.borrow_mut().on_event = on_event;
        bench.take_calls();
        let _ = bench.radio.take_calls();
        bench
    }

    fn take_calls(&self) -> Vec<String> {
        let calls = std::mem::take(&mut self.script.borrow_mut().calls);
        calls.into_iter().map(|(_, name)| name).collect()
    }

    fn command(&self, line: &str) {
        let mut console = self.console.borrow_mut();
        let taken = now_or_never(console.command(line)).expect("the loop takes each line");
        taken.unwrap();
    }

    fn reply(&self) -> Option<(String, bool)> {
        let reply = now_or_never(self.console.borrow_mut().next_reply())?;
        assert!(reply.is_framed());
        Some((reply.text().into(), reply.has_more()))
    }

    fn sent(&self) -> Vec<Vec<u8>> {
        let calls = self.radio.calls();
        let frames = calls.into_iter().filter_map(|(_, call)| match call {
            amigo_radio::mock::Call::Transmit { frame, .. } => Some(frame),
            _ => None,
        });
        frames.collect()
    }
}

fn save_token(number: u32) -> PersistToken {
    PersistToken {
        owner: PersistOwner::Core,
        number,
    }
}

fn persist(number: u32, class: PersistClass) -> Action {
    Action::Persist {
        token: save_token(number),
        key: RecordKey::ClockMark,
        class,
    }
}

fn transmit(number: u32) -> Action {
    Action::Transmit {
        link: Link::LORA,
        token: token(number),
        slot: slot(),
        access: Access::IfClear,
    }
}

fn reboot(reason: RebootReason, after: Duration) -> Action {
    Action::System(SystemRequest::Reboot { reason, after })
}

fn frame(byte: u8) -> Arrival {
    Arrival::Frame(Frame::from_bytes(&[byte; 10], Db(20), Dbm(-400)).unwrap())
}

// ---- Order ----

#[test]
fn work_only_when_idle() {
    let mut bench = Bench::ready(ORDINARY, nothing());
    for byte in 0..3 {
        bench.radio.play(frame(byte));
        bench.executor.settle_one(RADIO_TASK);
    }
    bench.command("one");
    bench.apps.request(Event::TextListeners(true));
    bench.script.borrow_mut().deadline = Some(bench.executor.time.now());
    let mut left = 3;
    bench.script.borrow_mut().on_work = Box::new(move |_| {
        left -= 1;
        left >= 0
    });
    bench.executor.settle_one(MESH_TASK);
    assert_eq!(
        bench.take_calls(),
        [
            "Received",
            "Received",
            "Received",
            "Command one",
            "TextListeners",
            "Tick",
            "work",
            "work",
            "work"
        ]
    );
}

#[test]
fn input_waits_at_most_one_work() {
    let mut bench = Bench::ready(ORDINARY, nothing());
    let console = Rc::clone(&bench.console);
    let mut done = 0;
    // Each piece of work takes long, and meanwhile a line is typed.
    let clock = bench.executor.time.clock.clone();
    bench.script.borrow_mut().on_work = Box::new(move |_| {
        done += 1;
        if done > 3 {
            return false;
        }
        clock.advance(ms(66));
        let line = format!("{done}");
        now_or_never(console.borrow_mut().command(&line))
            .unwrap()
            .unwrap();
        true
    });
    bench.command("0");
    bench.executor.settle();
    // There is a pause before the third.
    bench.executor.advance(WORK_PAUSE);
    assert_eq!(
        bench.take_calls(),
        [
            "Command 0",
            "work",
            "Command 1",
            "work",
            "Command 2",
            "work",
            "Command 3"
        ]
    );
}

/// Pieces of work with these lengths, over and over.
fn work_without_end(bench: &Bench, lengths: &'static [u64]) {
    let clock = bench.executor.time.clock.clone();
    let mut lengths = lengths.iter().cycle();
    bench.script.borrow_mut().on_work = Box::new(move |_| {
        clock.advance(ms(*lengths.next().unwrap()));
        true
    });
}

#[test]
fn slow_work_leaves_pauses_for_applications() {
    for lengths in [&[50][..], &[50, 31, 47], &[1], &[99], &[200]] {
        let mut bench = Bench::ready(ORDINARY, nothing());
        work_without_end(&bench, lengths);
        // It has the lowest priority, so it runs only while the loop waits.
        let gaps = Rc::new(RefCell::new(Vec::new()));
        let (seen, time) = (Rc::clone(&gaps), bench.executor.time.clone());
        bench.executor.spawn(async move {
            loop {
                let before = time.now();
                time.wait_until(before + ms(1)).await;
                seen.borrow_mut().push(time.now().since(before));
            }
        });
        bench.executor.advance(secs(20));
        let longest = *gaps.borrow().iter().max().unwrap();
        let last_piece = ms(*lengths.iter().max().unwrap());
        assert!(
            longest <= MOST_WORK + last_piece,
            "{lengths:?}: {longest:?}"
        );
        assert!(gaps.borrow().len() > 1000, "{lengths:?}");
        assert!(!bench.chip.watchdog_bites());
    }
}

#[test]
fn pauses_lose_no_work_and_cost_a_fifth() {
    for length in [1, 7, 50, 66, 99, 100, 101] {
        let mut bench = Bench::ready(ORDINARY, nothing());
        let clock = bench.executor.time.clock.clone();
        let done = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&done);
        let mut waiting = 0..200;
        bench.script.borrow_mut().on_work = Box::new(move |_| {
            let Some(piece) = waiting.next() else {
                return false;
            };
            clock.advance(ms(length));
            seen.borrow_mut().push((clock.now(), piece));
            true
        });
        let from = bench.executor.time.now();
        bench.command("go");
        bench.executor.advance(secs(60));
        let done = done.borrow();
        assert!(done.iter().map(|(_, piece)| *piece).eq(0..200));
        let took = done.last().unwrap().0.since(from);
        let work = ms(length * 200);
        assert!(took > work, "there are pauses");
        assert!(took <= ms(length * 240), "{length} ms: {took:?}");
    }
}

#[test]
fn all_but_slow_work_goes_on_in_a_pause() {
    let mut bench = Bench::ready(
        ORDINARY,
        Box::new(|event, out, _| {
            if matches!(event, Event::Command { .. }) {
                out.push(persist(1, PersistClass::Critical));
            }
        }),
    );
    work_without_end(&bench, &[50]);
    bench.command("begin");
    bench.executor.settle();
    assert!(bench.take_calls().contains(&"work".into()));

    bench.command("one");
    bench.radio.play(frame(1));
    bench.apps.request(Event::TextListeners(true));
    bench.script.borrow_mut().deadline = Some(bench.executor.time.now() + ms(2));
    bench.executor.advance(WORK_PAUSE - ms(1));
    let mut calls = bench.take_calls();
    calls.sort();
    assert_eq!(
        calls,
        [
            "Command one",
            "Persisted",
            "Received",
            "TextListeners",
            "Tick"
        ]
    );
    bench.executor.advance(ms(1));
    assert_eq!(bench.take_calls()[..2], ["work", "work"]);
}

#[test]
fn work_now_and_then_never_waits_for_a_pause() {
    let mut bench = Bench::ready(ORDINARY, nothing());
    let clock = bench.executor.time.clock.clone();
    let wanted = Rc::new(RefCell::new(false));
    let waits = Rc::clone(&wanted);
    bench.script.borrow_mut().on_work = Box::new(move |_| {
        let is_wanted = waits.replace(false);
        if is_wanted {
            clock.advance(ms(90));
        }
        is_wanted
    });
    for _ in 0..20 {
        *wanted.borrow_mut() = true;
        bench.command("go");
        bench.executor.settle();
        assert_eq!(bench.take_calls(), ["Command go", "work"]);
        bench.executor.advance(WORK_PAUSE);
    }
}

#[test]
fn inputs_go_by_urgency() {
    let mut bench = Bench::ready(
        ORDINARY,
        Box::new(|event, out, _| {
            if matches!(event, Event::Command { line: "begin", .. }) {
                out.push(transmit(1));
            }
        }),
    );
    bench.command("begin");
    bench.executor.settle_one(MESH_TASK);
    // Everything else happens while the loop does not run. The transmission ends, and a
    // frame and a damaged one arrive.
    bench.executor.settle_one(RADIO_TASK);
    bench
        .executor
        .time
        .clock
        .advance(time_on_air(&LORA, 10) + ms(1));
    bench.executor.settle_one(RADIO_TASK);
    bench.radio.play(frame(1));
    bench.executor.settle_one(RADIO_TASK);
    bench.radio.play(Arrival::Damaged { len: 9 });
    bench.executor.settle_one(RADIO_TASK);
    bench.apps.request(Event::TextListeners(true));
    bench.command("last");
    bench.script.borrow_mut().deadline = Some(bench.executor.time.now());
    bench.take_calls();
    bench.executor.settle_one(MESH_TASK);
    let calls = bench.take_calls();
    assert_eq!(
        calls[..6],
        [
            "TxDone",
            "Received",
            "Damaged",
            "Command last",
            "TextListeners",
            "Tick"
        ]
    );
}

/// A core that always has more to do than fits in one call. Nothing else may starve.
#[test]
fn a_deadline_in_the_past_lets_others_in() {
    let mut bench = Bench::ready(ORDINARY, nothing());
    bench.script.borrow_mut().deadline = Some(bench.executor.time.now());
    bench.script.borrow_mut().always_due = true;
    bench.command("poke");
    let mut ticks = 0;
    let console = Rc::clone(&bench.console);
    let clock = bench.executor.time.clock.clone();
    let works = Rc::new(RefCell::new(0));
    let counted = Rc::clone(&works);
    bench.script.borrow_mut().on_work = Box::new(move |_| {
        *counted.borrow_mut() += 1;
        false
    });
    bench.script.borrow_mut().on_event = Box::new(move |event, out, _| {
        if *event == Event::Tick {
            ticks += 1;
            clock.advance(Duration::from_micros(10));
            if ticks == 5 {
                out.push(persist(1, PersistClass::Critical));
                let _ = now_or_never(console.borrow_mut().command("in"));
            }
        }
    });
    // It never comes to rest, so it is polled by hand.
    bench.radio.allow_cancelled_calls();
    for _ in 0..300 {
        if !bench.script.borrow().saves.is_empty() {
            break;
        }
        bench.executor.poll_all_once();
    }
    let calls = bench.take_calls();
    let at = |name: &str| calls.iter().position(|call| call == name);
    assert_eq!(at("Command in"), Some(6), "right after the fifth tick");
    assert_eq!(bench.script.borrow().saves, [(save_token(1), Ok(()))]);
    assert!(*works.borrow() > 0);
}

#[test]
fn actions_done_before_next_call() {
    let mut bench = Bench::ready(
        ORDINARY,
        Box::new(|event, out, _| {
            if matches!(event, Event::Command { .. }) {
                out.push(Action::CommandReply(slot()));
                out.push(transmit(1));
                out.push(Action::Deliver(slot()));
                out.push(Action::Outcome {
                    token: SendToken(7),
                    outcome: Outcome::Replied(slot()),
                });
                out.push(Action::Changed(Area::Messages));
            }
        }),
    );
    // Both lines are there at once, so nothing else runs between the two calls.
    bench.command("one");
    bench.radio.play(frame(1));
    bench.executor.settle_one(RADIO_TASK);
    bench.executor.settle();
    let calls = bench.take_calls();
    assert_eq!(calls[..2], ["Received", "Command one"]);
    // What was said in the call of the command, which is the same number in all.
    let (text, _) = bench.reply().unwrap();
    let number: u8 = text.strip_prefix("reply ").unwrap().parse().unwrap();
    assert_eq!(bench.sent(), [vec![number; 10]]);
    assert_eq!(
        bench.apps.take_seen(),
        [
            "deliver Endpoint",
            "outcome 7 Replied(Slot(0, generation 0)) with reply",
            "changed Messages"
        ]
    );
}

#[test]
fn ticks_at_the_deadline() {
    let mut bench = Bench::ready(ORDINARY, nothing());
    let due = bench.executor.time.now() + ms(333);
    bench.script.borrow_mut().deadline = Some(due);
    // The loop asks for the deadline after each call.
    bench.command("poke");
    bench.executor.settle();
    bench.take_calls();
    bench.executor.advance(secs(1));
    let calls = bench.script.borrow().calls.clone();
    assert_eq!(calls, [(due, "Tick".to_string())]);
}

// ---- Saving ----

#[test]
fn persist_queue_full_reports_error() {
    let mut next = 0;
    let mut bench = Bench::ready(
        ORDINARY,
        Box::new(move |event, out, _| {
            if matches!(event, Event::Command { .. }) {
                while out.room() > 0 {
                    next += 1;
                    out.push(persist(next, PersistClass::Lazy));
                }
            }
        }),
    );
    bench.command("one");
    bench.executor.settle_one(MESH_TASK);
    assert!(bench.script.borrow().saves.is_empty());
    bench.command("two");
    bench.executor.settle_one(MESH_TASK);
    let full = bench.script.borrow().saves.clone();
    assert!(
        full.iter()
            .all(|(_, result)| *result == Err(PersistError::Full))
    );
    assert_eq!(full.len(), 32 - MAX_OPEN);

    // Each request gets one answer.
    bench.executor.advance(secs(400));
    let mut answers = BTreeMap::new();
    for (token, result) in &bench.script.borrow().saves {
        assert!(answers.insert(token.number, *result).is_none());
    }
    assert_eq!(answers.len(), 32);
    assert_eq!(
        answers.values().filter(|result| result.is_ok()).count(),
        MAX_OPEN
    );
}

#[test]
fn a_failed_save_is_told_and_logged() {
    let mut bench = Bench::ready(
        ORDINARY,
        Box::new(|event, out, _| {
            if matches!(event, Event::Command { .. }) {
                out.push(persist(1, PersistClass::Critical));
            }
        }),
    );
    fail(&mut bench.flash.borrow_mut(), Operation::Write, ALL);
    bench.command("save");
    bench.executor.advance(secs(5));
    let saves = bench.script.borrow().saves.clone();
    assert!(
        matches!(saves[..], [(_, Err(PersistError::Flash))]),
        "{saves:?}"
    );
    assert!(bench.chip.has_logged("StorageFault(Some("));
    assert!(bench.take_calls().contains(&"BoardState".into()));
    assert!(bench.apps.0.borrow().facts.storage_fault.is_some());
}

/// The core refuses to send until the clock mark is saved, so nothing is asked of it before.
#[test]
fn apps_wait_for_the_first_clock_mark() {
    let mut first = true;
    let on_event: OnEvent = Box::new(move |event, out, _| {
        if *event == Event::Tick && std::mem::take(&mut first) {
            out.push(persist(9, PersistClass::Critical));
        }
    });
    let mut bench = Bench::new(ORDINARY, on_event);
    bench.apps.request(Event::TextListeners(true));
    bench.command("meanwhile");
    bench.executor.advance(secs(3));
    let calls = bench.take_calls();
    let at = |name: &str| calls.iter().position(|call| call == name).unwrap();
    assert!(at("Command meanwhile") < at("Persisted"));
    assert!(at("Persisted") < at("TextListeners"));
    assert_eq!(bench.script.borrow().saves, [(save_token(9), Ok(()))]);
}

// ---- Radio ----

#[test]
fn frames_that_were_missed_are_counted_with_their_time() {
    let mut bench = Bench::ready(ORDINARY, nothing());
    let seen = Rc::new(RefCell::new(Vec::new()));
    let times = Rc::clone(&seen);
    bench.script.borrow_mut().on_event = Box::new(move |event, _, _| {
        if let Event::Damaged { airtime, .. } = event {
            times.borrow_mut().push(*airtime);
        }
    });
    for byte in 0..6 {
        bench.radio.play(frame(byte));
        bench.executor.settle_one(RADIO_TASK);
    }
    bench.radio.play(Arrival::Damaged { len: 50 });
    bench.executor.settle_one(RADIO_TASK);
    bench.executor.settle();
    let calls = bench.take_calls();
    assert_eq!(calls.iter().filter(|call| *call == "Received").count(), 4);
    let all = time_on_air(&LORA, 10) + time_on_air(&LORA, 10) + time_on_air(&LORA, 50);
    assert_eq!(*seen.borrow(), [all, Duration::ZERO, Duration::ZERO]);
}

#[test]
fn each_transmission_has_one_result() {
    // Two at once: the radio takes one.
    let mut bench = Bench::ready(
        ORDINARY,
        Box::new(|event, out, _| {
            if matches!(event, Event::Command { .. }) {
                out.push(transmit(1));
                out.push(transmit(2));
            }
        }),
    );
    bench.command("send");
    bench.executor.advance(secs(2));
    assert_eq!(
        bench.take_calls()[..3],
        ["Command send", "TxFailed", "TxDone"]
    );
    assert_eq!(bench.sent().len(), 1);
}

#[test]
fn nothing_is_sent_without_keys() {
    let like = Like {
        may_transmit: false,
        ..ORDINARY
    };
    let mut bench = Bench::ready(
        like,
        Box::new(|event, out, _| {
            if matches!(event, Event::Command { .. }) {
                out.push(transmit(1));
            }
        }),
    );
    bench.command("send");
    bench.executor.advance(secs(2));
    assert_eq!(bench.take_calls()[..2], ["Command send", "TxFailed"]);
    assert!(bench.sent().is_empty());
}

/// The loop's part: the core is told of the failed radio, and each frame fails at once.
#[test]
fn sends_fail_with_radio_failed() {
    let like = Like {
        radio_reboots: 3,
        ..ORDINARY
    };
    let mut bench = Bench::ready(
        like,
        Box::new(|event, out, _| {
            if matches!(event, Event::Command { .. }) {
                out.push(transmit(1));
            }
        }),
    );
    bench.radio.dead_until_reset(u32::MAX);
    bench.executor.advance(secs(70));
    assert!(bench.take_calls().contains(&"Failed".into()));
    assert!(bench.chip.restarted().is_none());
    for _ in 0..3 {
        bench.command("send");
        bench.executor.settle();
        assert_eq!(bench.take_calls(), ["Command send", "TxFailed"]);
    }
    assert!(bench.sent().is_empty());
}

#[test]
fn board_state_reaches_the_core() {
    let mut bench = Bench::ready(ORDINARY, nothing());
    let seen = Rc::new(RefCell::new(Vec::new()));
    let states = Rc::clone(&seen);
    bench.script.borrow_mut().on_event = Box::new(move |event, _, _| {
        if let Event::Board(state) = event {
            states.borrow_mut().push(*state);
        }
    });
    let state = BoardState {
        battery_millivolts: Some(3900),
        ..BoardState::default()
    };
    bench.board.set_state(state);
    bench.executor.advance(secs(3));
    assert_eq!(*seen.borrow(), [state]);
    bench.radio.deaf();
    bench.executor.advance(secs(60));
    let last = *seen.borrow().last().unwrap();
    assert_eq!(last.battery_millivolts, Some(3900));
    assert!(last.radio_faults > 0);
}

/// Every copy that was heard, and only what has really gone out.
#[test]
fn raw_feed_has_what_was_on_air() {
    let mut bench = Bench::ready(
        ORDINARY,
        Box::new(|event, out, said| match event {
            Event::Command {
                line: "configure", ..
            } => out.push(Action::Configure {
                link: Link::LORA,
                config: RADIO,
            }),
            Event::Command { line, .. } => {
                said.frame = vec![line.len() as u8; 20];
                out.push(transmit(1));
            }
            _ => {}
        }),
    );
    let feed = |bench: &Bench| std::mem::take(&mut bench.apps.0.borrow_mut().frames);
    bench.radio.play(frame(7));
    bench.executor.advance(ms(5));
    bench.radio.play(frame(7));
    bench.executor.advance(ms(5));
    let heard = feed(&bench);
    assert_eq!(heard.len(), 2);
    assert!(
        heard
            .iter()
            .all(|(what, bytes, _)| what == "heard" && *bytes == [7; 10])
    );

    bench.command("configure");
    bench.executor.advance(ms(100));
    bench.command("sent");
    bench.executor.settle();
    // Not before the radio says that it is out.
    assert!(feed(&bench).is_empty());
    bench.executor.advance(secs(2));
    assert_eq!(bench.sent().len(), 1);
    let airtime = time_on_air(&LORA, 20);
    assert_eq!(feed(&bench), [("sent".into(), vec![4; 20], airtime)]);

    bench.radio.tx_fails();
    bench.command("not sent");
    bench.executor.advance(secs(2));
    assert!(feed(&bench).is_empty());
}

// ---- Names of contacts ----

const NAMED: Like = Like {
    flash: lived_in,
    ..ORDINARY
};

fn names(bench: &Bench) -> Vec<String> {
    let mut seen = bench.apps.take_seen();
    seen.retain(|what| what.starts_with("name "));
    seen
}

fn want(bench: &Bench, row: u8, key: u8) {
    let wanted = (
        amigo_core::ContactRow(row),
        amigo_proto::PublicKey([key; 32]),
    );
    bench.apps.0.borrow_mut().wanted_name = Some(wanted);
    // An application has asked.
    bench.apps.request(Event::CommandMore(LocalOrigin::Usb));
}

#[test]
fn a_name_is_read_and_one_that_is_not_there_ends_the_wish() {
    let mut bench = Bench::ready(NAMED, nothing());
    want(&bench, 0, 0x31);
    bench.executor.advance(ms(5));
    assert_eq!(names(&bench), [r#"name Some("Example")"#]);
    // Another contact had this row when the name was saved, and nothing was ever saved here.
    for (row, key) in [(0, 0x32), (1, 0x31)] {
        want(&bench, row, key);
        bench.executor.advance(secs(5));
        assert_eq!(names(&bench), ["name None"]);
    }
}

#[test]
fn a_name_that_cannot_be_read_ends_the_wish() {
    let mut bench = Bench::ready(NAMED, nothing());
    fail(&mut bench.flash.borrow_mut(), Operation::Read, ALL);
    want(&bench, 0, 0x31);
    bench.executor.advance(secs(5));
    assert_eq!(names(&bench), ["name None"]);
}

/// The save waits because a long frame arrives, so the name does too. Frames come all the time and
/// drop the reading each time.
#[test]
fn a_name_waits_for_saves_and_frames_and_still_comes() {
    let mut bench = Bench::ready(
        NAMED,
        Box::new(|event, out, _| {
            if let Event::Command { .. } = event {
                out.push(persist(70, PersistClass::Critical));
            }
        }),
    );
    bench.radio.play_for(ms(400), frame(1));
    bench.executor.advance(ms(10));
    bench.command("save");
    bench.executor.settle();
    want(&bench, 0, 0x31);
    bench.take_calls();
    for _ in 0..50 {
        bench.radio.play(frame(2));
        bench.executor.advance(ms(5));
        // Each was handled at once.
        let calls = bench.take_calls();
        assert!(calls.contains(&"Received".into()), "{calls:?}");
        assert!(names(&bench).is_empty());
        assert!(
            !bench
                .script
                .borrow()
                .saves
                .iter()
                .any(|(token, _)| *token == save_token(70))
        );
    }
    bench.executor.advance(secs(1));
    assert_eq!(names(&bench), [r#"name Some("Example")"#]);
    let calls = bench.take_calls();
    assert!(calls.contains(&"Persisted".into()), "{calls:?}");
}

// ---- Log ----

fn logged(bench: &Bench, kind: &str) -> Vec<String> {
    let log = &bench.chip.state.borrow().log;
    let lines = log.iter().filter(|line| line.starts_with(kind));
    lines.cloned().collect()
}

/// Each command changes the level to its text, and says that the settings have changed.
fn sets_the_level(level: &Rc<Cell<UsbLog>>) -> OnEvent {
    let level = Rc::clone(level);
    Box::new(move |event, out, _| {
        if let Event::Command { line, .. } = event {
            level.set(match *line {
                "details" => UsbLog::Details,
                "packets" => UsbLog::Packets,
                "info" => UsbLog::Info,
                _ => UsbLog::Warnings,
            });
            out.push(Action::Changed(Area::Settings));
        }
    })
}

#[test]
fn the_level_is_logged_at_the_start_and_when_it_changes() {
    for safe in [false, true] {
        let mut bench = Bench::new(Like { safe, ..ORDINARY }, nothing());
        let level = Rc::clone(&bench.script.borrow().usb_log);
        level.set(UsbLog::Info);
        bench.script.borrow_mut().on_event = sets_the_level(&level);
        bench.executor.settle();
        assert_eq!(logged(&bench, "Level"), ["Level(Info)"]);
        for line in ["info", "packets", "packets", "details", "warnings"] {
            bench.command(line);
            bench.executor.settle();
        }
        assert_eq!(
            logged(&bench, "Level"),
            [
                "Level(Info)",
                "Level(Packets)",
                "Level(Details)",
                "Level(Warnings)"
            ]
        );
    }
}

#[test]
fn the_status_is_logged_once_a_minute_at_the_two_highest_levels() {
    let mut bench = Bench::ready(ORDINARY, nothing());
    let level = Rc::clone(&bench.script.borrow().usb_log);
    bench.script.borrow_mut().on_event = sets_the_level(&level);
    bench.board.set_state(BoardState {
        battery_millivolts: Some(3900),
        ..BoardState::default()
    });
    bench.radio.set_health(Some(Dbm::from_whole(-112)), 0);
    for line in ["warnings", "info"] {
        bench.command(line);
        bench.executor.advance(secs(300));
        assert!(logged(&bench, "Status").is_empty());
    }

    bench.command("packets");
    bench.executor.advance(secs(59));
    assert!(logged(&bench, "Status").is_empty());
    bench.executor.advance(secs(2));
    let lines = logged(&bench, "Status");
    assert_eq!(lines.len(), 1);
    for part in [
        "battery_millivolts: Some(3900)",
        &format!("noise_floor: {:?}", Some(Dbm::from_whole(-112))),
        "radio_faults: 0",
        "storage_fault: None",
        "records_given_up: 0",
    ] {
        assert!(lines[0].contains(part), "{part}: {}", lines[0]);
    }
    bench.executor.advance(secs(300));
    assert!((5..=6).contains(&logged(&bench, "Status").len()));

    bench.command("details");
    let before = logged(&bench, "Status").len();
    bench.executor.advance(secs(300));
    assert!((4..=5).contains(&(logged(&bench, "Status").len() - before)));

    bench.command("info");
    let before = logged(&bench, "Status").len();
    bench.executor.advance(secs(300));
    assert_eq!(logged(&bench, "Status").len(), before);
}

/// Each has what was counted since the one before it, or since the level was set.
#[test]
fn a_summary_is_logged_every_five_minutes_from_info_on() {
    let mut bench = Bench::ready(ORDINARY, nothing());
    let level = Rc::clone(&bench.script.borrow().usb_log);
    bench.script.borrow_mut().on_event = sets_the_level(&level);
    let count = |bench: &Bench, heard| bench.script.borrow_mut().counters.received_flood += heard;
    count(&bench, 100);
    bench.command("warnings");
    bench.executor.advance(secs(900));
    assert!(logged(&bench, "Summary").is_empty());

    bench.command("info");
    bench.executor.advance(secs(1));
    for (number, heard) in [(1, 7), (2, 0), (3, 30)] {
        count(&bench, heard);
        bench.executor.advance(secs(285));
        assert_eq!(logged(&bench, "Summary").len(), number - 1);
        bench.executor.advance(secs(15));
        let lines = logged(&bench, "Summary");
        assert_eq!(lines.len(), number);
        let heard = format!("received_flood: {heard},");
        assert!(lines[number - 1].contains(&heard), "{lines:?}");
    }
}

/// The application that gets raw packets is not needed for it.
#[test]
fn whole_packets_are_logged_only_with_details() {
    for (line, count) in [("packets", 0), ("details", 1)] {
        let mut bench = Bench::ready(ORDINARY, nothing());
        let level = Rc::clone(&bench.script.borrow().usb_log);
        bench.script.borrow_mut().on_event = sets_the_level(&level);
        bench.command(line);
        bench.executor.settle();
        bench.radio.play(frame(5));
        bench.executor.advance(secs(1));
        let mut sends = true;
        bench.script.borrow_mut().on_event = Box::new(move |_, out, _| {
            if std::mem::take(&mut sends) {
                out.push(transmit(1));
            }
        });
        bench.command("anything");
        bench.executor.advance(secs(2));
        let frames = logged(&bench, "Frame");
        let of = |is_sent: bool| {
            let end = format!("is_sent: {is_sent} }}");
            frames.iter().filter(|line| line.ends_with(&end)).count()
        };
        assert_eq!([of(false), of(true)], [count; 2], "{line}: {frames:?}");
    }
}

/// Times at which the loop ran while nothing happened.
fn idle_runs(level: UsbLog) -> usize {
    let mut bench = Bench::new(ORDINARY, nothing());
    bench.script.borrow().usb_log.set(level);
    bench.executor.advance(secs(10));
    let runs = Rc::new(Cell::new(0));
    let counter = Rc::clone(&runs);
    // It is asked for work each time.
    bench.script.borrow_mut().on_work = Box::new(move |_| {
        counter.set(counter.get() + 1);
        false
    });
    bench.executor.advance(secs(300));
    runs.get()
}

#[test]
fn the_log_does_not_wake_the_loop() {
    let runs = idle_runs(UsbLog::Warnings);
    assert!(runs > 0);
    assert_eq!(idle_runs(UsbLog::Info), runs);
    assert_eq!(idle_runs(UsbLog::Packets), runs);
    assert_eq!(idle_runs(UsbLog::Details), runs);
}

// ---- Console ----

/// Answers each command with as many replies as its line says.
fn in_parts() -> OnEvent {
    let mut left = 0;
    Box::new(move |event, out, said| {
        match event {
            Event::Command { line, .. } => left = line.parse().unwrap(),
            Event::CommandMore(LocalOrigin::Usb) => {}
            _ => return,
        }
        if left > 0 {
            left -= 1;
            said.more = left > 0;
            said.text = format!("{left} more");
            out.push(Action::CommandReply(slot()));
        }
    })
}

#[test]
fn safe_console_answers() {
    let like = Like {
        safe: true,
        ..ORDINARY
    };
    let mut bench = Bench::ready(like, in_parts());
    bench.command("1");
    bench.executor.settle();
    assert_eq!(bench.reply(), Some(("0 more".into(), false)));
    assert_eq!(bench.reply(), None);
}

#[test]
fn console_answers_with_radio_failed() {
    let like = Like {
        radio_reboots: 3,
        ..ORDINARY
    };
    let mut bench = Bench::ready(like, in_parts());
    bench.radio.dead_until_reset(u32::MAX);
    bench.executor.advance(secs(70));
    assert!(bench.take_calls().contains(&"Failed".into()));
    bench.command("1");
    bench.executor.settle();
    assert_eq!(bench.reply(), Some(("0 more".into(), false)));
}

#[test]
fn console_long_reply_in_parts() {
    let mut bench = Bench::ready(ORDINARY, in_parts());
    bench.command("3");
    for left in (0..3).rev() {
        bench.executor.advance(secs(1));
        // The next part is asked for only when this one is taken.
        assert_eq!(bench.reply(), Some((format!("{left} more"), left > 0)));
        assert_eq!(bench.reply(), None);
        bench.executor.settle();
    }
    bench.executor.advance(secs(1));
    assert_eq!(bench.reply(), None);
    let more = bench.take_calls();
    assert_eq!(more.iter().filter(|call| *call == "CommandMore").count(), 2);
}

/// A computer that stops reading must not stop the node, and gets the newest afterwards.
#[test]
fn console_that_reads_nothing_holds_up_nobody() {
    let mut bench = Bench::ready(ORDINARY, in_parts());
    for _ in 0..20 {
        bench.command("3");
        bench.executor.settle();
    }
    let mut replies = 0;
    while bench.reply().is_some() {
        replies += 1;
        assert!(replies < 100);
    }
    assert!(replies >= REPLY_QUEUE);
    bench.executor.settle();
    while bench.reply().is_some() {}
    bench.command("1");
    bench.executor.settle();
    assert_eq!(bench.reply(), Some(("0 more".into(), false)));
}

#[test]
fn console_refuses_a_long_line() {
    let bench = Bench::ready(ORDINARY, nothing());
    bench.command(&"x".repeat(MAX_LINE));
    let mut console = bench.console.borrow_mut();
    let line = "x".repeat(MAX_LINE + 1);
    assert_eq!(now_or_never(console.command(&line)), Some(Err(LineTooLong)));
}

#[test]
fn replies_go_to_whoever_asked() {
    let mut bench = Bench::ready(
        ORDINARY,
        Box::new(|event, out, said| {
            if matches!(event, Event::Command { .. }) {
                said.to = Origin::Application;
                said.text = "for you".into();
                out.push(Action::CommandReply(slot()));
            }
        }),
    );
    bench.apps.request(Event::Command {
        from: LocalOrigin::Application,
        line: "ver",
    });
    bench.executor.settle();
    assert_eq!(bench.apps.take_seen(), ["reply for you"]);
    assert_eq!(bench.reply(), None);
}

// ---- Questions ----

fn ask(question: u32, about: Question) -> Action {
    Action::Ask {
        question: QuestionId(question),
        about,
    }
}

type Answers = Rc<RefCell<Vec<(u32, Option<String>)>>>;

fn asks(about: Question) -> (OnEvent, Answers) {
    let answers = Answers::default();
    let seen = Rc::clone(&answers);
    let on_event: OnEvent = Box::new(move |event, out, said| match event {
        Event::Command { .. } => {
            said.text = "gain 5".into();
            out.push(ask(4, about));
        }
        Event::Answer { question, text } => {
            let text = text.ok().map(Into::into);
            seen.borrow_mut().push((question.0, text));
        }
        _ => {}
    });
    (on_event, answers)
}

#[test]
fn questions_about_the_past_are_answered_at_once() {
    for (about, text) in [
        (Question::Crash, "-none-"),
        (Question::ClearCrash, "OK"),
        (Question::Events, "0s ago: power on"),
    ] {
        let (on_event, answers) = asks(about);
        let mut bench = Bench::ready(ORDINARY, on_event);
        bench.command("ask");
        bench.executor.settle();
        assert_eq!(*answers.borrow(), [(4, Some(text.into()))]);
    }
}

#[test]
fn a_sensor_setting_goes_to_the_application() {
    let (on_event, answers) = asks(Question::SetSensor(slot()));
    let mut bench = Bench::ready(ORDINARY, on_event);
    bench.command("ask");
    bench.executor.settle();
    assert_eq!(bench.apps.take_seen(), ["sensor gain 5"]);
    assert!(answers.borrow().is_empty());

    // In safe mode nobody takes it.
    let (on_event, answers) = asks(Question::SetSensor(slot()));
    let like = Like {
        safe: true,
        ..ORDINARY
    };
    let mut bench = Bench::ready(like, on_event);
    bench.command("ask");
    bench.executor.settle();
    assert_eq!(*answers.borrow(), [(4, None)]);
}

#[test]
fn factory_reset_erases_answers_and_restarts() {
    let (on_event, answers) = asks(Question::FactoryReset);
    let mut bench = Bench::ready(ORDINARY, on_event);
    bench.command("erase");
    bench.executor.advance(ms(900));
    assert_eq!(
        *answers.borrow(),
        [(4, Some("File system erase: OK".into()))]
    );
    assert!(bench.chip.restarted().is_none(), "the reply comes first");
    bench.executor.advance(secs(7));
    assert!(bench.chip.restarted().is_some());
    assert_eq!(bench.chip.kept_now().planned, Some(RebootReason::Command));
    let flash = bench.flash.borrow().clone();
    let started = Begin::on(flash).start();
    let amigo_mesh::start::Boot::Normal(node) = &started.boot else {
        panic!("a reset node starts normally");
    };
    assert!(node.report().storage.first_start || node.report().storage.reset.is_some());
}

// ---- Restarting ----

#[test]
fn restart_waits_for_the_frame_and_the_saves() {
    let mut bench = Bench::ready(
        ORDINARY,
        Box::new(|event, out, _| {
            if matches!(event, Event::Command { .. }) {
                out.push(transmit(1));
                out.push(persist(1, PersistClass::Lazy));
                out.push(reboot(RebootReason::Settings, Duration::ZERO));
            }
        }),
    );
    let from = bench.executor.time.now();
    bench.command("reboot");
    bench.executor.advance(secs(6));
    let at = bench.chip.restarted().expect("it restarts");
    assert!(at >= from + time_on_air(&LORA, 10));
    assert!(at < from + RESTART_LIMIT);
    assert_eq!(bench.radio.tx_cut_off(), 0);
    assert_eq!(bench.script.borrow().saves, [(save_token(1), Ok(()))]);
    assert_eq!(bench.apps.take_seen(), ["closing"]);
    assert_eq!(bench.chip.kept_now().planned, Some(RebootReason::Settings));
}

#[test]
fn restart_does_not_wait_for_ever() {
    let mut bench = Bench::ready(
        ORDINARY,
        Box::new(|event, out, _| {
            if matches!(event, Event::Command { .. }) {
                out.push(transmit(1));
                out.push(reboot(RebootReason::Command, secs(2)));
            }
        }),
    );
    bench.radio.allow_cancelled_calls();
    // Without this the radio task would end the transmission itself.
    bench.radio.slow_next(CallKind::Transmit, secs(60));
    let from = bench.executor.time.now();
    bench.command("reboot");
    bench.executor.advance(secs(10));
    let at = bench.chip.restarted().expect("it restarts");
    assert!(at >= from + secs(2) + RESTART_LIMIT);
    assert!(at < from + secs(2) + RESTART_LIMIT + ms(50));
}

#[test]
fn no_new_frame_once_the_restart_has_begun() {
    let mut bench = Bench::ready(
        ORDINARY,
        Box::new(|event, out, _| match event {
            Event::Command { line: "reboot", .. } => {
                out.push(transmit(1));
                out.push(reboot(RebootReason::Command, Duration::ZERO));
            }
            Event::Command { .. } => out.push(transmit(2)),
            _ => {}
        }),
    );
    bench.command("reboot");
    bench.executor.advance(ms(20));
    bench.command("send");
    bench.executor.advance(secs(1));
    assert_eq!(bench.sent().len(), 1);
    assert!(bench.take_calls().contains(&"ChannelBusy".into()));
}

#[test]
fn power_off_saves_first() {
    let mut bench = Bench::ready(
        ORDINARY,
        Box::new(|event, out, _| {
            if matches!(event, Event::Command { .. }) {
                out.push(persist(1, PersistClass::Lazy));
                out.push(Action::System(SystemRequest::PowerOff));
            }
        }),
    );
    bench.command("poweroff");
    bench.executor.advance(secs(2));
    assert!(bench.chip.state.borrow().off);
    assert_eq!(bench.script.borrow().saves, [(save_token(1), Ok(()))]);
}

// ---- Watchdog ----

#[test]
fn watchdog_is_fed_while_all_run() {
    let mut bench = Bench::ready(ORDINARY, nothing());
    bench.executor.advance(secs(100));
    assert!(!bench.chip.watchdog_bites());

    // A part of the application that has promised to report, and stops.
    let beat = bench.beats.add().unwrap();
    for _ in 0..10 {
        bench.executor.advance(secs(10));
        beat.beat();
    }
    assert!(!bench.chip.watchdog_bites());
    bench.executor.advance(TIMEOUT + secs(3));
    assert!(bench.chip.watchdog_bites());
}

#[test]
fn watchdog_bites_if_the_radio_task_hangs() {
    let mut bench = Bench::ready(ORDINARY, nothing());
    bench.radio.allow_cancelled_calls();
    bench.radio.slow_next(CallKind::Check, secs(3600));
    bench.executor.advance(secs(61) + TIMEOUT + secs(3));
    assert!(bench.chip.watchdog_bites());
}
