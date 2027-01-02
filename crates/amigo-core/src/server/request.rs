//! What others may ask, and the answers.

use core::fmt::{self, Write as _};

use amigo_proto::{AnonQuery, PathRef, PayloadType, PlainBuf, PublicKey, Request, SharedSecret};
use amigo_radio::{Db, Dbm, Duration, Instant, RadioState};

use super::limits::QUERIES;
use super::telemetry::Allowed;
use super::{Role, access, is_logged_in, newest_time, stock_admin};
use crate::core::{Ctx, Handled, Peer, Rx, RxOrigin};
use crate::neighbour::one_byte;
use crate::reply::{self, ReplyContext};
use crate::roles;
use crate::settings::RelayMode;
use crate::tables::Neighbours;
use crate::types::{
    ClientEntry, ClientId, ClientRole, ContactFlags, DropReason, EpochSecs, IdentitySlot,
    NeighbourRow, RegionId, Uptime,
};

/// `SERVER_RESPONSE_DELAY`, the same in all of MeshCore's programs.
pub(super) const RESPONSE_DELAY: Duration = Duration::from_millis(300);
/// The entries of one list of neighbours (`simple_repeater/MyMesh.cpp:422`).
const NEIGHBOUR_BYTES: usize = 130;

// ---- The layout of answers ----

/// An answer that grows by whole entries, up to what fits.
///
/// MeshCore sends nothing at all if the whole is too long.
#[derive(Debug)]
pub(super) struct Answer {
    bytes: PlainBuf,
    most: usize,
}

impl Answer {
    /// `most` counts the tag too. See [`ReplyContext::max_len`].
    pub fn new(tag: EpochSecs, most: usize) -> Self {
        let mut answer = Self {
            bytes: PlainBuf::new(),
            most,
        };
        answer.add(&tag.0.to_le_bytes());
        answer
    }

    /// Adds all of it, or nothing. Returns whether it did.
    pub fn add(&mut self, entry: &[u8]) -> bool {
        self.bytes.len() + entry.len() <= self.most && self.bytes.extend(entry).is_ok()
    }

    /// Cut at a whole character.
    fn add_text(&mut self, text: &str) {
        let room = self.most.saturating_sub(self.bytes.len());
        let fits = text.get(..text.floor_char_boundary(room));
        self.add(fits.unwrap_or_default().as_bytes());
    }

    pub fn as_slice(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

impl fmt::Write for Answer {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.add_text(text);
        Ok(())
    }
}

/// `simple_repeater/MyMesh.h:45-61`
#[derive(Clone, Copy, Debug, Default)]
struct Stats {
    battery_millivolts: u16,
    queued: u16,
    noise_floor: i16,
    last_rssi: i16,
    received: u32,
    sent: u32,
    tx_airtime: u32,
    uptime: u32,
    sent_flood: u32,
    sent_direct: u32,
    received_flood: u32,
    received_direct: u32,
    errors: u16,
    last_snr: i16,
    direct_repeats: u16,
    flood_repeats: u16,
    rx_airtime: u32,
    damaged: u32,
}

impl Stats {
    fn write(&self, answer: &mut Answer) {
        let mut bytes = PlainBuf::new();
        let fields: [&[u8]; 18] = [
            &self.battery_millivolts.to_le_bytes(),
            &self.queued.to_le_bytes(),
            &self.noise_floor.to_le_bytes(),
            &self.last_rssi.to_le_bytes(),
            &self.received.to_le_bytes(),
            &self.sent.to_le_bytes(),
            &self.tx_airtime.to_le_bytes(),
            &self.uptime.to_le_bytes(),
            &self.sent_flood.to_le_bytes(),
            &self.sent_direct.to_le_bytes(),
            &self.received_flood.to_le_bytes(),
            &self.received_direct.to_le_bytes(),
            &self.errors.to_le_bytes(),
            &self.last_snr.to_le_bytes(),
            &self.direct_repeats.to_le_bytes(),
            &self.flood_repeats.to_le_bytes(),
            &self.rx_airtime.to_le_bytes(),
            &self.damaged.to_le_bytes(),
        ];
        for field in fields {
            // 56 bytes, which always fit.
            let _ = bytes.extend(field);
        }
        answer.add(bytes.as_slice());
    }
}

/// `simple_repeater/MyMesh.cpp:345-360`. Clients without rights are left out.
fn access_list<'c>(answer: &mut Answer, clients: impl Iterator<Item = &'c ClientEntry>) {
    for client in clients.filter(|client| client.permissions.0 != 0) {
        let [a, b, c, d, e, f, ..] = client.key.0;
        if !answer.add(&[a, b, c, d, e, f, client.permissions.0]) {
            return;
        }
    }
}

/// Which neighbours somebody wants to know of (`simple_repeater/MyMesh.cpp:361-380`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NeighbourQuery {
    count: u8,
    offset: u16,
    order: u8,
    key_len: usize,
}

impl NeighbourQuery {
    fn parse(body: &[u8]) -> Option<Self> {
        let [0, count, low, high, order, key_len, ..] = *body else {
            return None;
        };
        Some(Self {
            count,
            offset: u16::from_le_bytes([low, high]),
            order,
            key_len: usize::from(key_len).min(size_of::<PublicKey>()),
        })
    }

    /// What comes first has the lowest. Any other order is that of the table.
    fn rank(&self, neighbour: &NeighbourRow) -> i64 {
        let heard = i64::from(neighbour.heard_at);
        let snr = i64::from(neighbour.snr.0);
        match self.order {
            0 => -heard,
            1 => heard,
            2 => -snr,
            3 => snr,
            _ => 0,
        }
    }

    fn write(&self, answer: &mut Answer, neighbours: &Neighbours<'_>, now: Instant) {
        let total = u16::try_from(neighbours.iter().count()).unwrap_or(u16::MAX);
        let now = Uptime::at(now).as_secs();
        let (mut entries, mut returned) = (Answer::empty(NEIGHBOUR_BYTES), 0_u16);
        entries.most = entries
            .most
            .min(answer.most.saturating_sub(answer.bytes.len() + 4));
        // One after the other, because there is no memory to sort them in.
        let mut last = None;
        for index in 0..u32::from(self.offset) + u32::from(self.count) {
            let ranked = neighbours.iter().enumerate();
            let ranked = ranked.map(|(row, neighbour)| ((self.rank(neighbour), row), neighbour));
            let next = ranked
                .filter(|(rank, _)| last.is_none_or(|last| *rank > last))
                .min_by_key(|(rank, _)| *rank);
            let Some((rank, neighbour)) = next else {
                break;
            };
            last = Some(rank);
            if index < self.offset.into() {
                continue;
            }
            let ago = now.saturating_sub(neighbour.heard_at).to_le_bytes();
            let mut entry = PlainBuf::new();
            let key = neighbour.key.0.get(..self.key_len).unwrap_or_default();
            let snr = one_byte(neighbour.snr).to_le_bytes();
            let parts = [key, &ago, &snr];
            if parts.iter().any(|part| entry.extend(part).is_err())
                || !entries.add(entry.as_slice())
            {
                break;
            }
            returned += 1;
        }
        answer.add(&total.to_le_bytes());
        answer.add(&returned.to_le_bytes());
        answer.add(entries.as_slice());
    }
}

impl Answer {
    /// Without a tag.
    const fn empty(most: usize) -> Self {
        Self {
            bytes: PlainBuf::new(),
            most,
        }
    }
}

/// `RegionMap.cpp:319-349`. A name without room is left out, and a shorter one can follow.
fn region_names<'n>(answer: &mut Answer, names: impl Iterator<Item = &'n str>) {
    let mut separator: &[u8] = b"";
    for name in names {
        let name = name.strip_prefix('#').unwrap_or(name);
        let mut entry = PlainBuf::new();
        if entry.extend(separator).is_ok()
            && entry.extend(name.as_bytes()).is_ok()
            && answer.add(entry.as_slice())
        {
            separator = b",";
        }
    }
}

// ---- Requests of clients ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Status,
    Telemetry,
    AccessList,
    Neighbours,
    Owner,
}

impl Kind {
    /// `simple_repeater/MyMesh.cpp:55-61`. `None` also for those of MeshCore that we do not know.
    const fn of(number: u8) -> Option<Self> {
        match number {
            0x01 => Some(Self::Status),
            0x03 => Some(Self::Telemetry),
            0x05 => Some(Self::AccessList),
            0x06 => Some(Self::Neighbours),
            0x07 => Some(Self::Owner),
            _ => None,
        }
    }
}

pub(super) fn on_request(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    peer: &Peer,
    role: Role,
    data: &[u8],
) -> Handled {
    let Ok(request) = Request::parse(data) else {
        return Handled::No;
    };
    let Some(kind) = Kind::of(request.kind) else {
        return Handled::No;
    };
    let client = peer
        .client
        .filter(|id| stock_admin(ctx) && ctx.clients.get(*id).is_some_and(is_logged_in));
    if let Some(client) = client {
        of_client(ctx, rx, peer, client, (role, kind), &request);
    } else if kind == Kind::Telemetry && role == Role::Chat {
        of_contact(ctx, rx, peer, &request);
    }
    Handled::Yes
}

fn of_client(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    peer: &Peer,
    id: ClientId,
    (role, kind): (Role, Kind),
    request: &Request<'_>,
) {
    let tag = EpochSecs(request.timestamp);
    let Some(client) = ctx.clients.get(id) else {
        return;
    };
    let newest = match role {
        Role::Repeater => client.last_request,
        Role::Sensor | Role::Chat => newest_time(client),
    };
    // Its own row has the path to it, not that of a contact with the same key.
    let peer = Peer {
        contact: None,
        ..*peer
    };
    let Some(context) = reply::context(ctx, rx, &peer) else {
        return;
    };
    if tag <= newest {
        return;
    }
    let mut answer = Answer::new(tag, context.max_len(PayloadType::Response));
    if !answer_client(ctx, client, (role, kind), request.body, &mut answer) {
        return;
    }
    let now = ctx.time.calendar(ctx.now);
    if let Some(client) = ctx.clients.get_mut(id) {
        client.last_request = tag;
        client.last_active = now;
    }
    if !rx.flood {
        access::forget_old_path(ctx, id);
    }
    access::save_times_later(ctx, id);
    send(ctx, &context, &answer);
}

/// Returns whether there is an answer.
fn answer_client(
    ctx: &Ctx<'_, '_>,
    client: &ClientEntry,
    (role, kind): (Role, Kind),
    body: &[u8],
    answer: &mut Answer,
) -> bool {
    let rights = client.permissions.role();
    match (kind, role) {
        (Kind::Telemetry, _) => {
            // The bits are those that are not wanted (`simple_repeater/MyMesh.cpp:322-343`).
            let wanted = Allowed(!body.first().copied().unwrap_or(0));
            let allowed = match (rights, role) {
                (ClientRole::Guest, _) => Allowed::BASE,
                // A shared password does not tell where the node is
                // (`simple_sensor/SensorMesh.cpp:218-220`).
                (_, Role::Sensor | Role::Chat) if client.shared_login => {
                    wanted.without(Allowed::LOCATION)
                }
                _ => wanted,
            };
            let telemetry = &ctx.m.server.telemetry;
            telemetry.write(answer, allowed, &ctx.health.board, ctx.now);
        }
        (Kind::AccessList, _) => {
            if rights != ClientRole::Admin || !matches!(body, [0, 0, ..]) {
                return false;
            }
            let clients = ctx.clients.iter().map(|(_, other)| other);
            let of_same = clients.filter(|other| other.identity == client.identity);
            access_list(answer, of_same);
        }
        (_, Role::Sensor | Role::Chat) => return false,
        (Kind::Status, Role::Repeater) => stats(ctx).write(answer),
        (Kind::Neighbours, Role::Repeater) => {
            let Some(query) = NeighbourQuery::parse(body) else {
                return false;
            };
            query.write(answer, ctx.neighbours, ctx.now);
        }
        (Kind::Owner, Role::Repeater) => {
            let _ = writeln!(answer, "{}", ctx.node.version);
            name_and_owner(ctx, client.identity, answer);
        }
    }
    true
}

fn stats(ctx: &Ctx<'_, '_>) -> Stats {
    let counters = &ctx.health.counters;
    let short = |count: u32| u16::try_from(count).unwrap_or(u16::MAX);
    let seconds = |time: Duration| u32::try_from(time.as_secs()).unwrap_or(u32::MAX);
    let repeats = |reason: DropReason| {
        let count = counters.dropped.get(reason as usize);
        short(count.copied().unwrap_or(0))
    };
    let noise_floor = match ctx.health.radio {
        RadioState::Ready { noise_floor, .. } => noise_floor,
        _ => None,
    };
    let (snr, rssi) = ctx.health.last_signal.unwrap_or((Db(0), Dbm(0)));
    Stats {
        battery_millivolts: ctx.health.board.battery_millivolts.unwrap_or(0),
        queued: ctx.tx.queued().into(),
        noise_floor: noise_floor.map_or(0, |Dbm(quarters)| quarters / 4),
        last_rssi: rssi.0 / 4,
        received: counters
            .received_flood
            .saturating_add(counters.received_direct),
        sent: counters.sent_flood.saturating_add(counters.sent_direct),
        tx_airtime: seconds(counters.tx_airtime),
        uptime: seconds(ctx.now.since(Instant::from_micros(0))),
        sent_flood: counters.sent_flood,
        sent_direct: counters.sent_direct,
        received_flood: counters.received_flood,
        received_direct: counters.received_direct,
        errors: counters.errors,
        last_snr: snr.0,
        direct_repeats: repeats(DropReason::DuplicateDirect),
        flood_repeats: repeats(DropReason::DuplicateFlood),
        rx_airtime: seconds(counters.rx_airtime),
        damaged: counters.damaged,
    }
}

fn name_and_owner(ctx: &Ctx<'_, '_>, slot: IdentitySlot, answer: &mut Answer) {
    let identity = ctx.cfg.settings().identity(slot);
    match ctx.cfg.ids().get(slot) {
        // The name that its adverts have.
        Some(keys) if identity.name.is_empty() => {
            for byte in keys.public().0.iter().take(4) {
                let _ = write!(answer, "{byte:02X}");
            }
        }
        _ => answer.add_text(identity.name.as_str()),
    }
    answer.add_text("\n");
    answer.add_text(identity.owner_info.as_str());
}

fn send(ctx: &mut Ctx<'_, '_>, context: &ReplyContext, answer: &Answer) {
    let (kind, data) = (PayloadType::Response, answer.as_slice());
    // Without room there is no answer, and the client asks again.
    let _ = reply::send(ctx, context, kind, data, RESPONSE_DELAY, false);
}

/// A chat node tells its contacts what their flags allow. It answers a request that is not newer
/// too, like MeshCore's (`companion_radio/MyMesh.cpp:626-670`).
fn of_contact(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, request: &Request<'_>) {
    let contact = peer.contact.and_then(|id| ctx.contacts.get(id));
    let Some(flags) = contact.map(|contact| contact.flags) else {
        return;
    };
    let unwanted = request.body.first().copied().unwrap_or(0);
    let of_flag = [
        (ContactFlags::TELEMETRY_BASE, 1),
        (ContactFlags::TELEMETRY_LOCATION, 2),
        (ContactFlags::TELEMETRY_ENVIRONMENT, 4),
    ];
    let bits = of_flag
        .into_iter()
        .filter(|(flag, _)| flags.contains(*flag));
    let allowed = Allowed(bits.fold(0, |all, (_, bit)| all | bit) & !unwanted);
    let Some(context) = reply::context(ctx, rx, peer) else {
        return;
    };
    if allowed.0 & Allowed::BASE.0 == 0 {
        return;
    }
    let most = context.max_len(PayloadType::Response);
    let mut answer = Answer::new(EpochSecs(request.timestamp), most);
    let telemetry = &ctx.m.server.telemetry;
    telemetry.write(&mut answer, allowed, &ctx.health.board, ctx.now);
    send(ctx, &context, &answer);
}

// ---- Questions of anybody ----

/// For a repeater, which answers only what came direct
/// (`simple_repeater/MyMesh.cpp:167-222,711-716`).
pub(super) fn on_query(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    slot: IdentitySlot,
    (from, secret): (&PublicKey, &SharedSecret),
    tag: EpochSecs,
    (query, reply_path): (AnonQuery, PathRef<'_>),
) {
    if rx.flood || rx.from == RxOrigin::Internal {
        return;
    }
    let context = reply::context_for_stranger(ctx, rx, from, secret, Some(reply_path));
    let Some(context) = context else {
        return;
    };
    if !ctx.m.server.queries.allow(QUERIES, ctx.now) {
        return;
    }
    let mut answer = Answer::new(tag, context.max_len(PayloadType::Response));
    answer.add(&ctx.time.calendar(ctx.now).0.to_le_bytes());
    match query {
        AnonQuery::Regions => {
            let regions = ctx.cfg.regions();
            let ids = regions.iter().map(|region| region.id);
            let ids = core::iter::once(RegionId::WILDCARD).chain(ids);
            let open = ids.filter(|id| regions.allows_floods(*id) == Some(true));
            region_names(&mut answer, open.filter_map(|id| regions.name(id)));
        }
        AnonQuery::Owner => name_and_owner(ctx, slot, &mut answer),
        AnonQuery::Basic => {
            let relays = roles::relay_mode(&ctx.m.roles, ctx.cfg.settings()) == RelayMode::On;
            answer.add(&[if relays { 0 } else { 0x80 }]);
        }
    }
    send(ctx, &context, &answer);
}
