//! The task that owns the radio.
//!
//! [`RadioTask::run`] receives, sends, watches over the radio and repairs it. The node talks to
//! it through a [`RadioLink`], and the flash through a [`FlashPermission`]. All three share one
//! [`RadioPort`].
//!
//! Only [`Radio::wait`] is ever dropped before it has finished. Every other call runs to its
//! end, and between two calls the task looks again at what has changed. A received frame is
//! always read before something that would destroy it.
//!
//! # Repairs
//!
//! | | When | What |
//! |---|---|---|
//! | 1 | A transmission does not start or end, or the radio is not receiving | Apply the settings again |
//! | 2 | That did not help, was done three times in ten minutes already, or the radio has lost its settings or does not answer | Reset |
//! | 3 | That did not help | Reset again. The driver cuts the power as well, if it can. |
//! | 4 | Still no better | Ask the node for a reboot |
//! | 5 | There will be no reboot | [`RadioState::Failed`]. Reset and check every ten minutes. |
//!
//! Hearing nothing is not a fault.

mod permit;
mod port;

use core::future::pending;

use amigo_radio::{
    Access, Applied, Clock, Dbm, Duration, Frame, Health, Instant, MAX_FRAME, Radio, RadioConfig,
    RadioEvent, RadioState, TxStart, Verdict,
};
use embassy_futures::poll_once;
use embassy_futures::select::{Either3, select3};
use embassy_sync::blocking_mutex::raw::RawMutex;

pub use permit::{FlashPermission, Permit};
pub use port::{
    Counters, FRAME_QUEUE, Heard, Missed, Outstanding, RadioLink, RadioPort, Report, RunnerSide,
    TxResult,
};

/// The task reports that it runs at least this often.
pub const HEARTBEAT: Duration = Duration::from_secs(1);
/// How often to look at the radio while receiving. Drivers measure the noise floor then.
pub const NOISE_EVERY: Duration = Duration::from_millis(250);
pub const CHECK_EVERY: Duration = Duration::from_secs(60);
/// How long an arriving packet can hold up a change of the flash.
pub const ARRIVING_LIMIT: Duration = Duration::from_secs(2);
/// For so long, waiting users of the flash go ahead of a transmission. Then it is next.
pub const TX_YIELDS_FOR: Duration = Duration::from_millis(300);
/// If a permit is still out after this time, a transmission ends as [`TxResult::Busy`].
pub const TX_WAIT_LIMIT: Duration = Duration::from_millis(750);
/// After this time a permit no longer holds off the radio. An erase takes well under a second.
pub const PERMIT_LIMIT: Duration = Duration::from_secs(5);
/// How long to wait for a reboot before giving the radio up.
pub const REBOOT_LIMIT: Duration = Duration::from_secs(30);
/// How often to try a radio that has failed.
pub const RETRY_EVERY: Duration = Duration::from_secs(600);
/// So many repairs by [`Radio::configure`] in [`RESTART_WINDOW`], and the next is a reset.
pub const MAX_RESTARTS: usize = 3;
pub const RESTART_WINDOW: Duration = Duration::from_secs(600);

/// How often to ask whether a packet is still arriving.
const ARRIVING_EVERY: Duration = Duration::from_millis(20);
/// After so many wake-ups in a row with nothing to do or with an error, the radio's signal is
/// only looked at from time to time. Otherwise a stuck line would take all the processor.
const MAX_FALSE_ALARMS: u32 = 16;
const FALSE_ALARM_PAUSE: Duration = Duration::from_millis(10);

/// The longest that a transmission with this time on air may take: 1.5 times that, and 50 ms.
#[must_use]
pub fn tx_limit(airtime: Duration) -> Duration {
    airtime + Duration::from_micros(airtime.as_micros() / 2) + Duration::from_millis(50)
}

/// A clock that can also wait.
#[allow(
    async_fn_in_trait,
    reason = "used with a known type, so callers can see whether its futures are Send"
)]
pub trait Time: Clock {
    /// Returns when the clock has reached `at`. May be dropped at any time.
    async fn wait_until(&self, at: Instant);
}

/// The clock of `embassy-time`.
#[cfg(feature = "esp32s3")]
#[derive(Clone, Copy, Debug, Default)]
pub struct EmbassyTime;

#[cfg(feature = "esp32s3")]
impl Clock for EmbassyTime {
    fn now(&self) -> Instant {
        Instant::from_micros(embassy_time::Instant::now().as_micros())
    }
}

#[cfg(feature = "esp32s3")]
impl Time for EmbassyTime {
    async fn wait_until(&self, at: Instant) {
        embassy_time::Timer::at(embassy_time::Instant::from_micros(at.as_micros())).await;
    }
}

#[derive(Clone, Copy)]
enum Mode {
    /// No settings yet.
    Starting,
    Ready,
    /// All repairs have failed. The node decides about a reboot.
    AwaitingReboot {
        until: Instant,
    },
    Failed {
        retry_at: Instant,
    },
}

struct Sending {
    deadline: Instant,
    forced: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Repair {
    Restart,
    Reset,
}

/// What to do after a step.
#[derive(Clone, Copy)]
enum Next {
    /// There may be more to do.
    Again,
    /// Wait for the radio, a call from outside, or this moment.
    Wait(Instant),
}

/// Owns the radio.
pub struct RadioTask<'a, M: RawMutex, T, R, C> {
    radio: R,
    time: C,
    port: RunnerSide<'a, M, T>,
    calibrated: bool,

    mode: Mode,
    config: Option<RadioConfig>,
    /// `None` while the radio has never accepted `config`.
    applied: Option<Applied>,
    sending: Option<Sending>,
    frame: Frame,
    tx_bytes: [u8; MAX_FRAME],

    /// The last step was started by the radio's signal.
    woken_by_radio: bool,
    false_alarms: u32,

    check_at: Instant,
    /// The last transmission or calibration, which `recalibrate_every` counts from.
    calibration_from: Instant,
    restarts: [Option<Instant>; MAX_RESTARTS],

    tx_waits_since: Option<Instant>,
    arriving_since: Option<Instant>,
    permit_out_since: Option<Instant>,
}

impl<'a, M: RawMutex, T: Copy, R: Radio, C: Time> RadioTask<'a, M, T, R, C> {
    /// `calibrated` says whether this board's power and signal strength have been measured. It
    /// is only passed on, in [`RadioState::Ready`].
    pub fn new(radio: R, time: C, port: RunnerSide<'a, M, T>, calibrated: bool) -> Self {
        let now = time.now();
        Self {
            radio,
            time,
            port,
            calibrated,
            mode: Mode::Starting,
            config: None,
            applied: None,
            sending: None,
            frame: Frame::new(),
            tx_bytes: [0; MAX_FRAME],
            woken_by_radio: false,
            false_alarms: 0,
            check_at: now,
            calibration_from: now,
            restarts: [None; MAX_RESTARTS],
            tx_waits_since: None,
            arriving_since: None,
            permit_out_since: None,
        }
    }

    /// Runs for ever. Dropping it can cut off a call to the radio.
    pub async fn run(&mut self) -> ! {
        loop {
            self.port.beat();
            let next = match self.mode {
                Mode::Starting => self.start().await,
                Mode::Ready => self.step().await,
                Mode::AwaitingReboot { until } => self.await_reboot(until),
                Mode::Failed { retry_at } => self.retry(retry_at).await,
            };
            self.woken_by_radio = false;
            if let Next::Wait(until) = next {
                self.wait(until).await;
            }
        }
    }

    async fn wait(&mut self, until: Instant) {
        let now = self.time.now();
        let mut until = until.min(now + HEARTBEAT);
        let paused = self.false_alarms >= MAX_FALSE_ALARMS;
        let listens = matches!(self.mode, Mode::Ready) && !paused;
        if paused {
            until = until.min(now + FALSE_ALARM_PAUSE);
        }
        let radio = async {
            if listens {
                self.radio.wait().await;
            } else {
                pending::<()>().await;
            }
        };
        let first = select3(self.port.called(), self.time.wait_until(until), radio).await;
        self.woken_by_radio = matches!(first, Either3::Third(()));
    }

    /// Before the first settings.
    async fn start(&mut self) -> Next {
        let now = self.time.now();
        let waiting = self.port.waiting();
        if !waiting.config {
            // The radio does nothing, so the flash need not wait for it.
            self.port.set_free(true);
            if waiting.tx.is_some() {
                self.end_tx(TxResult::Failed);
            }
            return Next::Wait(now + HEARTBEAT);
        }
        self.port.set_free(false);
        if waiting.tx.is_some() {
            self.tx_waits_since.get_or_insert(now);
        }
        if let Some(next) = self.wait_for_permit(now) {
            return next;
        }
        self.take_config().await;
        Next::Again
    }

    /// One step with a working radio: at most one thing besides reading.
    async fn step(&mut self) -> Next {
        if self.read().await {
            return Next::Again;
        }

        let now = self.time.now();
        if let Some(sending) = &self.sending {
            if now < sending.deadline {
                return Next::Wait(sending.deadline);
            }
            self.port.count(|counters| &mut counters.timed_out);
            self.repair(Repair::Restart).await;
            return Next::Again;
        }

        let waiting = self.port.waiting();
        if waiting.tx.is_some() {
            self.tx_waits_since.get_or_insert(now);
        }
        if !waiting.flash {
            self.arriving_since = None;
        }
        if let Some(next) = self.wait_for_permit(now) {
            return next;
        }
        if waiting.config {
            self.take_config().await;
            return Next::Again;
        }
        let tx_is_next = self
            .tx_waits_since
            .is_some_and(|since| now.since(since) >= TX_YIELDS_FOR);
        if waiting.flash && !tx_is_next {
            return self.offer_flash(waiting.tx).await;
        }
        if waiting.tx.is_some() {
            self.transmit().await;
            return Next::Again;
        }

        let calibrate_at = self.calibrate_at();
        if calibrate_at.is_some_and(|at| at <= now) {
            self.calibration_from = now;
            if self.radio.recalibrate().await.is_err() {
                self.radio_error().await;
            }
            return Next::Again;
        }
        if self.check_at <= now {
            self.check().await;
            return Next::Again;
        }
        let until = self.check_at.min(now + NOISE_EVERY);
        Next::Wait(calibrate_at.map_or(until, |at| at.min(until)))
    }

    /// Asks the radio what has happened. True if there may be more.
    async fn read(&mut self) -> bool {
        match self.radio.service(&mut self.frame).await {
            Ok(RadioEvent::Idle) => {
                let more = self.has_signal();
                if !more && !self.woken_by_radio {
                    self.false_alarms = 0;
                    return false;
                }
                self.false_alarms = self.false_alarms.saturating_add(1);
                return more && self.false_alarms < MAX_FALSE_ALARMS;
            }
            Ok(RadioEvent::Received { airtime }) => self.port.heard(&self.frame, airtime),
            Ok(RadioEvent::Damaged { airtime }) => self.port.damaged(airtime),
            Ok(RadioEvent::TxDone) => {
                if let Some(sending) = self.sending.take() {
                    let now = self.time.now();
                    self.calibration_from = now;
                    if sending.forced {
                        self.check_at = now;
                    }
                    self.end_tx(TxResult::Sent);
                }
            }
            // The driver has noticed before we did that it takes too long.
            Ok(RadioEvent::TxFailed) => {
                if self.sending.is_some() {
                    self.repair(Repair::Restart).await;
                }
            }
            Err(_) => {
                self.false_alarms = self.false_alarms.saturating_add(1);
                // The driver has given the frame up, and `check` may already be content.
                if self.sending.take().is_some() {
                    self.end_tx(TxResult::Failed);
                }
                self.radio_error().await;
                return !matches!(self.mode, Mode::Ready) || self.false_alarms < MAX_FALSE_ALARMS;
            }
        }
        self.false_alarms = 0;
        true
    }

    /// Whether the radio has something to read, as far as that shows without asking it.
    fn has_signal(&mut self) -> bool {
        poll_once(self.radio.wait()).is_ready()
    }

    /// Something to wait for, if a permit is out. Transmissions and settings must wait too.
    fn wait_for_permit(&mut self, now: Instant) -> Option<Next> {
        if !self.port.waiting().permit_out {
            self.permit_out_since = None;
            return None;
        }
        let overdue_at = *self.permit_out_since.get_or_insert(now) + PERMIT_LIMIT;
        if overdue_at <= now {
            self.port.revoke_permits();
            self.permit_out_since = None;
            return Some(Next::Again);
        }
        let mut until = overdue_at.min(now + NOISE_EVERY);
        if let Some(since) = self.tx_waits_since {
            let late_at = since + TX_WAIT_LIMIT;
            if late_at <= now {
                self.end_tx(TxResult::Busy);
            } else {
                until = until.min(late_at);
            }
        }
        Some(Next::Wait(until))
    }

    /// Lets the next user of the flash go ahead, unless a packet is arriving.
    async fn offer_flash(&mut self, tx: Option<Access>) -> Next {
        // A forced transmission would destroy the packet anyway.
        if tx != Some(Access::Force) {
            match self.radio.arriving().await {
                Ok(false) => {}
                Ok(true) => {
                    if tx.is_some() {
                        self.end_tx(TxResult::Busy);
                    }
                    let now = self.time.now();
                    let limit = *self.arriving_since.get_or_insert(now) + ARRIVING_LIMIT;
                    if now < limit {
                        return Next::Wait(limit.min(now + ARRIVING_EVERY));
                    }
                }
                Err(_) => {
                    self.radio_error().await;
                    // If it needed a repair, everybody has been let in already.
                    if !matches!(self.mode, Mode::Ready) || !self.port.waiting().flash {
                        return Next::Again;
                    }
                }
            }
        }
        // The packet may have ended just now.
        if self.false_alarms < MAX_FALSE_ALARMS && self.has_signal() {
            return Next::Again;
        }
        self.arriving_since = None;
        self.permit_out_since = Some(self.time.now());
        self.port.grant();
        Next::Again
    }

    async fn transmit(&mut self) {
        let Some((len, access)) = self.port.take_tx(&mut self.tx_bytes) else {
            return;
        };
        self.tx_waits_since = None;
        let forced = access == Access::Force;
        if forced {
            self.port.count(|counters| &mut counters.forced);
        }
        let bytes = self.tx_bytes.get(..len).unwrap_or_default();
        match self.radio.transmit(bytes, access).await {
            Ok(TxStart::Started { airtime }) => {
                self.sending = Some(Sending {
                    deadline: self.time.now() + tx_limit(airtime),
                    forced,
                });
            }
            Ok(TxStart::Busy) => self.end_tx(TxResult::Busy),
            // Not only a check: a radio that receives but never sends would pass it each time.
            Err(_) => {
                self.port.count(|counters| &mut counters.faults);
                self.repair(Repair::Restart).await;
            }
        }
    }

    fn end_tx(&mut self, result: TxResult) {
        self.tx_waits_since = None;
        self.port.end_tx(result);
    }

    fn calibrate_at(&self) -> Option<Instant> {
        let every = self.config?.recalibrate_every?;
        (every > Duration::ZERO).then(|| self.calibration_from + every)
    }

    /// Takes new settings, if there are any that a radio can use.
    fn accept_config(&mut self) -> bool {
        let Some(config) = self.port.take_config() else {
            return false;
        };
        if !config.lora.is_valid() {
            self.port.count(|counters| &mut counters.refused_configs);
            return false;
        }
        self.config = Some(config);
        self.set_applied(None);
        true
    }

    fn set_applied(&mut self, applied: Option<Applied>) {
        self.applied = applied;
        self.port.applied(applied);
    }

    async fn take_config(&mut self) {
        if !self.accept_config() {
            return;
        }
        if self.configure().await {
            self.check().await;
        } else {
            self.repair(Repair::Reset).await;
        }
    }

    async fn configure(&mut self) -> bool {
        let Some(config) = self.config else {
            return false;
        };
        let applied = self.radio.configure(&config).await.ok();
        self.calibration_from = self.time.now();
        match applied {
            Some(_) => self.set_applied(applied),
            None => self.port.count(|counters| &mut counters.faults),
        }
        applied.is_some()
    }

    /// A call has failed. The check decides what is wrong, if anything.
    async fn radio_error(&mut self) {
        self.port.count(|counters| &mut counters.faults);
        self.check().await;
    }

    /// Checks the radio, and repairs it if necessary.
    async fn check(&mut self) {
        let health = self.health().await;
        match health.verdict {
            Verdict::Ok => self.ready(health.noise_floor),
            Verdict::NotReceiving => self.repair(Repair::Restart).await,
            Verdict::ConfigLost | Verdict::NoAnswer => self.repair(Repair::Reset).await,
        }
    }

    async fn health(&mut self) -> Health {
        let health = self.radio.check().await.unwrap_or(Health {
            verdict: Verdict::NoAnswer,
            noise_floor: None,
            device_errors: 0,
        });
        self.port.checked(health);
        self.check_at = self.time.now() + CHECK_EVERY;
        health
    }

    fn ready(&mut self, noise_floor: Option<Dbm>) {
        let Some(applied) = self.applied else {
            return;
        };
        self.mode = Mode::Ready;
        self.port.ready(RadioState::Ready {
            power: applied.power,
            chip_power: applied.chip_power,
            noise_floor,
            calibrated: self.calibrated,
        });
    }

    /// Goes through the repairs from this one on. A frame that was being sent has failed, which
    /// is reported before the radio is touched.
    async fn repair(&mut self, first: Repair) {
        self.sending = None;
        self.tx_waits_since = None;
        self.arriving_since = None;
        self.permit_out_since = None;
        self.port.out_of_order(RadioState::Recovering);

        if first == Repair::Restart && self.may_restart() {
            self.port.count(|counters| &mut counters.restarts);
            self.accept_config();
            if self.configure().await && self.confirm().await {
                return;
            }
        }
        for _ in 0..2 {
            self.port.beat();
            if self.reset().await {
                return;
            }
        }
        self.port.ask_for_reboot();
        self.mode = Mode::AwaitingReboot {
            until: self.time.now() + REBOOT_LIMIT,
        };
    }

    /// Whether receiving has not been restarted too often. Counts this time.
    fn may_restart(&mut self) -> bool {
        let now = self.time.now();
        for restart in &mut self.restarts {
            if restart.is_none_or(|at| now.since(at) >= RESTART_WINDOW) {
                *restart = Some(now);
                return true;
            }
        }
        false
    }

    /// Resets the radio. True if it works again.
    async fn reset(&mut self) -> bool {
        self.port.count(|counters| &mut counters.resets);
        self.accept_config();
        if self.radio.reset().await.is_err() {
            self.port.count(|counters| &mut counters.faults);
            return false;
        }
        self.calibration_from = self.time.now();
        // A reset brings back the last settings that the driver knows, and those may not be ours.
        if self.applied.is_none() && !self.configure().await {
            return false;
        }
        let works = self.confirm().await;
        if works {
            self.restarts = [None; MAX_RESTARTS];
        }
        works
    }

    /// The check after a repair.
    async fn confirm(&mut self) -> bool {
        let health = self.health().await;
        let works = health.verdict == Verdict::Ok;
        if works {
            self.ready(health.noise_floor);
        }
        works
    }

    fn await_reboot(&mut self, until: Instant) -> Next {
        let now = self.time.now();
        if now < until && !self.port.reboot_refused() {
            return Next::Wait(until);
        }
        self.port.forget_reboot();
        self.port.out_of_order(RadioState::Failed);
        let retry_at = now + RETRY_EVERY;
        self.mode = Mode::Failed { retry_at };
        Next::Wait(retry_at)
    }

    async fn retry(&mut self, retry_at: Instant) -> Next {
        if self.time.now() < retry_at {
            return Next::Wait(retry_at);
        }
        if self.reset().await {
            return Next::Again;
        }
        let retry_at = self.time.now() + RETRY_EVERY;
        self.mode = Mode::Failed { retry_at };
        Next::Wait(retry_at)
    }
}
