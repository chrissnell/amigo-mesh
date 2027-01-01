//! Serving clients: logins, permissions, requests and telemetry.

use amigo_proto::{PathReturn, PublicKey, SharedSecret, Text};
use amigo_radio::Instant;

use crate::command::{CommandError, CommandId, Reply};
use crate::config::BootState;
use crate::core::{Ctx, Handled, Peer, Rx};
use crate::event::{Area, Location, PersistError, TelemetryUpdate};
use crate::jobs::NoSecret;
use crate::types::{ClientId, IdentitySlot, Permissions, PersistToken};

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

/// An anonymous request to one of our identities that `secret` has opened: a login or a question.
/// `data` still has its padding.
pub fn on_anonymous(
    _ctx: &mut Ctx<'_, '_>,
    _rx: &Rx<'_>,
    _from: &PublicKey,
    _secret: &SharedSecret,
    _data: &[u8],
) {
}

/// A client tells the path to itself. It is never told ours in return
/// (`simple_repeater/MyMesh.cpp:917`).
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_path(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _peer: &Peer, _path: &PathReturn<'_>) {}

/// Every request to one of our identities, first of all. A contact can be no client and still ask
/// for telemetry. `No` if it is for [`app`](crate::app), and then without actions. At most [`MANY_ACTIONS`](crate::core::MANY_ACTIONS).
pub fn on_request(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _peer: &Peer, _data: &[u8]) -> Handled {
    Handled::No
}

/// The same for a text. That of an admin goes to [`command::on_line`](crate::command::on_line),
/// and after that to [`trial::on_confirm`](crate::trial::on_confirm), in this order. At most [`MANY_ACTIONS`](crate::core::MANY_ACTIONS).
pub fn on_text(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _peer: &Peer, _text: &Text<'_>) -> Handled {
    Handled::No
}

/// Gives or takes rights for a command, `setperm`. `key` is the start of a key. `Ok` if it is
/// being carried out: then [`command::on_done`](crate::command::on_done) follows. No more than
/// one action.
pub fn set_permissions(
    _ctx: &mut Ctx<'_, '_>,
    _id: CommandId,
    _identity: IdentitySlot,
    _key: &[u8],
    _permissions: Permissions,
) -> Result<(), CommandError> {
    Err(CommandError::Unsupported)
}

/// The secret shared with this client is known, or there is none. For every client that a
/// [`Job::Secret`](crate::jobs::Job::Secret) was for, whoever asked. At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_secret(_ctx: &mut Ctx<'_, '_>, _client: ClientId, _result: Result<(), NoSecret>) {}

/// The late reply to a command of an admin, see
/// [`Answered::Later`](crate::command::Answered::Later). Empty if there is none.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_command_done(_ctx: &mut Ctx<'_, '_>, _id: CommandId, _reply: &Reply) {}

/// A value that an application supplies.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_telemetry(_ctx: &mut Ctx<'_, '_>, _update: &TelemetryUpdate<'_>) {}

/// Where the node is, from a sensor. For adverts.
pub fn location(_state: &State) -> Option<Location> {
    None
}

/// The result of a save for [`PersistOwner::Server`](crate::PersistOwner::Server).
pub fn on_persisted(
    _ctx: &mut Ctx<'_, '_>,
    _token: PersistToken,
    _result: Result<(), PersistError>,
) {
}
