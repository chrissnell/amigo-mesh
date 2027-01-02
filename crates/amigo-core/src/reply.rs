//! How packets are made, and how a reply finds its way back.
//!
//! The functions here put a packet in the outgoing table. They choose its priority, the codes of
//! its region and its encryption, remember it so that a copy is not taken for new, and give it
//! to our own other identity if it is for that one.
//!
//! If the secret is not known yet, the packet waits for it, and
//! [`send::on_secret`](crate::send::on_secret) is called before it goes on. The sender fills in
//! the rest of the [`TxRow`](crate::TxRow), such as the acknowledgements that it expects.
//!
//! The identity that sends follows from the receiver, see [`sender`].
//!
//! Nothing here calls another module or pushes an action, so every module may use it within its
//! own limit. If a full table makes a more urgent packet throw out another,
//! [`sched::on_timer`](crate::sched::on_timer) reports that later.
//!
//! Packets of our own go out on [`Link::LORA`], and replies on the link of their request.

use amigo_proto::build::{self, MAX_ANON, MAX_DATAGRAM, MAX_PATH_AND_EXTRA, PathExtra};
use amigo_proto::{
    AckCode, Addressed, Anon, BuildError, Group, Packet, PathBuf, PathHashSize, PathRef,
    PayloadBuf, PayloadType, PlainBuf, PublicKey, Route, SharedSecret, TransportCode, hash_input,
};
use amigo_radio::Duration;

use crate::config::EndpointKind;
use crate::core::{Ctx, Peer, Rx, RxOrigin};
use crate::crypto::{packet_hash, seal};
use crate::event::FailReason;
use crate::jobs::{self, Job};
use crate::region::reply_region;
use crate::sched;
use crate::tables::Full;
use crate::timing::{ZERO_HOP_PRIORITY, direct_priority, flood_priority};
use crate::types::{
    ChannelId, IdentitySlot, Link, PeerId, PendingReply, RegionChoice, SeenState, TxExpects,
    TxOwner, TxRow, TxSlot, TxState,
};

/// An acknowledgement with its two extra bytes.
const ACK: usize = 6;

/// How a packet is sent.
#[derive(Clone, Copy, Debug)]
pub struct Sending<'a> {
    pub owner: TxOwner,
    pub way: Way<'a>,
    /// Before it may go.
    pub delay: Duration,
    pub expects: TxExpects,
    /// The payload still needs our signature. Then the packet stays in
    /// [`TxState::Preparing`](crate::types::TxState::Preparing), not encrypted, and the
    /// signature is queued as a [`Job::Sign`](crate::jobs::Job::Sign). After that, [`finish`]
    /// completes it. [`TxRow::bytes`](crate::TxRow::bytes) says where the signature goes.
    ///
    /// For [`plain`], [`datagram`] and [`path_return`]. The others refuse it with
    /// [`FailReason::NotAllowed`].
    pub sign: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way<'a> {
    Flood {
        region: RegionChoice,
        /// For the path that it collects.
        hash_size: PathHashSize,
    },
    Direct(PathRef<'a>),
    /// Only to nodes in direct reach.
    ZeroHop,
}

/// The identity that writes to this receiver, and whose key belongs to the secret of the two: the
/// endpoint to a contact, the identity that a client belongs to, and to one of our own the other.
/// `None` if the row of the receiver is gone.
pub fn sender(ctx: &Ctx<'_, '_>, to: PeerId) -> Option<IdentitySlot> {
    match to {
        PeerId::Contact(id) => ctx.contacts.get(id).map(|_| IdentitySlot::Endpoint),
        PeerId::Client(id) => ctx.clients.get(id).map(|client| client.identity),
        PeerId::Own(IdentitySlot::Endpoint) => Some(IdentitySlot::Relay),
        PeerId::Own(IdentitySlot::Relay) => Some(IdentitySlot::Endpoint),
    }
}

/// A payload that is not encrypted: an acknowledgement, a discovery, a trace or an advert.
pub fn plain(
    ctx: &mut Ctx<'_, '_>,
    kind: PayloadType,
    payload: &[u8],
    sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    let row = draft(ctx, Link::LORA, None, kind, payload, sending)?;
    queue(ctx, row, sending.sign)
}

/// Encrypted for one node: a text, a request or an answer.
pub fn datagram(
    ctx: &mut Ctx<'_, '_>,
    to: PeerId,
    kind: PayloadType,
    data: &[u8],
    sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    to_peer(ctx, Link::LORA, to, kind, data, sending)
}

/// Tells a node the path by which its packet came, together with an answer or acknowledgement.
pub fn path_return(
    ctx: &mut Ctx<'_, '_>,
    to: PeerId,
    path: PathRef<'_>,
    extra: PathExtra<'_>,
    sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    let data = build::path_return(path, extra).map_err(|_| FailReason::TooLarge)?;
    datagram(ctx, to, PayloadType::Path, data.as_slice(), sending)
}

/// With our whole key in front, for a node that may not know us: a login or a question.
pub fn anonymous(
    ctx: &mut Ctx<'_, '_>,
    to: PeerId,
    data: &[u8],
    sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    if sending.sign {
        return Err(FailReason::NotAllowed);
    }
    datagram(ctx, to, PayloadType::AnonReq, data, sending)
}

/// Encrypted for a channel: a text or data.
pub fn group(
    ctx: &mut Ctx<'_, '_>,
    channel: ChannelId,
    kind: PayloadType,
    data: &[u8],
    sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    if sending.sign {
        return Err(FailReason::NotAllowed);
    }
    let row = ctx.cfg.channels().get(channel);
    let row = row.ok_or(FailReason::UnknownChannel)?;
    let mut buffer = PlainBuf::new();
    let sealed = seal(&row.secret, data, &mut buffer).map_err(|_| FailReason::TooLarge)?;
    let group = Group {
        channel: row.hash,
        sealed,
    };
    let payload = group.to_payload().map_err(|_| FailReason::TooLarge)?;
    plain(ctx, kind, payload.as_slice(), sending)
}

/// Completes a draft whose signature is in place now, or encrypts one again whose contents the
/// owner has changed for another attempt. If the secret is missing, the packet waits for it.
///
/// After an error, the row is as it was.
pub fn finish(ctx: &mut Ctx<'_, '_>, draft: TxSlot) -> Result<(), FailReason> {
    let row = ctx.tx.rows.get(draft).ok_or(FailReason::QueueFull)?;
    let Some(done) = complete(ctx, row)? else {
        let peer = row.peer.ok_or(FailReason::NoKey)?;
        return jobs::request(ctx, Job::Secret(peer)).map_err(|Full| FailReason::QueueFull);
    };
    remember(ctx, &done);
    if let Some(row) = ctx.tx.rows.get_mut(draft) {
        *row = done;
    }
    Ok(())
}

// ---- From the contents to the packet ----

fn to_peer(
    ctx: &mut Ctx<'_, '_>,
    link: Link,
    to: PeerId,
    kind: PayloadType,
    data: &[u8],
    sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    let key = jobs::key(ctx, to).filter(|_| sender(ctx, to).is_some());
    let key = key.ok_or(FailReason::UnknownContact)?;
    // Our other identity can also be a client of this one.
    let to = own(ctx, key).map_or(to, PeerId::Own);
    let row = draft(ctx, link, Some(to), kind, data, sending)?;
    queue(ctx, row, sending.sign)
}

/// Our identity with this key. A packet for it never goes on air.
fn own(ctx: &Ctx<'_, '_>, key: &PublicKey) -> Option<IdentitySlot> {
    let slot = ctx.cfg.ids().find(key.node_hash())?;
    let keys = ctx.cfg.ids().get(slot)?;
    (keys.public() == key).then_some(slot)
}

/// A row in [`TxState::Preparing`], see [`TxRow::bytes`].
fn draft(
    ctx: &Ctx<'_, '_>,
    link: Link,
    peer: Option<PeerId>,
    kind: PayloadType,
    data: &[u8],
    sending: &Sending<'_>,
) -> Result<TxRow, FailReason> {
    let (route, path, priority, region) = match sending.way {
        Way::Flood { region, hash_size } => {
            let route = ctx.cfg.regions().flood_route(region, kind, &[]);
            let route = match route.ok_or(FailReason::UnknownRegion)? {
                Route::TransportFlood(_) => Route::TransportFlood([TransportCode([0; 2]); 2]),
                route => route,
            };
            (
                route,
                PathRef::empty(hash_size),
                flood_priority(kind),
                region,
            )
        }
        Way::Direct(path) => (
            Route::Direct,
            path,
            direct_priority(kind),
            RegionChoice::None,
        ),
        Way::ZeroHop => (
            Route::Direct,
            PathRef::empty(PathHashSize::One),
            ZERO_HOP_PRIORITY,
            RegionChoice::None,
        ),
    };
    let packet = Packet::new(route, kind, path, data).map_err(|error| match error {
        BuildError::TooLarge => FailReason::TooLarge,
        _ => FailReason::NotAllowed,
    })?;
    Ok(TxRow {
        state: TxState::Preparing {
            not_before: ctx.now + sending.delay,
        },
        owner: sending.owner,
        link,
        priority,
        order: 0,
        peer,
        region,
        attempt: 0,
        attempts_left: 0,
        auto_route: false,
        expects: sending.expects,
        deadline: None,
        acks: [AckCode([0; 4]); 4],
        bytes: sched::write(&packet).ok_or(FailReason::TooLarge)?,
    })
}

/// Queues a draft, completed if nothing is missing.
fn queue(ctx: &mut Ctx<'_, '_>, draft: TxRow, sign: bool) -> Result<TxSlot, FailReason> {
    let peer = draft.peer;
    if !sign && let Some(done) = complete(ctx, &draft)? {
        let slot = sched::queue(ctx, done.clone())?;
        remember(ctx, &done);
        return Ok(slot);
    }
    let slot = sched::queue(ctx, draft)?;
    let job = match peer {
        Some(peer) if !sign => Job::Secret(peer),
        _ => Job::Sign(slot),
    };
    if let Err(Full) = jobs::request(ctx, job) {
        ctx.tx.rows.take(slot);
        return Err(FailReason::QueueFull);
    }
    Ok(slot)
}

/// The packet as it goes on air. `None` if the secret is not known yet.
fn complete(ctx: &Ctx<'_, '_>, draft: &TxRow) -> Result<Option<TxRow>, FailReason> {
    let TxState::Preparing { not_before } = draft.state else {
        return Err(FailReason::NotAllowed);
    };
    let packet = Packet::parse(draft.bytes.as_slice()).map_err(|_| FailReason::TooLarge)?;
    let payload = match draft.peer {
        Some(peer) => {
            let Some(secret) = jobs::secret(ctx, peer) else {
                return Ok(None);
            };
            let from = sender(ctx, peer).ok_or(FailReason::UnknownContact)?;
            let to = jobs::key(ctx, peer).ok_or(FailReason::UnknownContact)?;
            encrypt(ctx, from, to, secret, &packet)?
        }
        None => PayloadBuf::from_slice(packet.payload).map_err(|_| FailReason::TooLarge)?,
    };
    let payload = payload.as_slice();
    let route = if packet.route.is_flood() {
        let regions = ctx.cfg.regions();
        let route = regions.flood_route(draft.region, packet.payload_type, payload);
        route.ok_or(FailReason::UnknownRegion)?
    } else {
        packet.route
    };
    let packet = Packet {
        route,
        payload,
        ..packet
    };
    Ok(Some(TxRow {
        state: TxState::Waiting {
            not_before,
            blocked_since: None,
        },
        bytes: sched::write(&packet).ok_or(FailReason::TooLarge)?,
        ..draft.clone()
    }))
}

fn encrypt(
    ctx: &Ctx<'_, '_>,
    from: IdentitySlot,
    to: &PublicKey,
    secret: &SharedSecret,
    draft: &Packet<'_>,
) -> Result<PayloadBuf, FailReason> {
    let keys = ctx.cfg.ids().get(from).ok_or(FailReason::NoKey)?;
    let anonymous = draft.payload_type == PayloadType::AnonReq;
    let most = if anonymous { MAX_ANON } else { MAX_DATAGRAM };
    if draft.payload.len() > most {
        return Err(FailReason::TooLarge);
    }
    let mut buffer = PlainBuf::new();
    let sealed = seal(secret, draft.payload, &mut buffer).map_err(|_| FailReason::TooLarge)?;
    let to = to.node_hash();
    let payload = if anonymous {
        let from = *keys.public();
        Anon { to, from, sealed }.to_payload()
    } else {
        let from = keys.public().node_hash();
        Addressed { to, from, sealed }.to_payload()
    };
    payload.map_err(|_| FailReason::TooLarge)
}

/// So that a copy is not taken for new, nor for a packet of the other node if somebody sends it
/// back with its addresses exchanged.
fn remember(ctx: &mut Ctx<'_, '_>, row: &TxRow) {
    if let Some(PeerId::Own(_)) = row.peer {
        return;
    }
    let Ok(packet) = Packet::parse(row.bytes.as_slice()) else {
        return;
    };
    let hash = packet_hash(&hash_input::packet(&packet));
    ctx.seen.mark(&hash, SeenState::Own, ctx.now);
    if let (
        PayloadType::Path | PayloadType::Req | PayloadType::Response | PayloadType::TxtMsg,
        Ok(view),
    ) = (packet.payload_type, Addressed::parse(packet.payload))
    {
        ctx.sent.add(&view.sealed);
    }
}

// ---- Replies ----

/// What is needed to answer a packet when it is gone. Only the functions here make one, so the
/// parts always fit together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyContext {
    to: ReplyTo,
    link: Option<Link>,
    flooded: Option<PathBuf>,
    along: Option<PathBuf>,
    region: RegionChoice,
    hash_size: PathHashSize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplyTo {
    Peer(PeerId),
    /// The sender of an anonymous request. It has no row.
    Stranger {
        /// The identity that was asked.
        asked: IdentitySlot,
        key: PublicKey,
        secret: SharedSecret,
    },
}

impl ReplyContext {
    pub const fn to(&self) -> &ReplyTo {
        &self.to
    }

    /// `None` if our own other identity asked.
    pub const fn link(&self) -> Option<Link> {
        self.link
    }

    /// The path that the request came by, if it was flooded. The reply tells it to the sender.
    pub const fn flooded(&self) -> Option<&PathBuf> {
        self.flooded.as_ref()
    }

    /// The path that the request asks the reply to take.
    pub const fn along(&self) -> Option<&PathBuf> {
        self.along.as_ref()
    }

    /// For a flooded reply, like the next one. See [`PendingReply::region`].
    pub const fn region(&self) -> RegionChoice {
        self.region
    }

    pub const fn hash_size(&self) -> PathHashSize {
        self.hash_size
    }

    /// Most bytes that a reply of this kind can have.
    pub fn max_len(&self, kind: PayloadType) -> usize {
        match (&self.flooded, kind) {
            (Some(path), PayloadType::Response) => {
                MAX_PATH_AND_EXTRA.saturating_sub(path.as_ref().as_bytes().len())
            }
            (_, PayloadType::Ack) => ACK,
            _ => MAX_DATAGRAM,
        }
    }
}

impl From<&PendingReply> for ReplyContext {
    fn from(pending: &PendingReply) -> Self {
        Self {
            to: ReplyTo::Peer(pending.peer),
            link: pending.link,
            flooded: pending.flooded,
            along: None,
            region: pending.region,
            hash_size: pending.hash_size,
        }
    }
}

/// For a packet from somebody who has a row, or from our own other identity. `None` if the packet
/// was not for one of our identities.
pub fn context(ctx: &Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer) -> Option<ReplyContext> {
    let to = ReplyTo::Peer(peer.ids().next()?);
    new_context(ctx, rx, to, None)
}

/// For an anonymous request. `along` is the path that it asks the reply to take.
pub fn context_for_stranger(
    ctx: &Ctx<'_, '_>,
    rx: &Rx<'_>,
    key: &PublicKey,
    secret: &SharedSecret,
    along: Option<PathRef<'_>>,
) -> Option<ReplyContext> {
    let to = ReplyTo::Stranger {
        asked: rx.to?,
        key: *key,
        secret: secret.clone(),
    };
    new_context(ctx, rx, to, along)
}

fn new_context(
    ctx: &Ctx<'_, '_>,
    rx: &Rx<'_>,
    to: ReplyTo,
    along: Option<PathRef<'_>>,
) -> Option<ReplyContext> {
    // A chat node answers as it sends. The others answer as they were asked
    // (`RoutingPolicy.h:65-71`).
    let chat =
        rx.to? == IdentitySlot::Endpoint && ctx.node.profile.endpoint() == Some(EndpointKind::Chat);
    Some(ReplyContext {
        to,
        link: match rx.from {
            RxOrigin::Air(link) => Some(link),
            RxOrigin::Internal => None,
        },
        flooded: rx.flood.then(|| rx.path.into()),
        along: along.map(PathBuf::from),
        region: match chat {
            true => RegionChoice::Default,
            false => reply_region(rx.region),
        },
        hash_size: match chat {
            true => ctx.cfg.settings().path_hash_size(),
            false => rx.path.hash_size(),
        },
    })
}

/// Sends a reply by the way that MeshCore would take (`RoutingPolicy.h:40-45`). `sign` is as in
/// [`Sending::sign`]. The packet belongs to [`TxOwner::Reply`].
///
/// An answer or acknowledgement to a flood goes in a returned path. A text never does
/// (`simple_repeater/MyMesh.cpp:886-892`).
pub fn send(
    ctx: &mut Ctx<'_, '_>,
    context: &ReplyContext,
    kind: PayloadType,
    data: &[u8],
    delay: Duration,
    sign: bool,
) -> Result<TxSlot, FailReason> {
    if data.len() > context.max_len(kind) {
        return Err(FailReason::TooLarge);
    }
    let key = match &context.to {
        ReplyTo::Peer(peer) => jobs::key(ctx, *peer),
        ReplyTo::Stranger { key, .. } => Some(key),
    };
    if let Some(slot) = key.and_then(|key| own(ctx, key)) {
        return send_to_own(ctx, slot, kind, data, delay, sign);
    }
    let flood = Way::Flood {
        region: context.region,
        hash_size: context.hash_size,
    };
    let known = known_path(ctx, &context.to);
    let (link, returned) = match context.link {
        Some(link) => (link, context.flooded.as_ref()),
        None => (Link::LORA, None),
    };
    let returned = returned.and_then(|path| match kind {
        PayloadType::Response => Some((path, PathExtra::Response(data))),
        PayloadType::Ack => Some((path, PathExtra::Ack(data))),
        _ => None,
    });
    let way = if context.link.is_none() {
        Way::ZeroHop
    } else if returned.is_some() {
        flood
    } else {
        let path = context.along.as_ref().or(known.as_ref());
        path.map_or(flood, |path| Way::Direct(path.as_ref()))
    };
    let sending = Sending {
        owner: TxOwner::Reply,
        way,
        delay,
        expects: TxExpects::Nothing,
        sign,
    };
    let with_path;
    let (kind, data) = match returned {
        Some((path, extra)) => {
            with_path =
                build::path_return(path.as_ref(), extra).map_err(|_| FailReason::TooLarge)?;
            (PayloadType::Path, with_path.as_slice())
        }
        None => (kind, data),
    };
    if kind == PayloadType::Ack {
        let row = draft(ctx, link, None, kind, data, &sending)?;
        return queue(ctx, row, sign);
    }
    match &context.to {
        ReplyTo::Peer(peer) => to_peer(ctx, link, *peer, kind, data, &sending),
        ReplyTo::Stranger { .. } if sign => Err(FailReason::NotAllowed),
        ReplyTo::Stranger { asked, key, secret } => {
            // Nobody keeps the secret, so it is used at once.
            let row = draft(ctx, link, None, kind, data, &sending)?;
            let plain = Packet::parse(row.bytes.as_slice()).map_err(|_| FailReason::TooLarge)?;
            let payload = encrypt(ctx, *asked, key, secret, &plain)?;
            let row = draft(ctx, link, None, kind, payload.as_slice(), &sending)?;
            queue(ctx, row, false)
        }
    }
}

/// A reply to our own other identity.
fn send_to_own(
    ctx: &mut Ctx<'_, '_>,
    slot: IdentitySlot,
    kind: PayloadType,
    data: &[u8],
    delay: Duration,
    sign: bool,
) -> Result<TxSlot, FailReason> {
    let sending = Sending {
        owner: TxOwner::Reply,
        way: Way::ZeroHop,
        delay,
        expects: TxExpects::Nothing,
        sign,
    };
    let to = PeerId::Own(slot);
    if kind == PayloadType::Ack {
        // By itself it names no receiver, and would go on air.
        let path = PathRef::empty(PathHashSize::One);
        return path_return(ctx, to, path, PathExtra::Ack(data), &sending);
    }
    datagram(ctx, to, kind, data, &sending)
}

/// The path to a node in its row, also for a stranger who has one.
fn known_path(ctx: &Ctx<'_, '_>, to: &ReplyTo) -> Option<PathBuf> {
    let client = |id| ctx.clients.get(id)?.path;
    match to {
        ReplyTo::Peer(PeerId::Contact(id)) => ctx.contacts.get(*id)?.path,
        ReplyTo::Peer(PeerId::Client(id)) => client(*id),
        ReplyTo::Peer(PeerId::Own(_)) => None,
        ReplyTo::Stranger { asked, key, .. } => client(ctx.clients.find(*asked, key)?),
    }
}

#[cfg(test)]
mod tests;
