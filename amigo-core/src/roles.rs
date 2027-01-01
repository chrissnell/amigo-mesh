//! Two identities in one node, and the states of relaying.

use amigo_radio::Instant;

use crate::command::parse::TypedKey;
use crate::config::BootState;
use crate::core::Ctx;
use crate::crypto::KeyError;
use crate::event::{Area, ChangeError, PowerState};
use crate::settings::{Applied, RelayMode, Settings};
use crate::types::{ChangeId, IdentityKeys, IdentitySlot};

/// Why an identity has no new key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyFailure {
    Key(KeyError),
    Change(ChangeError),
    /// The queue for slow work is full.
    Busy,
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

/// Whether the node relays now. It can be less than the settings say, while the battery is low.
pub fn relay_mode(_state: &State, settings: &Settings) -> RelayMode {
    settings.relay
}

/// The battery allows less or more than before.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_power(_ctx: &mut Ctx<'_, '_>, _state: PowerState) {}

/// Gives an identity the key that somebody typed over USB. The result comes later, to
/// [`command::on_key`](crate::command::on_key).
pub fn import_key(
    _ctx: &mut Ctx<'_, '_>,
    _slot: IdentitySlot,
    _key: TypedKey,
) -> Result<(), KeyFailure> {
    Err(KeyFailure::Busy)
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
