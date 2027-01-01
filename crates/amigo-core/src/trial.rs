//! Trials: a remote change is undone unless an admin confirms it.

use amigo_radio::Instant;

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
pub struct State {}

impl State {
    pub fn new(_boot: &BootState, _now: Instant) -> Self {
        Self {}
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

/// Called by [`server`](crate::server) after a login or a command of an admin, and by
/// [`signer`](crate::signer) after a signed text command.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_confirm(_ctx: &mut Ctx<'_, '_>, _what: Confirm, _origin: Origin) {}

/// The reply to the signed text command with this number has been sent, so that a later command of
/// the same signer can confirm. Called by [`signer`](crate::signer). No actions.
pub fn on_reply_sent(_ctx: &mut Ctx<'_, '_>, _origin: Origin, _number: u32) {}

/// A trial has begun, or has begun again with another value. The time to confirm it starts now.
/// For the radio, this follows [`change::begin_radio_trial`](crate::change::begin_radio_trial),
/// which this module calls at the start of the node.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_begin(_ctx: &mut Ctx<'_, '_>, _kind: TrialKind) {}

/// The end of any change, also one that somebody else has asked for.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_changed(_ctx: &mut Ctx<'_, '_>, _id: ChangeId, _result: Result<Applied, ChangeError>) {}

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
