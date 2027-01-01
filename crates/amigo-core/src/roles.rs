//! Two identities in one node, and the states of relaying.

use amigo_radio::Instant;

use crate::command::parse::TypedKey;
use crate::command::{CommandError, CommandId};
use crate::config::BootState;
use crate::core::Ctx;
use crate::crypto::KeyError;
use crate::event::{Area, ChangeError, PowerState};
use crate::settings::{Applied, RelayMode, Settings};
use crate::types::{ChangeId, IdentityKeys, IdentitySlot};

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

/// Whether the node relays now. It can be less than the settings say, while the battery is low.
pub fn relay_mode(_state: &State, settings: &Settings) -> RelayMode {
    settings.relay
}

/// The battery allows less or more than before.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_power(_ctx: &mut Ctx<'_, '_>, _state: PowerState) {}

/// Gives an identity the key that somebody typed over USB. `Ok` if it is being carried out: then
/// [`command::on_done`](crate::command::on_done) follows.
pub fn import_key(
    _ctx: &mut Ctx<'_, '_>,
    _id: CommandId,
    _slot: IdentitySlot,
    _key: TypedKey,
) -> Result<(), CommandError> {
    Err(CommandError::Unsupported)
}

/// Turns the relay identity on or off, `relay enable`. The first time, it needs a new key. `Ok`
/// if it is being carried out: then [`command::on_done`](crate::command::on_done) follows. No
/// more than one action.
pub fn enable_relay(
    _ctx: &mut Ctx<'_, '_>,
    _id: CommandId,
    _enabled: bool,
) -> Result<(), CommandError> {
    Err(CommandError::Unsupported)
}

/// The result of [`Job::NewKey`](crate::jobs::Job::NewKey) or
/// [`Job::ImportKey`](crate::jobs::Job::ImportKey). About one new key in 85 is
/// [`KeyError::Reserved`]: then ask for another, 64 times at most.
pub fn on_key(
    _ctx: &mut Ctx<'_, '_>,
    _slot: IdentitySlot,
    _result: Result<IdentityKeys, KeyError>,
) {
}

/// The end of any change, also one that somebody else has asked for.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_changed(_ctx: &mut Ctx<'_, '_>, _id: ChangeId, _result: Result<Applied, ChangeError>) {}
