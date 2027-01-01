//! Trials: a remote change is undone unless an admin confirms it.

use amigo_radio::Instant;

use crate::change;
use crate::config::BootState;
use crate::core::Ctx;
use crate::event::{Area, ChangeError, PersistError};
use crate::settings::Applied;
use crate::types::{ChangeId, Origin, PersistToken, TrialKind, TrialSnapshot};

/// What an admin did, as proof that the node can still be reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirm {
    Login,
    /// A command that was accepted, so it is no repeat.
    Command {
        /// Of a signed command.
        number: Option<u32>,
    },
}

/// What this module keeps.
#[derive(Debug)]
pub struct State {
    /// Confirmed, but not saved, because another change was open. By [`TrialKind`].
    waiting: [bool; 3],
}

impl State {
    pub fn new(_boot: &BootState, _now: Instant) -> Self {
        Self {
            waiting: [false; 3],
        }
    }
}

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(_state: &State) -> Option<Instant> {
    None
}

/// Does one thing that is due.
pub fn on_timer(_ctx: &mut Ctx<'_, '_>) {}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(_ctx: &mut Ctx<'_, '_>, _area: Area) {}

/// Keeps what is on trial. If another change is open, it waits for the end of that one. At most one
/// action.
///
/// That other change can be the very command that confirms. If it puts a new value on trial,
/// [`on_begin`] drops what waits, because nobody has tested the new one.
pub fn confirm(ctx: &mut Ctx<'_, '_>, kind: TrialKind) {
    let busy = change::confirm_trial(ctx, kind) == Err(ChangeError::Busy);
    if let Some(waits) = ctx.m.trial.waiting.get_mut(index(kind)) {
        *waits = busy;
    }
}

/// Of a kind in `State::waiting` and in what [`snapshot`] returns.
const fn index(kind: TrialKind) -> usize {
    match kind {
        TrialKind::Radio => 0,
        TrialKind::Power => 1,
        TrialKind::DefaultRegion => 2,
    }
}

/// Called by [`server`](crate::server) after a login or a command of an admin, and by
/// [`signer`](crate::signer) after a signed text command. For a command, always after
/// [`command::on_line`](crate::command::on_line): the other way round, the command would find that
/// another change is open, and fail.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_confirm(_ctx: &mut Ctx<'_, '_>, _what: Confirm, _origin: Origin) {}

/// The reply to the signed text command with this number has been sent, so that a later command of
/// the same signer can confirm. Called by [`signer`](crate::signer). No actions.
pub fn on_reply_sent(_ctx: &mut Ctx<'_, '_>, _origin: Origin, _number: u32) {}

/// A trial has begun, or has begun again with another value. The time to confirm it starts now.
/// For the radio, this follows [`change::begin_radio_trial`],
/// which this module calls at the start of the node. A confirmation that
/// still waits is dropped.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_begin(ctx: &mut Ctx<'_, '_>, kind: TrialKind) {
    if let Some(waits) = ctx.m.trial.waiting.get_mut(index(kind)) {
        *waits = false;
    }
}

/// The end of any change, also one that somebody else has asked for. After
/// [`change::revert_trial`], the old value is in use also if the save failed.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_changed(ctx: &mut Ctx<'_, '_>, _id: ChangeId, _result: Result<Applied, ChangeError>) {
    let kinds = [TrialKind::Radio, TrialKind::Power, TrialKind::DefaultRegion];
    let waiting = ctx.m.trial.waiting;
    let next = kinds.into_iter().zip(waiting).find(|(_, waits)| *waits);
    if let Some((kind, _)) = next {
        confirm(ctx, kind);
    }
}

/// The result of a save for [`PersistOwner::Trial`](crate::PersistOwner::Trial).
pub fn on_persisted(
    _ctx: &mut Ctx<'_, '_>,
    _token: PersistToken,
    _result: Result<(), PersistError>,
) {
}

/// The trials that run, by [`TrialKind`].
pub fn snapshot(_state: &State, _now: Instant) -> [Option<TrialSnapshot>; 3] {
    [None; 3]
}
