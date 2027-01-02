//! Logins with a password.

use amigo_proto::{LoginResponse, PayloadType, PublicKey, SharedSecret, build};
use rand_chacha::rand_core::Rng as _;

use super::limits::{WRONG_PASSWORDS, count_wrong, is_locked};
use super::request::RESPONSE_DELAY;
use super::{Role, access, has_own_rights, is_logged_in, newest_time};
use crate::core::{Ctx, FEW_ACTIONS, Peer, Rx, RxOrigin, hook};
use crate::event::{Action, Area, Note};
use crate::reply;
use crate::settings::Passwords;
use crate::tables::Full;
use crate::trial::{self, Confirm};
use crate::types::{
    ClientEntry, ClientId, ClientRole, EpochSecs, IdentitySlot, Origin, Permissions,
};

/// Which alerts of a sensor somebody gets. Every new admin gets both (`ClientACL.h:13-14`).
const ALERTS: u8 = 0b1100_0000;

/// A login, as it came.
#[derive(Clone, Copy)]
pub(super) struct Login<'a> {
    pub from: &'a PublicKey,
    pub secret: &'a SharedSecret,
    pub time: EpochSecs,
    pub password: &'a [u8],
}

/// `simple_repeater/MyMesh.cpp:103-165`, `simple_sensor/SensorMesh.cpp:435-498`
pub(super) fn on_login(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    (slot, role): (IdentitySlot, Role),
    login: &Login<'_>,
) {
    let known = ctx.clients.find(slot, login.from);
    let client = if login.password.is_empty() {
        // Nobody else gets in without a password, whatever the passwords are.
        known.filter(|id| ctx.clients.get(*id).is_some_and(is_logged_in))
    } else {
        with_password(ctx, known, (slot, role), login)
    };
    if let Some(client) = client {
        answer(ctx, rx, client, (slot, role), login);
    }
}

fn with_password(
    ctx: &mut Ctx<'_, '_>,
    known: Option<ClientId>,
    (slot, role): (IdentitySlot, Role),
    login: &Login<'_>,
) -> Option<ClientId> {
    let (now, server) = (ctx.now, &mut ctx.m.server);
    // Others can send old logins again, so these do not count as wrong passwords.
    let refused = match known.and_then(|id| Some((id, ctx.clients.get(id)?))) {
        Some((id, client)) => {
            login.time <= newest_login(client, role)
                || server.wrong_logins.has(id, login.time)
                || is_locked(client, now)
        }
        None => login.time == EpochSecs(0) || server.wrong_passwords.is_full(WRONG_PASSWORDS, now),
    };
    if refused {
        return None;
    }
    let passwords = ctx.cfg.settings().passwords(slot);
    let Some(rights) = rights_of(passwords, login.password) else {
        match known.and_then(|id| Some((id, ctx.clients.get_mut(id)?))) {
            Some((id, client)) => {
                count_wrong(client, now);
                server.wrong_logins.add(id, login.time);
            }
            None => server.wrong_passwords.count(WRONG_PASSWORDS, now),
        }
        return None;
    };
    let shared = rights != ClientRole::Admin;
    let permissions = match (rights, role) {
        (ClientRole::Admin, Role::Repeater) => Permissions(3),
        (ClientRole::Admin, _) => Permissions(ALERTS | 3),
        (ClientRole::ReadOnly, _) => Permissions(1),
        _ => Permissions(0),
    };
    let placed = match ctx.clients.login(slot, login.from, permissions, shared) {
        Ok(placed) => placed,
        Err(Full) => {
            ctx.out.push(Action::Note(Note::ClientsFull));
            return None;
        }
    };
    let id = placed.slot();
    let client = ctx.clients.get_mut(id)?;
    let own = has_own_rights(client);
    // A shared password changes nothing for a client with rights of its own.
    if !shared || !own {
        let Permissions(old) = client.permissions;
        client.permissions = Permissions(match role {
            Role::Repeater => old & !3 | permissions.0,
            _ if shared => permissions.0,
            _ if own => old | 3,
            _ => old | permissions.0,
        });
        client.shared_login = shared;
    }
    client.last_command = login.time;
    if role != Role::Repeater {
        client.last_request = login.time;
    }
    client.secret = Some(login.secret.clone());
    if !shared {
        access::save_later(ctx, id);
    }
    access::save_times_later(ctx, id);
    ctx.changed(Area::Clients);
    if !shared {
        let origin = Origin::StockAdmin {
            client: id,
            identity: slot,
        };
        hook!(ctx, FEW_ACTIONS, trial::on_confirm(Confirm::Login, origin));
    }
    Some(id)
}

/// The password of an admin comes first, then that of readers, then that of guests. Without one
/// that kind of login is off. MeshCore's repeater lets everybody in if that of guests is blank
/// (`simple_repeater/MyMesh.cpp:113-120`).
fn rights_of(passwords: &Passwords, password: &[u8]) -> Option<ClientRole> {
    let all = [
        (&passwords.admin, ClientRole::Admin),
        (&passwords.read_only, ClientRole::ReadOnly),
        (&passwords.guest, ClientRole::Guest),
    ];
    all.into_iter().find_map(|(stored, role)| {
        let stored = stored.as_ref()?.reveal();
        (!stored.is_empty() && stored.as_bytes() == password).then_some(role)
    })
}

fn newest_login(client: &ClientEntry, role: Role) -> EpochSecs {
    match role {
        Role::Repeater => client.last_command,
        Role::Sensor | Role::Chat => newest_time(client),
    }
}

fn answer(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    id: ClientId,
    (slot, role): (IdentitySlot, Role),
    login: &Login<'_>,
) {
    let now = ctx.time.calendar(ctx.now);
    let Some(client) = ctx.clients.get_mut(id) else {
        return;
    };
    client.last_active = now;
    if rx.flood {
        // The client has lost its path to us, so ours to it may be gone too.
        client.path = None;
    }
    let permissions = client.permissions;
    access::forget_old_path(ctx, id);
    let Ok(time) = ctx.time.unique(ctx.now) else {
        // For a few moments after a start without a clock. The client tries again.
        return;
    };
    let mut random = [0; 4];
    ctx.rng.fill_bytes(&mut random);
    let response = LoginResponse {
        server_time: time.0,
        is_admin: permissions.role() == ClientRole::Admin,
        permissions: permissions.0,
        random,
        level: match role {
            Role::Repeater => 2,
            Role::Sensor | Role::Chat => 1,
        },
    };
    let peer = Peer {
        key: *login.from,
        contact: None,
        client: Some(id),
        own: (rx.from == RxOrigin::Internal).then_some(match slot {
            IdentitySlot::Endpoint => IdentitySlot::Relay,
            IdentitySlot::Relay => IdentitySlot::Endpoint,
        }),
    };
    if let (Some(context), Ok(data)) = (
        reply::context(ctx, rx, &peer),
        build::login_response(&response),
    ) {
        let (kind, data) = (PayloadType::Response, data.as_slice());
        // Without room there is no answer, and the client tries again.
        let _ = reply::send(ctx, &context, kind, data, RESPONSE_DELAY, false);
    }
}
