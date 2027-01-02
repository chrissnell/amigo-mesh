//! Commands that show or set the clock.

use core::fmt;

use super::reply::Reply;
use crate::core::{Ctx, TimeRefused};
use crate::event::{Action, Area, SystemRequest};
use crate::types::{EpochSecs, Origin, TimeSource};

/// How far somebody on the mesh may move a clock that is known.
const DAY: u32 = 24 * 60 * 60;

/// A time as MeshCore writes it (`CommonCLI.cpp:240-243`).
pub(super) struct Utc(pub EpochSecs);

impl fmt::Display for Utc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let EpochSecs(seconds) = self.0;
        let (hour, minute) = (seconds / 3600 % 24, seconds / 60 % 60);
        let (year, month, day) = date(seconds / 86_400);
        write!(f, "{hour:02}:{minute:02} - {day}/{month}/{year} UTC")
    }
}

/// Year, month and day, from days since 1970. Years begin in March here, so that the day that is
/// sometimes missing is their last one.
const fn date(days: u32) -> (u32, u32, u32) {
    // From the year 0 on, in periods of 400 years.
    let days = days + 719_468;
    let (period, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let year = period * 400 + year;
    if month < 10 {
        (year, month + 3, day)
    } else {
        (year + 1, month - 9, day)
    }
}

enum Refused {
    Backwards,
    TooLarge,
    Clock(TimeRefused),
}

pub(super) fn show(ctx: &Ctx<'_, '_>, reply: &mut Reply) {
    reply.push_args(format_args!("{}", Utc(ctx.time.calendar(ctx.now))));
}

/// `clock sync`, with the time of the sender.
pub(super) fn sync(
    ctx: &mut Ctx<'_, '_>,
    origin: Origin,
    sent_at: Option<EpochSecs>,
    reply: &mut Reply,
) {
    let Some(EpochSecs(sent_at)) = sent_at else {
        // MeshCore takes a 0 for the time, and then always says that it cannot go back.
        return reply.push("ERR: no time from USB, use time");
    };
    // One second for the way, like MeshCore.
    let result = match ctx.time.calendar(ctx.now) {
        EpochSecs(now) if sent_at <= now => Err(Refused::Backwards),
        _ => set(ctx, origin, EpochSecs(sent_at.saturating_add(1))),
    };
    answer(ctx, result, "ERR: clock cannot go backwards", reply);
}

/// `time`, with a number of seconds since 1970.
pub(super) fn set_time(ctx: &mut Ctx<'_, '_>, origin: Origin, time: EpochSecs, reply: &mut Reply) {
    let result = set(ctx, origin, time);
    answer(ctx, result, "(ERR: clock cannot go backwards)", reply);
}

fn set(ctx: &mut Ctx<'_, '_>, origin: Origin, time: EpochSecs) -> Result<(), Refused> {
    let now = ctx.time.calendar(ctx.now);
    let goes_back = time <= now;
    if goes_back && (origin.is_remote() || !ctx.m.command.may_go_back) {
        return Err(Refused::Backwards);
    }
    let known = ctx.time.source() != TimeSource::Unknown;
    if origin.is_remote() && known && time.0 > now.0.saturating_add(DAY) {
        return Err(Refused::TooLarge);
    }
    let result = ctx.time.set(time, TimeSource::Operator, ctx.now);
    result.map_err(Refused::Clock)?;
    if goes_back {
        // Otherwise timestamps would go on from the time that was wrong.
        ctx.time.lower_mark(ctx.now);
    }
    ctx.m.command.may_go_back = false;
    ctx.changed(Area::Time);
    Ok(())
}

fn answer(
    ctx: &Ctx<'_, '_>,
    result: Result<(), Refused>,
    backwards: &'static str,
    reply: &mut Reply,
) {
    match result {
        Ok(()) => {
            reply.push("OK - clock set: ");
            show(ctx, reply);
        }
        Err(Refused::Backwards) => reply.push(backwards),
        Err(Refused::TooLarge) => reply.push("ERR: clock change too large, use USB"),
        Err(Refused::Clock(TimeRefused::OutOfRange)) => reply.push("ERR: time out of range"),
        Err(Refused::Clock(TimeRefused::BetterKnown)) => {
            reply.push("ERR: the clock is set by GPS");
        }
    }
}

/// `clock reset`, after a time that was too late. The next `time` from the node itself may also be
/// an earlier one.
pub(super) fn reset(ctx: &mut Ctx<'_, '_>, reply: &mut Reply) {
    ctx.time.lower_mark(ctx.now);
    ctx.m.command.may_go_back = true;
    ctx.out.push(Action::System(SystemRequest::ClockReset));
    ctx.changed(Area::Time);
    reply.push("OK - clock mark lowered: ");
    show(ctx, reply);
}
