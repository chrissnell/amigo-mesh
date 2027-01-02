//! Serving clients: logins, permissions, requests and telemetry.

mod access;
mod limits;
mod login;
mod request;
mod telemetry;
mod text;

use amigo_proto::{AnonBody, AnonRequest, NodeType, PathReturn, PublicKey, SharedSecret, Text};
use amigo_radio::Instant;

use self::access::{Change, Saves};
use self::limits::{Window, WrongLogins};
use self::login::Login;
use self::telemetry::Telemetry;
use self::text::Commands;
use crate::advert;

use crate::command::{CommandError, CommandId, Reply};
use crate::config::BootState;
use crate::core::{Ctx, Handled, Peer, Rx};
use crate::event::{Action, Area, Location, PersistError, TelemetryUpdate};
use crate::jobs::NoSecret;
use crate::types::{ClientEntry, ClientId, EpochSecs, IdentitySlot, Permissions, PersistToken};

/// What this module keeps.
#[derive(Debug)]
pub struct State {
    telemetry: Telemetry,
    saves: Saves,
    /// A change of rights that is not saved yet.
    change: Option<Change>,
    /// Of all senders without a row.
    wrong_passwords: Window,
    wrong_logins: WrongLogins,
    /// Questions that need no login.
    queries: Window,
    commands: Commands,
}

impl State {
    pub fn new(_boot: &BootState, _now: Instant) -> Self {
        Self {
            telemetry: Telemetry::new(),
            saves: Saves::new(),
            change: None,
            wrong_passwords: Window::default(),
            wrong_logins: WrongLogins::new(),
            queries: Window::default(),
            commands: Commands::new(),
        }
    }
}

/// Which of MeshCore's programs an identity behaves like towards its clients. A chat node is like
/// a sensor to them. MeshCore's has no clients, and ours has none until somebody sets a password.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Repeater,
    Sensor,
    Chat,
}

/// `None` if the identity is not in use.
fn role(ctx: &Ctx<'_, '_>, slot: IdentitySlot) -> Option<Role> {
    Some(match advert::role(ctx, slot)? {
        NodeType::REPEATER => Role::Repeater,
        NodeType::SENSOR => Role::Sensor,
        _ => Role::Chat,
    })
}

/// Without it nobody gets an answer, but the clients keep their rows.
const fn stock_admin(ctx: &Ctx<'_, '_>) -> bool {
    ctx.cfg.settings().access.stock_admin
}

/// Given by an admin or with the password of admins. Such rights are saved, and a shared password
/// does not change them (`ClientACL.cpp:104`).
fn has_own_rights(client: &ClientEntry) -> bool {
    client.permissions != Permissions(0) && !client.shared_login
}

/// A signer has a row also without this.
fn is_logged_in(client: &ClientEntry) -> bool {
    client.permissions != Permissions(0) || client.shared_login
}

/// A sensor has one time for everything that a client sends (`SensorMesh.cpp:472,706,741`).
fn newest_time(client: &ClientEntry) -> EpochSecs {
    client.last_command.max(client.last_request)
}

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(state: &State) -> Option<Instant> {
    state.saves.next_deadline()
}

/// Does one thing that is due.
pub fn on_timer(ctx: &mut Ctx<'_, '_>) {
    access::save_due(ctx);
}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(_ctx: &mut Ctx<'_, '_>, _area: Area) {}

/// An anonymous request to one of our identities that `secret` has opened: a login or a question.
/// `data` still has its padding.
pub fn on_anonymous(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    from: &PublicKey,
    secret: &SharedSecret,
    data: &[u8],
) {
    let (Some((slot, role)), Ok(request)) = (served(ctx, rx), AnonRequest::parse(data)) else {
        return;
    };
    if !stock_admin(ctx) {
        return;
    }
    let time = EpochSecs(request.timestamp);
    match request.body {
        AnonBody::Login(password) => {
            let login = Login {
                from,
                secret,
                time,
                password: password.0,
            };
            login::on_login(ctx, rx, (slot, role), &login);
        }
        AnonBody::Query { query, reply_path } if role == Role::Repeater => {
            request::on_query(ctx, rx, slot, (from, secret), time, (query, reply_path));
        }
        AnonBody::Query { .. } | AnonBody::Unknown(_) => {}
    }
}

fn served(ctx: &Ctx<'_, '_>, rx: &Rx<'_>) -> Option<(IdentitySlot, Role)> {
    rx.to.and_then(|slot| Some((slot, role(ctx, slot)?)))
}

/// A client tells the path to itself. It is never told ours in return
/// (`simple_repeater/MyMesh.cpp:917`).
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_path(ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, peer: &Peer, path: &PathReturn<'_>) {
    if let Some(client) = peer.client {
        access::on_path(ctx, client, path);
    }
}

/// Every request to one of our identities, first of all. A contact can be no client and still ask
/// for telemetry. `No` if it is for [`app`](crate::app), and then without actions. At most [`MANY_ACTIONS`](crate::core::MANY_ACTIONS).
pub fn on_request(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, data: &[u8]) -> Handled {
    match served(ctx, rx) {
        Some((_, role)) => request::on_request(ctx, rx, peer, role, data),
        None => Handled::Yes,
    }
}

/// The same for a text. That of an admin goes to [`command::on_line`](crate::command::on_line),
/// and after that to [`trial::on_confirm`](crate::trial::on_confirm), in this order. At most [`MANY_ACTIONS`](crate::core::MANY_ACTIONS).
pub fn on_text(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, text: &Text<'_>) -> Handled {
    match served(ctx, rx) {
        Some(served) => text::on_text(ctx, rx, peer, served, text),
        None => Handled::Yes,
    }
}

/// Gives or takes rights for a command, `setperm`. `key` is the start of a key. `Ok` if it is
/// being carried out: then [`command::on_done`](crate::command::on_done) follows. No more than
/// one action.
pub fn set_permissions(
    ctx: &mut Ctx<'_, '_>,
    id: CommandId,
    identity: IdentitySlot,
    key: &[u8],
    permissions: Permissions,
) -> Result<(), CommandError> {
    access::set_permissions(ctx, id, identity, key, permissions)
}

/// The secret shared with this client is known, or there is none. For every client that a
/// [`Job::Secret`](crate::jobs::Job::Secret) was for, whoever asked. At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_secret(ctx: &mut Ctx<'_, '_>, client: ClientId, result: Result<(), NoSecret>) {
    access::on_secret(ctx, client, result);
}

/// The late reply to a command of an admin, see
/// [`Answered::Later`](crate::command::Answered::Later). Empty if there is none.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_command_done(ctx: &mut Ctx<'_, '_>, id: CommandId, reply: &Reply) {
    text::on_command_done(ctx, id, reply);
}

/// A value that an application supplies.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_telemetry(ctx: &mut Ctx<'_, '_>, update: &TelemetryUpdate<'_>) {
    if let Some(note) = ctx.m.server.telemetry.update(update, ctx.now) {
        ctx.out.push(Action::Note(note));
    }
}

/// The names and values of the settings that sensors have, for `sensor list`.
pub fn sensor_settings(state: &State) -> impl Iterator<Item = (&str, &str)> {
    state.telemetry.settings()
}

/// The value of one of them, for `sensor get`.
pub fn sensor_setting<'s>(state: &'s State, name: &str) -> Option<&'s str> {
    let mut settings = sensor_settings(state);
    settings.find_map(|(known, value)| (known == name).then_some(value))
}

/// Where the node is, from a sensor. For adverts.
pub const fn location(state: &State) -> Option<Location> {
    state.telemetry.location
}

/// The result of a save for [`PersistOwner::Server`](crate::PersistOwner::Server).
pub fn on_persisted(ctx: &mut Ctx<'_, '_>, token: PersistToken, result: Result<(), PersistError>) {
    access::on_persisted(ctx, token.number, result);
}

#[cfg(test)]
mod tests;
