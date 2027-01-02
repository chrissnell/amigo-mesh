//! Changes on trial.

use super::reply::Reply;
use super::{Awaited, CommandId};
use crate::core::Ctx;
use crate::trial;
use crate::types::TrialKind;

/// `trial`
pub(super) fn show(ctx: &Ctx<'_, '_>, reply: &mut Reply) {
    let mut before = "> ";
    for kind in trial::KINDS {
        let Some(left) = trial::time_left(ctx, kind) else {
            continue;
        };
        let name = match kind {
            TrialKind::Radio => "radio",
            TrialKind::Power => "tx",
            TrialKind::DefaultRegion => "region default",
        };
        let minutes = left.as_secs().div_ceil(60);
        reply.push_args(format_args!("{before}{name} {minutes} min"));
        before = ", ";
    }
    if trial::is_armed(ctx) {
        reply.push_args(format_args!("{before}radio after reboot"));
        before = ", ";
    }
    if before == "> " {
        reply.push("> none");
    }
}

/// `trial confirm` and `trial revert`. Returns what to wait for.
pub(super) fn end(ctx: &mut Ctx<'_, '_>, keep: bool, reply: &mut Reply) -> Option<(u32, Awaited)> {
    let id = ctx.number();
    match trial::end_all(ctx, CommandId(id), keep) {
        Ok(()) => Some((id, Awaited::Trial)),
        Err(error) => {
            error.write(Awaited::Trial, reply);
            None
        }
    }
}
