//! Calendar time, and timestamps that never repeat.
//!
//! Everything is scheduled by [`Instant`]. Calendar time is only for what other nodes and people
//! see. Outgoing timestamps always rise, because other nodes refuse one that does not. To keep
//! this over a loss of power, they stay below a mark that is saved ahead of them.

use amigo_radio::{Duration, Instant};

use super::Ctx;
use crate::event::{Action, Area, FailReason, Note, PersistClass, PersistError, RecordKey};
use crate::types::{ClockMark, EpochSecs, PersistOwner, PersistToken, TimeSource};

/// With less time than this up to the mark, it is moved.
const BLOCK: u32 = 10 * 60;
/// How far ahead the mark is set.
const AHEAD: u32 = 2 * BLOCK;
/// After a failed save.
const RETRY: Duration = Duration::from_secs(10 * 60);
/// A time later than this after the build is a mistake.
const TWENTY_YEARS: u32 = 20 * 31_557_600;

/// Why a time was not taken over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeRefused {
    /// Before the firmware was built, or more than 20 years after.
    OutOfRange,
    /// The present time is from a better source.
    BetterKnown,
}

/// The clock of a node.
#[derive(Debug)]
pub struct TimeState {
    /// The time at `at`. It goes on from there.
    time: EpochSecs,
    at: Instant,
    source: TimeSource,
    /// The newest outgoing timestamp.
    last: EpochSecs,
    mark: ClockMark,
    saving: Option<(PersistToken, ClockMark)>,
    retry: Option<Instant>,
    /// After a start without a clock, until the first save of a mark has ended.
    unsaved: bool,
    build: EpochSecs,
}

impl TimeState {
    /// Without a clock that went on, time starts at the mark, because nothing later was ever
    /// sent. `last` is the newest timestamp before a sleep.
    pub fn new(
        clock: Option<(EpochSecs, TimeSource)>,
        mark: ClockMark,
        last: Option<EpochSecs>,
        build: EpochSecs,
        now: Instant,
    ) -> Self {
        let (time, source) = clock.unwrap_or((mark.time, TimeSource::Unknown));
        let time = time.max(build);
        Self {
            time,
            at: now,
            source,
            last: last.unwrap_or(time),
            mark,
            saving: None,
            retry: None,
            unsaved: clock.is_none(),
            build,
        }
    }

    /// The time, as well as it is known.
    pub fn calendar(&self, now: Instant) -> EpochSecs {
        let passed = u32::try_from(now.since(self.at).as_secs()).unwrap_or(u32::MAX);
        EpochSecs(self.time.0.saturating_add(passed))
    }

    pub const fn source(&self) -> TimeSource {
        self.source
    }

    /// The time for the order of events, such as
    /// [`ContactEntry::last_heard`](crate::ContactEntry::last_heard). It never goes back, but
    /// repeats within a second.
    pub fn steady(&self, now: Instant) -> EpochSecs {
        self.calendar(now).max(self.last)
    }

    /// A new timestamp for a packet, higher than all before. To be taken only for a packet that
    /// is sent, because each one can be a second ahead of the time (`MeshCore.h:119`).
    ///
    /// After a start without a clock, there is none until the first save of a mark has ended. The
    /// time began at the old mark, so a loss of power before that would make timestamps repeat.
    /// If that save fails, there are timestamps all the same.
    pub fn unique(&mut self, now: Instant) -> Result<EpochSecs, FailReason> {
        if self.unsaved {
            return Err(FailReason::TimeUnknown);
        }
        let next = EpochSecs(self.last.0.saturating_add(1));
        self.last = self.calendar(now).max(next);
        Ok(self.last)
    }

    /// The newest timestamp that was given out.
    pub const fn last_unique(&self) -> EpochSecs {
        self.last
    }

    /// Takes over a time, also an earlier one. Timestamps do not go back with it.
    ///
    /// A time from as good a source replaces the old one. How far somebody on the mesh may move
    /// it must be checked before.
    pub fn set(
        &mut self,
        time: EpochSecs,
        source: TimeSource,
        now: Instant,
    ) -> Result<(), TimeRefused> {
        if time < self.build || time.0 > self.build.0.saturating_add(TWENTY_YEARS) {
            return Err(TimeRefused::OutOfRange);
        }
        if source.rank() < self.source.rank() {
            return Err(TimeRefused::BetterKnown);
        }
        (self.time, self.at, self.source) = (time, now, source);
        Ok(())
    }

    /// Forgets that later timestamps were used, after the clock was set too far ahead. Nodes that
    /// saw those may ignore us until that time. A time that was only counted on from the mark
    /// goes back to that of the build.
    pub fn lower_mark(&mut self, now: Instant) {
        if self.source == TimeSource::Unknown {
            (self.time, self.at) = (self.build, now);
        }
        self.last = self.calendar(now);
        self.mark = ClockMark::default();
        (self.saving, self.retry) = (None, None);
    }

    /// The mark to save, or the saved one.
    pub fn mark(&self) -> ClockMark {
        self.saving.map_or(self.mark, |(_, mark)| mark)
    }

    /// When the mark has to be moved.
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        if self.saving.is_some() {
            return None;
        }
        let limit = self.mark.time.0.saturating_sub(BLOCK);
        if self.retry.is_some() || self.last.0 >= limit {
            return self.retry.or(Some(self.at));
        }
        let left = limit.saturating_sub(self.time.0);
        Some(self.at + Duration::from_secs(left.into()))
    }
}

/// Moves the mark if it is time. One action at most.
pub(super) fn on_timer(ctx: &mut Ctx<'_, '_>) {
    let due = ctx.time.next_deadline();
    if due.is_some_and(|due| due <= ctx.now) {
        reserve(ctx, Duration::ZERO);
    }
}

/// Saves a mark far enough ahead for timestamps after this time.
pub(super) fn reserve(ctx: &mut Ctx<'_, '_>, for_time: Duration) {
    let now = ctx.time.steady(ctx.now);
    let ahead = u32::try_from(for_time.as_secs())
        .unwrap_or(u32::MAX)
        .saturating_add(AHEAD);
    let mark = ClockMark {
        time: EpochSecs(now.0.saturating_add(ahead)),
        source: ctx.time.source,
    };
    // Until it is saved, a loss of power makes timestamps repeat.
    let class = if now >= ctx.time.mark.time || for_time > Duration::ZERO {
        PersistClass::Critical
    } else {
        PersistClass::Prompt
    };
    let token = ctx.persist(PersistOwner::Core, RecordKey::ClockMark, class);
    ctx.time.saving = Some((token, mark));
}

/// If a save fails, also the first one, the node sends all the same: one that falls silent is
/// worse than one whose timestamps repeat after a loss of power.
/// One action at most.
pub(super) fn on_persisted(
    ctx: &mut Ctx<'_, '_>,
    token: PersistToken,
    result: Result<(), PersistError>,
) {
    let Some((_, mark)) = ctx.time.saving.filter(|(saving, _)| *saving == token) else {
        return;
    };
    ctx.time.saving = None;
    ctx.time.unsaved = false;
    if result.is_ok() {
        ctx.time.mark = mark;
        ctx.time.retry = None;
    } else {
        ctx.time.retry = Some(ctx.now + RETRY);
        ctx.out
            .push(Action::Note(Note::SaveFailed(RecordKey::ClockMark)));
    }
}

/// A time from outside the mesh. One action at most.
pub(super) fn on_time_set(ctx: &mut Ctx<'_, '_>, time: EpochSecs, source: TimeSource) {
    if ctx.time.set(time, source, ctx.now).is_ok() {
        ctx.changed(Area::Time);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD: EpochSecs = EpochSecs(1_800_000_000);

    fn at(seconds: u64) -> Instant {
        Instant::from_micros(seconds * 1_000_000)
    }

    fn clock(clock: Option<(EpochSecs, TimeSource)>, mark: u32) -> TimeState {
        let mark = ClockMark {
            time: EpochSecs(mark),
            source: TimeSource::Gps,
        };
        TimeState::new(clock, mark, None, BUILD, at(0))
    }

    /// A start without a clock, after its first mark is saved.
    fn restarted(mark: u32) -> TimeState {
        let mut time = clock(None, mark);
        time.unsaved = false;
        time
    }

    #[test]
    fn without_a_clock_time_starts_at_the_mark() {
        let time = clock(None, BUILD.0 + 5000);
        assert_eq!(time.calendar(at(7)), EpochSecs(BUILD.0 + 5007));
        assert_eq!(time.source(), TimeSource::Unknown);
        assert_eq!(clock(None, 5).calendar(at(0)), BUILD);
    }

    #[test]
    fn timestamps_rise_when_the_time_goes_back() {
        let mut time = restarted(BUILD.0 + 5000);
        let first = time.unique(at(1)).unwrap();
        let second = time.unique(at(1)).unwrap();
        assert!(second > first);
        time.set(EpochSecs(BUILD.0 + 10), TimeSource::Gps, at(2))
            .unwrap();
        assert_eq!(time.calendar(at(2)), EpochSecs(BUILD.0 + 10));
        assert_eq!(time.unique(at(2)), Ok(EpochSecs(second.0 + 1)));
        assert!(time.steady(at(3)) > second);
    }

    #[test]
    fn a_time_out_of_range_or_from_a_worse_source_is_refused() {
        let mut time = clock(None, 0);
        let mut set = |time_: u32, source| time.set(EpochSecs(time_), source, at(0));
        let (mesh, gps) = (TimeSource::Mesh, TimeSource::Gps);
        assert_eq!(set(BUILD.0 - 1, gps), Err(TimeRefused::OutOfRange));
        assert_eq!(
            set(BUILD.0 + TWENTY_YEARS + 1, gps),
            Err(TimeRefused::OutOfRange)
        );
        assert_eq!(set(BUILD.0 + 9, gps), Ok(()));
        assert_eq!(set(BUILD.0 + 8, mesh), Err(TimeRefused::BetterKnown));
        assert_eq!(set(BUILD.0 + 7, gps), Ok(()));
    }

    #[test]
    fn mark_is_due_ten_minutes_before_it_is_reached() {
        let known = Some((BUILD, TimeSource::Gps));
        let time = clock(known, BUILD.0 + 1200);
        assert_eq!(time.next_deadline(), Some(at(600)));
        assert!(clock(known, BUILD.0 + 500).next_deadline() <= Some(at(0)));
        // Many timestamps in a short time can also use it up.
        let mut time = clock(known, BUILD.0 + 602);
        time.unique(at(0)).unwrap();
        assert_eq!(time.next_deadline(), Some(at(2)));
        time.unique(at(0)).unwrap();
        assert_eq!(time.next_deadline(), Some(at(0)));
    }

    #[test]
    fn lowered_mark_allows_earlier_timestamps() {
        let mut time = restarted(BUILD.0 + 1_000_000);
        time.unique(at(0)).unwrap();
        time.lower_mark(at(5));
        assert_eq!(time.unique(at(5)), Ok(EpochSecs(BUILD.0 + 1)));
        assert!(time.next_deadline() <= Some(at(5)));
    }
}
