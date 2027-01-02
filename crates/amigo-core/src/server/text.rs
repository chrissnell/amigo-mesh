//! Commands of admins at MeshCore's level of protection, and the replies.

use amigo_proto::text::TextKind;
use amigo_proto::{PathHashSize, PayloadType, Text, build};
use amigo_radio::{Duration, Instant};

use super::{Role, access, newest_time, role, stock_admin};
use crate::command::{self, Answered, CommandId, Reply};
use crate::core::{Ctx, FEW_ACTIONS, HOOK_ACTIONS, Handled, Peer, Rx, hook};
use crate::crypto::ack_code;
use crate::reply::{self, ReplyContext, Sending, Way};
use crate::trial::{self, Confirm};
use crate::types::{
    ClientId, ClientRole, EpochSecs, IdentitySlot, Link, Origin, PeerId, PendingReply, Port,
    RegionChoice, TxExpects, TxOwner,
};

/// `TXT_ACK_DELAY`
const ACK_DELAY: Duration = Duration::from_millis(200);
/// `CLI_REPLY_DELAY_MILLIS` of the repeater and of the sensor.
const REPEATER_DELAY: Duration = Duration::from_millis(600);
const SENSOR_DELAY: Duration = Duration::from_millis(1000);
/// Commands whose reply comes later.
const LATE: usize = 4;
/// `ERR_EVENT_DIAG1`: a text that is no text.
const ERROR_TEXT: u16 = 0x100;

/// Commands that wait for their reply, and the last reply.
#[derive(Debug)]
pub(super) struct Commands {
    late: [Option<(CommandId, Asked)>; LATE],
    /// For a client who did not get it, and sends the same command again.
    last: Option<(Asked, Reply)>,
}

/// A command, as far as its reply needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Asked {
    client: ClientId,
    identity: IdentitySlot,
    time: EpochSecs,
    /// Two commands can have the same time.
    hash: [u8; 4],
    /// Our own other identity has sent it.
    own: Option<IdentitySlot>,
    link: Option<Link>,
    region: RegionChoice,
    hash_size: PathHashSize,
}

impl Commands {
    pub const fn new() -> Self {
        Self {
            late: [const { None }; LATE],
            last: None,
        }
    }
}

impl Asked {
    /// A reply to a command is flooded as it is if there is no path, and never in a returned path.
    fn context(&self, now: Instant) -> ReplyContext {
        let peer = PeerId::Client(self.client);
        ReplyContext::from(&PendingReply {
            peer: self.own.map_or(peer, PeerId::Own),
            identity: self.identity,
            link: self.link,
            port: Port::ADMIN,
            tag: self.time.0,
            limit: 0,
            until: now,
            flooded: None,
            region: self.region,
            hash_size: self.hash_size,
            want_reply: false,
        })
    }
}

/// `simple_repeater/MyMesh.cpp:830-899`, `simple_sensor/SensorMesh.cpp:732-800`
pub(super) fn on_text(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    peer: &Peer,
    (slot, role): (IdentitySlot, Role),
    text: &Text<'_>,
) -> Handled {
    let runs = match (text.kind, role) {
        (TextKind::CliCommand, _) => true,
        // To a chat node, this is the reply to a command of its own.
        (TextKind::CliData, _) => role != Role::Chat,
        // Commands of old apps. On a sensor it is for the application.
        (TextKind::Plain, _) => role == Role::Repeater,
        _ => false,
    };
    let client = peer.client.and_then(|id| Some((id, ctx.clients.get(id)?)));
    let admin = client.filter(|(_, client)| client.permissions.role() == ClientRole::Admin);
    let Some((id, client)) = admin.filter(|_| runs) else {
        return Handled::No;
    };
    if !stock_admin(ctx) {
        return Handled::Yes;
    }
    let time = EpochSecs(text.timestamp);
    let newest = match role {
        Role::Repeater => client.last_command,
        Role::Sensor | Role::Chat => newest_time(client),
    };
    let Some(line) = text.as_str() else {
        ctx.health.counters.errors |= ERROR_TEXT;
        return Handled::Yes;
    };
    let peer = Peer {
        contact: None,
        ..*peer
    };
    let Some(context) = reply::context(ctx, rx, &peer) else {
        return Handled::Yes;
    };
    let asked = Asked {
        client: id,
        identity: slot,
        time,
        hash: ack_code(text.text(), &peer.key).0,
        own: peer.own,
        link: context.link(),
        region: context.region(),
        hash_size: context.hash_size(),
    };
    if time < newest {
        return Handled::Yes;
    }
    if time == newest {
        again(ctx, &asked, role, text);
        return Handled::Yes;
    }
    // Without a place for a late reply, the command does not run, and can be sent again.
    if ctx.m.server.commands.late.iter().all(Option::is_some) {
        return Handled::Yes;
    }
    let now = ctx.time.calendar(ctx.now);
    if let Some(client) = ctx.clients.get_mut(id) {
        (client.last_command, client.last_active) = (time, now);
        if role != Role::Repeater {
            client.last_request = time;
        }
    }
    if !rx.flood {
        access::forget_old_path(ctx, id);
    }
    access::save_times(ctx);
    if role == Role::Repeater {
        confirm(ctx, &asked, text);
    }
    run(ctx, &asked, role, line);
    Handled::Yes
}

/// The client has not heard from us, and sends its last command again. It never runs twice.
///
/// MeshCore's nodes do not repeat the reply.
fn again(ctx: &mut Ctx<'_, '_>, asked: &Asked, role: Role, text: &Text<'_>) {
    let last = ctx.m.server.commands.last.as_ref();
    let is_it = |(last, _): &&(Asked, Reply)| {
        (last.client, last.time, last.hash) == (asked.client, asked.time, asked.hash)
    };
    let reply = last.filter(is_it).map(|(_, reply)| reply.clone());
    if reply.is_some() {
        access::restore_old_path(ctx, asked.client);
    }
    if role == Role::Repeater {
        confirm(ctx, asked, text);
    }
    if let Some(reply) = reply {
        send(ctx, asked, role, &reply);
    }
}

/// Only for the commands of old apps (`simple_repeater/MyMesh.cpp:850-866`).
fn confirm(ctx: &mut Ctx<'_, '_>, asked: &Asked, text: &Text<'_>) {
    let Some(client) = ctx.clients.get(asked.client) else {
        return;
    };
    let (TextKind::Plain, Some(link)) = (text.kind, asked.link) else {
        return;
    };
    let code = ack_code(text.acknowledged(), &client.key);
    let path = client.path;
    let way = match &path {
        Some(path) => Way::Direct(path.as_ref()),
        None => Way::Flood {
            region: asked.region,
            hash_size: asked.hash_size,
        },
    };
    let sending = Sending {
        owner: TxOwner::Reply,
        way,
        delay: ACK_DELAY,
        expects: TxExpects::Nothing,
        sign: false,
    };
    // Without room there is none, and the client sends the command again.
    if let Ok(slot) = reply::plain(ctx, PayloadType::Ack, &code.0, &sending)
        && let Some(row) = ctx.tx.rows.get_mut(slot)
    {
        row.link = link;
    }
}

/// At most [`HOOK_ACTIONS`] and [`FEW_ACTIONS`].
fn run(ctx: &mut Ctx<'_, '_>, asked: &Asked, role: Role, line: &str) {
    let origin = Origin::StockAdmin {
        client: asked.client,
        identity: asked.identity,
    };
    let mut reply = Reply::new("");
    let answered = hook!(
        ctx,
        HOOK_ACTIONS,
        command::on_line(origin, Some(asked.time), line, &mut reply)
    );
    match answered {
        Answered::Now(_) => finish(ctx, asked, role, &reply),
        Answered::Later(id) => {
            let mut places = ctx.m.server.commands.late.iter_mut();
            if let Some(free) = places.find(|place| place.is_none()) {
                *free = Some((id, *asked));
            }
        }
    }
    let confirm = Confirm::Command { number: None };
    hook!(ctx, FEW_ACTIONS, trial::on_confirm(confirm, origin));
}

/// The reply to a command that was not answered at once. No actions.
pub(super) fn on_command_done(ctx: &mut Ctx<'_, '_>, id: CommandId, reply: &Reply) {
    let mut late = ctx.m.server.commands.late.iter_mut();
    let asked = late.find_map(|place| place.take_if(|(late, _)| *late == id));
    if let Some((_, asked)) = asked
        && let Some(role) = role(ctx, asked.identity)
    {
        finish(ctx, &asked, role, reply);
    }
}

fn finish(ctx: &mut Ctx<'_, '_>, asked: &Asked, role: Role, reply: &Reply) {
    ctx.m.server.commands.last = Some((*asked, reply.clone()));
    send(ctx, asked, role, reply);
}

fn send(ctx: &mut Ctx<'_, '_>, asked: &Asked, role: Role, reply: &Reply) {
    if reply.as_str().is_empty() {
        return;
    }
    let mut time = ctx.time.unique(ctx.now);
    if time == Ok(asked.time) {
        // Apps show the two in the order of their times.
        time = ctx.time.unique(ctx.now);
    }
    let delay = match role {
        Role::Repeater => REPEATER_DELAY,
        Role::Sensor | Role::Chat => SENSOR_DELAY,
    };
    if let Ok(time) = time
        && let Ok(data) = build::cli_reply(time.0, reply.as_str().as_bytes())
    {
        let (context, kind) = (asked.context(ctx.now), PayloadType::TxtMsg);
        // Without room there is none, and the client can send the command again.
        let _ = reply::send(ctx, &context, kind, data.as_slice(), delay, false);
    }
}

#[cfg(test)]
impl Commands {
    /// Makes the last command one whose reply comes later.
    pub fn make_late(&mut self, id: CommandId) {
        let (asked, _) = self.last.take().unwrap();
        let free = self.late.iter_mut().find(|place| place.is_none());
        *free.unwrap() = Some((id, asked));
    }
}
