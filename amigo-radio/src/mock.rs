//! A scripted radio, a front end and a manual clock, for tests.
//!
//! [`MockRadio::new`] gives two halves. The radio goes to the code under test. The
//! [`MockControl`] stays with the test: it plays received frames and faults, and
//! shows what was asked of the radio.
//!
//! [`MockFrontEnd`] is for tests of a driver. [`MockRadio`] has no front end inside.
//!
//! No time passes by itself. A frame goes out when [`ManualClock::advance`] has
//! passed its time on air.
//!
//! The mock follows the rules of [`Radio`], and makes it visible when a caller does
//! not: dropping any call but `wait` panics, and frames that were lost or cut off by
//! a call at the wrong moment are counted.

use core::future::poll_fn;
use core::task::{Poll, Waker};
use std::collections::VecDeque;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::vec::Vec;

use crate::airtime::time_on_air;
use crate::{
    Access, Applied, Clock, Db, Dbm, DelayNs, Duration, Frame, FrontEnd, FrontEndMode, Health,
    Instant, MAX_FRAME, Radio, RadioConfig, RadioEvent, TxStart, Verdict,
};

/// The range of an SX1262, which the mock limits its power to.
const CHIP_POWER: (Dbm, Dbm) = (Dbm::from_whole(-9), Dbm::from_whole(22));

// A test that panicked with the lock held has failed already. Do not hide its message.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A clock that moves only when told to. Clones share the same time.
#[derive(Clone, Debug)]
pub struct ManualClock(Arc<Mutex<ClockState>>);

#[derive(Debug)]
struct ClockState {
    now: Instant,
    wakers: Vec<Waker>,
}

impl ManualClock {
    /// A clock that starts at `now`.
    #[must_use]
    pub fn new(now: Instant) -> Self {
        Self(Arc::new(Mutex::new(ClockState {
            now,
            wakers: Vec::new(),
        })))
    }

    /// Moves the clock on, and wakes everything that waits for it.
    pub fn advance(&self, time: Duration) {
        let mut state = lock(&self.0);
        state.now += time;
        let wakers = mem::take(&mut state.wakers);
        drop(state);
        wakers.into_iter().for_each(Waker::wake);
    }

    fn wake_on_advance(&self, waker: &Waker) {
        let wakers = &mut lock(&self.0).wakers;
        if !wakers.iter().any(|known| known.will_wake(waker)) {
            wakers.push(waker.clone());
        }
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        lock(&self.0).now
    }
}

/// Moves the clock on by the delay and returns at once, so that a driver under test
/// can wait with nobody else moving the clock. Part of a microsecond counts as one.
impl DelayNs for ManualClock {
    async fn delay_ns(&mut self, ns: u32) {
        self.advance(Duration::from_micros(ns.div_ceil(1_000).into()));
    }
}

/// A call to the radio, apart from `wait`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    /// [`Radio::service`]
    Service,
    /// [`Radio::configure`]
    Configure(RadioConfig),
    /// [`Radio::transmit`]
    Transmit {
        /// The bytes to send.
        frame: Vec<u8>,
        /// Whether to respect a busy channel.
        access: Access,
    },
    /// [`Radio::arriving`]
    Arriving,
    /// [`Radio::check`]
    Check,
    /// [`Radio::recalibrate`]
    Recalibrate,
    /// [`Radio::reset`]
    Reset {
        /// Whether it cut the power, because no good check followed the last reset.
        power_cut: bool,
    },
    /// [`Radio::sleep`]
    Sleep,
}

impl Call {
    /// Which call it is.
    #[must_use]
    pub fn kind(&self) -> CallKind {
        match self {
            Self::Service => CallKind::Service,
            Self::Configure(_) => CallKind::Configure,
            Self::Transmit { .. } => CallKind::Transmit,
            Self::Arriving => CallKind::Arriving,
            Self::Check => CallKind::Check,
            Self::Recalibrate => CallKind::Recalibrate,
            Self::Reset { .. } => CallKind::Reset,
            Self::Sleep => CallKind::Sleep,
        }
    }
}

/// A [`Call`] without its contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(missing_docs, reason = "each is named after a function of `Radio`")]
pub enum CallKind {
    Service,
    Configure,
    Transmit,
    Arriving,
    Check,
    Recalibrate,
    Reset,
    Sleep,
}

/// Why the mock refused a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MockError {
    /// Asked for with [`MockControl::fail_next`].
    Injected,
    /// The chip is dead, see [`MockControl::dead_until_reset`].
    NoAnswer,
    /// The settings are not possible on any chip.
    BadSettings,
    /// The frame is empty or too long.
    BadLength,
    /// The radio is not receiving, so it cannot start to send.
    NotReceiving,
}

/// Something that reaches the radio from outside.
#[derive(Clone, Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "a box would only be a burden to tests"
)]
pub enum Arrival {
    /// A good frame.
    Frame(Frame),
    /// A frame with errors.
    Damaged {
        /// Its length.
        len: u8,
    },
    /// An interrupt with nothing behind it.
    Nothing,
}

/// What ends a fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cure {
    /// A `configure`, or a `reset`.
    Configure,
    /// This many calls of `reset`. `u32::MAX` is never.
    Resets(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Not configured, asleep, or stopped by a failed call.
    Stopped,
    Receiving,
    Transmitting {
        ends: Option<Instant>,
        result: RadioEvent,
    },
}

/// Something on its way to the radio.
#[derive(Debug)]
struct Incoming {
    begins: Instant,
    ends: Instant,
    arrival: Arrival,
}

#[derive(Debug)]
struct State {
    mode: Mode,
    config: Option<RadioConfig>,
    /// Sorted by the time each ends. `settle` removes what began while the radio was
    /// not receiving.
    incoming: VecDeque<Incoming>,
    /// Arrived while receiving, and not yet read.
    unread: VecDeque<Arrival>,
    waker: Option<Waker>,

    fault: Option<(Verdict, Cure)>,
    reset_unconfirmed: bool,
    fail_next: Vec<CallKind>,
    slow_next: Vec<(CallKind, Duration)>,
    busy_until: Option<Instant>,
    next_tx: Option<TxFault>,
    noise_floor: Option<Dbm>,
    device_errors: u16,
    receive_amplifier: bool,

    calls: Vec<(Instant, Call)>,
    cancelled: u32,
    cancel_allowed: bool,
    frames_lost: u32,
    tx_cut_off: u32,
}

#[derive(Clone, Copy, Debug)]
enum TxFault {
    Fails,
    NeverFinishes,
}

impl State {
    /// Brings the radio up to date: whatever has arrived by now was heard or missed.
    fn settle(&mut self, now: Instant) {
        if self.mode != Mode::Receiving || self.fault.is_some() {
            self.lose_incoming(now);
        }
        while let Some(heard) = self.incoming.pop_front_if(|incoming| incoming.ends <= now) {
            self.unread.push_back(heard.arrival);
        }
    }

    /// Loses whatever has begun to arrive by now.
    fn lose_incoming(&mut self, now: Instant) {
        for incoming in mem::take(&mut self.incoming) {
            if incoming.begins <= now {
                self.lose(&incoming.arrival);
            } else {
                self.incoming.push_back(incoming);
            }
        }
    }

    /// Whether a packet is arriving. Call `settle` first.
    fn is_arriving(&self, now: Instant) -> bool {
        self.incoming.iter().any(|incoming| incoming.begins <= now)
    }

    fn lose(&mut self, arrival: &Arrival) {
        if matches!(arrival, Arrival::Frame(_)) {
            self.frames_lost += 1;
        }
    }

    /// Changes the mode. This destroys unread and arriving frames, and ends a
    /// transmission.
    fn enter(&mut self, now: Instant, mode: Mode) {
        self.settle(now);
        self.lose_incoming(now);
        while let Some(arrival) = self.unread.pop_front() {
            self.lose(&arrival);
        }
        if matches!(self.mode, Mode::Transmitting { .. }) {
            self.tx_cut_off += 1;
        }
        self.mode = mode;
    }

    fn tx_result(&self, now: Instant) -> Option<RadioEvent> {
        match self.mode {
            Mode::Transmitting {
                ends: Some(ends),
                result,
            } if ends <= now => Some(result),
            _ => None,
        }
    }

    fn chip_dead(&self) -> bool {
        matches!(self.fault, Some((Verdict::NoAnswer, _)))
    }

    fn airtime(&self, len: usize) -> Duration {
        self.config
            .map_or(Duration::ZERO, |config| time_on_air(&config.lora, len))
    }
}

/// The radio for the code under test.
#[derive(Debug)]
pub struct MockRadio {
    clock: ManualClock,
    state: Arc<Mutex<State>>,
}

/// The test's side of a [`MockRadio`]. Clones control the same radio.
#[derive(Clone, Debug)]
pub struct MockControl {
    clock: ManualClock,
    state: Arc<Mutex<State>>,
}

/// Notices when the future of a call is dropped before it has finished.
struct Unfinished<'a> {
    clock: &'a ManualClock,
    state: &'a Mutex<State>,
    call: CallKind,
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        let now = self.clock.now();
        let mut state = lock(self.state);
        state.cancelled += 1;
        state.enter(now, Mode::Stopped);
        let allowed = state.cancel_allowed;
        drop(state);
        assert!(
            allowed || std::thread::panicking(),
            "{:?} was dropped before it had finished",
            self.call
        );
    }
}

impl MockRadio {
    /// A radio that is not yet configured, and its controls.
    #[must_use]
    pub fn new(clock: &ManualClock) -> (Self, MockControl) {
        let state = Arc::new(Mutex::new(State {
            mode: Mode::Stopped,
            config: None,
            incoming: VecDeque::new(),
            unread: VecDeque::new(),
            waker: None,
            fault: None,
            reset_unconfirmed: false,
            fail_next: Vec::new(),
            slow_next: Vec::new(),
            busy_until: None,
            next_tx: None,
            noise_floor: None,
            device_errors: 0,
            receive_amplifier: true,
            calls: Vec::new(),
            cancelled: 0,
            cancel_allowed: false,
            frames_lost: 0,
            tx_cut_off: 0,
        }));
        let control = MockControl {
            clock: clock.clone(),
            state: Arc::clone(&state),
        };
        (
            Self {
                clock: clock.clone(),
                state,
            },
            control,
        )
    }

    /// Records a call, lets it take its time, and then carries it out with `action`.
    ///
    /// Every call is pending at least once. Otherwise a caller that drops calls could
    /// go unnoticed.
    async fn call<T>(
        &mut self,
        call: Call,
        action: impl FnOnce(&mut State, Instant) -> Result<T, MockError>,
    ) -> Result<T, MockError> {
        let kind = call.kind();
        let started = self.clock.now();
        let done_at = {
            let mut state = lock(&self.state);
            state.calls.push((started, call));
            let slow = state.slow_next.iter().position(|(slow, _)| *slow == kind);
            slow.map(|i| started + state.slow_next.remove(i).1)
        };

        let unfinished = Unfinished {
            clock: &self.clock,
            state: &self.state,
            call: kind,
        };
        let mut yielded = false;
        poll_fn(|cx| {
            if !mem::replace(&mut yielded, true) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if done_at.is_some_and(|done_at| self.clock.now() < done_at) {
                self.clock.wake_on_advance(cx.waker());
                return Poll::Pending;
            }
            Poll::Ready(())
        })
        .await;
        mem::forget(unfinished);

        let now = self.clock.now();
        let mut state = lock(&self.state);
        state.settle(now);
        let injected = state.fail_next.iter().position(|failing| *failing == kind);
        if let Some(i) = injected {
            state.fail_next.remove(i);
            // As the trait demands: no half-applied settings.
            if matches!(kind, CallKind::Configure | CallKind::Reset) {
                state.enter(now, Mode::Stopped);
            }
            return Err(MockError::Injected);
        }
        action(&mut state, now)
    }
}

impl Radio for MockRadio {
    type Error = MockError;

    async fn wait(&mut self) {
        poll_fn(|cx| {
            let now = self.clock.now();
            let mut state = lock(&self.state);
            state.settle(now);
            if !state.chip_dead() && (!state.unread.is_empty() || state.tx_result(now).is_some()) {
                return Poll::Ready(());
            }
            state.waker = Some(cx.waker().clone());
            drop(state);
            self.clock.wake_on_advance(cx.waker());
            Poll::Pending
        })
        .await;
    }

    async fn service(&mut self, buf: &mut Frame) -> Result<RadioEvent, MockError> {
        self.call(Call::Service, |state, now| {
            if state.chip_dead() {
                return Err(MockError::NoAnswer);
            }
            if let Some(result) = state.tx_result(now) {
                state.mode = Mode::Receiving;
                return Ok(result);
            }
            Ok(match state.unread.pop_front() {
                Some(Arrival::Frame(frame)) => {
                    let airtime = state.airtime(frame.len.into());
                    *buf = frame;
                    RadioEvent::Received { airtime }
                }
                Some(Arrival::Damaged { len }) => RadioEvent::Damaged {
                    airtime: state.airtime(len.into()),
                },
                Some(Arrival::Nothing) | None => RadioEvent::Idle,
            })
        })
        .await
    }

    async fn configure(&mut self, c: &RadioConfig) -> Result<Applied, MockError> {
        self.call(Call::Configure(*c), |state, now| {
            state.enter(now, Mode::Stopped);
            if state.chip_dead() {
                return Err(MockError::NoAnswer);
            }
            if !c.lora.is_valid() {
                return Err(MockError::BadSettings);
            }
            if matches!(state.fault, Some((_, Cure::Configure))) {
                state.fault = None;
            }
            state.config = Some(*c);
            state.mode = Mode::Receiving;
            let power = c.power.clamp(CHIP_POWER.0, CHIP_POWER.1);
            let fem_rx_gain = state.receive_amplifier.then_some(c.fem_rx_gain);
            Ok(Applied {
                power,
                chip_power: power,
                fem_rx_gain,
            })
        })
        .await
    }

    async fn transmit(&mut self, frame: &[u8], access: Access) -> Result<TxStart, MockError> {
        self.call(
            Call::Transmit {
                frame: frame.to_vec(),
                access,
            },
            |state, now| {
                if state.chip_dead() {
                    return Err(MockError::NoAnswer);
                }
                if frame.is_empty() || frame.len() > MAX_FRAME {
                    return Err(MockError::BadLength);
                }
                if state.mode != Mode::Receiving {
                    return Err(MockError::NotReceiving);
                }
                let noise = state.busy_until.is_some_and(|until| now < until);
                if access == Access::IfClear && (noise || state.is_arriving(now)) {
                    return Ok(TxStart::Busy);
                }
                let airtime = state.airtime(frame.len());
                let (ends, result) = match state.next_tx.take() {
                    None => (Some(now + airtime), RadioEvent::TxDone),
                    Some(TxFault::Fails) => (Some(now + airtime), RadioEvent::TxFailed),
                    Some(TxFault::NeverFinishes) => (None, RadioEvent::TxFailed),
                };
                state.enter(now, Mode::Transmitting { ends, result });
                Ok(TxStart::Started { airtime })
            },
        )
        .await
    }

    async fn arriving(&mut self) -> Result<bool, MockError> {
        self.call(Call::Arriving, |state, now| {
            if state.chip_dead() {
                Err(MockError::NoAnswer)
            } else {
                Ok(state.is_arriving(now))
            }
        })
        .await
    }

    async fn check(&mut self) -> Result<Health, MockError> {
        self.call(Call::Check, |state, _| {
            let verdict = match state.fault {
                Some((verdict, _)) => verdict,
                None if state.mode == Mode::Receiving => Verdict::Ok,
                None => Verdict::NotReceiving,
            };
            if verdict == Verdict::Ok {
                state.reset_unconfirmed = false;
            }
            Ok(Health {
                verdict,
                noise_floor: state.noise_floor,
                device_errors: state.device_errors,
            })
        })
        .await
    }

    async fn recalibrate(&mut self) -> Result<(), MockError> {
        self.call(Call::Recalibrate, |state, _| {
            if state.chip_dead() {
                Err(MockError::NoAnswer)
            } else {
                Ok(())
            }
        })
        .await
    }

    async fn reset(&mut self) -> Result<(), MockError> {
        let power_cut = mem::replace(&mut lock(&self.state).reset_unconfirmed, true);
        self.call(Call::Reset { power_cut }, |state, now| {
            state.enter(now, Mode::Stopped);
            state.fault = match state.fault {
                None | Some((_, Cure::Configure | Cure::Resets(0 | 1))) => None,
                Some((verdict, Cure::Resets(u32::MAX))) => Some((verdict, Cure::Resets(u32::MAX))),
                Some((verdict, Cure::Resets(n))) => Some((verdict, Cure::Resets(n - 1))),
            };
            if state.chip_dead() {
                return Err(MockError::NoAnswer);
            }
            if state.config.is_some() {
                state.mode = Mode::Receiving;
            }
            Ok(())
        })
        .await
    }

    async fn sleep(&mut self) -> Result<(), MockError> {
        self.call(Call::Sleep, |state, now| {
            state.enter(now, Mode::Stopped);
            if state.chip_dead() {
                Err(MockError::NoAnswer)
            } else {
                Ok(())
            }
        })
        .await
    }
}

impl MockControl {
    /// Plays an arrival now.
    pub fn play(&self, arrival: Arrival) {
        self.play_at(self.clock.now(), arrival);
    }

    /// Plays an arrival once the clock reaches `due`, the moment when it ends.
    ///
    /// The radio misses it unless it is receiving then.
    pub fn play_at(&self, due: Instant, arrival: Arrival) {
        self.add(Incoming {
            begins: due,
            ends: due,
            arrival,
        });
    }

    /// Plays an arrival that begins now and ends after `time`.
    ///
    /// Until then [`Radio::arriving`] is true and the channel is busy. It is lost if
    /// the radio is not receiving all that time, so any call that stops reception
    /// destroys it.
    pub fn play_for(&self, time: Duration, arrival: Arrival) {
        let begins = self.clock.now();
        self.add(Incoming {
            begins,
            ends: begins + time,
            arrival,
        });
    }

    fn add(&self, incoming: Incoming) {
        let mut state = lock(&self.state);
        let place = state
            .incoming
            .partition_point(|other| other.ends <= incoming.ends);
        state.incoming.insert(place, incoming);
        let waker = state.waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Makes the next call of this kind return an error. Call it twice for two errors.
    ///
    /// After a failed `configure` or `reset` the radio has stopped.
    pub fn fail_next(&self, call: CallKind) {
        lock(&self.state).fail_next.push(call);
    }

    /// Makes the next call of this kind last until the clock has moved on by `time`.
    pub fn slow_next(&self, call: CallKind, time: Duration) {
        lock(&self.state).slow_next.push((call, time));
    }

    /// Makes the channel busy for `time` from now. `Access::Force` ignores it.
    ///
    /// This is noise and not a packet, so [`Radio::arriving`] stays false.
    pub fn busy_for(&self, time: Duration) {
        lock(&self.state).busy_until = Some(self.clock.now() + time);
    }

    /// Makes the next transmission end with `TxFailed`.
    pub fn tx_fails(&self) {
        lock(&self.state).next_tx = Some(TxFault::Fails);
    }

    /// Makes the next transmission start but never end.
    pub fn never_finishes(&self) {
        lock(&self.state).next_tx = Some(TxFault::NeverFinishes);
    }

    /// The radio hears nothing until it is configured or reset.
    pub fn deaf(&self) {
        self.fault(Verdict::NotReceiving, Cure::Configure);
    }

    /// Every call fails until the `n`th `reset`, which succeeds. `check` alone still
    /// answers, with [`Verdict::NoAnswer`].
    pub fn dead_until_reset(&self, n: u32) {
        self.fault(Verdict::NoAnswer, Cure::Resets(n));
    }

    /// Starts a fault. `check` reports the verdict, and no frame is heard.
    ///
    /// With any verdict but `NoAnswer` the other calls succeed, so only `check` shows
    /// that a repair has not worked. `Verdict::Ok` gives a fault that no check finds.
    pub fn fault(&self, verdict: Verdict, cure: Cure) {
        let mut state = lock(&self.state);
        let now = self.clock.now();
        state.settle(now);
        state.lose_incoming(now);
        state.fault = Some((verdict, cure));
    }

    /// Ends a fault without any call to the radio.
    pub fn heal(&self) {
        let mut state = lock(&self.state);
        state.settle(self.clock.now());
        state.fault = None;
    }

    /// Sets what `check` reports beside its verdict.
    pub fn set_health(&self, noise_floor: Option<Dbm>, device_errors: u16) {
        let mut state = lock(&self.state);
        state.noise_floor = noise_floor;
        state.device_errors = device_errors;
    }

    /// Takes away the switch for the front end's receive amplifier, so that
    /// [`Applied::fem_rx_gain`] is `None`.
    pub fn no_receive_amplifier(&self) {
        lock(&self.state).receive_amplifier = false;
    }

    /// Stops dropped calls from panicking. They are still counted.
    pub fn allow_cancelled_calls(&self) {
        lock(&self.state).cancel_allowed = true;
    }

    /// All calls so far with the time each began, `wait` excepted.
    #[must_use]
    pub fn calls(&self) -> Vec<(Instant, Call)> {
        lock(&self.state).calls.clone()
    }

    /// Like [`calls`](Self::calls), and empties the list.
    #[must_use]
    pub fn take_calls(&self) -> Vec<(Instant, Call)> {
        mem::take(&mut lock(&self.state).calls)
    }

    /// How many calls were dropped before they had finished, `wait` excepted.
    #[must_use]
    pub fn cancelled(&self) -> u32 {
        lock(&self.state).cancelled
    }

    /// Good frames that the radio missed, or that a call destroyed before they were read.
    #[must_use]
    pub fn frames_lost(&self) -> u32 {
        let mut state = lock(&self.state);
        state.settle(self.clock.now());
        state.frames_lost
    }

    /// Transmissions that another call ended, or whose end nobody had read by then.
    #[must_use]
    pub fn tx_cut_off(&self) -> u32 {
        lock(&self.state).tx_cut_off
    }
}

/// A call that changes a [`FrontEnd`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontEndCall {
    /// [`FrontEnd::set_mode`]
    SetMode(FrontEndMode),
    /// [`FrontEnd::set_receive_gain`]
    SetReceiveGain(bool),
}

/// A front end that records what a driver asks of it. Clones share the same state, so
/// a test keeps one and gives the other to the driver.
#[derive(Clone, Debug)]
pub struct MockFrontEnd(Arc<Mutex<FrontEndState>>);

#[derive(Debug)]
struct FrontEndState {
    transmit_gain: Db,
    receive_amplifier: Option<Db>,
    amplifier_on: bool,
    mode: FrontEndMode,
    calls: Vec<FrontEndCall>,
}

impl MockFrontEnd {
    /// The most this front end gives at the antenna.
    pub const MAX_OUTPUT: Dbm = Dbm::from_whole(22);

    /// A front end in receive mode, with these gains. `receive_amplifier` is `None` for
    /// a board that cannot switch one. It starts switched off.
    #[must_use]
    pub fn new(transmit_gain: Db, receive_amplifier: Option<Db>) -> Self {
        Self(Arc::new(Mutex::new(FrontEndState {
            transmit_gain,
            receive_amplifier,
            amplifier_on: false,
            mode: FrontEndMode::Receive,
            calls: Vec::new(),
        })))
    }

    /// The present mode.
    #[must_use]
    pub fn mode(&self) -> FrontEndMode {
        lock(&self.0).mode
    }

    /// All changes asked for so far, in order.
    #[must_use]
    pub fn calls(&self) -> Vec<FrontEndCall> {
        lock(&self.0).calls.clone()
    }

    /// Like [`calls`](Self::calls), and empties the list.
    #[must_use]
    pub fn take_calls(&self) -> Vec<FrontEndCall> {
        mem::take(&mut lock(&self.0).calls)
    }
}

impl FrontEnd for MockFrontEnd {
    fn max_output(&self) -> Dbm {
        Self::MAX_OUTPUT
    }

    fn chip_power(&self, at_antenna: Dbm) -> Dbm {
        at_antenna.min(Self::MAX_OUTPUT) - lock(&self.0).transmit_gain
    }

    fn receive_gain(&self) -> Db {
        let state = lock(&self.0);
        state
            .receive_amplifier
            .filter(|_| state.amplifier_on)
            .unwrap_or_default()
    }

    fn set_receive_gain(&mut self, on: bool) -> Option<bool> {
        let mut state = lock(&self.0);
        state.calls.push(FrontEndCall::SetReceiveGain(on));
        state.receive_amplifier?;
        state.amplifier_on = on;
        Some(on)
    }

    async fn set_mode(&mut self, mode: FrontEndMode) {
        let mut state = lock(&self.0);
        state.calls.push(FrontEndCall::SetMode(mode));
        state.mode = mode;
    }
}
