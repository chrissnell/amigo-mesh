//! Messages to and from applications.
//!
//! [`envelope`] has the layouts. This module delivers, answers and remembers. Whatever is special
//! about signed commands is in [`signer`].
//!
//! A request is delivered once. Its sender repeats it until it hears an answer, so the last
//! answers are kept, and a repeat gets the same one again.

use core::num::NonZeroU32;

use amigo_proto::build::{self, MAX_DATAGRAM, MAX_GROUP_DATA};
use amigo_proto::{
    BuildError, GroupData, GroupText, NodeType, PayloadType, PlainBuf, Position, PublicKey, Text,
    TextKind, TraceHashSize,
};
use amigo_radio::{Duration, Instant};
use rand_chacha::rand_core::Rng;

use crate::change::Config;
use crate::config::BootState;
use crate::core::{Ctx, Peer, Rx};
use crate::envelope::{
    self, ChannelData, PORT_DATA_TYPE, Reply, Request, Status, Unreadable, is_greater,
};
use crate::event::{
    Action, Addressing, Area, Body, Delivery, DeliveryBody, Destination, FailReason, Outcome,
    PersistClass, RecordKey, ReplyRequest, SendRequest, Sender,
};
use crate::limits::{PENDING_REPLIES, PORTS, REPLY_TIME};
use crate::neighbour::{keep, unproven};
use crate::reply::{self, ReplyContext};
use crate::send::Release;
use crate::signer;
use crate::tables::{Clients, Contacts};
use crate::types::{
    ChannelId, ClientRole, ContactRow, EpochSecs, IdentityKeys, IdentitySlot, InboxKind, InboxRow,
    InboxSender, PeerId, PendingReply, PersistOwner, Port, ReplyHandle, RowStore, ShortBytes, Slot,
    Trust, TxSlot,
};

/// Before an answer may go (`simple_sensor/SensorMesh.cpp:44`).
pub(crate) const REPLY_DELAY: Duration = Duration::from_millis(300);

/// Whether a text is delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextResult {
    Accepted,
    /// It is not confirmed, so its sender does not believe that somebody has read it.
    Refused,
}

/// What came in a channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupMessage<'a> {
    Text(GroupText<'a>),
    Data(GroupData<'a>),
}

/// The contents of a message of ours, before encryption.
#[derive(Clone, Debug)]
pub struct Encoded {
    pub kind: PayloadType,
    /// For a request, the tag that the answer repeats comes first, 4 bytes long.
    pub data: PlainBuf,
    /// For [`Sending::sign`](crate::reply::Sending::sign).
    pub sign: bool,
}

/// What an answer to a request of ours means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The request has ended like this. If it is `Replied`, its row is in the inbox already.
    End(Outcome),
    /// It counts only if its signature is good, and that is being checked. The request goes on
    /// waiting, and [`send::end`](crate::send::end) ends it if the signature is good.
    Checking,
    /// It cannot be read, so the request goes on waiting.
    Invalid,
}

// ---- State ----

/// What this module keeps.
#[derive(Debug)]
pub struct State {
    /// An application takes texts.
    texts: bool,
    ports: [Option<PortRow>; PORTS],
    /// Requests that were delivered and not answered, and commands that are being saved.
    pending: RowStore<PendingReply, PENDING_REPLIES>,
    /// When the first of them has waited long enough.
    due: Option<Instant>,
    /// The last answers. The newest takes the place of the oldest.
    answered: [Option<Answered>; PENDING_REPLIES],
    next_answered: usize,
    /// The time of the last request from each of our own identities, which has no row for it.
    own_requests: [EpochSecs; 2],
    /// Of the last data to a channel. `None` before the first, which begins anywhere.
    counter: Option<u32>,
}

/// See [`Event::PortRoom`](crate::Event::PortRoom).
#[derive(Clone, Copy, Debug)]
struct PortRow {
    port: Port,
    /// Places for signed commands. `None` if nobody takes them.
    room: Option<u8>,
    signed_only: bool,
}

/// An answer, for a repeated request.
#[derive(Clone, Debug)]
struct Answered {
    peer: PeerId,
    tag: u32,
    status: Status,
    more: bool,
    data: ShortBytes<{ envelope::reply_data(MAX_DATAGRAM) }>,
}

impl State {
    pub fn new(_boot: &BootState, _now: Instant) -> Self {
        Self {
            texts: false,
            ports: [None; PORTS],
            pending: RowStore::new(),
            due: None,
            answered: [const { None }; PENDING_REPLIES],
            next_answered: 0,
            own_requests: [EpochSecs(0); 2],
            counter: None,
        }
    }

    fn port(&self, port: Port) -> Option<&PortRow> {
        self.ports.iter().flatten().find(|row| row.port == port)
    }

    /// After every change of the table.
    fn find_due(&mut self) {
        let rows = self.pending.rows();
        let times = rows.values().iter().flatten().map(|row| row.until);
        self.due = times.filter(|until| *until != SAVING).min();
    }

    fn own_request(&mut self, slot: IdentitySlot) -> &mut EpochSecs {
        let [endpoint, relay] = &mut self.own_requests;
        match slot {
            IdentitySlot::Endpoint => endpoint,
            IdentitySlot::Relay => relay,
        }
    }
}

/// In [`PendingReply::until`], while the number of the command is being saved.
const SAVING: Instant = Instant::from_micros(u64::MAX);

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(state: &State) -> Option<Instant> {
    state.due
}

/// Does one thing that is due.
pub fn on_timer(ctx: &mut Ctx<'_, '_>) {
    let now = ctx.now;
    let rows = ctx.m.app.pending.rows();
    let over = rows
        .iter()
        .find_map(|(slot, row)| (row.until <= now).then_some(slot));
    if let Some(slot) = over {
        finish(ctx, slot, Status::Received, &[], false);
    }
}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(_ctx: &mut Ctx<'_, '_>, _area: Area) {}

/// See [`Event::PortRoom`](crate::Event::PortRoom). No actions.
pub fn on_port_room(ctx: &mut Ctx<'_, '_>, port: Port, room: Option<u8>, signed_only: bool) {
    let rows = &mut ctx.m.app.ports;
    let is_it = |row: &Option<PortRow>| row.is_some_and(|row| row.port == port);
    let place = match rows.iter().position(is_it) {
        Some(at) => rows.get_mut(at),
        None => rows.iter_mut().find(|row| row.is_none()),
    };
    if let Some(place) = place {
        let anybody = room.is_some() || !signed_only;
        *place = anybody.then_some(PortRow {
            port,
            room,
            signed_only,
        });
    }
}

/// See [`Event::TextListeners`](crate::Event::TextListeners). No actions.
pub fn on_text_listeners(ctx: &mut Ctx<'_, '_>, any: bool) {
    ctx.m.app.texts = any;
}

// ---- Sending ----

/// Makes the contents of a [`Body::Port`](crate::event::Body::Port),
/// [`Body::Signed`](crate::event::Body::Signed) or
/// [`Body::ChannelData`](crate::event::Body::ChannelData), and checks their length. Called by
/// [`send::on_send`](crate::send::on_send) when the message is really sent, because this takes
/// its timestamp and number. No actions.
pub fn encode(ctx: &mut Ctx<'_, '_>, request: &SendRequest<'_>) -> Result<Encoded, FailReason> {
    encode_release(ctx, request, &mut Release::default())
}

/// [`encode`] for a message that was held. No actions.
///
/// In a later release of a held message, data has the same time, so its receiver knows it. A
/// command has the same number, and is never carried out twice because of that. Its time is a new
/// one: the receiver says nothing to a command that is older than the last request, and could not
/// say that the number is too low. The signature does not cover the time.
pub fn encode_release(
    ctx: &mut Ctx<'_, '_>,
    request: &SendRequest<'_>,
    release: &mut Release,
) -> Result<Encoded, FailReason> {
    let (port, bytes, want_reply, sign) = match request.body {
        Body::Port {
            port,
            bytes,
            want_reply,
        } => (port, bytes, want_reply, false),
        Body::Signed {
            port,
            bytes,
            want_reply,
        } => (port, bytes, want_reply, true),
        Body::ChannelData {
            data_type,
            port,
            bytes,
        } => return encode_for_channel(ctx, data_type, port, bytes),
        _ => return Err(FailReason::NotAllowed),
    };
    match port {
        Port::ADMIN if !sign => return Err(FailReason::Refused),
        Port::ADMIN => {}
        port if port < Port::FIRST_FREE => return Err(FailReason::NotAllowed),
        _ => {}
    }
    let Destination::Contact(to) = request.to else {
        return Err(FailReason::NotAllowed);
    };
    let from = ctx.cfg.ids().get(request.from).ok_or(FailReason::NoKey)?;
    let mut message = Request {
        tag: 0,
        port,
        want_reply,
        from_greater: is_greater(from.public(), &to),
        number: sign.then_some(0),
        data: bytes,
    };
    // Before the time and the number, which are used up.
    message.encode().map_err(too_large)?;
    if sign {
        let time = ctx.time.unique(ctx.now)?;
        let kept = release.stamp.map(NonZeroU32::get);
        let number = kept.unwrap_or_else(|| signer::next_number(ctx, &to, time));
        release.stamp = NonZeroU32::new(number);
        (message.tag, message.number) = (time.0, Some(number));
    } else {
        message.tag = release.time(ctx)?.0;
    }
    let mut data = message.encode().map_err(too_large)?;
    if let Some(extra) = release.extra().filter(|_| !sign) {
        // Behind the length that it says, where the receiver does not look.
        data.extend(&[extra]).map_err(too_large)?;
    }
    Ok(Encoded {
        kind: PayloadType::Req,
        data,
        sign,
    })
}

fn encode_for_channel(
    ctx: &mut Ctx<'_, '_>,
    data_type: u16,
    port: Option<Port>,
    bytes: &[u8],
) -> Result<Encoded, FailReason> {
    let with_port;
    let data = match port {
        None => Some(bytes),
        // Receivers look for a port only in data of this type.
        Some(port) if data_type != PORT_DATA_TYPE || port < Port::FIRST_FREE => {
            return Err(FailReason::NotAllowed);
        }
        Some(port) => {
            let mut message = ChannelData {
                port,
                counter: 0,
                data: bytes,
            };
            message.encode().map_err(too_large)?;
            let last = ctx.m.app.counter.unwrap_or_else(|| ctx.rng.next_u32());
            message.counter = last.wrapping_add(1);
            ctx.m.app.counter = Some(message.counter);
            with_port = message.encode().map_err(too_large)?;
            Some(with_port.as_slice())
        }
    };
    let data = data.filter(|data| data.len() <= MAX_GROUP_DATA);
    let data = data.ok_or(FailReason::TooLarge)?;
    Ok(Encoded {
        kind: PayloadType::GrpData,
        data: build::group_data(data_type, data).map_err(too_large)?,
        sign: false,
    })
}

fn too_large(_: BuildError) -> FailReason {
    FailReason::TooLarge
}

/// Writes the number of another attempt into a request that [`encode`] has made, so that relays
/// do not take it for a copy. The tag and a signature stay as they are.
pub fn next_attempt(data: &mut [u8], attempt: u8) {
    envelope::set_attempt(data, attempt);
}

/// Reads the answer to a request that [`encode`] has made. Called by
/// [`send::on_response`](crate::send::on_response), with the packet of the request. At most one
/// action.
pub fn read_answer(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    peer: &Peer,
    request: TxSlot,
    data: &[u8],
) -> Answer {
    let Some(reply) = Reply::parse(data) else {
        return Answer::Invalid;
    };
    let failed = |why| Answer::End(Outcome::Failed(why));
    match reply.status {
        // This very command was accepted before, and only the answer was lost.
        Status::Received | Status::Repeat => Answer::End(Outcome::Delivered),
        Status::NoListener => failed(FailReason::NoListener),
        Status::Refused => failed(FailReason::Refused),
        Status::Busy => failed(FailReason::Busy),
        Status::BadVersion => failed(FailReason::BadVersion),
        Status::Stale => signer::on_stale(ctx, rx, peer, request, &reply),
        Status::Reply => {
            let kind = InboxKind::Response { more: reply.more };
            let row = message(ctx, rx, peer, kind, reply.data);
            let row = row.map(|row| InboxRow {
                tag: reply.tag,
                admin_session: false,
                ..row
            });
            // Without room, the next attempt asks again.
            match row.and_then(|row| keep(ctx, row)) {
                Some(slot) => Answer::End(Outcome::Replied(slot)),
                None => Answer::Invalid,
            }
        }
    }
}

// ---- Requests ----

/// A request that [`server`](crate::server) did not take, to the endpoint or from a client of
/// either identity. Signed commands come this way too. `data` still has its padding. At most
/// [`MANY_ACTIONS`](crate::core::MANY_ACTIONS).
pub fn on_request(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, data: &[u8]) {
    let ours = rx.to.and_then(|slot| ctx.cfg.ids().get(slot));
    let Some(ours) = ours.map(IdentityKeys::public) else {
        return;
    };
    let from_greater = is_greater(&peer.key, ours);
    let (request, signature) = match Request::parse(data) {
        Ok(request) => request,
        Err(Unreadable::Version {
            tag,
            from_greater: said,
        }) => {
            if said == from_greater {
                refuse(ctx, rx, peer, tag, Status::BadVersion);
            }
            return;
        }
        // Like MeshCore, which has nothing to say about a type that it does not know.
        Err(Unreadable::Malformed) => return,
    };
    // Otherwise it is one of ours that somebody has sent back. And no sender has this time.
    if request.from_greater != from_greater || request.tag == 0 {
        return;
    }
    if repeat_answer(ctx, rx, peer, request.tag) {
        return;
    }
    if signature.is_some() {
        signer::on_command(ctx, rx, peer, &request);
    } else {
        on_data(ctx, rx, peer, &request);
    }
}

/// Data without a signature.
fn on_data(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, request: &Request<'_>) {
    let (time, last) = (EpochSecs(request.tag), last_request(ctx, peer));
    if time < last {
        return;
    }
    if time == last {
        // It was delivered, but that is too long ago to know the answer.
        refuse(ctx, rx, peer, request.tag, Status::Received);
        return;
    }
    let refused = match ctx.m.app.port(request.port) {
        _ if request.port == Port::ADMIN => Some(Status::Refused),
        None => Some(Status::NoListener),
        Some(row) if row.signed_only => Some(Status::Refused),
        Some(_) => None,
    };
    if let Some(status) = refused {
        refuse(ctx, rx, peer, request.tag, status);
        return;
    }
    let row = message(ctx, rx, peer, InboxKind::Port(request.port), request.data);
    let Some(row) = row.filter(|_| has_inbox(ctx)) else {
        refuse(ctx, rx, peer, request.tag, Status::Busy);
        return;
    };
    let reply = if request.want_reply {
        let Some(handle) = reserve(ctx, rx, peer, request) else {
            refuse(ctx, rx, peer, request.tag, Status::Busy);
            return;
        };
        on_delivered(ctx, handle.row, ctx.now + REPLY_TIME);
        Some(handle)
    } else {
        None
    };
    let row = InboxRow {
        sent_at: Some(time),
        tag: request.tag,
        reply,
        ..row
    };
    if let Some(slot) = keep(ctx, row) {
        ctx.out.push(Action::Deliver(slot));
    }
    use_time(ctx, peer, time);
    if reply.is_none()
        && let Some(context) = reply::context(ctx, rx, peer)
    {
        let to = peer.ids().next();
        remember(ctx, to, request.tag, Status::Received, &[], false);
        let _ = answer(ctx, &context, request.tag, Status::Received, &[], false);
    }
}

/// Time in the newest request of this node, by its clock.
pub(crate) fn last_request(ctx: &mut Ctx<'_, '_>, peer: &Peer) -> EpochSecs {
    let contact = peer.contact.and_then(|id| ctx.contacts.get(id));
    let client = peer.client.and_then(|id| ctx.clients.get(id));
    let times = [
        contact.map(|contact| contact.last_request),
        client.map(|client| client.last_request),
        peer.own.map(|slot| *ctx.m.app.own_request(slot)),
    ];
    times.into_iter().flatten().max().unwrap_or_default()
}

/// Uses up the time of a request, so that a copy of it is refused later. Two actions at most.
pub(crate) fn use_time(ctx: &mut Ctx<'_, '_>, peer: &Peer, time: EpochSecs) {
    let (owner, class) = (PersistOwner::Signer, PersistClass::Lazy);
    if let Some(id) = peer.contact
        && let Some(contact) = ctx.contacts.get_mut(id)
    {
        contact.last_request = contact.last_request.max(time);
        ctx.persist(owner, RecordKey::Contact(ContactRow(id.index())), class);
    }
    if let Some(id) = peer.client
        && let Some(client) = ctx.clients.get_mut(id)
    {
        client.last_request = client.last_request.max(time);
        ctx.persist(owner, RecordKey::Replay, PersistClass::Prompt);
    }
    if let Some(slot) = peer.own {
        let last = ctx.m.app.own_request(slot);
        *last = time.max(*last);
    }
}

/// Whether a signed command for this port can be delivered, beside those that are being saved.
pub(crate) fn takes_command(ctx: &Ctx<'_, '_>, port: Port) -> Result<(), Status> {
    if port == Port::ADMIN {
        return Ok(());
    }
    let room = ctx.m.app.port(port).and_then(|row| row.room);
    let room = room.ok_or(Status::NoListener)?;
    let waiting = signer::waiting_for(ctx, port);
    if usize::from(room) > waiting {
        Ok(())
    } else {
        Err(Status::Busy)
    }
}

/// A signed command was delivered to this port.
pub(crate) fn use_room(ctx: &mut Ctx<'_, '_>, port: Port) {
    let rows = &mut ctx.m.app.ports;
    let row = rows.iter_mut().flatten().find(|row| row.port == port);
    if let Some(room) = row.and_then(|row| row.room.as_mut()) {
        *room = room.saturating_sub(1);
    }
}

// ---- Answers ----

/// An application answers a request.
pub fn on_reply(ctx: &mut Ctx<'_, '_>, reply: &ReplyRequest<'_>) {
    if awaits_reply(&ctx.m.app, reply.to) {
        finish(ctx, reply.to.row, Status::Reply, reply.bytes, false);
    }
}

/// Whether this request is delivered and its answer would still be sent.
pub fn awaits_reply(state: &State, to: ReplyHandle) -> bool {
    let row = state.pending.get(to.row);
    row.is_some_and(|row| row.until != SAVING)
}

/// Keeps what is needed to answer a request. Until [`on_delivered`], it has no time limit. `None`
/// if there is no room.
pub(crate) fn reserve(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    peer: &Peer,
    request: &Request<'_>,
) -> Option<ReplyHandle> {
    let context = reply::context(ctx, rx, peer)?;
    let limit = reply_limit(&context);
    let identity = rx.to?;
    let pending = PendingReply {
        peer: peer.ids().next()?,
        identity,
        link: context.link(),
        port: request.port,
        tag: request.tag,
        limit,
        until: SAVING,
        flooded: context.flooded().copied(),
        region: context.region(),
        hash_size: context.hash_size(),
        want_reply: request.want_reply,
    };
    let mut rows = ctx.m.app.pending.rows();
    let free = (0..=u8::MAX)
        .zip(rows.values())
        .find_map(|(index, row)| row.is_none().then_some(index))?;
    Some(ReplyHandle {
        row: rows.put(free, pending)?,
        identity,
        limit,
    })
}

/// The time to answer starts.
pub(crate) fn on_delivered(ctx: &mut Ctx<'_, '_>, row: Slot<PendingReply>, until: Instant) {
    let state = &mut ctx.m.app;
    if let Some(row) = state.pending.rows().get_mut(row) {
        row.until = until;
    }
    state.find_due();
}

pub(crate) fn pending<'c>(
    ctx: &'c Ctx<'_, '_>,
    row: Slot<PendingReply>,
) -> Option<&'c PendingReply> {
    ctx.m.app.pending.get(row)
}

/// Frees the row without an answer.
pub(crate) fn forget(ctx: &mut Ctx<'_, '_>, row: Slot<PendingReply>) -> Option<PendingReply> {
    let state = &mut ctx.m.app;
    let pending = state.pending.rows().take(row);
    state.find_due();
    pending
}

/// Answers a request, and frees its row. The answer is cut if it is too long.
pub(crate) fn finish(
    ctx: &mut Ctx<'_, '_>,
    row: Slot<PendingReply>,
    status: Status,
    data: &[u8],
    more: bool,
) -> Option<TxSlot> {
    let pending = forget(ctx, row)?;
    // The request can be sent again after this one.
    if status != Status::Busy {
        remember(ctx, Some(pending.peer), pending.tag, status, data, more);
    }
    let context = ReplyContext::from(&pending);
    // Without room or without the sender's row, nothing is sent. He asks again.
    answer(ctx, &context, pending.tag, status, data, more).ok()
}

/// Answers a request that has no row.
pub(crate) fn refuse(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    peer: &Peer,
    tag: u32,
    status: Status,
) -> Option<TxSlot> {
    let context = reply::context(ctx, rx, peer)?;
    answer(ctx, &context, tag, status, &[], false).ok()
}

/// The most data in an answer that goes this way.
pub fn reply_limit(request: &ReplyContext) -> u8 {
    let limit = envelope::reply_data(request.max_len(PayloadType::Response));
    u8::try_from(limit.min(envelope::reply_data(MAX_DATAGRAM))).unwrap_or(u8::MAX)
}

fn answer(
    ctx: &mut Ctx<'_, '_>,
    context: &ReplyContext,
    tag: u32,
    status: Status,
    data: &[u8],
    more: bool,
) -> Result<TxSlot, FailReason> {
    let fits = data.get(..reply_limit(context).into());
    let reply = Reply {
        tag,
        status,
        more: more || fits.is_some_and(|fits| fits.len() < data.len()),
        data: fits.unwrap_or(data),
    };
    let mut data = reply.encode().map_err(too_large)?;
    let kind = PayloadType::Response;
    // Makes a repeat of it another packet, or relays would drop that as a copy. It is behind the
    // length that the answer says. The longest answers have no room for it.
    if data.as_slice().len() < context.max_len(kind).min(MAX_DATAGRAM) {
        let mut random = [0];
        ctx.rng.fill_bytes(&mut random);
        data.extend(&random).map_err(too_large)?;
    }
    reply::send(ctx, context, kind, data.as_slice(), REPLY_DELAY, false)
}

fn remember(
    ctx: &mut Ctx<'_, '_>,
    peer: Option<PeerId>,
    tag: u32,
    status: Status,
    data: &[u8],
    more: bool,
) {
    let most = envelope::reply_data(MAX_DATAGRAM).min(data.len());
    let answered = peer.and_then(|peer| {
        Some(Answered {
            peer,
            tag,
            status,
            more: more || most < data.len(),
            data: ShortBytes::new(data.get(..most)?)?,
        })
    });
    let state = &mut ctx.m.app;
    if let Some(oldest) = state.answered.get_mut(state.next_answered) {
        *oldest = answered;
    }
    state.next_answered = (state.next_answered + 1) % PENDING_REPLIES;
}

/// Whether the request with this tag waits for its answer, or for its number to be saved.
pub(crate) fn is_pending(ctx: &mut Ctx<'_, '_>, peer: &Peer, tag: u32) -> bool {
    let rows = ctx.m.app.pending.rows();
    let mut rows = rows.values().iter().flatten();
    rows.any(|row| row.tag == tag && peer.is(row.peer))
}

/// If this request was delivered before, its sender gets the answer once more, or none yet.
pub(crate) fn repeat_answer(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, tag: u32) -> bool {
    if is_pending(ctx, peer, tag) {
        return true;
    }
    let is_it = |answered: &&Answered| answered.tag == tag && peer.is(answered.peer);
    let Some(known) = ctx.m.app.answered.iter().flatten().find(is_it).cloned() else {
        return false;
    };
    if let Some(context) = reply::context(ctx, rx, peer) {
        let (status, data) = (known.status, known.data.as_slice());
        let _ = answer(ctx, &context, tag, status, data, known.more);
    }
    true
}

// ---- Deliveries ----

pub(crate) fn has_inbox(ctx: &Ctx<'_, '_>) -> bool {
    ctx.inbox.values().iter().any(Option::is_none)
}

/// A row for something that this node has sent to us alone.
pub(crate) fn message(
    ctx: &Ctx<'_, '_>,
    rx: &Rx<'_>,
    peer: &Peer,
    kind: InboxKind,
    data: &[u8],
) -> Option<InboxRow> {
    Some(InboxRow {
        trust: Trust::Contact,
        from: InboxSender::Peer(peer.ids().next()?),
        admin_session: is_admin(ctx, peer),
        ..unproven(rx, rx.to?, kind, data)?
    })
}

/// Whether it is a contact who is logged in here as admin.
fn is_admin(ctx: &Ctx<'_, '_>, peer: &Peer) -> bool {
    let client = peer.client.and_then(|id| ctx.clients.get(id));
    ctx.cfg.settings().access.stock_admin
        && peer.contact.is_some()
        && client.is_some_and(|client| client.permissions.role() == ClientRole::Admin)
}

/// The first copy of a text to the endpoint that [`server`](crate::server) did not take.
pub fn on_text(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, text: &Text<'_>) -> TextResult {
    let kind = match text.kind {
        // An answer to a command of ours is never confirmed, so nobody is misled.
        TextKind::CliData => InboxKind::CommandReply,
        _ if !ctx.m.app.texts => return TextResult::Refused,
        TextKind::Plain => InboxKind::Text,
        TextKind::Signed => InboxKind::RoomText,
        TextKind::CliCommand | TextKind::Other(_) => return TextResult::Refused,
    };
    let author = text.author.unwrap_or_default();
    let mut data = PlainBuf::new();
    let author = if kind == InboxKind::RoomText {
        &author[..]
    } else {
        &[]
    };
    if data.extend(author).is_err() || data.extend(text.text()).is_err() {
        return TextResult::Refused;
    }
    let contact = peer.contact.and_then(|id| ctx.contacts.get(id));
    let is_room = contact.is_some_and(|contact| contact.node_type == NodeType::ROOM);
    let row = message(ctx, rx, peer, kind, data.as_slice()).map(|row| {
        // Anybody in the room can have written it.
        let from_room = is_room || kind == InboxKind::RoomText;
        InboxRow {
            sent_at: Some(EpochSecs(text.timestamp)),
            trust: if from_room {
                Trust::ChannelMember
            } else {
                row.trust
            },
            admin_session: row.admin_session && !from_room,
            ..row
        }
    });
    match row.and_then(|row| keep(ctx, row)) {
        Some(slot) => {
            ctx.out.push(Action::Deliver(slot));
            TextResult::Accepted
        }
        None => TextResult::Refused,
    }
}

/// A message in a channel, which is ours or from anybody who has its key.
pub fn on_group(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    channel: ChannelId,
    message: &GroupMessage<'_>,
) {
    let mut contents = PlainBuf::new();
    let (kind, name, data, sent_at) = match message {
        GroupMessage::Text(text) => {
            let (name, rest) = text.claimed_sender().unwrap_or((&[], text.text));
            (InboxKind::Text, name, rest, Some(EpochSecs(text.timestamp)))
        }
        GroupMessage::Data(data) => {
            let with_port = (data.data_type == PORT_DATA_TYPE)
                .then(|| ChannelData::parse(data.data))
                .flatten();
            let kind = InboxKind::ChannelData {
                data_type: data.data_type,
                port: with_port.map(|data| data.port),
            };
            let data = with_port.map_or(data.data, |data| data.data);
            (kind, &[][..], data, None)
        }
    };
    let (Ok(()), Ok(()), Ok(name_len)) = (
        contents.extend(name),
        contents.extend(data),
        u8::try_from(name.len()),
    ) else {
        return;
    };
    let from = if name.is_empty() {
        InboxSender::Unknown
    } else {
        InboxSender::Claimed
    };
    let row = unproven(rx, own_identity(ctx), kind, contents.as_slice()).map(|row| InboxRow {
        trust: Trust::ChannelMember,
        from,
        channel: Some(channel),
        sent_at,
        name_len,
        ..row
    });
    if let Some(slot) = row.and_then(|row| keep(ctx, row)) {
        ctx.out.push(Action::Deliver(slot));
    }
}

/// A packet in a format of its own. Only direct ones, as in MeshCore.
pub fn on_raw(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, data: &[u8]) {
    let row = unproven(rx, own_identity(ctx), InboxKind::Raw, data);
    if let Some(slot) = row.and_then(|row| keep(ctx, row)) {
        ctx.out.push(Action::Deliver(slot));
    }
}

/// Who gets what is for everybody.
fn own_identity(ctx: &Ctx<'_, '_>) -> IdentitySlot {
    match ctx.node.profile.endpoint() {
        Some(_) => IdentitySlot::Endpoint,
        None => IdentitySlot::Relay,
    }
}

/// Reads a row of the inbox as the application gets it.
pub fn delivery<'a>(
    row: &'a InboxRow,
    cfg: &'a Config<'_>,
    contacts: &'a Contacts<'_>,
    clients: &'a Clients<'_>,
) -> Delivery<'a> {
    let data = row.data.as_slice();
    let (name, rest) = data
        .split_at_checked(row.name_len.into())
        .unwrap_or((&[], data));
    let sender = match row.from {
        InboxSender::Peer(PeerId::Contact(id)) => contacts
            .get(id)
            .map(|contact| Sender::Contact(id, contact.key)),
        InboxSender::Peer(PeerId::Client(id)) => {
            clients.get(id).map(|client| Sender::Client(id, client.key))
        }
        InboxSender::Peer(PeerId::Own(slot)) => {
            let keys = cfg.ids().get(slot);
            keys.map(|keys| Sender::Own(slot, *keys.public()))
        }
        InboxSender::Claimed => Some(Sender::Claimed(name)),
        InboxSender::Unknown => None,
    };
    Delivery {
        identity: row.identity,
        link: row.link,
        trust: row.trust,
        from: sender.unwrap_or(Sender::Unknown),
        addressing: row.channel.map_or(Addressing::Direct, Addressing::Channel),
        body: body(row, name, rest),
        sent_at: row.sent_at,
        snr: row.snr,
        rssi: row.rssi,
        hops: row.hops,
        flooded: row.flooded,
        reply: row.reply,
        admin_session: row.admin_session,
    }
}

fn body<'a>(row: &InboxRow, name: &'a [u8], rest: &'a [u8]) -> DeliveryBody<'a> {
    match row.kind {
        InboxKind::Text => DeliveryBody::Text(rest),
        InboxKind::RoomText => match rest.split_first_chunk() {
            Some((author, text)) => DeliveryBody::RoomText {
                author: *author,
                text,
            },
            None => DeliveryBody::Text(rest),
        },
        InboxKind::CommandReply => DeliveryBody::CommandReply(rest),
        InboxKind::Port(port) => DeliveryBody::Port { port, bytes: rest },
        InboxKind::ChannelData { data_type, port } => DeliveryBody::ChannelData {
            data_type,
            port,
            bytes: rest,
        },
        InboxKind::Response { more } => DeliveryBody::Response {
            tag: row.tag,
            bytes: rest,
            more,
        },
        InboxKind::Trace { hash_size } => {
            let (hashes, snrs) = split_trace(rest, hash_size);
            DeliveryBody::Trace {
                tag: row.tag,
                hash_size,
                hashes,
                snrs,
            }
        }
        InboxKind::Raw => DeliveryBody::Raw(rest),
        InboxKind::Discovered {
            node_type,
            their_snr,
        } => {
            let (key, position) = rest.split_first_chunk().unwrap_or((&[0; 32], &[]));
            DeliveryBody::Discovered {
                node_type,
                key: PublicKey(*key),
                name,
                position: read_position(position),
                their_snr,
            }
        }
    }
}

/// One signal strength belongs to each hop, and one more to us.
fn split_trace(data: &[u8], hash_size: TraceHashSize) -> (&[u8], &[u8]) {
    let hops = data.len().saturating_sub(1) / (hash_size.len() + 1);
    data.split_at_checked(hops * hash_size.len())
        .unwrap_or((data, &[]))
}

fn read_position(data: &[u8]) -> Option<Position> {
    let (latitude, longitude) = data.split_first_chunk()?;
    Some(Position {
        latitude: i32::from_le_bytes(*latitude),
        longitude: i32::from_le_bytes(*longitude.first_chunk()?),
    })
}

#[cfg(test)]
pub(crate) mod tests;
