//! Units. All arithmetic saturates, so none of it can overflow or panic.

use core::ops::{Add, AddAssign, Mul, Neg, Sub};

/// A power level in quarters of a dBm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Dbm(pub i16);

impl Dbm {
    /// From a whole number of dBm.
    #[must_use]
    pub const fn from_whole(dbm: i16) -> Self {
        Self(dbm.saturating_mul(4))
    }
}

/// A ratio in quarters of a dB: a gain, a loss, or a signal-to-noise ratio.
///
/// Packets carry the signal-to-noise ratio in the same quarters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Db(pub i16);

impl Db {
    /// From a whole number of dB.
    #[must_use]
    pub const fn from_whole(db: i16) -> Self {
        Self(db.saturating_mul(4))
    }
}

impl Add<Db> for Dbm {
    type Output = Self;
    fn add(self, gain: Db) -> Self {
        Self(self.0.saturating_add(gain.0))
    }
}

impl Sub<Db> for Dbm {
    type Output = Self;
    fn sub(self, loss: Db) -> Self {
        Self(self.0.saturating_sub(loss.0))
    }
}

impl Sub for Dbm {
    type Output = Db;
    fn sub(self, other: Self) -> Db {
        Db(self.0.saturating_sub(other.0))
    }
}

impl Add for Db {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }
}

impl Sub for Db {
    type Output = Self;
    fn sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }
}

impl Neg for Db {
    type Output = Self;
    fn neg(self) -> Self {
        Self(self.0.saturating_neg())
    }
}

/// A frequency or bandwidth.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Hertz(pub u32);

/// A length of time, in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Duration(u64);

impl Duration {
    /// No time at all.
    pub const ZERO: Self = Self(0);

    /// From microseconds.
    #[must_use]
    pub const fn from_micros(us: u64) -> Self {
        Self(us)
    }

    /// From milliseconds.
    #[must_use]
    pub const fn from_millis(ms: u64) -> Self {
        Self(ms.saturating_mul(1_000))
    }

    /// From seconds.
    #[must_use]
    pub const fn from_secs(s: u64) -> Self {
        Self(s.saturating_mul(1_000_000))
    }

    /// In microseconds.
    #[must_use]
    pub const fn as_micros(self) -> u64 {
        self.0
    }

    /// In whole milliseconds, rounded down.
    #[must_use]
    pub const fn as_millis(self) -> u64 {
        self.0 / 1_000
    }

    /// In whole seconds, rounded down.
    #[must_use]
    pub const fn as_secs(self) -> u64 {
        self.0 / 1_000_000
    }
}

impl Add for Duration {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }
}

impl AddAssign for Duration {
    fn add_assign(&mut self, other: Self) {
        *self = *self + other;
    }
}

impl Sub for Duration {
    type Output = Self;
    fn sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }
}

impl Mul<u32> for Duration {
    type Output = Self;
    fn mul(self, factor: u32) -> Self {
        Self(self.0.saturating_mul(factor.into()))
    }
}

/// A moment, in microseconds since the clock started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Instant(u64);

impl Instant {
    /// From microseconds since the clock started.
    #[must_use]
    pub const fn from_micros(us: u64) -> Self {
        Self(us)
    }

    /// Microseconds since the clock started.
    #[must_use]
    pub const fn as_micros(self) -> u64 {
        self.0
    }

    /// The time since `earlier`, or zero if `earlier` is in fact later.
    #[must_use]
    pub const fn since(self, earlier: Self) -> Duration {
        Duration(self.0.saturating_sub(earlier.0))
    }
}

impl Add<Duration> for Instant {
    type Output = Self;
    fn add(self, time: Duration) -> Self {
        Self(self.0.saturating_add(time.0))
    }
}

impl AddAssign<Duration> for Instant {
    fn add_assign(&mut self, time: Duration) {
        *self = *self + time;
    }
}

impl Sub<Duration> for Instant {
    type Output = Self;
    fn sub(self, time: Duration) -> Self {
        Self(self.0.saturating_sub(time.0))
    }
}

/// A clock that never goes back.
pub trait Clock {
    /// The current moment.
    fn now(&self) -> Instant;
}

impl<C: Clock + ?Sized> Clock for &C {
    fn now(&self) -> Instant {
        C::now(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_saturate() {
        assert_eq!(Dbm(i16::MAX) + Db(1), Dbm(i16::MAX));
        assert_eq!(Dbm(i16::MIN) - Db(1), Dbm(i16::MIN));
        assert_eq!(Dbm(i16::MAX) - Dbm(-1), Db(i16::MAX));
        assert_eq!(Db(i16::MIN) + Db(-1), Db(i16::MIN));
        assert_eq!(Db(i16::MIN) - Db(1), Db(i16::MIN));
        assert_eq!(-Db(i16::MIN), Db(i16::MAX));
        assert_eq!(Dbm::from_whole(i16::MIN), Dbm(i16::MIN));
        assert_eq!(Db::from_whole(i16::MAX), Db(i16::MAX));

        let longest = Duration::from_micros(u64::MAX);
        assert_eq!(longest + Duration::from_micros(1), longest);
        assert_eq!(Duration::ZERO - longest, Duration::ZERO);
        assert_eq!(longest * 2, longest);
        assert_eq!(Duration::from_millis(u64::MAX), longest);
        assert_eq!(Duration::from_secs(u64::MAX), longest);

        let (first, last) = (Instant::from_micros(0), Instant::from_micros(u64::MAX));
        assert_eq!(first.since(last), Duration::ZERO);
        assert_eq!(last.since(first), longest);
        assert_eq!(last + Duration::from_micros(1), last);
        assert_eq!(first - Duration::from_micros(1), first);
    }

    #[test]
    fn quarter_db_exact() {
        // Every value that fits the signed byte in a packet.
        for quarters in i8::MIN..=i8::MAX {
            let snr = Db(quarters.into());
            assert_eq!(f32::from(snr.0) / 4.0 * 4.0, f32::from(quarters));
            assert_eq!(i8::try_from(snr.0), Ok(quarters));
            assert_eq!((Dbm::from_whole(-100) + snr) - Dbm::from_whole(-100), snr);
        }
        assert_eq!(Db::from_whole(-20), Db(-80));
        assert_eq!(Dbm::from_whole(22), Dbm(88));
    }

    #[test]
    fn durations_round_down() {
        let time = Duration::from_micros(1_999_999);
        assert_eq!((time.as_millis(), time.as_secs()), (1_999, 1));
    }
}
