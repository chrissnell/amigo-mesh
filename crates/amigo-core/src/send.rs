//! Sending, retries and outcomes.
//!
//! Every packet with the token of an application has [`TxOwner::Send`](crate::TxOwner::Send),
//! also a trace, a search or an advert that [`trace`](crate::trace),
//! [`neighbour`](crate::neighbour) or [`advert`](crate::advert) has put in the table. This module
//! alone ends them: after a cancellation, before sleep, without radio or power, when the time for
//! an answer is over, and with `Sent` if [`TxRow::expects`](crate::TxRow::expects) says that
//! nothing else comes. Whoever gets the answer calls [`end`]. So those three modules have no
//! function for any of this.
//!
//! **A token belongs to one row at a time**, or to one place in the echo watch. Its outcome is
//! given in the same step in which it leaves, so there is exactly one.

use core::num::NonZeroU32;

use amigo_proto::build::{MAX_ANON, MAX_DATAGRAM};
use amigo_proto::request::KEEP_ALIVE;
use amigo_proto::{
    AckCode, Addressed, Anon, BuildError, LoginResponse, MAX_FRAME, NodeType, Packet, PacketHash,
    PathBuf, PathRef, PayloadType, PlainBuf, PublicKey, Response, Route, Sealed, SharedSecret,
    Text, Trace, TransportCode, build, hash_input,
};
use amigo_radio::airtime::time_on_air;
use amigo_radio::{Duration, Instant, LoraParams, RadioState};

use crate::config::BootState;
use crate::core::{Ctx, FEW_ACTIONS, HOOK_ACTIONS, Handled, Peer, Rx, RxOrigin, hook};
use crate::crypto::{Opened, ack_code, open, packet_hash};
use crate::event::{
    Area, Body, Destination, FailReason, Outcome, PowerState, RouteChoice, SendOptions, SendRequest,
};
use crate::jobs::NoSecret;
use crate::reply;
use crate::sched::{Outgoing, TxResult};
use crate::settings::TextAttempts;
use crate::timing::{direct_priority, flood_priority};
use crate::types::{
    ChannelId, EpochSecs, IdentitySlot, InboxKind, InboxRow, InboxSender, InboxState, PeerId,
    RegionChoice, RxSlot, SendToken, ShortBytes, Trust, TxExpects, TxOwner, TxRow, TxSlot, TxState,
    Uptime,
};
use crate::{app, mailbox, path, pipeline};

/// There are only four attempt numbers, and with them four different acknowledgements.
const MAX_ATTEMPTS: u8 = 4;

// ---- State ----

/// What this module keeps.
#[derive(Debug)]
pub struct State {
    /// Why nothing can be sent now. Until that is over, every send ends with this.
    closing: Option<FailReason>,
    echoes: [Option<Echo>; State::ECHOES],
    /// The rows whose request [`app::encode`] has made.
    encoded_by_app: RowSet,
}

impl State {
    const ECHOES: usize = 8;

    pub fn new(boot: &BootState, _now: Instant) -> Self {
        Self {
            closing: closing(boot.radio, PowerState::Normal),
            echoes: [None; Self::ECHOES],
            encoded_by_app: RowSet([0; 8]),
        }
    }

    fn take_echo(&mut self, is_it: impl Fn(&Echo) -> bool) -> Option<Echo> {
        let found = |echo: &&mut Option<Echo>| echo.as_ref().is_some_and(&is_it);
        self.echoes.iter_mut().find(found)?.take()
    }
}

/// A packet that was sent, and that a relay may repeat. Its row is free already.
#[derive(Clone, Copy, Debug)]
struct Echo {
    token: SendToken,
    hash: PacketHash,
    /// Then it ends with [`Outcome::Sent`].
    until: Instant,
    /// Hops on the way, or `None` for a flood.
    direct: Option<u8>,
}

/// Numbers of rows.
#[derive(Debug)]
struct RowSet([u32; 8]);

impl RowSet {
    fn contains(&self, slot: TxSlot) -> bool {
        let word = self.0.get(usize::from(slot.index() / 32));
        word.is_some_and(|word| word >> (slot.index() % 32) & 1 == 1)
    }

    fn set(&mut self, slot: TxSlot, is_in: bool) {
        if let Some(word) = self.0.get_mut(usize::from(slot.index() / 32)) {
            let bit = 1 << (slot.index() % 32);
            *word = if is_in { *word | bit } else { *word & !bit };
        }
    }
}

const fn closing(radio: RadioState, power: PowerState) -> Option<FailReason> {
    match (radio, power) {
        (_, PowerState::PrepareSleep { .. }) => Some(FailReason::ShuttingDown),
        (_, PowerState::NoTransmit) => Some(FailReason::LowPower),
        (RadioState::Failed, _) => Some(FailReason::RadioFailed),
        _ => None,
    }
}

// ---- Time ----

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(state: &State, tx: &Outgoing<'_>) -> Option<Instant> {
    let mut sends = sends(tx).peekable();
    let mut echoes = state.echoes.iter().flatten().peekable();
    if state.closing.is_some() {
        let any = sends.peek().is_some() || echoes.peek().is_some();
        return any.then_some(Instant::from_micros(0));
    }
    let rows = sends.filter_map(|(_, row)| due(row));
    rows.chain(echoes.map(|echo| echo.until)).min()
}

fn sends<'t>(tx: &'t Outgoing<'_>) -> impl Iterator<Item = (TxSlot, &'t TxRow)> {
    let rows = tx.rows.iter();
    rows.filter(|(_, row)| matches!(row.owner, TxOwner::Send(_)))
}

/// When this row needs this module. While it is on air, its result comes first.
fn due(row: &TxRow) -> Option<Instant> {
    let deadline = row.deadline.map(instant);
    match row.state {
        TxState::Transmitting { .. } => None,
        TxState::AwaitingAck { until } => Some(deadline.map_or(until, |end| end.min(until))),
        TxState::Preparing { .. } | TxState::Waiting { .. } => deadline,
    }
}

fn instant(uptime: Uptime) -> Instant {
    Instant::from_micros(0) + Duration::from_secs(uptime.as_secs().into())
}

/// Does one thing that is due.
pub fn on_timer(ctx: &mut Ctx<'_, '_>) {
    if ctx.m.send.closing.is_some() {
        close_one(ctx);
        return;
    }
    let now = ctx.now;
    let is_due = |row: &TxRow| due(row).is_some_and(|due| due <= now);
    let slot = sends(ctx.tx).find_map(|(slot, row)| is_due(row).then_some(slot));
    if let Some(slot) = slot {
        on_time_over(ctx, slot);
    } else if let Some(echo) = ctx.m.send.take_echo(|echo| echo.until <= now) {
        ctx.outcome(echo.token, Outcome::Sent);
    }
}

/// Ends one send, because nothing can be sent now. False if there is none left.
fn close_one(ctx: &mut Ctx<'_, '_>) -> bool {
    let Some(why) = ctx.m.send.closing else {
        return false;
    };
    let slot = sends(ctx.tx).map(|(slot, _)| slot).next();
    if let Some(slot) = slot {
        end(ctx, slot, Outcome::Failed(why));
    } else if let Some(echo) = ctx.m.send.take_echo(|_| true) {
        // This one was sent before.
        ctx.outcome(echo.token, Outcome::Sent);
    } else {
        return false;
    }
    true
}

/// The time for an answer is over, or that for the whole send.
fn on_time_over(ctx: &mut Ctx<'_, '_>, slot: TxSlot) {
    let Some(row) = ctx.tx.rows.get(slot) else {
        return;
    };
    let given_up = row.deadline.is_some_and(|end| instant(end) <= ctx.now);
    let why = match row.state {
        // It was sent at least once.
        TxState::AwaitingAck { .. } | TxState::Transmitting { .. } => unanswered(row.expects),
        _ if row.attempt > 0 => unanswered(row.expects),
        TxState::Waiting {
            blocked_since: Some(_),
            ..
        } => FailReason::AirtimeLimit,
        TxState::Waiting { .. } | TxState::Preparing { .. } => FailReason::Expired,
    };
    if given_up || row.attempts_left == 0 {
        end(ctx, slot, Outcome::Failed(why));
    } else if let Err(why) = next_attempt(ctx, slot) {
        end(ctx, slot, Outcome::Failed(why));
    }
}

const fn unanswered(expects: TxExpects) -> FailReason {
    match expects {
        TxExpects::Reply => FailReason::NoReply,
        _ => FailReason::NoAck,
    }
}

/// How long to wait for an answer after a flood (`companion_radio/MyMesh.cpp:875-877`).
///
/// MeshCore starts this when the packet is queued, we when it was sent. It measures the packet
/// before its route is known, so with region codes and without a path.
pub fn flood_timeout(lora: &LoraParams, payload_len: usize) -> Duration {
    BASE_TIMEOUT + measured(lora, payload_len) * 16
}

/// The same after a direct packet over this many relays (`companion_radio/MyMesh.cpp:878-883`).
pub fn direct_timeout(lora: &LoraParams, payload_len: usize, relays: usize) -> Duration {
    let each = measured(lora, payload_len) * 6 + Duration::from_millis(250);
    let hops = u32::try_from(relays).unwrap_or(u32::MAX).saturating_add(1);
    BASE_TIMEOUT + each * hops
}

const BASE_TIMEOUT: Duration = Duration::from_millis(500);

/// In whole milliseconds, as MeshCore does.
fn measured(lora: &LoraParams, payload_len: usize) -> Duration {
    let airtime = time_on_air(lora, payload_len.saturating_add(6));
    Duration::from_millis(airtime.as_millis())
}

fn timeout(lora: &LoraParams, packet: &Packet<'_>) -> Duration {
    let len = packet.payload.len();
    if packet.route.is_flood() {
        return flood_timeout(lora, len);
    }
    // A trace has its route in the payload.
    let trace = (packet.payload_type == PayloadType::Trace)
        .then(|| Trace::parse(packet.payload).ok())
        .flatten();
    let relays = trace.map_or(packet.path.count(), |trace| {
        trace.route().len() / trace.hash_size().len()
    });
    direct_timeout(lora, len, relays)
}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(_ctx: &mut Ctx<'_, '_>, _area: Area) {}

// ---- A new message ----

/// Sends a message, but not an advert, a search or a trace: those go to [`advert`](crate::advert),
/// [`neighbour`](crate::neighbour) and [`trace`](crate::trace). Called after
/// [`mailbox::offer`](crate::mailbox::offer) has left it, and by the mailbox when it lets one go.
///
/// Every send ends in one [`Action::Outcome`](crate::Action::Outcome), now or later.
///
/// For [`Body::Port`](crate::event::Body::Port), [`Body::Signed`](crate::event::Body::Signed) and
/// [`Body::ChannelData`](crate::event::Body::ChannelData),
/// [`app::encode`](crate::app::encode) makes the contents.
pub fn on_send(ctx: &mut Ctx<'_, '_>, request: &SendRequest<'_>) {
    on_release(ctx, request, &mut Release::default());
}

/// Which time the same message is sent, for one that was held. Each time has up to four attempts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Release {
    /// From 0 to [`LAST`](Self::LAST).
    pub number: u8,
    /// What the receiver knows the message by: the number of a signed command, and the time of a
    /// text or of data. `None` takes a new one and puts it here. MeshCore's own requests and
    /// logins have none, because its servers want a new time.
    pub stamp: Option<NonZeroU32>,
}

impl Release {
    /// The attempts of more would not fit in MeshCore's byte.
    pub const LAST: u8 = 62;

    /// MeshCore's byte for attempts after the fourth (`BaseChatMesh.cpp:477-480`), for the first
    /// attempt of this release. Without it, the same contents would make the same packets, which
    /// relays and the receiver drop as copies. `None` for the first release.
    pub(crate) const fn extra(&self) -> Option<u8> {
        match self.number {
            0 => None,
            number => Some(number.saturating_mul(4)),
        }
    }

    /// The time for a new message, or that of the first release.
    pub(crate) fn time(&mut self, ctx: &mut Ctx<'_, '_>) -> Result<EpochSecs, FailReason> {
        if let Some(stamp) = self.stamp {
            return Ok(EpochSecs(stamp.get()));
        }
        let time = ctx.time.unique(ctx.now)?;
        self.stamp = NonZeroU32::new(time.0);
        Ok(time)
    }
}

/// [`on_send`] for a message that was held, and may have been sent before.
pub fn on_release(ctx: &mut Ctx<'_, '_>, request: &SendRequest<'_>, release: &mut Release) {
    if let Err(why) = try_send(ctx, request, release) {
        ctx.outcome(request.token, Outcome::Failed(why));
    }
}

/// Whether a send with this token has no outcome yet, here or in the [`mailbox`].
pub fn in_use(ctx: &Ctx<'_, '_>, token: SendToken) -> bool {
    let echoes = ctx.m.send.echoes.iter().flatten();
    sends(ctx.tx).any(|(_, row)| row.owner == TxOwner::Send(token))
        || echoes.into_iter().any(|echo| echo.token == token)
        || mailbox::in_use(&ctx.m.mailbox, token)
}

/// Whether one more packet may wait for an answer or for work with keys. All of them together may
/// take half of the table, so that there is always room to relay.
///
/// [`sched`](crate::sched) goes by the same rule. This asks before a timestamp is used up.
pub fn has_room(ctx: &Ctx<'_, '_>) -> bool {
    let rows = ctx.tx.rows.values();
    let waits = |row: &&TxRow| {
        matches!(row.expects, TxExpects::Ack | TxExpects::Reply)
            || matches!(row.state, TxState::Preparing { .. })
    };
    rows.iter().flatten().filter(waits).count() < rows.len() / 2
}

/// A message before it is encrypted.
struct Message {
    kind: PayloadType,
    data: PlainBuf,
    expects: TxExpects,
    sign: bool,
    by_app: bool,
}

/// Which way an attempt goes.
#[derive(Clone, Copy, Debug)]
enum Chosen {
    Flood,
    Direct(PathBuf),
    ZeroHop,
}

fn try_send(
    ctx: &mut Ctx<'_, '_>,
    request: &SendRequest<'_>,
    release: &mut Release,
) -> Result<(), FailReason> {
    if in_use(ctx, request.token) {
        return Err(FailReason::Duplicate);
    }
    if let Some(why) = ctx.m.send.closing {
        return Err(why);
    }
    if is_disabled(ctx, request.from) {
        return Err(FailReason::NotAllowed);
    }
    if ctx.cfg.radio().frequency.is_none() {
        return Err(FailReason::NoFrequency);
    }
    // Also for a direct packet, whose last attempt can be a flood.
    if let RegionChoice::Named(id) = request.options.region
        && ctx.cfg.regions().allows_floods(id).is_none()
    {
        return Err(FailReason::UnknownRegion);
    }
    match request.to {
        Destination::Contact(key) => to_node(ctx, request, &key, release),
        Destination::Channel(channel) => to_channel(ctx, request, channel),
        Destination::Neighbours => Err(FailReason::NotAllowed),
    }
}

/// Whether the identity is there but takes no part, so that no answer would reach it.
fn is_disabled(ctx: &Ctx<'_, '_>, slot: IdentitySlot) -> bool {
    ctx.cfg.ids().get(slot).is_some() && pipeline::identity(ctx, slot).is_none()
}

fn to_node(
    ctx: &mut Ctx<'_, '_>,
    request: &SendRequest<'_>,
    key: &PublicKey,
    release: &mut Release,
) -> Result<(), FailReason> {
    let options = &request.options;
    let to = receiver(ctx, request.from, key)?;
    if !has_room(ctx) {
        return Err(FailReason::QueueFull);
    }
    let Message {
        kind,
        data,
        expects,
        sign,
        by_app,
    } = message(ctx, to, request, release)?;

    let path = path::known(ctx, to);
    let numbers = ctx.cfg.settings().text_attempts;
    let chosen = match (to, options.route) {
        (PeerId::Own(_), _) | (_, RouteChoice::ZeroHop) => Chosen::ZeroHop,
        (_, RouteChoice::Flood) => Chosen::Flood,
        (_, RouteChoice::Direct(path)) => Chosen::Direct(path.into()),
        (_, RouteChoice::Auto) => match path {
            Some(path) if numbers.direct > 0 => Chosen::Direct(path),
            _ => Chosen::Flood,
        },
    };
    let attempts = match expects {
        TxExpects::Ack | TxExpects::Reply => attempts(numbers, options, path.is_some()),
        TxExpects::Nothing | TxExpects::Echo => 1,
    };

    let sending = reply::Sending {
        owner: TxOwner::Send(request.token),
        way: way(ctx, &chosen, options),
        delay: Duration::ZERO,
        expects,
        sign,
    };
    let slot = match kind {
        PayloadType::AnonReq => reply::anonymous(ctx, to, data.as_slice(), &sending),
        _ => reply::datagram(ctx, to, kind, data.as_slice(), &sending),
    }?;
    ctx.m.send.encoded_by_app.set(slot, by_app);
    let code = code(ctx, request.from, kind, by_app, &data);
    fill_in(ctx, slot, options, |row| {
        row.attempts_left = attempts - 1;
        row.auto_route = matches!(options.route, RouteChoice::Auto);
        if matches!(expects, TxExpects::Ack | TxExpects::Reply) {
            row.acks = [code, NO_CODE, NO_CODE, NO_CODE];
        }
    });
    Ok(())
}

const NO_CODE: AckCode = AckCode([0; 4]);

fn to_channel(
    ctx: &mut Ctx<'_, '_>,
    request: &SendRequest<'_>,
    channel: ChannelId,
) -> Result<(), FailReason> {
    let options = &request.options;
    if ctx.cfg.channels().get(channel).is_none() {
        return Err(FailReason::UnknownChannel);
    }
    let (kind, data) = match request.body {
        Body::Text(text) => {
            let name = ctx.cfg.settings().identity(request.from).name;
            let data = build::group_text(0, name.as_str().as_bytes(), text).map_err(too_large)?;
            (PayloadType::GrpTxt, stamped(ctx, data)?)
        }
        Body::ChannelData { .. } => {
            let encoded = hook!(ctx, 0, app::encode(request))?;
            (encoded.kind, encoded.data)
        }
        _ => return Err(FailReason::NotAllowed),
    };
    let chosen = match options.route {
        RouteChoice::Auto | RouteChoice::Flood => Chosen::Flood,
        RouteChoice::Direct(path) => Chosen::Direct(path.into()),
        RouteChoice::ZeroHop => Chosen::ZeroHop,
    };
    let sending = reply::Sending {
        owner: TxOwner::Send(request.token),
        way: way(ctx, &chosen, options),
        delay: Duration::ZERO,
        expects: TxExpects::Echo,
        sign: false,
    };
    let slot = reply::group(ctx, channel, kind, data.as_slice(), &sending)?;
    fill_in(ctx, slot, options, |_| {});
    Ok(())
}

fn fill_in(
    ctx: &mut Ctx<'_, '_>,
    slot: TxSlot,
    options: &SendOptions<'_>,
    more: impl FnOnce(&mut TxRow),
) {
    let now = ctx.now;
    if let Some(row) = ctx.tx.rows.get_mut(slot) {
        row.attempt = 0;
        row.attempts_left = 0;
        row.auto_route = false;
        // A direct packet has none, but its last attempt can be a flood.
        row.region = options.region;
        row.deadline = options.deadline.map(|time| Uptime::at(now + time));
        more(row);
    }
}

/// Who has this key. Contacts belong to the endpoint alone.
fn receiver(ctx: &Ctx<'_, '_>, from: IdentitySlot, key: &PublicKey) -> Result<PeerId, FailReason> {
    let ids = ctx.cfg.ids();
    if ids.get(from).is_none() {
        return Err(FailReason::NoKey);
    }
    let other = match from {
        IdentitySlot::Endpoint => IdentitySlot::Relay,
        IdentitySlot::Relay => IdentitySlot::Endpoint,
    };
    if ids.get(other).is_some_and(|keys| keys.public() == key) {
        return match is_disabled(ctx, other) {
            true => Err(FailReason::NotAllowed),
            false => Ok(PeerId::Own(other)),
        };
    }
    if from != IdentitySlot::Endpoint {
        return Err(FailReason::NotAllowed);
    }
    let contact = ctx.contacts.find(key).ok_or(FailReason::UnknownContact)?;
    Ok(PeerId::Contact(contact))
}

fn message(
    ctx: &mut Ctx<'_, '_>,
    to: PeerId,
    request: &SendRequest<'_>,
    release: &mut Release,
) -> Result<Message, FailReason> {
    let confirmed = |expects| match request.options.confirm {
        true => expects,
        false => TxExpects::Echo,
    };
    let (kind, data, expects) = match request.body {
        Body::Text(text) => {
            if !amigo_proto::text::is_valid_text(text) {
                // Nobody would take it.
                return Err(FailReason::NotAllowed);
            }
            let data = build::text(0, 0, text);
            (PayloadType::TxtMsg, data, confirmed(TxExpects::Ack))
        }
        // The answer is a text of its own, and does not say which command it belongs to.
        Body::Command(line) => {
            let data = build::cli_command(0, 0, line);
            (PayloadType::TxtMsg, data, TxExpects::Echo)
        }
        Body::Request { kind, bytes } => {
            // The only one with an acknowledgement (`simple_room_server/MyMesh.cpp:561-588`).
            let expects = match kind {
                KEEP_ALIVE => TxExpects::Ack,
                _ => TxExpects::Reply,
            };
            (PayloadType::Req, build::request(0, kind, bytes), expects)
        }
        Body::Login { password } => {
            let data = if is_room(ctx, to) {
                build::room_login(0, 0, password)
            } else {
                build::login(0, password)
            };
            (PayloadType::AnonReq, data, TxExpects::Reply)
        }
        Body::Port { want_reply, .. } => {
            let expects = match want_reply {
                true => TxExpects::Reply,
                false => confirmed(TxExpects::Reply),
            };
            return encoded(ctx, request, expects, release);
        }
        Body::Signed { .. } => return encoded(ctx, request, TxExpects::Reply, release),
        Body::ChannelData { .. } | Body::Advert | Body::Discover { .. } | Body::Trace { .. } => {
            return Err(FailReason::NotAllowed);
        }
    };
    let mut data = data.map_err(too_large)?;
    if kind == PayloadType::TxtMsg {
        if let Some(extra) = release.extra() {
            data.extend(&[0, extra]).map_err(too_large)?;
        }
        let time = release.time(ctx)?;
        set_time(&mut data, time);
    } else {
        data = stamped(ctx, data)?;
    }
    Ok(Message {
        kind,
        data,
        expects,
        sign: false,
        by_app: false,
    })
}

fn encoded(
    ctx: &mut Ctx<'_, '_>,
    request: &SendRequest<'_>,
    expects: TxExpects,
    release: &mut Release,
) -> Result<Message, FailReason> {
    let encoded = hook!(ctx, 0, app::encode_release(request, release))?;
    Ok(Message {
        kind: encoded.kind,
        data: encoded.data,
        expects,
        sign: encoded.sign,
        by_app: true,
    })
}

fn is_room(ctx: &Ctx<'_, '_>, to: PeerId) -> bool {
    let PeerId::Contact(id) = to else {
        return false;
    };
    let contact = ctx.contacts.get(id);
    contact.is_some_and(|contact| contact.node_type == NodeType::ROOM)
}

const fn too_large(error: BuildError) -> FailReason {
    match error {
        BuildError::TooLarge | BuildError::PathFull => FailReason::TooLarge,
        BuildError::Invalid => FailReason::NotAllowed,
    }
}

/// With a timestamp of its own in the first four bytes. Taken last, when nothing else can be
/// wrong, because each one is used up.
fn stamped(ctx: &mut Ctx<'_, '_>, mut data: PlainBuf) -> Result<PlainBuf, FailReason> {
    let time = ctx.time.unique(ctx.now)?;
    set_time(&mut data, time);
    Ok(data)
}

fn set_time(data: &mut PlainBuf, time: EpochSecs) {
    if let Some(first) = data.as_mut_slice().first_chunk_mut() {
        *first = time.0.to_le_bytes();
    }
}

/// How often it is sent at most.
fn attempts(numbers: TextAttempts, options: &SendOptions<'_>, path_known: bool) -> u8 {
    let usual = match options.route {
        RouteChoice::Auto if path_known => numbers.direct.saturating_add(numbers.flood),
        RouteChoice::Auto | RouteChoice::Flood => numbers.no_path,
        RouteChoice::Direct(_) | RouteChoice::ZeroHop => numbers.direct,
    };
    let wanted = match options.attempts {
        0 => usual,
        wanted => wanted,
    };
    wanted.clamp(1, MAX_ATTEMPTS)
}

fn way<'p>(ctx: &Ctx<'_, '_>, chosen: &'p Chosen, options: &SendOptions<'_>) -> reply::Way<'p> {
    match chosen {
        Chosen::Flood => reply::Way::Flood {
            region: options.region,
            hash_size: ctx.cfg.settings().path_hash_size(),
        },
        Chosen::Direct(path) => reply::Way::Direct(path.as_ref()),
        Chosen::ZeroHop => reply::Way::ZeroHop,
    }
}

/// What the answer has in it: an acknowledgement, or the tag of a request.
fn code(
    ctx: &Ctx<'_, '_>,
    from: IdentitySlot,
    kind: PayloadType,
    by_app: bool,
    data: &PlainBuf,
) -> AckCode {
    let acknowledged = match (kind, data.as_slice()) {
        (PayloadType::TxtMsg, text) => Text::parse(text).ok().map(|text| text.acknowledged()),
        // With the zeros of its padding, if it has no time.
        (PayloadType::Req, [_, _, _, _, KEEP_ALIVE, ..]) if !by_app => {
            let mut padded = data.clone();
            let _ = padded.pad();
            let all = padded.as_slice();
            let code = all.get(..9).zip(ctx.cfg.ids().get(from));
            return code.map_or(NO_CODE, |(data, keys)| ack_code(data, keys.public()));
        }
        _ => None,
    };
    match acknowledged.zip(ctx.cfg.ids().get(from)) {
        Some((text, keys)) => ack_code(text, keys.public()),
        None => data
            .as_slice()
            .first_chunk()
            .map_or(NO_CODE, |tag| AckCode(*tag)),
    }
}

// ---- Another attempt ----

/// Puts the next attempt in the row of the last one. Nobody keeps a second copy of the contents:
/// they are decrypted, changed and encrypted again.
fn next_attempt(ctx: &mut Ctx<'_, '_>, slot: TxSlot) -> Result<(), FailReason> {
    let row = ctx.tx.rows.get(slot).ok_or(FailReason::QueueFull)?;
    let over = unanswered(row.expects);
    let to = row.peer.ok_or(over)?;
    let from = reply::sender(ctx, to).ok_or(FailReason::UnknownContact)?;
    let (attempt, auto_route, region) = (row.attempt + 1, row.auto_route, row.region);
    let same_way = row.priority;
    let packet = Packet::parse(row.bytes.as_slice()).map_err(|_| over)?;
    let kind = packet.payload_type;
    let was_direct = (!packet.route.is_flood()).then(|| PathBuf::from(packet.path));

    // If our key has changed since, this does not open any more, and nobody could read it.
    let mut data = PlainBuf::new();
    let sealed = sealed(&packet).ok_or(over)?;
    let Opened::Plain(_) = open(secret(ctx, to).ok_or(over)?, &sealed, &mut data) else {
        return Err(over);
    };
    let data = without_excess(kind, &data)?;
    let by_app = ctx.m.send.encoded_by_app.contains(slot);
    let data = renewed(ctx, kind, by_app, attempt, data)?;
    let code = code(ctx, from, kind, by_app, &data);

    let numbers = ctx.cfg.settings().text_attempts;
    let known = path::known(ctx, to);
    let direct = match was_direct {
        was_direct if !auto_route => was_direct,
        was_direct => direct_again(numbers, attempt, was_direct, known),
    };
    let size = ctx.cfg.settings().path_hash_size();
    let (route, path, priority) = match &direct {
        Some(path) if was_direct.is_some() => (Route::Direct, path.as_ref(), same_way),
        Some(path) => (Route::Direct, path.as_ref(), direct_priority(kind)),
        None => {
            // `finish` calculates the codes.
            let route = ctx.cfg.regions().flood_route(region, kind, &[]);
            let route = match route.ok_or(FailReason::UnknownRegion)? {
                Route::TransportFlood(_) => Route::TransportFlood([TransportCode([0; 2]); 2]),
                route => route,
            };
            (route, PathRef::empty(size), flood_priority(kind))
        }
    };
    let draft = draft(route, kind, path, data.as_slice()).ok_or(over)?;

    let not_before = ctx.now;
    let row = ctx.tx.rows.get_mut(slot).ok_or(over)?;
    row.bytes = draft;
    row.state = TxState::Preparing { not_before };
    row.priority = priority;
    row.attempt = attempt;
    row.attempts_left = row.attempts_left.saturating_sub(1);
    if let Some(next) = row.acks.get_mut(usize::from(attempt)) {
        *next = code;
    }
    reply::finish(ctx, slot)?;

    // Now, and not when the flood has failed too: others who write to it should not use it.
    if let (true, None, PeerId::Contact(contact)) = (auto_route, direct, to)
        && was_direct.is_some()
        && known == was_direct
    {
        path::forget(ctx, contact);
    }
    Ok(())
}

/// The path for another attempt, or `None` for a flood. A path that was learned since the last
/// attempt is always used.
fn direct_again(
    numbers: TextAttempts,
    attempt: u8,
    last: Option<PathBuf>,
    known: Option<PathBuf>,
) -> Option<PathBuf> {
    if numbers.direct == 0 {
        return None;
    }
    let same = known == last;
    known.filter(|_| !same || attempt < numbers.direct || numbers.flood == 0)
}

/// Long contents have grown over the limit by their padding, and would be refused. What is behind
/// the limit can only be padding.
fn without_excess(kind: PayloadType, data: &PlainBuf) -> Result<PlainBuf, FailReason> {
    let most = match kind {
        PayloadType::AnonReq => MAX_ANON,
        _ => MAX_DATAGRAM,
    };
    let data = data.as_slice();
    PlainBuf::from_slice(data.get(..most).unwrap_or(data)).map_err(too_large)
}

/// The same contents as another packet, or relays would take it for a copy.
///
/// MeshCore's servers answer a request only if its time is later than that of the last one
/// (`simple_repeater/MyMesh.cpp:804`). So those get a new one each time, and with it another tag.
fn renewed(
    ctx: &mut Ctx<'_, '_>,
    kind: PayloadType,
    by_app: bool,
    attempt: u8,
    mut data: PlainBuf,
) -> Result<PlainBuf, FailReason> {
    if kind == PayloadType::TxtMsg {
        let text = Text::parse(data.as_slice()).map_err(|_| FailReason::NoAck)?;
        let extra = text.ack_extra();
        data = PlainBuf::from_slice(text.acknowledged()).map_err(too_large)?;
        if let Some(flags) = data.as_mut_slice().get_mut(4) {
            *flags = *flags & !0x03 | attempt & 0x03;
        }
        if extra != 0 {
            let extra = extra & !0x03 | attempt & 0x03;
            data.extend(&[0, extra]).map_err(too_large)?;
        }
        Ok(data)
    } else if by_app {
        app::next_attempt(data.as_mut_slice(), attempt);
        Ok(data)
    } else {
        stamped(ctx, data)
    }
}

fn sealed<'a>(packet: &Packet<'a>) -> Option<Sealed<'a>> {
    match packet.payload_type {
        PayloadType::AnonReq => Anon::parse(packet.payload).ok().map(|anon| anon.sealed),
        _ => Addressed::parse(packet.payload).ok().map(|to| to.sealed),
    }
}

fn secret<'c>(ctx: &'c Ctx<'_, '_>, to: PeerId) -> Option<&'c SharedSecret> {
    match to {
        PeerId::Contact(id) => ctx.contacts.get(id)?.secret.as_ref(),
        PeerId::Client(id) => ctx.clients.get(id)?.secret.as_ref(),
        PeerId::Own(_) => ctx.cfg.ids().pair_secret(),
    }
}

/// See [`TxRow::bytes`].
fn draft(
    route: Route,
    kind: PayloadType,
    path: PathRef<'_>,
    data: &[u8],
) -> Option<ShortBytes<MAX_FRAME>> {
    let packet = Packet::new(route, kind, path, data).ok()?;
    let mut frame = [0; MAX_FRAME];
    let len = packet.write(&mut frame).ok()?;
    ShortBytes::new(frame.get(..len)?)
}

// ---- The end ----

/// Ends the send of this packet, if it has no outcome yet, and frees its row. For whoever finds
/// out how it went: [`trace`](crate::trace) with an answer, or [`app`](crate::app) and
/// [`signer`](crate::signer) after the check of a signature. An outdated slot does nothing. At
/// most one action.
///
/// A packet that is on air keeps its row until its result has come, because that still has to be
/// counted. It belongs to [`TxOwner::Reply`] then, so nobody waits for it.
pub fn end(ctx: &mut Ctx<'_, '_>, slot: TxSlot, outcome: Outcome) {
    let Some(row) = ctx.tx.rows.get_mut(slot) else {
        return;
    };
    let TxOwner::Send(token) = row.owner else {
        return;
    };
    if matches!(row.state, TxState::Transmitting { .. }) {
        row.owner = TxOwner::Reply;
        row.expects = TxExpects::Nothing;
    } else {
        ctx.tx.rows.take(slot);
    }
    ctx.outcome(token, outcome);
}

/// Ends a send with `Cancelled`, if it has no outcome yet.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_cancel(ctx: &mut Ctx<'_, '_>, token: SendToken) {
    let cancelled = Outcome::Failed(FailReason::Cancelled);
    let slot =
        sends(ctx.tx).find_map(|(slot, row)| (row.owner == TxOwner::Send(token)).then_some(slot));
    if let Some(slot) = slot {
        end(ctx, slot, cancelled);
    } else if ctx.m.send.take_echo(|echo| echo.token == token).is_some() {
        ctx.outcome(token, cancelled);
    }
}

/// The time on the radio has ended for a packet of [`TxOwner::Send`](crate::TxOwner::Send). Its row
/// is still there, and this frees it or lets it wait for an answer.
///
/// For a trace, the time to wait is that of a direct packet along its whole route.
///
/// A failure counts as an attempt, and the next one waits just as long: the packet may have been on
/// air all the same.
pub fn on_tx_result(ctx: &mut Ctx<'_, '_>, slot: TxSlot, result: TxResult) {
    let lora = ctx.cfg.radio().lora;
    let Some(row) = ctx.tx.rows.get_mut(slot) else {
        return;
    };
    let TxOwner::Send(token) = row.owner else {
        return;
    };
    let packet = Packet::parse(row.bytes.as_slice());
    let wait = packet.map_or(BASE_TIMEOUT, |packet| timeout(&lora, &packet));
    let until = ctx.now + wait;
    let answered = matches!(row.expects, TxExpects::Ack | TxExpects::Reply);
    let outcome = match result {
        TxResult::Done if answered => None,
        TxResult::Failed if answered && row.attempts_left > 0 => None,
        TxResult::Done => Some(Outcome::Sent),
        TxResult::Failed => Some(Outcome::Failed(FailReason::RadioFailed)),
        TxResult::Dropped(why) => Some(Outcome::Failed(why)),
    };
    let Some(outcome) = outcome else {
        row.state = TxState::AwaitingAck { until };
        return;
    };
    let echo = packet
        .ok()
        .filter(|_| row.expects == TxExpects::Echo && outcome == Outcome::Sent)
        .and_then(|packet| {
            let direct = (!packet.route.is_flood())
                .then(|| u8::try_from(packet.path.count()).unwrap_or(u8::MAX));
            // Nobody repeats a packet without hops left.
            (direct != Some(0)).then(|| Echo {
                token,
                hash: packet_hash(&hash_input::packet(&packet)),
                until,
                direct,
            })
        });
    ctx.tx.rows.take(slot);
    match echo {
        Some(echo) => watch(ctx, echo),
        None => ctx.outcome(token, outcome),
    }
}

/// Waits for an echo. Without room, the one that has waited longest ends now.
fn watch(ctx: &mut Ctx<'_, '_>, echo: Echo) {
    let echoes = &mut ctx.m.send.echoes;
    let place = echoes
        .iter_mut()
        .min_by_key(|place| place.as_ref().map(|echo| echo.until));
    if let Some(old) = place.and_then(|place| place.replace(echo)) {
        ctx.outcome(old.token, Outcome::Sent);
    }
}

/// The secret is known for which this packet was waiting, or there is none. If it is known, the
/// packet goes on without help. If not, this ends the send and frees the row.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_secret(ctx: &mut Ctx<'_, '_>, slot: TxSlot, result: Result<(), NoSecret>) {
    let why = match result {
        Ok(()) => return,
        Err(NoSecret::BadKey) => FailReason::NoKey,
        Err(NoSecret::Gone) => FailReason::UnknownContact,
    };
    end(ctx, slot, Outcome::Failed(why));
}

// ---- Answers ----

/// An acknowledgement, also of an earlier attempt, whatever the last one is doing. One that waits is
/// not sent any more. See [`ack::on_ack`](crate::ack::on_ack).
pub(crate) fn on_confirmed(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, ack: AckCode) -> Handled {
    if ack == NO_CODE {
        return Handled::No;
    }
    let is_it = |row: &TxRow| row.expects == TxExpects::Ack && row.acks.contains(&ack);
    let Some((slot, peer)) =
        sends(ctx.tx).find_map(|(slot, row)| is_it(row).then_some((slot, row.peer)))
    else {
        return Handled::No;
    };
    if let Some(peer) = peer {
        on_answer(ctx, rx, peer);
    }
    end(ctx, slot, Outcome::Delivered);
    Handled::Yes
}

/// The node has answered. No actions.
fn on_answer(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, from: PeerId) {
    if let PeerId::Contact(contact) = from {
        let now = ctx.time.steady(ctx.now);
        ctx.contacts.heard(contact, now);
    }
    // With a path, `path::on_path` has seen to it.
    let with_path =
        Packet::parse(rx.frame).is_ok_and(|packet| packet.payload_type == PayloadType::Path);
    if rx.flood && !with_path {
        path::repeat_reciprocal(ctx, from, rx.path);
    }
}

/// The request with this tag that waits for an answer of this node. For an answer that had to
/// wait for the check of its signature.
pub fn waits_for(ctx: &Ctx<'_, '_>, peer: &Peer, tag: u32) -> Option<TxSlot> {
    let tag = AckCode(tag.to_le_bytes());
    if tag == NO_CODE {
        return None;
    }
    requests(ctx, peer).find_map(|(slot, row)| row.acks.contains(&tag).then_some(slot))
}

fn requests<'c>(
    ctx: &'c Ctx<'_, '_>,
    peer: &Peer,
) -> impl Iterator<Item = (TxSlot, &'c TxRow)> + use<'c> {
    let peer = *peer;
    sends(ctx.tx).filter(move |(_, row)| {
        row.expects == TxExpects::Reply && row.peer.is_some_and(|id| peer.is(id))
    })
}

/// An answer to a request, alone or together with a path. `data` still has its padding. `No` if
/// nobody waits for it. If the request was made by [`app::encode`](crate::app::encode),
/// [`app::read_answer`](crate::app::read_answer) says what the answer means.
pub fn on_response(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, data: &[u8]) -> Handled {
    let Ok(response) = Response::parse(data) else {
        return Handled::No;
    };
    let by_tag = waits_for(ctx, peer, response.tag);
    let Some(slot) = by_tag.or_else(|| login(ctx, peer, data)) else {
        return Handled::No;
    };
    let Some(from) = ctx.tx.rows.get(slot).and_then(|row| row.peer) else {
        return Handled::No;
    };
    on_answer(ctx, rx, from);
    if ctx.m.send.encoded_by_app.contains(slot) {
        let answer = hook!(ctx, 1, app::read_answer(rx, peer, slot, data));
        if let app::Answer::End(outcome) = answer {
            end(ctx, slot, outcome);
        }
    } else if let Some(answer) = keep(ctx, rx, from, &response) {
        end(ctx, slot, Outcome::Replied(answer));
    }
    // Without room for the answer, the request goes on waiting, and the next attempt asks again.
    Handled::Yes
}

/// The login that waits for this node. Its answer has the server's time where others have the tag
/// (`simple_repeater/MyMesh.cpp:155`).
fn login(ctx: &Ctx<'_, '_>, peer: &Peer, data: &[u8]) -> Option<TxSlot> {
    LoginResponse::parse(data).ok()?;
    let is_login = |row: &TxRow| {
        let packet = Packet::parse(row.bytes.as_slice());
        packet.is_ok_and(|packet| packet.payload_type == PayloadType::AnonReq)
    };
    requests(ctx, peer).find_map(|(slot, row)| is_login(row).then_some(slot))
}

/// Puts an answer to one of MeshCore's requests in the inbox.
fn keep(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    from: PeerId,
    response: &Response<'_>,
) -> Option<RxSlot> {
    let free = (0..=u8::MAX)
        .zip(ctx.inbox.values())
        .find_map(|(index, row)| row.is_none().then_some(index))?;
    let hops = if rx.flood { rx.path.count() } else { 0 };
    let row = InboxRow {
        state: InboxState::Delivered,
        identity: rx.to?,
        link: match rx.from {
            RxOrigin::Air(link) => Some(link),
            RxOrigin::Internal => None,
        },
        trust: Trust::Contact,
        from: InboxSender::Peer(from),
        channel: None,
        kind: InboxKind::Response { more: false },
        sent_at: None,
        tag: response.tag,
        snr: rx.snr,
        rssi: rx.rssi,
        hops: u8::try_from(hops).unwrap_or(u8::MAX),
        flooded: rx.flood,
        admin_session: false,
        reply: None,
        name_len: 0,
        data: ShortBytes::new(response.body)?,
    };
    ctx.inbox.put(free, row)
}

/// A copy of a packet that we sent is heard, whatever its hop count. Before a direct packet that
/// is not for us is dropped.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
///
/// Only a relay changes the path. A copy that is still as we sent it proves nothing.
pub fn on_echo(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>) {
    let repeated = |echo: &Echo| match echo.direct {
        None => rx.flood && !rx.path.is_empty(),
        Some(hops) => !rx.flood && rx.path.count() < usize::from(hops),
    };
    let echo = ctx
        .m
        .send
        .take_echo(|echo| echo.hash == rx.hash && repeated(echo));
    if let Some(echo) = echo {
        ctx.outcome(echo.token, Outcome::Relayed);
    }
}

// ---- Radio and power ----

/// If it is [`RadioState::Failed`], every send ends with `RadioFailed`. Those that do not fit
/// in this call follow in [`on_timer`].
pub fn on_radio_state(ctx: &mut Ctx<'_, '_>, state: RadioState) {
    ctx.m.send.closing = closing(state, ctx.health.power);
    close(ctx, HOOK_ACTIONS);
}

/// Without permission to send, sends end with `LowPower`, and before sleep with `ShuttingDown`.
/// Those that do not fit in this call follow in [`on_timer`].
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_power(ctx: &mut Ctx<'_, '_>, state: PowerState) {
    ctx.m.send.closing = closing(ctx.health.radio, state);
    close(ctx, FEW_ACTIONS);
}

fn close(ctx: &mut Ctx<'_, '_>, most: usize) {
    for _ in 0..most {
        if !close_one(ctx) {
            return;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
