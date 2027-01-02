//! Restarts a node whose radio task or mesh task has stopped.
//!
//! Both report at least once a second. Only the mesh task feeds the chip's watchdog, and only
//! when both have reported since the last time. So an application that takes long, or hangs, does
//! not restart the node, unless it asks for that with an [`AppBeat`].

use core::sync::atomic::{AtomicU32, Ordering};

use amigo_radio::{Duration, Instant};

use crate::crash::Late;

/// Longer than any repair of the radio, change of the flash or calculation with keys.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// A part that has not reported for so long is named if the watchdog restarts the chip.
pub const LATE_AFTER: Duration = Duration::from_secs(10);

/// For printing why a program has failed.
pub const PANIC_TIMEOUT: Duration = Duration::from_secs(3);

/// Parts of the application that report too.
#[derive(Debug, Default)]
pub struct Beats {
    /// One bit for each that must report.
    expected: AtomicU32,
    seen: AtomicU32,
}

impl Beats {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            expected: AtomicU32::new(0),
            seen: AtomicU32::new(0),
        }
    }

    /// From now on the node restarts if this does not report. `None` if there are 32 already.
    pub fn add(&self) -> Option<AppBeat<'_>> {
        let free = |bits: u32| {
            let bit = 1_u32.checked_shl(bits.trailing_ones())?;
            Some(bits | bit)
        };
        let before = self
            .expected
            .try_update(Ordering::AcqRel, Ordering::Acquire, free)
            .ok()?;
        let beat = AppBeat {
            beats: self,
            bit: 1 << before.trailing_ones(),
        };
        beat.beat();
        Some(beat)
    }

    /// True if all have reported since this was last true.
    fn take(&self) -> bool {
        let expected = self.expected.load(Ordering::Acquire);
        if self.seen.load(Ordering::Acquire) & expected != expected {
            return false;
        }
        self.seen.fetch_and(!expected, Ordering::AcqRel);
        true
    }
}

/// A part of the application that the watchdog waits for, until this is dropped.
#[derive(Debug)]
pub struct AppBeat<'a> {
    beats: &'a Beats,
    bit: u32,
}

impl AppBeat<'_> {
    /// To be called at least every 10 seconds.
    pub fn beat(&self) {
        self.beats.seen.fetch_or(self.bit, Ordering::AcqRel);
    }
}

impl Drop for AppBeat<'_> {
    fn drop(&mut self) {
        self.beats.expected.fetch_and(!self.bit, Ordering::AcqRel);
    }
}

/// Decides when the watchdog is fed.
#[derive(Debug, Default)]
pub struct Keeper {
    radio: bool,
    mesh: bool,
    fed: Option<Instant>,
}

impl Keeper {
    pub const fn radio_runs(&mut self) {
        self.radio = true;
    }

    pub const fn mesh_runs(&mut self) {
        self.mesh = true;
    }

    /// Whether to feed it now. If so, everybody has to report again.
    #[must_use]
    pub fn is_due(&mut self, now: Instant, beats: &Beats) -> bool {
        if !(self.radio && self.mesh && beats.take()) {
            self.fed.get_or_insert(now);
            return false;
        }
        *self = Self {
            fed: Some(now),
            ..Self::default()
        };
        true
    }

    /// Who has not reported for a while.
    pub fn late(&self, now: Instant) -> Option<Late> {
        let is_late = self.fed.is_some_and(|fed| now.since(fed) >= LATE_AFTER);
        is_late.then_some(if self.radio {
            Late::Application
        } else {
            Late::Radio
        })
    }
}

/// Starts the chip's watchdog. It restarts everything but the part that keeps memory.
#[cfg(feature = "esp32s3")]
pub(crate) fn arm(rwdt: &mut esp_hal::rtc_cntl::Rwdt, timeout: Duration) {
    use esp_hal::rtc_cntl::{RwdtStage, RwdtStageAction};

    let timeout = esp_hal::time::Duration::from_micros(timeout.as_micros());
    // It may be running already, and for longer than the new time.
    rwdt.feed();
    rwdt.set_timeout(RwdtStage::Stage0, timeout);
    rwdt.enable();
    // `enable` has chosen a reset that could also lose the memory kept over a restart.
    rwdt.set_stage_action(RwdtStage::Stage0, RwdtStageAction::ResetCore);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_both_tasks() {
        let (beats, mut keeper) = (Beats::new(), Keeper::default());
        for _ in 0..2 {
            keeper.radio_runs();
            assert!(!keeper.is_due(Instant::from_micros(0), &beats));
            keeper.mesh_runs();
            assert!(keeper.is_due(Instant::from_micros(0), &beats));
            keeper.mesh_runs();
            assert!(!keeper.is_due(Instant::from_micros(0), &beats));
            keeper.radio_runs();
            assert!(keeper.is_due(Instant::from_micros(0), &beats));
        }
    }

    #[test]
    fn waits_for_the_application_only_if_asked() {
        let (beats, mut keeper) = (Beats::new(), Keeper::default());
        let mut is_due = || {
            keeper.radio_runs();
            keeper.mesh_runs();
            keeper.is_due(Instant::from_micros(0), &beats)
        };
        let (one, two) = (beats.add().unwrap(), beats.add().unwrap());
        // Adding counts as a report.
        assert!(is_due());
        one.beat();
        assert!(!is_due());
        two.beat();
        assert!(is_due());
        drop(two);
        one.beat();
        assert!(is_due());
        drop(one);
        assert!(is_due());
    }

    #[test]
    fn has_room_for_32() {
        let beats = Beats::new();
        let all: [_; 32] = core::array::from_fn(|_| beats.add().unwrap());
        assert!(beats.add().is_none());
        let [first, ..] = all;
        drop(first);
        assert!(beats.add().is_some());
    }

    #[test]
    fn names_who_is_late() {
        let at = |s: u64| Instant::from_micros(s * 1_000_000);
        let (beats, mut keeper) = (Beats::new(), Keeper::default());
        let beat = beats.add().unwrap();
        keeper.radio_runs();
        keeper.mesh_runs();
        assert!(keeper.is_due(at(0), &beats));
        for (from, radio, late) in [(0, false, Late::Radio), (20, true, Late::Application)] {
            keeper.mesh_runs();
            if radio {
                keeper.radio_runs();
            }
            assert!(!keeper.is_due(at(from + 5), &beats));
            assert_eq!(keeper.late(at(from + 9)), None);
            assert_eq!(keeper.late(at(from + 10)), Some(late));
            beat.beat();
            keeper.radio_runs();
            assert!(keeper.is_due(at(from + 20), &beats));
            assert_eq!(keeper.late(at(from + 21)), None);
        }
    }
}
