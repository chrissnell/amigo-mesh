//! How much a node may send: MeshCore's budget, and a legal limit by the hour.
//!
//! How long one frame is on air is in [`amigo_radio::airtime`].

use amigo_radio::airtime::time_on_air;
use amigo_radio::{Duration, Hertz, Instant, LoraParams, MAX_FRAME};

use crate::settings::LegalLimit;
use crate::types::AirtimeSnapshot;

/// Cuts off the fraction, as a cast does in C. A number out of range becomes the nearest.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a cast from a float saturates, and the fraction is meant to go"
)]
pub(crate) const fn whole(number: f64) -> u32 {
    number as u32
}

// ---- MeshCore's budget ----

/// The time on air that MeshCore lets a node use. It refills over an hour, in milliseconds
/// (`Dispatcher.cpp:25-53,86-106,275-288`).
///
/// `factor` is [`Settings::airtime_factor`](crate::Settings::airtime_factor): silence after
/// sending, as a multiple of the time on air.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    left: u32,
    updated: u64,
}

impl Budget {
    const WINDOW: f32 = 3_600_000.0;
    /// With less than this left, the node waits after it has sent.
    const RESERVE: u32 = 100;

    /// The share of the time that a node may send.
    fn duty(factor: f32) -> f32 {
        1.0 / (1.0 + factor.max(0.0))
    }

    fn most(factor: f32) -> u32 {
        whole((Self::WINDOW * Self::duty(factor)).into())
    }

    /// The full budget, which a node has when it starts.
    pub fn full(factor: f32, now: Instant) -> Self {
        Self {
            left: Self::most(factor),
            updated: millis(now),
        }
    }

    /// Goes on after sleep. `left` and `age` are from before, and `slept` is the time since.
    pub fn resume(
        factor: f32,
        left: Duration,
        age: Duration,
        slept: Duration,
        now: Instant,
    ) -> Self {
        let refill = Self::refill_in((age + slept).as_millis(), factor);
        let left = u32::try_from(left.as_millis()).unwrap_or(u32::MAX);
        Self {
            left: left.saturating_add(refill).min(Self::most(factor)),
            updated: millis(now),
        }
    }

    pub const fn left(&self) -> Duration {
        Duration::from_millis(self.left as u64)
    }

    /// The time since the last refill. It counts towards the next one.
    pub const fn age(&self, now: Instant) -> Duration {
        Duration::from_millis(millis(now).saturating_sub(self.updated))
    }

    /// Adds what has come in since the last time.
    ///
    /// Time that is too short for a whole millisecond is kept for later, so nothing is lost by
    /// asking often.
    pub fn refill(&mut self, factor: f32, now: Instant) {
        let refill = Self::refill_in(self.age(now).as_millis(), factor);
        if refill > 0 {
            self.left = self.left.saturating_add(refill).min(Self::most(factor));
            self.updated = millis(now);
        }
    }

    fn refill_in(elapsed: u64, factor: f32) -> u32 {
        whole((elapsed as f32 * Self::duty(factor)).into())
    }

    /// The time to wait before the next frame, whatever its length. Zero means to send now.
    ///
    /// MeshCore asks for half the time of the longest frame. With slow settings and a high
    /// factor, even the full budget is less than that, and it never sends again. So here the
    /// full budget is always enough.
    pub fn wait(&mut self, factor: f32, lora: &LoraParams, now: Instant) -> Duration {
        self.refill(factor, now);
        let half = time_on_air(lora, MAX_FRAME).as_millis() / 2;
        let half = u32::try_from(half).unwrap_or(u32::MAX);
        self.time_until(half.min(Self::most(factor)), factor)
    }

    /// Takes off the measured time of a frame that was sent. Returns the time to wait before the
    /// next one. A transmission that failed costs nothing.
    pub fn spend(&mut self, factor: f32, airtime: Duration, now: Instant) -> Duration {
        self.refill(factor, now);
        let spent = u32::try_from(airtime.as_millis()).unwrap_or(u32::MAX);
        self.left = self.left.saturating_sub(spent);
        self.time_until(Self::RESERVE, factor)
    }

    fn time_until(&self, needed: u32, factor: f32) -> Duration {
        let missing = needed.saturating_sub(self.left);
        Duration::from_millis(whole((missing as f32 / Self::duty(factor)).into()).into())
    }
}

const fn millis(now: Instant) -> u64 {
    now.as_micros() / 1000
}

// ---- The legal limit ----

struct Band {
    from: Hertz,
    to: Hertz,
    /// The share of an hour that one node may send, in thousandths.
    per_mille: u16,
}

const fn band(from_khz: u32, to_khz: u32, per_mille: u16) -> Band {
    Band {
        from: Hertz(from_khz * 1000),
        to: Hertz(to_khz * 1000),
        per_mille,
    }
}

/// CEPT Recommendation ERC/REC 70-03, "Relating to the use of Short Range Devices", edition of
/// October 2026 (amended 9 October 2026), <https://docdb.cept.org/document/845>. All rows are
/// from Annex 1, non-specific devices, whose pages are marked October 2025. The share counts over
/// any hour (Appendix 4).
///
/// - Most rows allow "listen before talk with adaptive frequency agility" instead. A node stays
///   on one frequency, so that is not open to it.
/// - Some bands have no limit at very low power at the antenna. The gain of the antenna is not
///   known here, so that is not used.
const BANDS: [Band; 10] = [
    // October 2026 edition, g1: 10 %.
    band(433_050, 434_790, 100),
    // October 2026 edition, h0: 0.1 %.
    band(862_000, 863_000, 1),
    // October 2026 edition, h1.2: 0.1 %. Also for what lies across the borders of the next rows.
    // It leaves out the bands for alarms in Annex 7, where nobody else may send. They are not
    // left out here, because no limit at all would be worse.
    band(863_000, 870_000, 1),
    // October 2026 edition, h1.3: 0.1 %.
    band(863_000, 865_000, 1),
    // October 2026 edition, h1.4: 1 %.
    band(865_000, 868_000, 10),
    // October 2026 edition, h1.5: 1 %.
    band(868_000, 868_600, 10),
    // October 2026 edition, h1.6: 0.1 %.
    band(868_700, 869_200, 1),
    // October 2026 edition, h1.7: 10 %.
    band(869_400, 869_650, 100),
    // October 2026 edition, h1.9: 1 %. No limit up to 5 mW (h1.8).
    band(869_700, 870_000, 10),
    // October 2026 edition, h2: 1 %. Countries that protect railway radio allow 0.01 % above 873.
    band(870_000, 874_400, 10),
];

/// The limit in force, in thousandths of an hour. `None` if there is none, or none is known.
///
/// A frequency does not tell the country. Above 902 MHz, [`LegalLimit::Auto`] gives `None`: the
/// Americas and others have no such limit there, but Europe allows only 1 % in 915 to 919.4 MHz
/// (the same Annex, h3).
pub fn legal_limit(setting: LegalLimit, frequency: Hertz, bandwidth: Hertz) -> Option<u16> {
    match setting {
        LegalLimit::Off => None,
        LegalLimit::PerMille(share) => Some(share),
        LegalLimit::Auto => known_limit(frequency, bandwidth),
    }
}

/// A band counts only if the whole signal lies in it. Of several, the most generous counts. A
/// signal that is partly outside gets the strictest limit of all bands that it touches.
fn known_limit(Hertz(frequency): Hertz, Hertz(bandwidth): Hertz) -> Option<u16> {
    let half = bandwidth.div_ceil(2);
    let (low, high) = (
        frequency.saturating_sub(half),
        frequency.saturating_add(half),
    );
    let inside = |band: &&Band| band.from.0 <= low && high <= band.to.0;
    let touches = |band: &&Band| band.from.0 < high && low < band.to.0;
    let share = |band: &Band| band.per_mille;
    let most = BANDS.iter().filter(inside).map(share).max();
    most.or_else(|| BANDS.iter().filter(touches).map(share).min())
}

/// An answer of [`HourLog::check`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permit {
    Now,
    /// Not before this time.
    At(Instant),
    /// The frame alone takes longer than is allowed in an hour.
    Never,
}

/// What was sent in the last hour, for the legal limit.
///
/// It counts by the minute, so it looks back for 60 to 61 minutes and never for less.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HourLog {
    log: AirtimeSnapshot,
    /// The age of the current minute at `updated`. It can have begun before the clock did.
    age: Duration,
    updated: Instant,
}

const MINUTE: Duration = Duration::from_secs(60);
/// Time in a bin is counted in units of this many microseconds.
const UNIT: u64 = 4_000;
/// Units in a thousandth of an hour.
const UNITS_PER_MILLE: u32 = 900;

impl HourLog {
    /// For a node that has sent nothing.
    pub const fn new(now: Instant) -> Self {
        Self {
            log: AirtimeSnapshot {
                bins: [0; AirtimeSnapshot::BINS],
                position: 0,
            },
            age: Duration::ZERO,
            updated: now,
        }
    }

    /// Goes on after sleep or a restart. `since` is the time since the snapshot was taken, or
    /// `None` if that is unknown. Then nothing in it is forgotten early.
    ///
    /// The snapshot does not say how old its current minute was. Keep
    /// [`minute_age`](Self::minute_age) with it, and add that to `since`. Otherwise up to a
    /// minute is lost each time, and a node that sleeps every few seconds forgets nothing and
    /// falls silent.
    pub fn resume(snapshot: &AirtimeSnapshot, since: Option<Duration>, now: Instant) -> Self {
        let mut log = Self {
            log: *snapshot,
            age: since.unwrap_or_default(),
            updated: now,
        };
        log.advance(now);
        log
    }

    pub fn snapshot(&mut self, now: Instant) -> AirtimeSnapshot {
        self.advance(now);
        self.log
    }

    /// The age of the current minute, less than 60 seconds.
    pub fn minute_age(&mut self, now: Instant) -> Duration {
        self.advance(now);
        self.age
    }

    /// Counts a transmission when it has ended, also if it failed: part of it may have been on
    /// air.
    pub fn record(&mut self, airtime: Duration, now: Instant) {
        self.advance(now);
        let units = u16::try_from(units(airtime)).unwrap_or(u16::MAX);
        if let Some(bin) = self.log.bins.get_mut(usize::from(self.log.position)) {
            *bin = bin.saturating_add(units);
        }
    }

    /// Whether a frame can start now, with a limit from [`legal_limit`]. Every transmission
    /// before must have been [recorded](Self::record).
    pub fn check(&mut self, per_mille: u16, airtime: Duration, now: Instant) -> Permit {
        self.advance(now);
        let allowed = u32::from(per_mille) * UNITS_PER_MILLE;
        let Some(rest) = allowed.checked_sub(units(airtime)) else {
            return Permit::Never;
        };
        let mut used: u32 = self.log.bins.iter().copied().map(u32::from).sum();
        if used <= rest {
            return Permit::Now;
        }
        let mut wait = Duration::ZERO;
        let (newer, older) = self.log.bins.split_at(self.next());
        for bin in older.iter().chain(newer) {
            wait += MINUTE;
            used = used.saturating_sub((*bin).into());
            if used <= rest {
                break;
            }
        }
        Permit::At(self.updated + (wait - self.age))
    }

    fn advance(&mut self, now: Instant) {
        let age = (self.age + now.since(self.updated)).as_micros();
        self.age = Duration::from_micros(age % MINUTE.as_micros());
        self.updated = self.updated.max(now);
        let minutes = age / MINUTE.as_micros();
        for _ in 0..minutes.min(AirtimeSnapshot::BINS as u64) {
            let next = self.next();
            if let Some(bin) = self.log.bins.get_mut(next) {
                *bin = 0;
            }
            self.log.position = u16::try_from(next).unwrap_or(0);
        }
    }

    /// The bin of the next minute, which is now the oldest. In range for any snapshot.
    fn next(&self) -> usize {
        (usize::from(self.log.position) + 1) % AirtimeSnapshot::BINS
    }
}

/// Rounded up, so that many short frames are not counted as nothing.
fn units(airtime: Duration) -> u32 {
    u32::try_from(airtime.as_micros().div_ceil(UNIT)).unwrap_or(u32::MAX)
}
