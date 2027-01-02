//! What the radio task and the rest of the node exchange.

use core::future::poll_fn;
use core::task::{Poll, Waker};

use amigo_radio::{
    Access, Applied, Duration, Frame, Health, MAX_FRAME, RadioConfig, RadioState, Verdict,
};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::RawMutex;
use heapless::Deque;

use super::permit::{FlashPermission, Gate};

/// Received frames that wait for the node. If one more arrives, it is dropped and counted.
pub const FRAME_QUEUE: usize = 4;

/// A received frame.
#[derive(Clone, Debug)]
pub struct Heard {
    pub frame: Frame,
    /// How long it was on air.
    pub airtime: Duration,
}

/// What was on air but did not reach the frame queue, since the last look.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Missed {
    /// Good frames that found the queue full.
    pub dropped: u32,
    pub dropped_airtime: Duration,
    /// Frames that arrived with errors.
    pub damaged: u32,
    pub damaged_airtime: Duration,
}

/// How a transmission ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxResult {
    /// The whole frame has gone out.
    Sent,
    /// The radio did not send it, or not to its end.
    Failed,
    /// Nothing was sent, because the channel or the radio was busy. It can be tried again.
    Busy,
}

/// The last transmission has no result yet, or nobody has taken it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outstanding;

impl core::fmt::Display for Outstanding {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("the result of the last transmission is still outstanding")
    }
}

impl core::error::Error for Outstanding {}

/// Counted since the start. They stop at the largest value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    /// Good frames, with those that were dropped.
    pub received: u32,
    /// Frames that found the queue full.
    pub dropped: u32,
    pub damaged: u32,
    pub sent: u32,
    pub busy: u32,
    pub failed: u32,
    /// Of the failed ones, those that did not end in time.
    pub timed_out: u32,
    /// Of the failed ones, those with no byte or too many. A fault of the caller.
    pub wrong_length: u32,
    /// Transmissions that ignored a busy channel.
    pub forced: u32,
    /// Settings that no radio can use. A fault of the caller.
    pub refused_configs: u32,
    /// Errors that the radio returned, and checks that found a fault.
    pub faults: u32,
    /// Times that receiving was started again to repair the radio.
    pub restarts: u32,
    pub resets: u32,
    /// Permits to use the flash that did not come back in time.
    pub overdue_permits: u32,
}

pub(super) fn count(counter: &mut u32) {
    *counter = counter.saturating_add(1);
}

/// Facts for a status display.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub counters: Counters,
    /// What the radio made of the last settings. `None` until it has accepted them.
    pub applied: Option<Applied>,
    /// The last health check.
    pub health: Option<Health>,
}

impl Report {
    pub(crate) const fn repairs(&self) -> u32 {
        self.counters.restarts.saturating_add(self.counters.resets)
    }
}

enum Tx<T> {
    None,
    Posted { token: T, access: Access },
    Sending { token: T },
    Ended { token: T, result: TxResult },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reboot {
    NotWanted,
    /// The flag is set until the node has seen the request.
    Wanted {
        unseen: bool,
    },
    Refused,
}

pub(super) struct Shared<T> {
    pub(super) gate: Gate,
    pub(super) report: Report,

    config: Option<RadioConfig>,
    tx: Tx<T>,
    tx_bytes: [u8; MAX_FRAME],
    tx_len: usize,
    /// False while the radio is being repaired or has failed.
    accepts_tx: bool,

    frames: Deque<Heard, FRAME_QUEUE>,
    missed: Missed,
    state: RadioState,
    state_unseen: bool,
    reboot: Reboot,
    alive: bool,

    /// Something has changed that the radio task has not looked at.
    runner_called: bool,
    runner: Option<Waker>,
    node: Option<Waker>,
}

/// What waits for the radio task.
pub(super) struct Waiting {
    pub(super) config: bool,
    pub(super) tx: Option<Access>,
    pub(super) flash: bool,
    pub(super) permit_out: bool,
}

/// Memory shared by the radio task, the node and the users of the flash.
///
/// `T` names a transmission, and comes back with its result. `M` is
/// `CriticalSectionRawMutex` if they run on more than one executor. It is only locked to look at
/// a few fields or to copy one frame.
pub struct RadioPort<M: RawMutex, T> {
    shared: Mutex<M, Shared<T>>,
}

impl<M: RawMutex, T> Default for RadioPort<M, T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M: RawMutex, T> RadioPort<M, T> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            shared: Mutex::new(Shared {
                gate: Gate::new(),
                report: Report {
                    counters: Counters {
                        received: 0,
                        dropped: 0,
                        damaged: 0,
                        sent: 0,
                        busy: 0,
                        failed: 0,
                        timed_out: 0,
                        wrong_length: 0,
                        forced: 0,
                        refused_configs: 0,
                        faults: 0,
                        restarts: 0,
                        resets: 0,
                        overdue_permits: 0,
                    },
                    applied: None,
                    health: None,
                },
                config: None,
                tx: Tx::None,
                tx_bytes: [0; MAX_FRAME],
                tx_len: 0,
                accepts_tx: true,
                frames: Deque::new(),
                missed: Missed {
                    dropped: 0,
                    dropped_airtime: Duration::ZERO,
                    damaged: 0,
                    damaged_airtime: Duration::ZERO,
                },
                state: RadioState::Starting,
                state_unseen: false,
                reboot: Reboot::NotWanted,
                alive: false,
                runner_called: false,
                runner: None,
                node: None,
            }),
        }
    }

    /// The three sides: for the node, for [`RadioTask::new`](super::RadioTask::new), and for the
    /// users of the flash. Forgets everything from an earlier use.
    pub fn split(
        &mut self,
    ) -> (
        RadioLink<'_, M, T>,
        RunnerSide<'_, M, T>,
        FlashPermission<'_, M, T>,
    ) {
        *self = Self::new();
        let port = &*self;
        (
            RadioLink { port },
            RunnerSide { port },
            FlashPermission::new(port),
        )
    }

    pub(super) fn with<R>(&self, f: impl FnOnce(&mut Shared<T>) -> R) -> R {
        self.shared.lock(f)
    }

    /// Changes something, and calls the radio task to look at it.
    pub(super) fn for_runner<R>(&self, f: impl FnOnce(&mut Shared<T>) -> R) -> R {
        let (result, waker) = self.with(|shared| {
            shared.runner_called = true;
            (f(shared), shared.runner.take())
        });
        if let Some(waker) = waker {
            waker.wake();
        }
        result
    }

    /// Changes something, and wakes the node.
    fn for_node<R>(&self, f: impl FnOnce(&mut Shared<T>) -> R) -> R {
        let (result, waker) = self.with(|shared| (f(shared), shared.node.take()));
        if let Some(waker) = waker {
            waker.wake();
        }
        result
    }
}

pub(super) fn register(place: &mut Option<Waker>, waker: &Waker) {
    if !place.as_ref().is_some_and(|known| known.will_wake(waker)) {
        *place = Some(waker.clone());
    }
}

impl<T: Copy> Shared<T> {
    /// Gives the transmission in hand its result. It has one already if there is none in hand.
    fn end_tx(&mut self, result: TxResult) {
        if let Tx::Posted { token, .. } | Tx::Sending { token } = self.tx {
            self.tx = Tx::Ended { token, result };
            count(match result {
                TxResult::Sent => &mut self.report.counters.sent,
                TxResult::Failed => &mut self.report.counters.failed,
                TxResult::Busy => &mut self.report.counters.busy,
            });
        }
    }

    fn publish(&mut self, state: RadioState) {
        if self.state != state {
            self.state = state;
            self.state_unseen = true;
        }
    }

    fn has_news(&self) -> bool {
        matches!(self.tx, Tx::Ended { .. })
            || !self.frames.is_empty()
            || self.missed != Missed::default()
            || self.state_unseen
            || self.reboot == (Reboot::Wanted { unseen: true })
    }
}

/// The node's side. All functions but [`wait`](Self::wait) return at once.
pub struct RadioLink<'a, M: RawMutex, T> {
    port: &'a RadioPort<M, T>,
}

impl<M: RawMutex, T: Copy> RadioLink<'_, M, T> {
    /// Waits until there is something to take. May be dropped at any time.
    pub async fn wait(&mut self) {
        poll_fn(|cx| {
            self.port.with(|shared| {
                if shared.has_news() {
                    return Poll::Ready(());
                }
                register(&mut shared.node, cx.waker());
                Poll::Pending
            })
        })
        .await;
    }

    /// Hands over a frame to send. Exactly one [`take_result`](Self::take_result) follows.
    ///
    /// The result is there at once if the length is wrong, or the radio is being repaired or has
    /// failed.
    ///
    /// # Errors
    ///
    /// If the result of the last one has not been taken. Then nothing has changed, and no result
    /// follows for this one.
    pub fn transmit(&mut self, token: T, frame: &[u8], access: Access) -> Result<(), Outstanding> {
        self.port.for_runner(|shared| {
            if !matches!(shared.tx, Tx::None) {
                return Err(Outstanding);
            }
            shared.tx = Tx::Posted { token, access };
            let space = shared.tx_bytes.get_mut(..frame.len());
            match space.filter(|space| !space.is_empty()) {
                None => {
                    count(&mut shared.report.counters.wrong_length);
                    shared.end_tx(TxResult::Failed);
                }
                Some(_) if !shared.accepts_tx => shared.end_tx(TxResult::Failed),
                Some(space) => {
                    space.copy_from_slice(frame);
                    shared.tx_len = frame.len();
                }
            }
            Ok(())
        })
    }

    /// Hands over new settings. They replace earlier ones that the radio has not yet taken, and
    /// wait until a frame that is being sent has gone out.
    pub fn configure(&mut self, config: RadioConfig) {
        self.port.for_runner(|shared| shared.config = Some(config));
    }

    /// The end of the last transmission.
    pub fn take_result(&mut self) -> Option<(T, TxResult)> {
        self.port.with(|shared| match shared.tx {
            Tx::Ended { token, result } => {
                shared.tx = Tx::None;
                Some((token, result))
            }
            _ => None,
        })
    }

    /// The oldest received frame.
    pub fn take_frame(&mut self) -> Option<Heard> {
        self.port.with(|shared| shared.frames.pop_front())
    }

    /// What was on air since the last call, but is not in the frame queue.
    pub fn take_missed(&mut self) -> Option<Missed> {
        let missed = self.port.with(|shared| core::mem::take(&mut shared.missed));
        (missed != Missed::default()).then_some(missed)
    }

    /// The state of the radio, if it has changed since the last call.
    pub fn take_state(&mut self) -> Option<RadioState> {
        self.port
            .with(|shared| core::mem::take(&mut shared.state_unseen).then_some(shared.state))
    }

    /// True once each time that the repairs have failed and only a reboot may help. Reboot, or
    /// call [`refuse_reboot`](Self::refuse_reboot).
    pub fn take_reboot_request(&mut self) -> bool {
        self.port.with(|shared| {
            let wanted = shared.reboot == (Reboot::Wanted { unseen: true });
            if wanted {
                shared.reboot = Reboot::Wanted { unseen: false };
            }
            wanted
        })
    }

    /// Says that there will be no reboot. The radio becomes [`RadioState::Failed`], and is tried
    /// again from time to time. Does nothing if no reboot was asked for.
    pub fn refuse_reboot(&mut self) {
        self.port.for_runner(|shared| {
            if matches!(shared.reboot, Reboot::Wanted { .. }) {
                shared.reboot = Reboot::Refused;
            }
        });
    }

    /// Whether the radio task has made progress since the last call. It does so at least once a
    /// second, with a working radio or a broken one, except during a call to the radio that takes
    /// longer.
    pub fn take_heartbeat(&mut self) -> bool {
        self.port.with(|shared| core::mem::take(&mut shared.alive))
    }

    #[must_use]
    pub fn report(&self) -> Report {
        self.port.with(|shared| shared.report)
    }
}

/// The radio task's side.
pub struct RunnerSide<'a, M: RawMutex, T> {
    port: &'a RadioPort<M, T>,
}

impl<M: RawMutex, T: Copy> RunnerSide<'_, M, T> {
    /// Waits until something was changed since the last call.
    pub(super) async fn called(&self) {
        poll_fn(|cx| {
            self.port.with(|shared| {
                if core::mem::take(&mut shared.runner_called) {
                    return Poll::Ready(());
                }
                register(&mut shared.runner, cx.waker());
                Poll::Pending
            })
        })
        .await;
    }

    pub(super) fn beat(&self) {
        self.port.with(|shared| shared.alive = true);
    }

    pub(super) fn waiting(&self) -> Waiting {
        self.port.with(|shared| Waiting {
            config: shared.config.is_some(),
            tx: match shared.tx {
                Tx::Posted { access, .. } => Some(access),
                _ => None,
            },
            flash: shared.gate.is_wanted(),
            permit_out: shared.gate.is_held(),
        })
    }

    pub(super) fn count(&self, counter: impl FnOnce(&mut Counters) -> &mut u32) {
        self.port
            .with(|shared| count(counter(&mut shared.report.counters)));
    }

    pub(super) fn take_config(&self) -> Option<RadioConfig> {
        self.port.with(|shared| shared.config.take())
    }

    /// Copies the waiting frame out. From now on it is being sent.
    pub(super) fn take_tx(&self, buf: &mut [u8; MAX_FRAME]) -> Option<(usize, Access)> {
        self.port.with(|shared| {
            let Tx::Posted { token, access } = shared.tx else {
                return None;
            };
            shared.tx = Tx::Sending { token };
            *buf = shared.tx_bytes;
            Some((shared.tx_len, access))
        })
    }

    pub(super) fn end_tx(&self, result: TxResult) {
        self.port.for_node(|shared| shared.end_tx(result));
    }

    pub(super) fn heard(&self, frame: &Frame, airtime: Duration) {
        self.port.for_node(|shared| {
            count(&mut shared.report.counters.received);
            if shared.frames.is_full() {
                count(&mut shared.report.counters.dropped);
                count(&mut shared.missed.dropped);
                shared.missed.dropped_airtime += airtime;
                return;
            }
            // Cannot fail: there is room.
            let _ = shared.frames.push_back(Heard {
                frame: frame.clone(),
                airtime,
            });
        });
    }

    pub(super) fn damaged(&self, airtime: Duration) {
        self.port.for_node(|shared| {
            count(&mut shared.report.counters.damaged);
            count(&mut shared.missed.damaged);
            shared.missed.damaged_airtime += airtime;
        });
    }

    pub(super) fn applied(&self, applied: Option<Applied>) {
        self.port.with(|shared| shared.report.applied = applied);
    }

    pub(super) fn checked(&self, health: Health) {
        self.port.with(|shared| {
            shared.report.health = Some(health);
            if health.verdict != Verdict::Ok {
                count(&mut shared.report.counters.faults);
            }
        });
    }

    pub(super) fn set_free(&self, free: bool) {
        self.port.with(|shared| shared.gate.set_free(free)).wake();
    }

    pub(super) fn grant(&self) {
        if let Some(waker) = self.port.with(|shared| shared.gate.grant()) {
            waker.wake();
        }
    }

    pub(super) fn revoke_permits(&self) {
        self.port.with(|shared| {
            shared.gate.revoke();
            count(&mut shared.report.counters.overdue_permits);
        });
    }

    pub(super) fn ready(&self, state: RadioState) {
        self.port.for_node(|shared| {
            shared.accepts_tx = true;
            // Nobody is granted anything by this, so nobody needs to be woken.
            let _ = shared.gate.set_free(false);
            shared.publish(state);
        });
    }

    /// The radio does not work. A transmission in hand fails, and so do all that follow. The
    /// flash can be used at any time.
    pub(super) fn out_of_order(&self, state: RadioState) {
        let wakers = self.port.for_node(|shared| {
            shared.end_tx(TxResult::Failed);
            shared.accepts_tx = false;
            shared.publish(state);
            shared.gate.set_free(true)
        });
        wakers.wake();
    }

    pub(super) fn ask_for_reboot(&self) {
        self.port
            .for_node(|shared| shared.reboot = Reboot::Wanted { unseen: true });
    }

    pub(super) fn reboot_refused(&self) -> bool {
        self.port.with(|shared| shared.reboot == Reboot::Refused)
    }

    pub(super) fn forget_reboot(&self) {
        self.port.with(|shared| shared.reboot = Reboot::NotWanted);
    }
}
