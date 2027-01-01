//! The radio task on the mock radio, with a clock that moves only when a test moves it.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use amigo_mesh::radio_task::{
    ARRIVING_LIMIT, CHECK_EVERY, FRAME_QUEUE, FlashPermission, HEARTBEAT, Missed, NOISE_EVERY,
    Outstanding, PERMIT_LIMIT, Permit, REBOOT_LIMIT, RETRY_EVERY, RadioLink, RadioPort, RadioTask,
    TX_WAIT_LIMIT, Time, TxResult, tx_limit,
};
use amigo_radio::airtime::time_on_air;
use amigo_radio::mock::{Arrival, Call, CallKind, Cure, ManualClock, MockControl, MockRadio};
use amigo_radio::{
    Access, Clock, Db, Dbm, Duration, Frame, Hertz, Instant, LoraParams, RadioConfig, RadioState,
    Verdict,
};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;

type Raw = CriticalSectionRawMutex;
type Token = u32;
type Flash = FlashPermission<'static, Raw, Token>;
type Held = Permit<'static, Raw, Token>;

const LORA: LoraParams = LoraParams {
    bandwidth: Hertz(62_500),
    sf: 8,
    cr: 5,
};

const CONFIG: RadioConfig = RadioConfig {
    frequency: Hertz(869_618_000),
    lora: LORA,
    power: Dbm::from_whole(10),
    cad: false,
    int_thresh: 0,
    rx_boosted: true,
    fem_rx_gain: true,
    recalibrate_every: None,
};

/// So many polls without the clock moving mean that the task spins.
const MOST_POLLS: u32 = 1_000;
/// Finer than any limit that the tests look at.
const HOP: Duration = Duration::from_millis(5);

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

const fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

#[derive(Default)]
struct Flag(AtomicU32);

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl Flag {
    fn take(&self) -> bool {
        self.0.swap(0, Ordering::Relaxed) > 0
    }
}

#[derive(Clone)]
struct TestTime {
    clock: ManualClock,
    timers: Rc<RefCell<Vec<(Instant, Waker)>>>,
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
            timers.retain(|(_, waker)| !waker.will_wake(cx.waker()));
            timers.push((at, cx.waker().clone()));
            Poll::Pending
        })
        .await;
    }
}

struct Bench {
    time: TestTime,
    radio: MockControl,
    link: RadioLink<'static, Raw, Token>,
    flash: Flash,
    task: Pin<Box<dyn Future<Output = std::convert::Infallible>>>,
    flag: Arc<Flag>,
    polls: Cell<u64>,
}

impl Bench {
    /// The task has not run yet, and has no settings.
    fn new() -> Self {
        let clock = ManualClock::new(Instant::from_micros(1_000_000));
        let (radio, control) = MockRadio::new(&clock);
        let time = TestTime {
            clock,
            timers: Rc::default(),
        };
        let port: &'static mut RadioPort<Raw, Token> = Box::leak(Box::default());
        let (link, runner, flash) = port.split();
        let mut task = RadioTask::new(radio, time.clone(), runner, false);
        let flag = Arc::new(Flag::default());
        flag.wake_by_ref();
        Self {
            time,
            radio: control,
            link,
            flash,
            task: Box::pin(async move { match task.run().await {} }),
            flag,
            polls: Cell::new(0),
        }
    }

    /// Receiving, with nothing left to report.
    fn ready() -> Self {
        let mut bench = Self::new();
        bench.link.configure(CONFIG);
        bench.settle();
        assert!(matches!(
            bench.link.take_state(),
            Some(RadioState::Ready { .. })
        ));
        let _ = bench.radio.take_calls();
        bench
    }

    /// Runs the task until it waits, polling it only when it was woken.
    fn settle(&mut self) {
        let waker = Waker::from(Arc::clone(&self.flag));
        for _ in 0..MOST_POLLS {
            if !self.flag.take() {
                return;
            }
            self.polls.set(self.polls.get() + 1);
            let poll = self.task.as_mut().poll(&mut Context::from_waker(&waker));
            assert!(poll.is_pending());
        }
        panic!("the task does not come to rest");
    }

    /// Moves the clock, in hops that stop at each timer.
    fn advance(&mut self, time: Duration) {
        let end = self.now() + time;
        // Timers stay exact. Only what the radio does is noticed later.
        let hop = if time > CHECK_EVERY { ms(250) } else { HOP };
        self.settle();
        while self.now() < end {
            let next = self.time.timers.borrow().iter().map(|timer| timer.0).min();
            let to = next.map_or(end, |next| next.max(self.now()).min(end));
            self.time
                .clock
                .advance(to.min(self.now() + hop).since(self.now()));
            let now = self.now();
            self.time.timers.borrow_mut().retain(|(at, waker)| {
                if *at <= now {
                    waker.wake_by_ref();
                }
                *at > now
            });
            self.settle();
        }
    }

    fn now(&self) -> Instant {
        self.time.now()
    }

    fn send(&mut self, token: Token, access: Access) {
        self.link.transmit(token, &[7; 20], access).unwrap();
        self.settle();
    }

    fn kinds(&self) -> Vec<CallKind> {
        let calls = self.radio.take_calls();
        let kinds = calls.iter().map(|(_, call)| call.kind());
        // Read before and after everything else.
        kinds.filter(|kind| *kind != CallKind::Service).collect()
    }

    fn times(&self, kind: CallKind) -> Vec<Instant> {
        let calls = self.radio.calls();
        let calls = calls.iter().filter(|(_, call)| call.kind() == kind);
        calls.map(|(at, _)| *at).collect()
    }

    /// The state now, not only a change of it.
    fn state(&mut self, last: &mut Option<RadioState>) -> RadioState {
        if let Some(state) = self.link.take_state() {
            *last = Some(state);
        }
        last.unwrap()
    }

    /// Until the next health check, and the repairs that follow. A dead radio is noticed when
    /// the task looks at it the next time, and other faults by the regular check.
    fn until_check(&mut self) {
        let _ = self.radio.take_calls();
        while self.times(CallKind::Check).is_empty() {
            self.advance(NOISE_EVERY);
        }
    }

    fn fail_for_good(&mut self) {
        self.radio.dead_until_reset(u32::MAX);
        self.until_check();
        assert!(self.link.take_reboot_request());
        self.link.refuse_reboot();
        self.settle();
        assert_eq!(self.link.take_state(), Some(RadioState::Failed));
        let _ = self.radio.take_calls();
    }
}

/// A user of the flash.
struct Asker {
    request: Option<Pin<Box<dyn Future<Output = Held>>>>,
    flag: Arc<Flag>,
}

impl Asker {
    fn new(flash: Flash) -> Self {
        let flag = Arc::new(Flag::default());
        flag.wake_by_ref();
        Self {
            request: Some(Box::pin(async move { flash.permit().await })),
            flag,
        }
    }

    /// Polls the request, if it was woken.
    fn permit(&mut self) -> Option<Held> {
        if !self.flag.take() {
            return None;
        }
        let waker = Waker::from(Arc::clone(&self.flag));
        let request = self.request.as_mut().unwrap();
        match request.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Ready(permit) => {
                self.request = None;
                Some(permit)
            }
            Poll::Pending => None,
        }
    }
}

fn frame(byte: u8, len: usize) -> Arrival {
    Arrival::Frame(Frame::from_bytes(&vec![byte; len], Db(20), Dbm(-400)).unwrap())
}

fn airtime(len: usize) -> Duration {
    time_on_air(&LORA, len)
}

fn is_ready(state: Option<RadioState>) -> bool {
    matches!(state, Some(RadioState::Ready { .. }))
}

// ---- Receiving and sending ----

#[test]
fn receives_and_sends() {
    let mut bench = Bench::ready();
    bench.radio.play(frame(1, 30));
    bench.settle();
    let heard = bench.link.take_frame().unwrap();
    assert_eq!(heard.frame.bytes(), [1; 30]);
    assert_eq!((heard.frame.snr, heard.frame.rssi), (Db(20), Dbm(-400)));
    assert_eq!(heard.airtime, airtime(30));
    assert!(bench.link.take_frame().is_none());

    bench.send(5, Access::IfClear);
    bench.advance(airtime(20) - ms(10));
    assert_eq!(bench.link.take_result(), None);
    bench.advance(ms(10));
    assert_eq!(bench.link.take_result(), Some((5, TxResult::Sent)));
    assert_eq!(bench.link.take_result(), None);
    let calls = bench.radio.calls();
    let sent = calls.iter().find_map(|(_, call)| match call {
        Call::Transmit { frame, access } => Some((frame.clone(), *access)),
        _ => None,
    });
    assert_eq!(sent, Some((vec![7; 20], Access::IfClear)));
}

#[test]
fn state_shows_what_the_radio_applied() {
    let mut bench = Bench::new();
    bench.radio.set_health(Some(Dbm(-460)), 0);
    bench.link.configure(RadioConfig {
        power: Dbm::from_whole(40),
        ..CONFIG
    });
    bench.settle();
    let limit = Dbm::from_whole(22);
    let ready = |noise| RadioState::Ready {
        power: limit,
        chip_power: limit,
        noise_floor: Some(Dbm(noise)),
        calibrated: false,
    };
    assert_eq!(bench.link.take_state(), Some(ready(-460)));
    assert_eq!(bench.link.report().applied.unwrap().power, limit);

    // Only the latest counts, and only if it differs.
    bench.radio.set_health(Some(Dbm(-440)), 0);
    bench.advance(CHECK_EVERY);
    bench.radio.set_health(Some(Dbm(-420)), 0);
    bench.advance(CHECK_EVERY);
    assert_eq!(bench.link.take_state(), Some(ready(-420)));
    bench.advance(CHECK_EVERY);
    assert_eq!(bench.link.take_state(), None);
}

#[test]
fn node_is_woken_by_each_kind_of_news() {
    type Cause = fn(&mut Bench);
    type Take = fn(&mut Bench) -> bool;
    let news: [(Cause, Take); 5] = [
        (
            |bench| bench.radio.play(frame(1, 9)),
            |bench| bench.link.take_frame().is_some(),
        ),
        (
            |bench| bench.radio.play(Arrival::Damaged { len: 9 }),
            |bench| bench.link.take_missed().is_some(),
        ),
        (
            |bench| {
                bench.radio.busy_for(ms(1));
                bench
                    .link
                    .transmit(1, &[1], Access::IfClear)
                    .expect("nothing outstanding");
            },
            |bench| bench.link.take_result().is_some(),
        ),
        (
            |bench| {
                bench.link.configure(RadioConfig {
                    power: Dbm::from_whole(3),
                    ..CONFIG
                });
            },
            |bench| bench.link.take_state().is_some(),
        ),
        (
            |bench| {
                bench.radio.dead_until_reset(u32::MAX);
                bench.until_check();
                assert_eq!(bench.link.take_state(), Some(RadioState::Recovering));
            },
            |bench| bench.link.take_reboot_request(),
        ),
    ];
    for (cause, take) in news {
        let mut bench = Bench::ready();
        let flag = Arc::new(Flag::default());
        let waker = Waker::from(Arc::clone(&flag));
        let poll = |bench: &mut Bench| {
            let wait = std::pin::pin!(bench.link.wait());
            wait.poll(&mut Context::from_waker(&waker))
        };
        assert!(poll(&mut bench).is_pending());
        cause(&mut bench);
        bench.settle();
        assert!(flag.take());
        assert!(poll(&mut bench).is_ready());
        assert!(take(&mut bench));
        assert!(!take(&mut bench));
        assert!(poll(&mut bench).is_pending());
    }
}

#[test]
fn frame_queue_full_drops_new_and_counts() {
    let mut bench = Bench::ready();
    for i in 0..FRAME_QUEUE as u8 + 2 {
        bench.radio.play(frame(i, 10 + usize::from(i)));
        bench.settle();
    }
    bench.radio.play(Arrival::Damaged { len: 50 });
    bench.settle();
    for i in 0..FRAME_QUEUE as u8 {
        assert_eq!(bench.link.take_frame().unwrap().frame.bytes()[0], i);
    }
    assert!(bench.link.take_frame().is_none());
    assert_eq!(
        bench.link.take_missed(),
        Some(Missed {
            dropped: 2,
            dropped_airtime: airtime(10 + FRAME_QUEUE) + airtime(11 + FRAME_QUEUE),
            damaged: 1,
            damaged_airtime: airtime(50),
        })
    );
    assert_eq!(bench.link.take_missed(), None);
    let counters = bench.link.report().counters;
    let expected = (FRAME_QUEUE as u32 + 2, 2, 1);
    assert_eq!(
        (counters.received, counters.dropped, counters.damaged),
        expected
    );
}

#[test]
fn result_survives_full_frame_queue() {
    let mut bench = Bench::ready();
    for i in 0..10 {
        bench.radio.play(frame(i, 10));
    }
    bench.send(3, Access::IfClear);
    bench.advance(airtime(20));
    for i in 0..10 {
        bench.radio.play(frame(i, 10));
        bench.settle();
    }
    assert_eq!(bench.link.take_result(), Some((3, TxResult::Sent)));
    assert_eq!(bench.radio.frames_lost(), 0);
    assert_eq!(bench.link.report().counters.dropped, 16);
}

#[test]
fn busy_error_and_failure_have_one_result() {
    let mut bench = Bench::ready();
    bench.radio.busy_for(ms(100));
    bench.send(1, Access::IfClear);
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Busy)));
    bench.advance(ms(100));

    bench.radio.fail_next(CallKind::Transmit);
    bench.send(2, Access::IfClear);
    assert_eq!(bench.link.take_result(), Some((2, TxResult::Failed)));

    bench.radio.tx_fails();
    bench.send(3, Access::IfClear);
    bench.advance(airtime(20));
    assert_eq!(bench.link.take_result(), Some((3, TxResult::Failed)));

    bench.radio.fail_next(CallKind::Service);
    bench.send(4, Access::IfClear);
    assert_eq!(bench.link.take_result(), None);
    bench.radio.fail_next(CallKind::Service);
    bench.advance(airtime(20));
    assert_eq!(bench.link.take_result(), Some((4, TxResult::Failed)));
    bench.advance(secs(5));
    assert_eq!(bench.link.take_result(), None);
    assert!(is_ready(bench.link.take_state()) || bench.link.take_state().is_none());
}

#[test]
fn wrong_length_never_reaches_the_radio() {
    let mut bench = Bench::ready();
    for len in [0, 256, 1000] {
        let bytes = vec![1; len];
        bench.link.transmit(9, &bytes, Access::Force).unwrap();
        assert_eq!(bench.link.take_result(), Some((9, TxResult::Failed)));
        bench.settle();
    }
    assert_eq!(bench.kinds(), []);
    assert_eq!(bench.link.report().counters.wrong_length, 3);
    for len in [1, 255] {
        let bytes = vec![1; len];
        bench.link.transmit(9, &bytes, Access::IfClear).unwrap();
        bench.advance(airtime(len));
        assert_eq!(bench.link.take_result(), Some((9, TxResult::Sent)));
    }
}

#[test]
fn second_transmission_is_refused_until_the_result_is_taken() {
    let mut bench = Bench::ready();
    bench.send(1, Access::IfClear);
    let second = |bench: &mut Bench| bench.link.transmit(2, &[1], Access::IfClear);
    assert_eq!(second(&mut bench), Err(Outstanding));
    bench.advance(secs(2));
    assert_eq!(second(&mut bench), Err(Outstanding));
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Sent)));
    assert_eq!(second(&mut bench), Ok(()));
    bench.advance(secs(2));
    assert_eq!(bench.link.take_result(), Some((2, TxResult::Sent)));
}

#[test]
fn nothing_is_sent_without_settings() {
    let mut bench = Bench::new();
    bench.settle();
    bench.send(1, Access::Force);
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Failed)));
    bench.advance(secs(200));
    assert_eq!(bench.radio.calls(), []);
    assert_eq!(bench.link.take_state(), None);

    // Handed over together with the first settings, it waits for them.
    bench.link.configure(CONFIG);
    bench.send(2, Access::IfClear);
    bench.advance(airtime(20));
    assert_eq!(bench.link.take_result(), Some((2, TxResult::Sent)));
}

// ---- Settings ----

#[test]
fn config_during_tx_waits() {
    let mut bench = Bench::ready();
    bench.send(1, Access::IfClear);
    let first = RadioConfig {
        power: Dbm::from_whole(1),
        ..CONFIG
    };
    let second = RadioConfig {
        power: Dbm::from_whole(2),
        ..CONFIG
    };
    bench.link.configure(first);
    bench.settle();
    bench.link.configure(second);
    bench.advance(airtime(20) - ms(5));
    assert_eq!(bench.kinds(), [CallKind::Transmit]);
    bench.advance(ms(5));
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Sent)));
    let configs: Vec<_> = bench
        .radio
        .calls()
        .into_iter()
        .filter_map(|(_, call)| match call {
            Call::Configure(config) => Some(config),
            _ => None,
        })
        .collect();
    // The latest replaced the one before it.
    assert_eq!(configs, [second]);
    assert_eq!(bench.radio.tx_cut_off(), 0);
}

#[test]
fn pending_frame_read_before_config() {
    let mut bench = Bench::ready();
    // All of this is there before the task runs again.
    for i in 0..3 {
        bench.radio.play(Arrival::Nothing);
        bench.radio.play(frame(i, 10));
    }
    bench.link.configure(CONFIG);
    bench.link.transmit(1, &[1], Access::Force).unwrap();
    bench.settle();
    assert_eq!(
        bench.kinds(),
        [CallKind::Configure, CallKind::Check, CallKind::Transmit]
    );
    assert_eq!(bench.radio.frames_lost(), 0);
    for i in 0..3 {
        assert_eq!(bench.link.take_frame().unwrap().frame.bytes()[0], i);
    }
    // Neither does a frame that arrived just before a transmission, or during a slow call.
    bench.advance(secs(1));
    assert!(bench.link.take_result().is_some());
    bench.radio.slow_next(CallKind::Check, ms(100));
    bench.advance(CHECK_EVERY - secs(1));
    bench.radio.play(frame(9, 10));
    bench.link.configure(CONFIG);
    bench.advance(ms(200));
    assert_eq!(bench.link.take_frame().unwrap().frame.bytes()[0], 9);
    assert_eq!(bench.radio.frames_lost(), 0);
}

#[test]
fn impossible_config_changes_nothing() {
    let bad = RadioConfig {
        lora: LoraParams { sf: 13, ..LORA },
        ..CONFIG
    };
    let mut bench = Bench::new();
    bench.link.configure(bad);
    bench.settle();
    assert_eq!(bench.radio.calls(), []);
    bench.link.configure(CONFIG);
    bench.settle();
    assert!(is_ready(bench.link.take_state()));
    let _ = bench.radio.take_calls();

    bench.link.configure(bad);
    bench.settle();
    assert_eq!(bench.kinds(), []);
    assert_eq!(bench.link.take_state(), None);
    assert_eq!(bench.link.report().counters.refused_configs, 2);
    bench.send(1, Access::IfClear);
    bench.advance(airtime(20));
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Sent)));
}

// ---- Repairs ----

#[test]
fn never_finishes_within_limit() {
    let mut bench = Bench::ready();
    bench.radio.never_finishes();
    bench.send(1, Access::IfClear);
    let limit = tx_limit(airtime(20));
    assert_eq!(limit.as_micros(), airtime(20).as_micros() * 3 / 2 + 50_000);
    bench.advance(limit - Duration::from_micros(1));
    assert_eq!(bench.link.take_result(), None);
    bench.advance(Duration::from_micros(1));
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Failed)));
    assert_eq!(bench.link.report().counters.timed_out, 1);
}

#[test]
fn radio_is_asked_before_a_transmission_counts_as_failed() {
    // It has ended, but the task was held up and sees only that the time is over.
    let mut bench = Bench::ready();
    bench.send(1, Access::IfClear);
    let _ = bench.radio.take_calls();
    bench.time.clock.advance(airtime(20) * 3);
    bench.advance(ms(1));
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Sent)));
    assert_eq!(bench.link.report().counters.timed_out, 0);
    assert!(!bench.kinds().contains(&CallKind::Configure));

    // It has not ended, and `wait` stays silent.
    bench.radio.never_finishes();
    bench.send(2, Access::IfClear);
    let _ = bench.radio.take_calls();
    bench.advance(tx_limit(airtime(20)) - Duration::from_micros(1));
    assert_eq!(bench.radio.take_calls(), []);
    bench.advance(Duration::from_micros(1));
    let calls = bench.radio.calls();
    let kinds: Vec<_> = calls.iter().map(|(_, call)| call.kind()).collect();
    assert_eq!(kinds[..2], [CallKind::Service, CallKind::Configure]);
    assert_eq!(bench.link.take_result(), Some((2, TxResult::Failed)));
}

#[test]
fn tx_timeout_reports_then_recovers() {
    let mut bench = Bench::ready();
    bench.radio.never_finishes();
    bench.radio.slow_next(CallKind::Configure, secs(20));
    bench.radio.fail_next(CallKind::Configure);
    bench.radio.slow_next(CallKind::Reset, secs(20));
    bench.send(1, Access::IfClear);
    bench.advance(tx_limit(airtime(20)));
    // The repair has only begun, and the result is there.
    assert_eq!(bench.kinds(), [CallKind::Transmit, CallKind::Configure]);
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Failed)));
    assert_eq!(bench.link.take_state(), Some(RadioState::Recovering));

    // Others fail at once, although the task is in the middle of a slow call.
    for token in 2..5 {
        bench.link.transmit(token, &[1], Access::Force).unwrap();
        assert_eq!(bench.link.take_result(), Some((token, TxResult::Failed)));
        bench.advance(secs(10));
    }
    bench.advance(secs(20));
    assert_eq!(bench.kinds(), [CallKind::Reset, CallKind::Check]);
    assert!(is_ready(bench.link.take_state()));
    bench.send(6, Access::IfClear);
    bench.advance(airtime(20));
    assert_eq!(bench.link.take_result(), Some((6, TxResult::Sent)));
}

#[test]
fn ladder_order() {
    use CallKind::{Check, Configure, Reset};
    let after_check = |fault: fn(&MockControl)| {
        let mut bench = Bench::ready();
        fault(&bench.radio);
        bench.until_check();
        let power_cuts: Vec<_> = bench
            .radio
            .calls()
            .into_iter()
            .filter_map(|(_, call)| match call {
                Call::Reset { power_cut } => Some(power_cut),
                _ => None,
            })
            .collect();
        (
            bench.kinds(),
            power_cuts,
            bench.link.take_reboot_request(),
            is_ready(bench.link.take_state()),
        )
    };

    // Not receiving: restart.
    let (calls, _, reboot, _) = after_check(MockControl::deaf);
    assert_eq!((calls, reboot), (vec![Check, Configure, Check], false));

    // The restart fails, or does not help: reset.
    let (calls, cuts, reboot, _) = after_check(|radio| {
        radio.deaf();
        radio.fail_next(Configure);
    });
    assert_eq!(calls, [Check, Configure, Reset, Check]);
    assert_eq!((cuts, reboot), (vec![false], false));
    let (calls, ..) = after_check(|radio| radio.fault(Verdict::NotReceiving, Cure::Resets(1)));
    assert_eq!(calls, [Check, Configure, Check, Reset, Check]);

    // Settings lost, or no answer: reset without a restart before it.
    let (calls, ..) = after_check(|radio| radio.fault(Verdict::ConfigLost, Cure::Resets(1)));
    assert_eq!(calls, [Check, Reset, Check]);
    let (calls, ..) = after_check(|radio| radio.dead_until_reset(1));
    assert_eq!(calls, [Check, Reset, Check]);
    // No verdict at all counts as no answer.
    let (calls, ..) = after_check(|radio| radio.fail_next(Check));
    assert_eq!(calls, [Check, Reset, Check]);

    // The check after the reset fails: again, and this time without power.
    let (calls, cuts, reboot, _) =
        after_check(|radio| radio.fault(Verdict::ConfigLost, Cure::Resets(2)));
    assert_eq!(calls, [Check, Reset, Check, Reset, Check]);
    assert_eq!((cuts, reboot), (vec![false, true], false));
    let (calls, cuts, reboot, _) = after_check(|radio| radio.dead_until_reset(2));
    assert_eq!(calls, [Check, Reset, Reset, Check]);
    assert_eq!((cuts, reboot), (vec![false, true], false));

    // Still no better: a reboot.
    let (calls, _, reboot, ready) = after_check(|radio| radio.dead_until_reset(3));
    assert_eq!(calls, [Check, Reset, Reset]);
    assert_eq!((reboot, ready), (true, false));
}

#[test]
fn fourth_restart_in_ten_minutes_is_a_reset() {
    let mut bench = Bench::ready();
    let round = |bench: &mut Bench| {
        bench.radio.deaf();
        bench.advance(CHECK_EVERY);
        assert!(is_ready(bench.link.take_state()) || bench.link.take_state().is_none());
        bench.kinds().contains(&CallKind::Reset)
    };
    let resets: Vec<_> = (0..8).map(|_| round(&mut bench)).collect();
    // A reset starts the count again.
    let expected = [false, false, false, true, false, false, false, true];
    assert_eq!(resets, expected);

    // Spread out, they stay restarts.
    let mut bench = Bench::ready();
    for _ in 0..8 {
        assert!(!round(&mut bench));
        bench.advance(secs(200));
    }
    assert_eq!(bench.link.report().counters.restarts, 8);
}

#[test]
fn radio_that_never_sends_is_reset() {
    // It receives and passes each check.
    let faults: [fn(&MockControl); 3] = [
        MockControl::tx_fails,
        MockControl::never_finishes,
        |radio| radio.fail_next(CallKind::Transmit),
    ];
    for fault in faults {
        let mut bench = Bench::ready();
        for token in 0..4 {
            assert_eq!(bench.link.report().counters.resets, 0);
            fault(&bench.radio);
            bench.send(token, Access::IfClear);
            bench.advance(secs(2));
            assert_eq!(bench.link.take_result(), Some((token, TxResult::Failed)));
        }
        assert_eq!(bench.link.report().counters.resets, 1);
    }
}

#[test]
fn ladder_stops_at_failed() {
    let mut bench = Bench::ready();
    bench.radio.dead_until_reset(u32::MAX);
    bench.until_check();
    assert!(bench.link.take_reboot_request());
    assert!(!bench.link.take_reboot_request());
    assert_eq!(bench.link.take_state(), Some(RadioState::Recovering));
    let _ = bench.radio.take_calls();
    bench.advance(secs(10));
    assert_eq!(bench.link.take_state(), None);

    bench.link.refuse_reboot();
    bench.settle();
    assert_eq!(bench.link.take_state(), Some(RadioState::Failed));
    bench.advance(RETRY_EVERY - secs(1));
    assert_eq!(bench.radio.calls(), []);
    bench.link.transmit(1, &[1], Access::Force).unwrap();
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Failed)));
    assert!(!bench.link.take_reboot_request());

    // With no answer from the node, it does not wait for ever.
    let mut bench = Bench::ready();
    bench.radio.dead_until_reset(u32::MAX);
    bench.advance(NOISE_EVERY + REBOOT_LIMIT);
    assert_eq!(bench.link.take_state(), Some(RadioState::Failed));
    assert!(!bench.link.take_reboot_request());
}

#[test]
fn refusal_without_a_request_does_nothing() {
    let mut bench = Bench::ready();
    bench.link.refuse_reboot();
    bench.radio.dead_until_reset(u32::MAX);
    bench.until_check();
    assert!(bench.link.take_reboot_request());
    assert_eq!(bench.link.take_state(), Some(RadioState::Recovering));
}

#[test]
fn retry_every_10_min() {
    let mut bench = Bench::ready();
    bench.fail_for_good();
    let failed_at = bench.now();
    bench.advance(RETRY_EVERY * 3 + secs(1));
    let expected: Vec<_> = (1..=3).map(|n| failed_at + RETRY_EVERY * n).collect();
    assert_eq!(bench.times(CallKind::Reset), expected);
    assert_eq!(bench.link.take_state(), None);
    assert!(!bench.link.take_reboot_request());
}

#[test]
fn retry_success_returns_ready() {
    let mut bench = Bench::ready();
    bench.fail_for_good();
    // Settings that change meanwhile are used.
    let config = RadioConfig {
        power: Dbm::from_whole(5),
        ..CONFIG
    };
    bench.link.configure(config);
    bench.advance(secs(1));
    bench.radio.heal();
    bench.advance(RETRY_EVERY);
    let Some(RadioState::Ready { power, .. }) = bench.link.take_state() else {
        panic!("not ready");
    };
    assert_eq!(power, config.power);
    let kinds = bench.kinds();
    let expected = [CallKind::Reset, CallKind::Configure, CallKind::Check];
    assert_eq!(kinds, expected);
    bench.send(1, Access::IfClear);
    bench.advance(airtime(20));
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Sent)));

    // A reset that succeeds is not enough. The check must be good too.
    let mut bench = Bench::ready();
    bench.fail_for_good();
    bench.radio.heal();
    bench
        .radio
        .fault(Verdict::NotReceiving, Cure::Resets(u32::MAX));
    bench.advance(RETRY_EVERY);
    assert_eq!(bench.kinds(), [CallKind::Reset, CallKind::Check]);
    assert_eq!(bench.link.take_state(), None);
}

#[test]
fn first_configure_can_fail_too() {
    let mut bench = Bench::new();
    bench.radio.fail_next(CallKind::Configure);
    bench.link.configure(CONFIG);
    bench.send(1, Access::IfClear);
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Failed)));
    let expected = [
        CallKind::Configure,
        CallKind::Reset,
        CallKind::Configure,
        CallKind::Check,
    ];
    assert_eq!(bench.kinds(), expected);
    assert!(is_ready(bench.link.take_state()));
}

#[test]
fn heartbeat_during_failure() {
    let mut bench = Bench::ready();
    bench.radio.dead_until_reset(u32::MAX);
    let mut last = None;
    let mut seen = BTreeSet::new();
    for second in 0..1500 {
        bench.advance(HEARTBEAT);
        assert!(bench.link.take_heartbeat(), "silent in second {second}");
        assert!(!bench.link.take_heartbeat());
        if bench.link.report().health.unwrap().verdict != Verdict::Ok {
            seen.insert(format!("{:?}", bench.state(&mut last)));
        }
    }
    assert_eq!(Vec::from_iter(seen), ["Failed", "Recovering"]);

    // Without settings, while receiving, while sending, and while a permit is out.
    let mut bench = Bench::new();
    let beats = |bench: &mut Bench| {
        for _ in 0..4 {
            bench.advance(HEARTBEAT);
            assert!(bench.link.take_heartbeat());
        }
    };
    beats(&mut bench);
    bench.link.configure(RadioConfig {
        lora: LoraParams { sf: 12, ..LORA },
        ..CONFIG
    });
    beats(&mut bench);
    bench.link.transmit(1, &[1; 255], Access::IfClear).unwrap();
    beats(&mut bench);
    assert_eq!(bench.link.take_result(), None);
    bench.advance(secs(30));
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.settle();
    let permit = asker.permit();
    assert!(permit.is_some());
    beats(&mut bench);
}

// ---- Checks and recalibration ----

#[test]
fn silence_is_not_a_fault() {
    let mut bench = Bench::ready();
    let start = bench.now();
    bench.advance(secs(7200));
    let checks = bench.times(CallKind::Check);
    let expected: Vec<_> = (1..=120).map(|n| start + CHECK_EVERY * n).collect();
    assert_eq!(checks, expected);
    assert_eq!(bench.kinds().len(), checks.len());
    assert_eq!(bench.link.take_state(), None);
}

#[test]
fn noise_is_sampled_while_receiving() {
    assert_eq!(NOISE_EVERY, ms(250));
    let mut bench = Bench::ready();
    let mut last = bench.now();
    bench.advance(secs(10));
    // While a permit is out it still receives.
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.settle();
    let permit = asker.permit();
    assert!(permit.is_some());
    bench.advance(secs(4));
    drop(permit);
    bench.advance(secs(1));
    // So it does while a packet holds up the flash.
    bench.radio.play_for(secs(3), frame(1, 50));
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.advance(secs(5));
    drop(asker);
    // And with other work, and other reasons to wake up, in between.
    for _ in 0..50 {
        bench.advance(ms(90));
        bench.radio.play(frame(1, 5));
        bench.link.configure(CONFIG);
    }
    for at in bench.times(CallKind::Service) {
        assert!(at.since(last) <= NOISE_EVERY);
        last = at;
    }
    assert!(bench.now().since(last) <= NOISE_EVERY);

    // No more often than that if there is nothing else to do.
    bench.advance(secs(1));
    let _ = bench.radio.take_calls();
    bench.advance(secs(10));
    assert_eq!(bench.times(CallKind::Service).len(), 40);
}

#[test]
fn force_prompts_one_check() {
    let mut bench = Bench::ready();
    bench.radio.busy_for(secs(100));
    bench.send(1, Access::Force);
    bench.advance(airtime(20) - ms(1));
    assert_eq!(bench.kinds(), [CallKind::Transmit]);
    bench.advance(secs(30));
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Sent)));
    assert_eq!(bench.kinds(), [CallKind::Check]);
    assert_eq!(bench.link.report().counters.forced, 1);

    bench.radio.busy_for(ms(0));
    bench.send(2, Access::IfClear);
    bench.advance(secs(20));
    assert_eq!(bench.kinds(), [CallKind::Transmit]);
}

#[test]
fn recalibrates_when_idle() {
    let mut bench = Bench::new();
    let every = secs(20);
    bench.link.configure(RadioConfig {
        recalibrate_every: Some(every),
        ..CONFIG
    });
    bench.settle();
    let start = bench.now();
    bench.advance(secs(50));
    assert_eq!(
        bench.times(CallKind::Recalibrate),
        [start + every, start + every * 2]
    );
    // A transmission puts it off.
    bench.send(1, Access::IfClear);
    bench.advance(airtime(20));
    let sent = bench.now();
    let _ = bench.radio.take_calls();
    bench.advance(every - ms(1));
    assert!(bench.times(CallKind::Recalibrate).is_empty());
    bench.advance(ms(1));
    assert_eq!(bench.times(CallKind::Recalibrate), [sent + every]);

    // Off, in both ways to say it.
    for off in [None, Some(Duration::ZERO)] {
        bench.link.configure(RadioConfig {
            recalibrate_every: off,
            ..CONFIG
        });
        bench.settle();
        let _ = bench.radio.take_calls();
        bench.advance(secs(100));
        assert!(bench.times(CallKind::Recalibrate).is_empty());
    }
}

#[test]
fn failed_recalibration_is_followed_by_a_check() {
    let mut bench = Bench::new();
    bench.link.configure(RadioConfig {
        recalibrate_every: Some(secs(20)),
        ..CONFIG
    });
    bench.settle();
    let _ = bench.radio.take_calls();
    bench.radio.fail_next(CallKind::Recalibrate);
    bench.advance(secs(21));
    assert_eq!(bench.kinds(), [CallKind::Recalibrate, CallKind::Check]);
}

#[test]
fn stuck_signal_does_not_take_all_the_time() {
    let mut bench = Bench::ready();
    for _ in 0..500 {
        bench.radio.play(Arrival::Nothing);
    }
    bench.settle();
    assert!(bench.times(CallKind::Service).len() < 40);
    // Everything else goes on, and in the end the signal is trusted again.
    bench.send(1, Access::IfClear);
    bench.advance(secs(10));
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Sent)));
    let before = bench.polls.get();
    bench.advance(secs(1));
    assert!(bench.polls.get() - before < 1_000);
    bench.radio.play(frame(1, 5));
    bench.settle();
    assert!(bench.link.take_frame().is_some());
}

#[test]
fn errors_with_good_checks_do_not_spin() {
    let mut bench = Bench::ready();
    bench.radio.play(frame(1, 5));
    for _ in 0..100 {
        bench.radio.fail_next(CallKind::Service);
    }
    bench.settle();
    assert!(bench.times(CallKind::Service).len() < 40);
    bench.advance(secs(2));
    assert!(bench.link.take_frame().is_some());
}

#[test]
fn nothing_follows_a_repair_that_failed() {
    let mut bench = Bench::new();
    bench.link.configure(RadioConfig {
        recalibrate_every: Some(secs(1)),
        ..CONFIG
    });
    bench.settle();
    bench.advance(secs(1) - Duration::from_micros(1));
    // A stuck signal, and then an error just when a recalibration is due.
    for _ in 0..100 {
        bench.radio.play(Arrival::Nothing);
    }
    bench.settle();
    let _ = bench.radio.take_calls();
    bench.radio.dead_until_reset(u32::MAX);
    bench.advance(Duration::from_micros(1));
    use CallKind::{Check, Reset};
    assert_eq!(bench.kinds(), [Check, Reset, Reset]);
}

#[test]
fn only_wait_is_cancelled() {
    // The mock panics if another call is dropped. Here each is slow, and everything that can
    // wake the task happens during the call.
    for kind in [
        CallKind::Service,
        CallKind::Configure,
        CallKind::Transmit,
        CallKind::Arriving,
        CallKind::Check,
        CallKind::Recalibrate,
        CallKind::Reset,
    ] {
        let mut bench = Bench::ready();
        bench.radio.slow_next(kind, secs(3));
        match kind {
            CallKind::Reset => bench.radio.dead_until_reset(2),
            CallKind::Recalibrate => bench.link.configure(RadioConfig {
                recalibrate_every: Some(secs(1)),
                ..CONFIG
            }),
            CallKind::Configure => bench.link.configure(CONFIG),
            CallKind::Transmit => bench.link.transmit(1, &[1], Access::Force).unwrap(),
            _ => {}
        }
        let mut asker = Asker::new(bench.flash);
        if kind == CallKind::Arriving {
            assert!(asker.permit().is_none());
        }
        for _ in 0..60 {
            bench.advance(secs(1));
            bench.radio.play(frame(1, 5));
            bench.link.configure(CONFIG);
            let _ = bench.link.transmit(2, &[1], Access::IfClear);
            let _ = bench.link.take_result();
            asker = Asker::new(bench.flash);
            drop(asker.permit());
        }
        bench.advance(secs(10));
        assert!(!bench.times(kind).is_empty(), "{kind:?} was not called");
        assert_eq!(bench.radio.cancelled(), 0);
    }
}

// ---- Permission to change the flash ----

#[test]
fn flash_is_free_until_the_task_runs() {
    let mut bench = Bench::new();
    bench.link.configure(CONFIG);
    let first = Asker::new(bench.flash).permit().unwrap();
    let second = Asker::new(bench.flash).permit().unwrap();

    // The first step takes over, and waits for both before it touches the radio.
    bench.settle();
    let mut third = Asker::new(bench.flash);
    assert!(third.permit().is_none());
    bench.advance(ms(100));
    drop(first);
    bench.advance(ms(100));
    assert_eq!(bench.radio.calls(), []);
    drop(second);
    bench.settle();
    assert_eq!(bench.kinds()[..2], [CallKind::Configure, CallKind::Check]);
    assert!(is_ready(bench.link.take_state()));
    assert!(third.permit().is_some());
}

#[test]
fn flash_is_free_without_settings() {
    let mut bench = Bench::new();
    bench.settle();
    let permit = Asker::new(bench.flash).permit().unwrap();
    bench.link.configure(CONFIG);
    bench.settle();
    assert_eq!(bench.radio.calls(), []);
    drop(permit);
    bench.settle();
    assert!(is_ready(bench.link.take_state()));
}

#[test]
fn permit_holds_off_transmissions_and_settings() {
    let mut bench = Bench::ready();
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.settle();
    let permit = asker.permit().unwrap();
    bench.link.configure(CONFIG);
    bench.send(1, Access::Force);
    // Reading goes on.
    bench.radio.play(frame(1, 5));
    bench.advance(ms(300));
    assert!(bench.link.take_frame().is_some());
    assert_eq!(bench.kinds(), [CallKind::Arriving]);
    assert_eq!(bench.link.take_result(), None);
    drop(permit);
    bench.settle();
    assert_eq!(
        bench.kinds(),
        [CallKind::Configure, CallKind::Check, CallKind::Transmit]
    );
}

#[test]
fn flash_refused_while_sending() {
    let mut bench = Bench::ready();
    bench.send(1, Access::IfClear);
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.advance(airtime(20) - ms(5));
    assert!(asker.permit().is_none());
    bench.advance(ms(5));
    assert!(asker.permit().is_some());

    // The channel check belongs to the transmission.
    let mut bench = Bench::ready();
    bench.radio.slow_next(CallKind::Transmit, ms(500));
    bench.send(1, Access::IfClear);
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.advance(ms(490) + airtime(20));
    assert!(asker.permit().is_none());
    bench.advance(ms(20));
    assert!(asker.permit().is_some());
}

#[test]
fn flash_waits_for_an_arriving_packet() {
    let mut bench = Bench::ready();
    bench.radio.play_for(ms(700), frame(1, 50));
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.advance(ms(695));
    assert!(asker.permit().is_none());
    bench.advance(ms(5));
    assert!(asker.permit().is_some());
    // It was read first.
    assert!(bench.link.take_frame().is_some());

    // One after the other: the limit is for all together.
    let mut bench = Bench::ready();
    for i in 1..20 {
        bench.radio.play_for(ms(300 * i), frame(1, 50));
    }
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.advance(ARRIVING_LIMIT - ms(5));
    assert!(asker.permit().is_none());
    bench.advance(ms(5));
    assert!(asker.permit().is_some());
}

#[test]
fn packet_that_ends_during_the_question_is_read_first() {
    let mut bench = Bench::ready();
    bench.radio.slow_next(CallKind::Arriving, ms(100));
    bench.radio.play_for(ms(50), frame(1, 50));
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.settle();
    bench.radio.slow_next(CallKind::Service, ms(100));
    bench.advance(ms(150));
    assert!(asker.permit().is_none());
    bench.advance(ms(50));
    assert!(asker.permit().is_some());
    assert!(bench.link.take_frame().is_some());
}

#[test]
fn each_request_has_its_own_limits() {
    // The wait for a packet does not count for a later request.
    let mut bench = Bench::ready();
    bench.radio.play_for(secs(10), frame(1, 50));
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.advance(ms(1_900));
    drop(asker);
    bench.settle();
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.advance(ARRIVING_LIMIT - ms(5));
    assert!(asker.permit().is_none());
    bench.advance(ms(5));
    let permit = asker.permit();
    assert!(permit.is_some());

    // Neither does the time of a permit from before a repair.
    bench.advance(PERMIT_LIMIT - ms(100));
    bench.radio.slow_next(CallKind::Reset, ms(50));
    bench.radio.dead_until_reset(1);
    bench.radio.play(Arrival::Nothing);
    bench.radio.fail_next(CallKind::Service);
    bench.advance(NOISE_EVERY);
    drop(permit);
    let counters = bench.link.report().counters;
    assert_eq!((counters.resets, counters.overdue_permits), (1, 0));
}

#[test]
fn error_while_asking_for_an_arriving_packet() {
    // The radio is fine otherwise: go ahead.
    let mut bench = Bench::ready();
    bench.radio.fail_next(CallKind::Arriving);
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.settle();
    assert_eq!(bench.kinds(), [CallKind::Arriving, CallKind::Check]);
    assert!(asker.permit().is_some());
    assert_eq!(bench.link.take_state(), None);

    // It is not: go ahead as well, while it is being repaired.
    let mut bench = Bench::ready();
    bench.radio.fail_next(CallKind::Arriving);
    bench.radio.fault(Verdict::ConfigLost, Cure::Resets(1));
    bench.radio.slow_next(CallKind::Reset, secs(5));
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.settle();
    let expected = [CallKind::Arriving, CallKind::Check, CallKind::Reset];
    assert_eq!(bench.kinds(), expected);
    assert!(asker.permit().is_some());
    bench.advance(secs(6));
    assert!(is_ready(bench.link.take_state()));
}

#[test]
fn transmission_while_the_flash_waits_for_a_packet() {
    // The channel is busy, so it does not have to wait for the answer.
    let mut bench = Bench::ready();
    bench.radio.play_for(secs(1), frame(1, 50));
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.settle();
    bench.send(1, Access::IfClear);
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Busy)));
    assert!(asker.permit().is_none());
    assert_eq!(bench.radio.frames_lost(), 0);

    // A forced one destroys the packet, so the flash need not wait for it either.
    bench.send(2, Access::Force);
    let permit = asker.permit();
    assert!(permit.is_some());
    bench.advance(ms(50));
    assert!(!bench.kinds().contains(&CallKind::Transmit));
    drop(permit);
    bench.settle();
    assert_eq!(bench.kinds(), [CallKind::Transmit]);
}

#[test]
fn flash_not_starved() {
    // The next transmission is there as soon as the last has ended.
    let mut bench = Bench::ready();
    let mut token = 0;
    bench.send(token, Access::IfClear);
    let mut asker = Asker::new(bench.flash);
    let mut granted = 0;
    for _ in 0..4_000 {
        bench.advance(HOP);
        if bench.link.take_result().is_some() {
            token += 1;
            bench.link.transmit(token, &[1; 20], Access::Force).unwrap();
        }
        if let Some(permit) = asker.permit() {
            drop(permit);
            granted += 1;
            asker = Asker::new(bench.flash);
            assert!(asker.permit().is_none());
        }
        bench.settle();
    }
    // At least one for each transmission.
    assert!(token > 20);
    assert!(granted >= token, "{granted} permits, {token} transmissions");
}

#[test]
fn transmission_not_starved_by_the_flash() {
    // Somebody always waits for the flash, as in a factory reset.
    let mut bench = Bench::ready();
    let mut askers: Vec<_> = (0..3).map(|_| Asker::new(bench.flash)).collect();
    let mut token = 0;
    bench.send(token, Access::IfClear);
    let mut held: Option<(Held, u32)> = None;
    let mut sent = 0;
    for _ in 0..4_000 {
        bench.advance(HOP);
        if let Some((_, result)) = bench.link.take_result() {
            sent += u32::from(result == TxResult::Sent);
            token += 1;
            bench
                .link
                .transmit(token, &[1; 20], Access::IfClear)
                .unwrap();
        }
        // Each operation takes 50 ms.
        held = held.and_then(|(permit, left)| Some((permit, left.checked_sub(1)?)));
        for asker in &mut askers {
            if let Some(permit) = asker.permit() {
                assert!(held.is_none(), "one at a time");
                held = Some((permit, 10));
                *asker = Asker::new(bench.flash);
            }
        }
        bench.settle();
    }
    assert!(sent >= 10, "only {sent} sent");
}

#[test]
fn flash_granted_when_failed() {
    let mut bench = Bench::ready();
    // Asked for while sending, and granted as soon as the repair begins.
    bench.radio.never_finishes();
    bench.radio.slow_next(CallKind::Configure, secs(3));
    bench.send(1, Access::IfClear);
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.advance(tx_limit(airtime(20)));
    assert!(asker.permit().is_some());
    assert!(Asker::new(bench.flash).permit().is_some());
    bench.advance(secs(3));
    // The radio works again, so the gate is back.
    assert!(Asker::new(bench.flash).permit().is_none());

    bench.fail_for_good();
    let permits: Vec<_> = (0..20)
        .map(|_| Asker::new(bench.flash).permit().unwrap())
        .collect();
    // Even a retry does not wait.
    bench.radio.slow_next(CallKind::Reset, secs(1));
    bench.advance(RETRY_EVERY);
    assert_eq!(bench.kinds(), [CallKind::Reset]);
    assert!(Asker::new(bench.flash).permit().is_some());
    drop(permits);
    bench.advance(secs(1));
}

#[test]
fn requests_are_granted_in_order_and_can_be_withdrawn() {
    let mut bench = Bench::ready();
    // More than there are places in the queue.
    let mut askers: Vec<_> = (0..12).map(|_| Asker::new(bench.flash)).collect();
    for asker in &mut askers {
        assert!(asker.permit().is_none());
    }
    let mut order = Vec::new();
    // Withdrawn before it is granted.
    askers[1].request = None;
    bench.settle();
    // Withdrawn after it was granted, but before it knew.
    askers[0].request = None;
    for _ in 0..40 {
        bench.settle();
        let mut held = Vec::new();
        for (i, asker) in askers.iter_mut().enumerate() {
            if asker.request.is_some()
                && let Some(permit) = asker.permit()
            {
                held.push(permit);
                order.push(i);
            }
        }
        assert!(held.len() <= 1);
    }
    assert_eq!(order[..6], [2, 3, 4, 5, 6, 7]);
    order.sort_unstable();
    assert_eq!(order, Vec::from_iter(2..12));

    // A transmission goes on as soon as a granted permit is withdrawn.
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.settle();
    let _ = bench.radio.take_calls();
    bench.send(9, Access::IfClear);
    assert_eq!(bench.kinds(), []);
    drop(asker);
    bench.settle();
    assert_eq!(bench.kinds(), [CallKind::Transmit]);
    bench.advance(airtime(20));
    assert!(bench.link.take_result().is_some());

    // Nothing is left behind.
    bench.send(1, Access::IfClear);
    bench.advance(airtime(20));
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Sent)));
}

#[test]
fn permit_that_does_not_come_back() {
    let mut bench = Bench::ready();
    let mut asker = Asker::new(bench.flash);
    assert!(asker.permit().is_none());
    bench.settle();
    let permit = asker.permit().unwrap();
    bench.send(1, Access::IfClear);
    bench.advance(TX_WAIT_LIMIT - ms(5));
    assert_eq!(bench.link.take_result(), None);
    bench.advance(ms(5));
    assert_eq!(bench.link.take_result(), Some((1, TxResult::Busy)));

    bench.advance(PERMIT_LIMIT - TX_WAIT_LIMIT);
    assert_eq!(bench.link.report().counters.overdue_permits, 1);
    bench.send(2, Access::IfClear);
    bench.advance(airtime(20));
    assert_eq!(bench.link.take_result(), Some((2, TxResult::Sent)));

    // Its return does not end the permit of somebody else.
    let mut next = Asker::new(bench.flash);
    assert!(next.permit().is_none());
    bench.settle();
    let theirs = next.permit().unwrap();
    drop(permit);
    let _ = bench.radio.take_calls();
    bench.send(3, Access::IfClear);
    assert_eq!(bench.kinds(), []);
    drop(theirs);
    bench.settle();
    assert_eq!(bench.kinds(), [CallKind::Transmit]);
}

#[test]
fn granted_permit_that_nobody_collects() {
    let mut bench = Bench::ready();
    let mut lazy = Asker::new(bench.flash);
    let mut other = Asker::new(bench.flash);
    assert!(lazy.permit().is_none());
    assert!(other.permit().is_none());
    bench.advance(PERMIT_LIMIT - ms(5));
    assert!(other.permit().is_none());
    // The next one gets its turn, and the first can still get one later.
    bench.advance(ms(5));
    assert!(other.permit().is_some());
    bench.settle();
    assert!(lazy.permit().is_some());
}

// ---- Everything at once ----

struct Random(u64);

impl Random {
    /// SplitMix64
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
}

struct Outcome {
    /// Everything that was seen, to compare two runs.
    trace: Vec<(Instant, String)>,
    handed_over: u32,
    results: [u32; 3],
    failed_states: u32,
}

/// `steps` random steps, with random faults if `faults` is set, and slow calls if `slow` is.
/// Without those, every result must be there in time.
fn random_run(seed: u64, steps: u32, faults: bool, slow: bool) -> Outcome {
    const KINDS: [CallKind; 7] = [
        CallKind::Service,
        CallKind::Configure,
        CallKind::Transmit,
        CallKind::Arriving,
        CallKind::Check,
        CallKind::Recalibrate,
        CallKind::Reset,
    ];
    let mut random = Random(seed);
    let mut bench = Bench::new();
    let mut outcome = Outcome {
        trace: Vec::new(),
        handed_over: 0,
        results: [0; 3],
        failed_states: 0,
    };
    let mut token = 0;
    let mut open: Option<(Token, Instant, Duration)> = None;
    let mut failed = false;
    let mut askers: Vec<Asker> = Vec::new();
    let mut held: Vec<(Held, Instant)> = Vec::new();

    for step in 0..steps {
        let choice = if faults && !failed && random.one_in(8) {
            12 + random.below(9)
        } else {
            random.below(12)
        };
        match choice {
            0..=3 if open.is_none() => {
                token += 1;
                let len = match random.below(20) {
                    0 => 0,
                    1 => 256,
                    _ => 1 + random.below(255) as usize,
                };
                let access = if random.one_in(4) {
                    Access::Force
                } else {
                    Access::IfClear
                };
                let bytes = vec![token as u8; len];
                bench.link.transmit(token, &bytes, access).unwrap();
                open = Some((token, bench.now(), airtime(len.min(255))));
                outcome.handed_over += 1;
            }
            4 => {
                let time = ms(random.below(1500));
                bench.radio.play_for(time, frame(step as u8, 40));
            }
            5 => bench.radio.play(Arrival::Damaged { len: 9 }),
            6 => bench.radio.busy_for(ms(random.below(800))),
            7 | 8 if askers.len() < 10 => {
                let mut asker = Asker::new(bench.flash);
                match asker.permit() {
                    Some(permit) => held.push((permit, bench.now())),
                    None => askers.push(asker),
                }
            }
            9 if !askers.is_empty() => {
                askers.swap_remove(random.below(askers.len() as u64) as usize);
            }
            10 if step == 10 || random.one_in(20) => bench.link.configure(RadioConfig {
                power: Dbm(random.below(80) as i16),
                recalibrate_every: random.one_in(2).then_some(secs(30)),
                lora: LoraParams {
                    sf: if random.one_in(5) { 99 } else { 8 },
                    ..LORA
                },
                ..CONFIG
            }),
            12 => bench.radio.tx_fails(),
            13 => bench.radio.never_finishes(),
            14 if random.one_in(4) => bench.radio.deaf(),
            15 if random.one_in(8) => {
                bench.radio.dead_until_reset(1 + random.below(5) as u32);
            }
            16 if random.one_in(8) => {
                let cure = Cure::Resets(1 + random.below(3) as u32);
                bench.radio.fault(Verdict::ConfigLost, cure);
            }
            17 | 18 => bench.radio.fail_next(KINDS[random.below(7) as usize]),
            19 if slow && random.one_in(4) => {
                let time = ms(random.below(4000));
                bench.radio.slow_next(KINDS[random.below(7) as usize], time);
            }
            20 => bench.radio.play(Arrival::Nothing),
            _ => {}
        }
        if step == 0 {
            bench.link.configure(CONFIG);
        }
        // Mostly short, and at times long enough for a retry.
        let time = match random.below(400) {
            0 => secs(700),
            1..=20 if failed => secs(700),
            1..=20 => secs(random.below(20)),
            21..=200 => ms(random.below(300)),
            _ => ms(0),
        };
        bench.advance(time);

        let now = bench.now();
        held.retain(|(_, since)| now.since(*since) < ms(400) && !random.one_in(4));
        for asker in &mut askers {
            if let Some(permit) = asker.permit() {
                held.push((permit, now));
            }
        }
        askers.retain(|asker| asker.request.is_some());

        if let Some((got, result)) = bench.link.take_result() {
            let (expected, ..) = open.take().expect("a result that nobody waits for");
            assert_eq!(got, expected);
            outcome.results[result as usize] += 1;
            outcome.trace.push((now, format!("{got} {result:?}")));
            assert_eq!(bench.link.take_result(), None);
        }
        if let Some((token, since, airtime)) = open
            && !slow
        {
            let limit = tx_limit(airtime) + ms(950);
            assert!(now.since(since) <= limit, "{token} has no result");
        }
        while let Some(heard) = bench.link.take_frame() {
            outcome
                .trace
                .push((now, format!("frame {}", heard.frame.data[0])));
        }
        if let Some(state) = bench.link.take_state() {
            failed = state == RadioState::Failed;
            outcome.failed_states += u32::from(failed);
            outcome.trace.push((now, format!("{state:?}")));
        }
        bench.link.take_missed();
        if bench.link.take_reboot_request() && random.one_in(2) {
            bench.link.refuse_reboot();
        }
        if time > HEARTBEAT && !slow {
            assert!(bench.link.take_heartbeat());
        }
        let calls = bench.radio.take_calls();
        outcome.trace.extend(
            calls
                .into_iter()
                .map(|(at, call)| (at, format!("{call:?}"))),
        );
    }
    // Lets a slow call and the last transmission finish.
    drop((askers, held));
    bench.advance(secs(60));
    if open.is_some() {
        let (got, result) = bench.link.take_result().expect("no result");
        assert_eq!(Some(got), open.map(|open| open.0));
        outcome.results[result as usize] += 1;
    }
    assert_eq!(bench.link.take_result(), None);
    assert_eq!(bench.radio.cancelled(), 0);
    let counters = bench.link.report().counters;
    assert_eq!(
        [counters.sent, counters.failed, counters.busy],
        outcome.results
    );
    if !faults {
        assert_eq!(counters.resets + counters.restarts, 0);
        assert_eq!(bench.radio.tx_cut_off(), 0);
    }
    outcome
}

#[test]
fn every_transmit_has_one_result() {
    let mut failed_states = 0;
    for seed in 0..4 {
        let outcome = random_run(seed, 25_000, true, seed % 2 == 1);
        assert_eq!(outcome.results.iter().sum::<u32>(), outcome.handed_over);
        // Each kind of result must have been common, or this shows little.
        assert!(
            outcome.results.iter().all(|n| *n > 100),
            "{:?}",
            outcome.results
        );
        failed_states += outcome.failed_states;
        println!(
            "{:?}, failed {} times",
            outcome.results, outcome.failed_states
        );
    }
    assert!(failed_states > 10);
}

#[test]
fn working_radio_needs_no_repair() {
    let outcome = random_run(100, 25_000, false, false);
    assert_eq!(outcome.results.iter().sum::<u32>(), outcome.handed_over);
    assert!(outcome.results[0] > 1_000, "{:?}", outcome.results);
}

#[test]
fn runs_repeat_exactly() {
    let run = || random_run(7, 3_000, true, true).trace;
    assert!(run() == run());
    assert!(run() != random_run(8, 3_000, true, true).trace);
}
