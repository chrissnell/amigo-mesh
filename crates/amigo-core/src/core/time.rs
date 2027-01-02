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
/// How far ahead the mark is set, of the time or of the newest timestamp if that is later. So a mark
/// that is further ahead of the time shows that the time has been set back.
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
    /// After a start at the old mark, until the first save of a new one has ended.
    unsaved: bool,
    /// The time was set back. Either the mark does not show that there are later timestamps, or it
    /// is for ones that were never used.
    set_back: bool,
    build: EpochSecs,
}

impl TimeState {
    /// Without a clock that went on, time starts at the mark, because nothing later was ever
    /// sent. `last` is the newest timestamp before a sleep.
    ///
    /// After a crash the clock can have gone on while `last` is lost. The newest timestamp was not
    /// later than the time then, unless the time had been set back. In that case only the mark
    /// tells where they may go on. More than one timestamp a second can still put a few of them
    /// ahead of the time, which the mark does not show.
    pub fn new(
        clock: Option<(EpochSecs, TimeSource)>,
        mark: ClockMark,
        last: Option<EpochSecs>,
        build: EpochSecs,
        now: Instant,
    ) -> Self {
        let (time, source) = clock.unwrap_or((mark.time, TimeSource::Unknown));
        let time = time.max(build);
        let set_back = last.is_none() && mark.time.0 > time.0.saturating_add(AHEAD);
        let newest = if set_back { mark.time } else { time };
        Self {
            time,
            at: now,
            source,
            last: last.unwrap_or(newest),
            mark,
            saving: None,
            retry: None,
            unsaved: clock.is_none() || set_back,
            set_back: false,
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
    /// After a start at the old mark, there is none until the first save of a new one has ended. A
    /// loss of power before that would make timestamps repeat.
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
        // The usual correction by a second is not worth a save.
        let (mark, newest) = (self.mark().time.0, self.last.max(time));
        let hidden = self.last > time && mark <= time.0.saturating_add(AHEAD);
        let unused = mark > newest.0.saturating_add(AHEAD + BLOCK);
        self.set_back = hidden || unused;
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
        (self.saving, self.retry, self.set_back) = (None, None, false);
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
        if self.retry.is_some() || self.last.0 >= limit || self.set_back {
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
    let urgent = now >= ctx.time.mark.time || ctx.time.set_back;
    let class = if urgent || for_time > Duration::ZERO {
        PersistClass::Critical
    } else {
        PersistClass::Prompt
    };
    let token = ctx.persist(PersistOwner::Core, RecordKey::ClockMark, class);
    (ctx.time.saving, ctx.time.set_back) = (Some((token, mark)), false);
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

    /// The clock goes on through a crash, and nothing else does.
    fn crashed(before: &TimeState, mark: u32, now: u64) -> TimeState {
        let known = Some((before.calendar(at(now)), before.source()));
        clock(known, mark)
    }

    /// What `reserve` saves.
    fn mark_for(time: &TimeState, now: u64) -> u32 {
        time.steady(at(now)).0 + AHEAD
    }

    #[test]
    fn timestamps_rise_over_a_crash_after_the_time_was_set_back() {
        for back in [1, 60, 1000, 1_000_000] {
            let start = EpochSecs(BUILD.0 + 2_000_000);
            let mut time = clock(Some((start, TimeSource::Gps)), 0);
            let newest = time.unique(at(5)).unwrap();
            time.set(EpochSecs(start.0 + 5 - back), TimeSource::Gps, at(5))
                .unwrap();
            assert!(time.next_deadline() <= Some(at(5)), "a new mark is due");

            let mut after = crashed(&time, mark_for(&time, 5), 5);
            assert_eq!(
                after.unique(at(1)),
                Err(FailReason::TimeUnknown),
                "the old mark could be passed"
            );
            assert!(after.next_deadline() <= Some(at(0)));
            after.unsaved = false;
            assert!(after.unique(at(1)).unwrap() > newest, "{back}");
            assert_eq!(after.calendar(at(0)).0, start.0 + 5 - back);
        }
    }

    #[test]
    fn crash_with_the_right_time_does_not_move_timestamps_ahead() {
        let start = EpochSecs(BUILD.0 + 2_000_000);
        let mut time = clock(Some((start, TimeSource::Gps)), 0);
        time.unique(at(0)).unwrap();
        let mark = mark_for(&time, 0);
        for passed in [1, 600, 5000] {
            let mut after = crashed(&time, mark, passed);
            let now = after.calendar(at(0));
            assert!(after.unique(at(0)).unwrap().0 <= now.0 + 1);
        }
    }

    #[test]
    fn small_corrections_save_nothing() {
        let start = BUILD.0 + 2_000_000;
        let mut time = clock(Some((EpochSecs(start), TimeSource::Gps)), start + AHEAD);
        for n in 1..100 {
            let back = EpochSecs(start + 5 * n - 1);
            time.set(back, TimeSource::Gps, at((5 * n).into())).unwrap();
            assert!(time.next_deadline() > Some(at((5 * n).into())), "{n}");
        }
    }

    /// Nothing was sent with the wrong time, so the far mark goes away with it.
    #[test]
    fn wrong_time_that_was_never_used_leaves_nothing() {
        let start = EpochSecs(BUILD.0 + 1000);
        let mut time = clock(Some((start, TimeSource::Gps)), start.0 + AHEAD);
        time.set(EpochSecs(start.0 + 1_000_000), TimeSource::Gps, at(0))
            .unwrap();
        assert!(time.next_deadline() <= Some(at(0)));
        time.mark.time = EpochSecs(start.0 + 1_000_000 + AHEAD);
        time.set(start, TimeSource::Gps, at(0)).unwrap();
        assert!(time.next_deadline() <= Some(at(0)));
        assert_eq!(mark_for(&time, 0), start.0 + AHEAD);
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
