//! A whole node on a computer: mock flash, a mock radio, a clock that moves only when a test
//! moves it, and a chip that only writes down what it is told.
#![allow(dead_code, reason = "each test file uses a part of this")]

use std::cell::{Cell, RefCell};
use std::future::{Future, poll_fn};
use std::ops::Range;
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use amigo_core::config::StartKind;
use amigo_core::event::{
    Area as Changed, ChangeError, CommandReply, Delivery, EditDone, Outcome, RebootReason,
};
use amigo_core::settings::SettingOf;
use amigo_core::{ContactRow, EditToken, Event, NodeConfig, QuestionId, SendToken, TxToken};
use amigo_flash_mock::MockFlash;
use amigo_mesh::console::Log;
use amigo_mesh::crash::{Area, Trace};
use amigo_mesh::mesh_task::{Apps, Facts, LogLine};
use amigo_mesh::radio_task::Time;
use amigo_mesh::rng::{ChaCha20Rng, NoNoise};
use amigo_mesh::start::{
    BoardCell, Boot, Interface, IntoRadio, Kept, Past, Platform, Raw, ResetCause, Resources, Setup,
    StorePart, start,
};
use amigo_mesh::storage::driver::Simulated;
use amigo_mesh::storage::record::{CrashKind, CrashRecord};
use amigo_mesh::storage::saver::{Partitions, SeedableRng};
use amigo_mesh::watchdog::TIMEOUT;
use amigo_proto::PublicKey;
use amigo_radio::mock::{Call, CallKind, ManualClock, MockControl, MockRadio};
use amigo_radio::{Clock, Dbm, Duration, Frame, Hertz, Instant, LoraParams, RadioConfig};

use crate::storage_common::Shared;
use crate::storage_common::node::{
    CONFIG, CONTACT, CONTACTS, CORE_A, CORE_B, DIAGNOSTICS, GOOD, OTHER,
};

pub const LORA: LoraParams = LoraParams {
    bandwidth: Hertz(62_500),
    sf: 8,
    cr: 5,
};

pub const RADIO: RadioConfig = RadioConfig {
    frequency: Hertz(869_618_000),
    lora: LORA,
    power: Dbm::from_whole(10),
    cad: false,
    int_thresh: 0,
    rx_boosted: true,
    fem_rx_gain: true,
    recalibrate_every: None,
};

pub const WITH_FREQUENCY: NodeConfig = NodeConfig {
    settings: &[SettingOf::Radio(RADIO.frequency, LORA)],
    ..CONFIG
};

pub const CONTACT_KEYS: usize = 2 * CONTACTS;
pub type Driver = Simulated<Shared<'static>>;
pub type Store = StorePart<Driver>;
pub type Saver = amigo_mesh::storage::saver::Saver<Raw, Store, CONTACTS, CONTACT_KEYS>;
type Memory = Resources<Driver, CONTACTS, CONTACT_KEYS, 6, 4, 2, 8, 2, 2, 8, 4, 2>;

pub const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

pub const fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

// ---- Time and tasks ----

#[derive(Default)]
pub struct Flag(AtomicU32);

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl Flag {
    pub fn take(&self) -> bool {
        self.0.swap(0, Ordering::Relaxed) > 0
    }
}

#[derive(Clone)]
pub struct TestTime {
    pub clock: ManualClock,
    timers: Rc<RefCell<Vec<(Instant, Waker)>>>,
}

impl TestTime {
    pub fn new() -> Self {
        Self {
            clock: ManualClock::new(Instant::from_micros(1_000_000)),
            timers: Rc::default(),
        }
    }
}

impl Clock for TestTime {
    fn now(&self) -> Instant {
        self.clock.now()
    }
}

impl Time for TestTime {
    async fn wait_until(&self, at: Instant) {
        poll_fn(|cx| {
            if self.clock.now() >= at {
                return Poll::Ready(());
            }
            let mut timers = self.timers.borrow_mut();
            let is_known =
                |(known, waker): &(Instant, Waker)| *known == at && waker.will_wake(cx.waker());
            if !timers.iter().any(is_known) {
                timers.push((at, cx.waker().clone()));
            }
            Poll::Pending
        })
        .await;
    }
}

/// A task never ends.
type Task = Pin<Box<dyn Future<Output = ()>>>;

/// Runs tasks that only the clock and each other wake.
pub struct Executor {
    pub time: TestTime,
    tasks: Vec<(Task, Arc<Flag>)>,
}

impl Executor {
    pub fn new(time: &TestTime) -> Self {
        Self {
            time: time.clone(),
            tasks: Vec::new(),
        }
    }

    pub fn spawn(&mut self, task: impl Future + 'static) {
        let flag = Arc::new(Flag::default());
        flag.wake_by_ref();
        let task = async move {
            task.await;
            panic!("a task has ended");
        };
        self.tasks.push((Box::pin(task), flag));
    }

    /// Runs one task until it waits.
    pub fn settle_one(&mut self, task: usize) -> bool {
        let (task, flag) = &mut self.tasks[task];
        let waker = Waker::from(Arc::clone(flag));
        let mut ran = false;
        for _ in 0..10_000 {
            if !flag.take() {
                return ran;
            }
            ran = true;
            let _ = task.as_mut().poll(&mut Context::from_waker(&waker));
        }
        panic!("the task does not come to rest");
    }

    /// Polls each task once, for tasks that never come to rest.
    pub fn poll_all_once(&mut self) {
        for (task, flag) in &mut self.tasks {
            let waker = Waker::from(Arc::clone(flag));
            let _ = task.as_mut().poll(&mut Context::from_waker(&waker));
        }
    }

    /// Runs all until all wait. The first has the highest priority.
    pub fn settle(&mut self) {
        while (0..self.tasks.len()).any(|task| self.settle_one(task)) {}
    }

    /// Moves the clock, and stops at each timer.
    pub fn advance(&mut self, time: Duration) {
        self.advance_until(time, || false);
    }

    /// The same, until something has happened. True if it has.
    pub fn advance_until(&mut self, time: Duration, done: impl Fn() -> bool) -> bool {
        let end = self.time.now() + time;
        let hop = if time > secs(60) { ms(250) } else { ms(5) };
        self.settle();
        while self.time.now() < end && !done() {
            let now = self.time.now();
            let timers = self.time.timers.borrow();
            let next = timers.iter().map(|timer| timer.0).min();
            drop(timers);
            let to = next
                .map_or(end, |next| next.max(now))
                .min(end)
                .min(now + hop);
            self.time.clock.advance(to.since(now));
            self.time.timers.borrow_mut().retain(|(at, waker)| {
                if *at <= to {
                    waker.wake_by_ref();
                }
                *at > to
            });
            self.settle();
        }
        done()
    }
}

/// Polls something once.
pub fn now_or_never<T>(future: impl Future<Output = T>) -> Option<T> {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => Some(value),
        Poll::Pending => None,
    }
}

// ---- The chip ----

pub struct ChipState {
    pub cause: ResetCause,
    pub kept: [u32; Kept::WORDS],
    pub crash: Area,
    pub trace: [u32; Trace::WORDS],
    fed: Instant,
    pub restarted: Option<Instant>,
    pub off: bool,
    pub log: Vec<String>,
    /// Gets the same lines, as in a program.
    pub usb: Option<&'static Log>,
}

#[derive(Clone)]
pub struct TestChip {
    pub state: Rc<RefCell<ChipState>>,
    time: TestTime,
}

impl TestChip {
    pub fn new(time: &TestTime, cause: ResetCause, kept: [u32; Kept::WORDS]) -> Self {
        Self {
            state: Rc::new(RefCell::new(ChipState {
                cause,
                kept,
                crash: Area::EMPTY,
                trace: [0; Trace::WORDS],
                fed: time.now(),
                restarted: None,
                off: false,
                log: Vec::new(),
                usb: None,
            })),
            time: time.clone(),
        }
    }

    pub fn kept_now(&self) -> Kept {
        Kept::decode(self.state.borrow().kept).unwrap_or_default()
    }

    /// What the panic handler does, without a place.
    pub fn panics(&self, message: &'static str) {
        let mut state = self.state.borrow_mut();
        let trace = Trace::decode(state.trace).unwrap_or_default();
        state.crash = Area::new(&CrashRecord {
            kind: CrashKind::PANIC,
            version: CONFIG.version,
            build_id: [0; 8],
            uptime: trace.uptime,
            boots: trace.starts,
            location: Some(("src/app.rs", 7)),
            addresses: [0x4200_1234].into_iter().collect(),
            task: None,
            radio: trace.radio,
            message: Some(message),
        });
        if let Some(kept) = Kept::decode(state.kept) {
            state.kept = kept.crashed().encode();
        }
    }

    pub fn restarted(&self) -> Option<Instant> {
        self.state.borrow().restarted
    }

    /// Whether the real chip would have been restarted by its watchdog by now.
    pub fn watchdog_bites(&self) -> bool {
        self.time.now().since(self.state.borrow().fed) >= TIMEOUT
    }

    pub fn has_logged(&self, part: &str) -> bool {
        self.state
            .borrow()
            .log
            .iter()
            .any(|line| line.contains(part))
    }
}

impl Platform for TestChip {
    fn reset_cause(&self) -> ResetCause {
        self.state.borrow().cause
    }

    fn kept(&self) -> Option<Kept> {
        Kept::decode(self.state.borrow().kept)
    }

    fn keep(&mut self, kept: Option<Kept>) {
        self.state.borrow_mut().kept = kept.map_or([0; _], Kept::encode);
    }

    fn crash(&self) -> Area {
        self.state.borrow().crash.clone()
    }

    fn forget_crash(&mut self) {
        self.state.borrow_mut().crash = Area::EMPTY;
    }

    fn trace(&self) -> Option<Trace> {
        Trace::decode(self.state.borrow().trace)
    }

    fn set_trace(&mut self, trace: Trace) {
        self.state.borrow_mut().trace = trace.encode();
    }

    fn feed_watchdog(&mut self) {
        assert!(!self.watchdog_bites(), "fed too late");
        self.state.borrow_mut().fed = self.time.now();
    }

    fn pause(&mut self, time: Duration) {
        self.time.clock.advance(time);
    }

    fn restart(&mut self) {
        let mut state = self.state.borrow_mut();
        assert!(state.restarted.is_none() && !state.off);
        state.restarted = Some(self.time.now());
    }

    fn power_off(&mut self) {
        self.state.borrow_mut().off = true;
    }

    fn log(&mut self, now: Instant, line: LogLine<'_>) {
        let mut state = self.state.borrow_mut();
        if let Some(usb) = state.usb {
            usb.add(now, &line);
        }
        state.log.push(format!("{line:?}"));
    }
}

// ---- Applications ----

/// Requests for the core, and everything that it gave to the applications.
#[derive(Default)]
pub struct AppState {
    pub requests: Vec<Event<'static>>,
    pub seen: Vec<String>,
    /// Until it comes.
    pub wanted_name: Option<(ContactRow, PublicKey)>,
    /// What the interface got when the node started.
    pub split: Option<(StartKind, &'static BoardCell)>,
    pub looks: u32,
    /// The raw feed: `heard` or `sent`, the bytes, and the time on air.
    pub frames: Vec<(String, Vec<u8>, Duration)>,
    pub facts: Facts,
    waker: Option<Waker>,
}

#[derive(Clone, Default)]
pub struct TestApps(pub Rc<RefCell<AppState>>);

/// What the applications of [`TestApps`] get.
pub struct Handle(TestApps);

impl TestApps {
    pub fn request(&self, event: Event<'static>) {
        let mut state = self.0.borrow_mut();
        state.requests.push(event);
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }

    pub fn take_seen(&self) -> Vec<String> {
        std::mem::take(&mut self.0.borrow_mut().seen)
    }

    fn see_frame(&self, what: &str, frame: &[u8], airtime: Duration) {
        let mut state = self.0.borrow_mut();
        state.frames.push((what.into(), frame.into(), airtime));
    }

    fn see(&self, what: String) {
        self.0.borrow_mut().seen.push(what);
    }
}

impl Handle {
    pub fn request(&self, event: Event<'static>) {
        self.0.request(event);
    }
}

impl Interface for TestApps {
    type Handle = Handle;
    type Apps = Self;

    fn split(self, start: StartKind, board: &'static BoardCell) -> (Handle, Self) {
        self.0.borrow_mut().split = Some((start, board));
        (Handle(self.clone()), self)
    }
}

impl<L> Apps<L> for TestApps {
    async fn wait(&mut self) {
        poll_fn(|cx| {
            let mut state = self.0.borrow_mut();
            if !state.requests.is_empty() {
                return Poll::Ready(());
            }
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }

    fn next(&mut self) -> Option<Event<'_>> {
        let mut state = self.0.borrow_mut();
        (!state.requests.is_empty()).then(|| state.requests.remove(0))
    }

    fn heard(&mut self, frame: &Frame, airtime: Duration, _: Instant) {
        self.see_frame("heard", frame.bytes(), airtime);
    }

    fn sent(&mut self, frame: &[u8], airtime: Duration, _: Instant) {
        self.see_frame("sent", frame, airtime);
    }

    fn deliver(&mut self, message: Delivery<'_>) {
        self.see(format!("deliver {:?}", message.identity));
    }

    fn outcome(&mut self, token: SendToken, outcome: Outcome, reply: Option<Delivery<'_>>) {
        let reply = if reply.is_some() { " with reply" } else { "" };
        self.see(format!("outcome {} {outcome:?}{reply}", token.0));
    }

    fn wanted_name(&self) -> Option<(ContactRow, PublicKey)> {
        self.0.borrow().wanted_name
    }

    fn name(&mut self, name: Option<&[u8]>) {
        self.0.borrow_mut().wanted_name = None;
        let name = name.map(|name| std::str::from_utf8(name).unwrap());
        self.see(format!("name {name:?}"));
    }

    fn edited(&mut self, _: EditToken, result: Result<EditDone, ChangeError>) {
        self.see(format!("edited {}", result.is_ok()));
    }

    fn changed(&mut self, area: Changed) {
        self.see(format!("changed {area:?}"));
    }

    fn reply(&mut self, reply: CommandReply<'_>) {
        self.see(format!("reply {}", reply.text));
    }

    fn set_sensor(&mut self, _: QuestionId, text: &str) -> bool {
        self.see(format!("sensor {text}"));
        true
    }

    fn look(&mut self, _: Instant, _: &L, facts: &Facts) {
        let mut state = self.0.borrow_mut();
        state.looks += 1;
        state.facts = *facts;
    }

    fn closing(&mut self) {
        self.see("closing".into());
    }
}

// ---- The node ----

pub struct TestRadio(pub MockRadio);

impl IntoRadio for TestRadio {
    type Radio = MockRadio;

    fn into_radio(self) -> MockRadio {
        self.0
    }
}

pub type FlashCell = &'static RefCell<MockFlash>;

pub fn share(flash: MockFlash) -> (FlashCell, Driver) {
    let cell: FlashCell = Box::leak(Box::new(RefCell::new(flash)));
    let skip = Box::leak(Box::new(Cell::new(None)));
    (cell, Simulated(Shared(cell, skip)))
}

pub const KEY_VALUE: Range<u32> = OTHER;

pub fn stores() -> Partitions<Range<u32>> {
    Partitions {
        core_a: CORE_A,
        core_b: CORE_B,
        last_known_good: GOOD,
        contacts: CONTACT,
        diagnostics: DIAGNOSTICS,
        others: Default::default(),
    }
}

/// How a test node is started.
pub struct Begin {
    pub flash: MockFlash,
    pub config: NodeConfig,
    pub noise: bool,
    pub cause: ResetCause,
    pub kept: [u32; Kept::WORDS],
    pub crash: Area,
    pub trace: [u32; Trace::WORDS],
    /// The radio answers nobody, whatever is done to it.
    pub dead_radio: bool,
}

impl Begin {
    pub fn on(flash: MockFlash) -> Self {
        Self {
            flash,
            config: WITH_FREQUENCY,
            noise: true,
            cause: ResetCause::PowerOn,
            kept: [0; Kept::WORDS],
            crash: Area::EMPTY,
            trace: [0; Trace::WORDS],
            dead_radio: false,
        }
    }

    pub fn start(self) -> Started {
        let time = TestTime::new();
        let (radio, control) = MockRadio::new(&time.clock);
        if self.dead_radio {
            control.dead_until_reset(u32::MAX);
        }
        let (flash, driver) = share(self.flash);
        let chip = TestChip::new(&time, self.cause, self.kept);
        chip.state.borrow_mut().crash = self.crash;
        chip.state.borrow_mut().trace = self.trace;
        let apps = TestApps::default();
        // Never the same, or a second identity would look like the first.
        static STARTS: AtomicU32 = AtomicU32::new(0);
        let seed = STARTS.fetch_add(1, Ordering::Relaxed);
        let rng = ChaCha20Rng::seed_from_u64(seed.into());
        let resources: &'static mut Memory = Box::leak(Box::default());
        let boot = start(
            resources,
            Setup {
                radio: TestRadio(radio),
                calibrated: false,
                flash: driver,
                stores: stores(),
                key_value: KEY_VALUE,
                rng: self.noise.then_some(rng).ok_or(NoNoise),
                time: time.clone(),
                platform: chip.clone(),
                interface: apps.clone(),
                image_confirmed: true,
                config: self.config,
            },
        );
        Started {
            boot: boot.unwrap(),
            time,
            radio: control,
            flash,
            chip,
            apps,
        }
    }
}

pub type TestBoot =
    Boot<Handle, TestRadio, TestApps, Driver, TestTime, TestChip, CONTACTS, CONTACT_KEYS>;

pub struct Started {
    pub boot: TestBoot,
    pub time: TestTime,
    pub radio: MockControl,
    pub flash: FlashCell,
    pub chip: TestChip,
    pub apps: TestApps,
}

/// A started node with its runners.
pub struct Running {
    pub executor: Executor,
    pub handle: Option<Handle>,
    pub console: amigo_mesh::start::ConsolePort<'static>,
    pub radio: MockControl,
    pub flash: FlashCell,
    pub chip: TestChip,
    pub apps: TestApps,
}

impl Started {
    /// Runs the node for a moment.
    pub fn run(self) -> Running {
        let mut executor = Executor::new(&self.time);
        let (handle, console, radio, mesh) = match self.boot {
            Boot::Normal(node) => {
                let (handle, console, radio, mesh) = node.split();
                (Some(handle), console, radio, mesh)
            }
            Boot::Safe(node) => {
                let (console, radio, mesh) = node.split();
                (None, console, radio, mesh)
            }
        };
        executor.spawn(async move { match radio.run().await {} });
        executor.spawn(async move { match mesh.run().await {} });
        executor.settle();
        Running {
            executor,
            handle,
            console,
            radio: self.radio,
            flash: self.flash,
            chip: self.chip,
            apps: self.apps,
        }
    }
}

impl Running {
    pub fn count(&self, kind: CallKind) -> usize {
        let calls = self.radio.calls();
        calls.iter().filter(|(_, call)| call.kind() == kind).count()
    }

    pub fn has_configured(&self) -> bool {
        self.count(CallKind::Configure) > 0
    }

    pub fn frames_sent(&self) -> Vec<Vec<u8>> {
        let calls = self.radio.calls();
        let frames = calls.into_iter().filter_map(|(_, call)| match call {
            Call::Transmit { frame, .. } => Some(frame),
            _ => None,
        });
        frames.collect()
    }

    /// The next start, after whatever the chip calls this. What was not saved is lost.
    pub fn next(&self, cause: ResetCause) -> Begin {
        let state = self.chip.state.borrow();
        Begin {
            cause,
            kept: state.kept,
            crash: state.crash.clone(),
            trace: state.trace,
            ..Begin::on(self.flash.borrow().clone())
        }
    }

    /// Sends a command over USB that gets no reply.
    pub fn tell(&mut self, line: &str) {
        now_or_never(self.console.command(line)).unwrap().unwrap();
        self.executor.settle();
    }

    /// The same, and returns its reply.
    pub fn ask(&mut self, line: &str) -> String {
        self.tell(line);
        for _ in 0..100 {
            self.executor.advance(ms(50));
            if let Some(reply) = now_or_never(self.console.next_reply()) {
                return reply.text().into();
            }
        }
        panic!("no reply to {line}");
    }

    /// Goes on until the node restarts. Returns what the next start has.
    pub fn until_restart(mut self, limit: Duration) -> Option<(MockFlash, [u32; Kept::WORDS])> {
        let chip = self.chip.clone();
        let restarted = self
            .executor
            .advance_until(limit, || chip.restarted().is_some());
        restarted.then(|| (self.flash.borrow().clone(), chip.state.borrow().kept))
    }
}

pub fn kept(radio_reboots: u8, planned: Option<RebootReason>) -> [u32; Kept::WORDS] {
    let past = Past {
        radio_reboots,
        ..Past::default()
    };
    Kept {
        past,
        planned,
        panicked: false,
    }
    .encode()
}

pub const fn token(number: u32) -> TxToken {
    TxToken(number)
}
