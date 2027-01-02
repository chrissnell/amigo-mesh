//! What happens to a received packet, step by step.
//!
//! For a packet that one of our keys opens, in this order:
//!
//! 1. [`mailbox::on_heard`](crate::mailbox::on_heard).
//! 2. It is learned from: [`path::on_path`](crate::path::on_path) for a path to a contact and
//!    [`server::on_path`](crate::server::on_path) for one to a client.
//! 3. It is delivered. [`server`](crate::server) is always asked first. What it does not take
//!    goes on to [`app`](crate::app): a request to the endpoint, or from a client of either
//!    identity, and a text only to the endpoint. A text to the relay identity that
//!    [`server`](crate::server) leaves is neither confirmed nor delivered, as in MeshCore.
//! 4. It is relayed, if it still has to be.
//!
//! An advert goes to [`advert::on_advert`](crate::advert::on_advert) instead of 1 to 3. Only that
//! knows whether it is newer than the last one, so it calls
//! [`mailbox::on_heard`](crate::mailbox::on_heard) itself.

use amigo_proto::{
    Ack, AckCode, Addressed, Advert, Anon, Control, Group, GroupData, GroupText, Multipart,
    NodeHash, Packet, PacketHash, PathHashSize, PathReturn, PayloadType, PlainBuf, PublicKey,
    SharedSecret, Text, Trace, TransportCode, build::PathExtra, hash_input,
};
use amigo_radio::airtime::time_on_air;
use amigo_radio::{Db, Dbm, Duration};
use rand_chacha::rand_core::Rng;

use crate::ack::Repeat;
use crate::advert::Precheck;
use crate::app::{GroupMessage, TextResult};
use crate::core::{
    Ctx, FEW_ACTIONS, HOOK_ACTIONS, Handled, MANY_ACTIONS, Peer, Rx, RxOrigin, hook,
};
use crate::crypto::{Opened, open, packet_hash};
use crate::event::{Action, Fate, Note, Repeated, Through};
use crate::jobs::{self, Check, HeldId};
use crate::path::PathReply;
use crate::reply::{self, Sending, Way};
use crate::sched::count_drop;
use crate::settings::{RelayMode, UsbLog};
use crate::tables::{PeerMatch, peers};
use crate::timing::{rx_delay, score};
use crate::types::{
    ChannelId, DropReason, IdentityKeys, IdentitySlot, Link, PeerId, RxRow, RxWait, SeenState,
    TxExpects, TxOwner,
};
use crate::{ack, advert, app, mailbox, neighbour, path, relay, roles, send, server, trace};

/// Before the path that we took is told to the other node (`Mesh.cpp:177`).
const RECIPROCAL_DELAY: Duration = Duration::from_millis(500);

// ---- Arrival ----

/// A packet from the radio. At most [`RECEIVE_ACTIONS`](crate::core::RECEIVE_ACTIONS).
pub fn admit(
    ctx: &mut Ctx<'_, '_>,
    link: Link,
    bytes: &[u8],
    (snr, rssi): (Db, Dbm),
    airtime: Duration,
) {
    let arrival = Arrival {
        from: RxOrigin::Air(link),
        snr,
        rssi,
        airtime,
        frame: bytes,
    };
    if link == Link::LORA {
        ctx.health.counters.rx_airtime += airtime;
    }
    let Ok(packet) = Packet::parse(bytes) else {
        count_drop(ctx, DropReason::Malformed);
        let header = bytes.first().copied().unwrap_or(0);
        let fate = Fate::Dropped(DropReason::Malformed);
        note(ctx, &arrival, PacketHash([0; 8]), header, 0, fate);
        return;
    };
    let counters = &mut ctx.health.counters;
    let received = match packet.route.is_flood() {
        true => &mut counters.received_flood,
        false => &mut counters.received_direct,
    };
    *received = received.saturating_add(1);

    let hash = packet_hash(&hash_input::packet(&packet));
    // A copy of a known packet does not need to wait. The result is the same.
    let waits = packet.route.is_flood() && link == Link::LORA && ctx.seen.get(&hash).is_none();
    if waits {
        let sf = ctx.cfg.radio().lora.sf;
        let base = ctx.cfg.settings().rx_delay_base;
        let delay = rx_delay(base, score(snr, sf, bytes.len()), airtime);
        if delay > Duration::ZERO {
            let until = ctx.now + delay;
            match jobs::delay(ctx, &arrival.held(hash), until) {
                jobs::Delayed::Yes => return,
                jobs::Delayed::Repeat => {
                    count_drop(ctx, DropReason::DuplicateFlood);
                    return;
                }
                // Better too early than not at all.
                jobs::Delayed::NoRoom => {}
            }
        }
    }
    arrival.process(ctx, Turn::First);
}

/// A packet whose checksum is wrong. It is counted, and the log can get a note.
pub fn on_damaged(ctx: &mut Ctx<'_, '_>, link: Link, airtime: Duration) {
    let counters = &mut ctx.health.counters;
    counters.damaged = counters.damaged.saturating_add(1);
    if link == Link::LORA {
        counters.rx_airtime += airtime;
    }
    if ctx.cfg.settings().usb_log >= UsbLog::Packets {
        ctx.out.push(Action::Note(Note::Damaged { airtime }));
    }
}

/// Goes on with a held packet, after its delay or its job. Frees its row.
pub fn resume(ctx: &mut Ctx<'_, '_>, held: HeldId) {
    let Some(row) = ctx.jobs.held.take(held) else {
        return;
    };
    let turn = match row.wait {
        RxWait::Secret(peer) => Turn::Secret(peer),
        _ => Turn::First,
    };
    resume_row(ctx, &row, turn);
}

pub(crate) fn resume_row(ctx: &mut Ctx<'_, '_>, row: &RxRow, turn: Turn<'_>) {
    Arrival::from_held(ctx, row).process(ctx, turn);
}

/// What is known when a packet is looked at.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Turn<'a> {
    /// Nothing yet.
    First,
    /// The secret shared with this node was calculated, or cannot be.
    Secret(PeerId),
    /// The same for the sender of an anonymous request.
    Exchanged(Option<&'a SharedSecret>),
    /// Whether the signature of an advert is good.
    Checked(bool),
}

struct Arrival<'a> {
    from: RxOrigin,
    snr: Db,
    rssi: Dbm,
    airtime: Duration,
    frame: &'a [u8],
}

impl<'a> Arrival<'a> {
    fn from_held(ctx: &Ctx<'_, '_>, row: &'a RxRow) -> Self {
        let frame = row.frame.as_slice();
        Self {
            from: row.link.map_or(RxOrigin::Internal, RxOrigin::Air),
            snr: row.snr,
            rssi: row.rssi,
            airtime: time_on_air(&ctx.cfg.radio().lora, frame.len()),
            frame,
        }
    }

    fn held(&self, hash: PacketHash) -> jobs::ToHold<'a> {
        jobs::ToHold {
            link: match self.from {
                RxOrigin::Air(link) => Some(link),
                RxOrigin::Internal => None,
            },
            hash,
            snr: self.snr,
            rssi: self.rssi,
            frame: self.frame,
        }
    }

    fn facts(&self, ctx: &Ctx<'_, '_>, packet: &Packet<'a>) -> Rx<'a> {
        Rx {
            from: self.from,
            to: None,
            hash: packet_hash(&hash_input::packet(packet)),
            flood: packet.route.is_flood(),
            path: packet.path,
            region: ctx
                .cfg
                .regions()
                .of_packet(packet.route, packet.payload_type, packet.payload),
            share: packet.route.codes() == Some([TransportCode([0; 2]); 2]),
            snr: self.snr,
            rssi: self.rssi,
            frame: self.frame,
        }
    }

    fn process(&self, ctx: &mut Ctx<'_, '_>, turn: Turn<'_>) {
        // It could be read when it arrived.
        let Ok(packet) = Packet::parse(self.frame) else {
            return;
        };
        let mut rx = self.facts(ctx, &packet);
        let is_logged = ctx.cfg.settings().usb_log >= UsbLog::Info;
        let before = is_logged.then(|| ctx.seen.get(&rx.hash)).flatten();
        let fate = match handle(ctx, &mut rx, &packet, turn) {
            Ok(fate) => fate,
            Err(reason) => {
                count_drop(ctx, reason);
                Fate::Dropped(reason)
            }
        };
        if rx.from != RxOrigin::Internal {
            let header = self.frame.first().copied().unwrap_or(0);
            let hops = u8::try_from(packet.path.count()).unwrap_or(u8::MAX);
            note(ctx, self, rx.hash, header, hops, fate);
            note_repeat(ctx, &rx, before);
        }
    }
}

fn note(
    ctx: &mut Ctx<'_, '_>,
    arrival: &Arrival<'_>,
    hash: PacketHash,
    header: u8,
    hops: u8,
    fate: Fate,
) {
    if ctx.cfg.settings().usb_log >= UsbLog::Packets {
        ctx.out.push(Action::Note(Note::Packet {
            hash,
            header,
            hops,
            snr: Some(arrival.snr),
            rssi: Some(arrival.rssi),
            airtime: arrival.airtime,
            fate,
        }));
    }
}

/// Looks whether a received packet is a copy of one that we have sent, for the log. `before` is what
/// was known of it, and `None` if nothing is logged.
fn note_repeat(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, before: Option<SeenState>) {
    let of = match before {
        Some(SeenState::Own) => Repeated::Own,
        Some(SeenState::Relayed) if rx.flood => {
            let copied = ctx.tx.trail.on_heard(&rx.hash, rx.path);
            if copied.is_some_and(|copied| copied.is_first) {
                let counters = &mut ctx.health.counters;
                counters.came_back = counters.came_back.saturating_add(1);
            }
            Repeated::Flood(match copied {
                Some(copied) if copied.through_us => Through::Us,
                None if names_us(ctx, rx) => Through::Unknown,
                _ => Through::Others,
            })
        }
        Some(SeenState::Relayed) => Repeated::Direct,
        _ => return,
    };
    if ctx.cfg.settings().usb_log >= UsbLog::Details {
        let hash = rx.hash;
        ctx.out.push(Action::Note(Note::Repeat { hash, of }));
    }
}

/// Whether the prefix of our relay is anywhere in the path.
fn names_us(ctx: &Ctx<'_, '_>, rx: &Rx<'_>) -> bool {
    let keys = ctx.cfg.ids().get(IdentitySlot::Relay);
    keys.is_some_and(|keys| rx.path.hashes().any(|hash| hash.matches(keys.public())))
}

// ---- By route ----

type Result<T = Fate> = core::result::Result<T, DropReason>;

/// `Mesh.cpp:42-331`
fn handle(ctx: &mut Ctx<'_, '_>, rx: &mut Rx<'_>, packet: &Packet<'_>, turn: Turn<'_>) -> Result {
    // Before anything is dropped: a direct packet that went on is not for us any more.
    if rx.from != RxOrigin::Internal && ctx.seen.get(&rx.hash) == Some(SeenState::Own) {
        hook!(ctx, FEW_ACTIONS, send::on_echo(rx));
    }
    if rx.flood {
        return here(ctx, rx, packet, turn);
    }
    if packet.payload_type == PayloadType::Trace {
        return direct_trace(ctx, rx, packet);
    }
    if packet.payload_type == PayloadType::Control
        && Control::parse(packet.payload).is_ok_and(|control| control.is_zero_hop())
    {
        if !packet.path.is_empty() {
            return Err(DropReason::NotForUs);
        }
        hook!(ctx, HOOK_ACTIONS, neighbour::on_control(rx, packet.payload));
        return Ok(Fate::Heard);
    }
    if packet.path.is_empty() {
        here(ctx, rx, packet, turn)
    } else {
        direct(ctx, rx, packet, turn)
    }
}

fn direct_trace(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, packet: &Packet<'_>) -> Result {
    // Its path is a plain count of signal strengths.
    if packet.path.hash_size() != PathHashSize::One {
        return Err(DropReason::Malformed);
    }
    let trace = Trace::parse(packet.payload).map_err(|_| DropReason::Malformed)?;
    let Some(next) = trace.next_hop(packet.path.count()) else {
        hook!(ctx, HOOK_ACTIONS, trace::on_end(rx, &trace));
        return Ok(Fate::Heard);
    };
    if !is_relay(ctx, next) {
        return Err(DropReason::NotForUs);
    }
    relay_once(ctx, rx, packet)
}

/// A direct packet with hops left. It is never delivered, and is marked only if it goes on: we
/// can be a later hop of it too.
fn direct(ctx: &mut Ctx<'_, '_>, rx: &mut Rx<'_>, packet: &Packet<'_>, turn: Turn<'_>) -> Result {
    let ours = match Ack::parse(packet.payload) {
        Ok(ack) if packet.payload_type == PayloadType::Ack => on_ack(ctx, rx, ack.code),
        _ => false,
    };
    if ours {
        // MeshCore would send on a broken packet here, if we are also the next hop.
        return Ok(Fate::Heard);
    }
    let next = packet.path.first();
    if !next.is_some_and(|hash| is_relay(ctx, hash.as_bytes())) {
        return Err(DropReason::NotForUs);
    }
    match packet.payload_type {
        PayloadType::Ack => {
            check_new(ctx, rx, &rx.hash)?;
            relay::forward_ack(ctx, rx, packet, packet.payload, None)?;
            mark(ctx, rx, SeenState::Relayed);
            Ok(Fate::Relayed)
        }
        PayloadType::Multipart => {
            let multipart = Multipart::parse(packet.payload).map_err(|_| DropReason::Malformed)?;
            let hash = hash_input::multipart_ack(packet).ok_or(DropReason::NotForUs)?;
            let hash = packet_hash(&hash);
            check_new(ctx, rx, &hash)?;
            let remaining = Some(multipart.remaining);
            relay::forward_ack(ctx, rx, packet, multipart.inner, remaining)?;
            ctx.seen.mark(&hash, SeenState::Relayed, ctx.now);
            Ok(Fate::Relayed)
        }
        _ => {
            if packet.path.count() == 1
                && let Some(fate) = last_hop_to_endpoint(ctx, rx, packet, turn)?
            {
                return Ok(fate);
            }
            relay_once(ctx, rx, packet)
        }
    }
}

/// Nobody is behind us on this path, but our own endpoint can be meant. Stock paths end at the
/// relay before, but one that somebody has typed can name us.
fn last_hop_to_endpoint(
    ctx: &mut Ctx<'_, '_>,
    rx: &mut Rx<'_>,
    packet: &Packet<'_>,
    turn: Turn<'_>,
) -> Result<Option<Fate>> {
    let to = match packet.payload_type {
        PayloadType::AnonReq => Anon::parse(packet.payload).map(|packet| packet.to),
        PayloadType::Path | PayloadType::Req | PayloadType::Response | PayloadType::TxtMsg => {
            Addressed::parse(packet.payload).map(|packet| packet.to)
        }
        _ => return Ok(None),
    };
    let to = to.ok().and_then(|hash| find(ctx, hash));
    if to != Some(IdentitySlot::Endpoint) {
        return Ok(None);
    }
    check_new(ctx, rx, &rx.hash)?;
    rx.to = to;
    let opened = match packet.payload_type {
        PayloadType::AnonReq => open_anonymous(ctx, rx, packet, turn),
        _ => open_addressed(ctx, rx, packet, turn),
    }?;
    Ok((opened != Opening::No).then_some(Fate::Heard))
}

fn relay_once(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, packet: &Packet<'_>) -> Result {
    check_new(ctx, rx, &rx.hash)?;
    relay::forward(ctx, rx, packet)?;
    mark(ctx, rx, SeenState::Relayed);
    Ok(Fate::Relayed)
}

fn is_relay(ctx: &Ctx<'_, '_>, hash: &[u8]) -> bool {
    let keys = identity(ctx, IdentitySlot::Relay);
    keys.is_some_and(|keys| keys.public().starts_with(hash))
}

/// The keys of an identity that takes part. A disabled relay identity does not, as if there were
/// none.
pub(crate) fn identity<'c>(ctx: &'c Ctx<'_, '_>, slot: IdentitySlot) -> Option<&'c IdentityKeys> {
    let mode = || roles::relay_mode(&ctx.m.roles, ctx.cfg.settings());
    if slot == IdentitySlot::Relay && mode() == RelayMode::Disabled {
        return None;
    }
    ctx.cfg.ids().get(slot)
}

fn find(ctx: &Ctx<'_, '_>, hash: NodeHash) -> Option<IdentitySlot> {
    let slot = ctx.cfg.ids().find(hash)?;
    identity(ctx, slot).map(|_| slot)
}

// ---- Copies ----

fn mark(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, state: SeenState) {
    // What our two identities send each other was never on air.
    if rx.from != RxOrigin::Internal {
        ctx.seen.mark(&rx.hash, state, ctx.now);
    }
}

const fn repeat(rx: &Rx<'_>) -> DropReason {
    if rx.flood {
        DropReason::DuplicateFlood
    } else {
        DropReason::DuplicateDirect
    }
}

/// Refuses a copy, also of a packet that waits for work with keys.
fn check_new(ctx: &Ctx<'_, '_>, rx: &Rx<'_>, hash: &PacketHash) -> Result<()> {
    let known = ctx.seen.get(hash).is_some() || jobs::is_pending(ctx, hash);
    if rx.from != RxOrigin::Internal && known {
        Err(repeat(rx))
    } else {
        Ok(())
    }
}

/// The same for a flood. Another copy can be relayed if the settings say so and the first one
/// could not go further on its way. Then the answer is what became of it.
fn is_first(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, packet: &Packet<'_>) -> Result<Option<Fate>> {
    let Err(repeat) = check_new(ctx, rx, &rx.hash) else {
        return Ok(None);
    };
    let blocked = matches!(
        ctx.seen.get(&rx.hash),
        Some(SeenState::NotRelayed(
            DropReason::HopLimit | DropReason::PathFull | DropReason::Loop
        ))
    );
    if !(rx.flood && blocked && ctx.cfg.settings().relay_later_copy) {
        return Err(repeat);
    }
    relay::forward(ctx, rx, packet).map_err(|_| repeat)?;
    mark(ctx, rx, SeenState::Relayed);
    Ok(Some(Fate::Relayed))
}

/// Relays a flood that was not for us alone.
fn route(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, packet: &Packet<'_>) -> Result {
    if !rx.flood || rx.from == RxOrigin::Internal {
        return Err(DropReason::NotForUs);
    }
    match relay::forward(ctx, rx, packet) {
        Ok(()) => {
            mark(ctx, rx, SeenState::Relayed);
            Ok(Fate::Relayed)
        }
        Err(reason) => {
            mark(ctx, rx, SeenState::NotRelayed(reason));
            Err(reason)
        }
    }
}

// ---- Floods, and direct packets at their last hop ----

/// Each packet is marked before it is opened.
fn here(ctx: &mut Ctx<'_, '_>, rx: &mut Rx<'_>, packet: &Packet<'_>, turn: Turn<'_>) -> Result {
    match packet.payload_type {
        PayloadType::Ack => acknowledgement(ctx, rx, packet),
        PayloadType::Path | PayloadType::Req | PayloadType::Response | PayloadType::TxtMsg => {
            let view = Addressed::parse(packet.payload).map_err(|_| DropReason::Malformed)?;
            to_one(ctx, rx, packet, turn, find(ctx, view.to))
        }
        PayloadType::AnonReq => {
            let view = Anon::parse(packet.payload).map_err(|_| DropReason::Malformed)?;
            to_one(ctx, rx, packet, turn, find(ctx, view.to))
        }
        PayloadType::GrpTxt | PayloadType::GrpData => group(ctx, rx, packet),
        PayloadType::Advert => advert(ctx, rx, packet, turn),
        PayloadType::RawCustom if !rx.flood => {
            check_new(ctx, rx, &rx.hash)?;
            mark(ctx, rx, SeenState::Handled);
            hook!(ctx, HOOK_ACTIONS, app::on_raw(rx, packet.payload));
            Ok(Fate::Heard)
        }
        PayloadType::Multipart => multipart(ctx, rx, packet),
        // Nobody floods these yet, and unknown ones are never passed on (`Mesh.cpp:326-329`).
        _ => Err(DropReason::NotForUs),
    }
}

fn acknowledgement(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, packet: &Packet<'_>) -> Result {
    let ack = Ack::parse(packet.payload).map_err(|_| DropReason::Malformed)?;
    if let Some(fate) = is_first(ctx, rx, packet)? {
        return Ok(fate);
    }
    mark(ctx, rx, SeenState::Handled);
    if on_ack(ctx, rx, ack.code) {
        Ok(Fate::Heard)
    } else {
        route(ctx, rx, packet)
    }
}

/// Whether the acknowledgement was for us.
fn on_ack(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, code: AckCode) -> bool {
    let handled = hook!(ctx, FEW_ACTIONS, ack::on_ack(rx, code));
    #[cfg(test)]
    let handled = tests::expected(code).unwrap_or(handled);
    handled == Handled::Yes
}

/// Only acknowledgements come in several parts, and never by a flood, so these are not relayed
/// (`Mesh.cpp:300-324`).
fn multipart(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, packet: &Packet<'_>) -> Result {
    let parts = Multipart::parse(packet.payload).map_err(|_| DropReason::Malformed)?;
    let hash = hash_input::multipart_ack(packet);
    let (Some(ack), Some(hash)) = (parts.ack(), hash) else {
        return Err(if packet.payload.len() <= 2 {
            DropReason::Malformed
        } else {
            DropReason::NotForUs
        });
    };
    let hash = packet_hash(&hash);
    check_new(ctx, rx, &hash)?;
    ctx.seen.mark(&hash, SeenState::Handled, ctx.now);
    if on_ack(ctx, rx, ack.code) {
        Ok(Fate::Heard)
    } else {
        Err(DropReason::NotForUs)
    }
}

fn to_one(
    ctx: &mut Ctx<'_, '_>,
    rx: &mut Rx<'_>,
    packet: &Packet<'_>,
    turn: Turn<'_>,
    to: Option<IdentitySlot>,
) -> Result {
    if let Some(fate) = is_first(ctx, rx, packet)? {
        return Ok(fate);
    }
    rx.to = to;
    if to.is_some() {
        let opened = match packet.payload_type {
            PayloadType::AnonReq => open_anonymous(ctx, rx, packet, turn),
            _ => open_addressed(ctx, rx, packet, turn),
        }?;
        if opened != Opening::No {
            return Ok(Fate::Heard);
        }
    }
    mark(ctx, rx, SeenState::Handled);
    let routed = route(ctx, rx, packet);
    if to.is_some() {
        routed.map_err(|_| DropReason::BadCheck)
    } else {
        routed
    }
}

/// Everybody who has the channel's key gets it, so it is always relayed too.
fn group(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, packet: &Packet<'_>) -> Result {
    let view = Group::parse(packet.payload).map_err(|_| DropReason::Malformed)?;
    if let Some(fate) = is_first(ctx, rx, packet)? {
        return Ok(fate);
    }
    mark(ctx, rx, SeenState::Handled);
    let mut plain = PlainBuf::new();
    let channel = open_group(ctx, &view, &mut plain);
    if let Some(channel) = channel {
        let data = plain.as_slice();
        let message = match packet.payload_type {
            PayloadType::GrpTxt => GroupText::parse(data).map(GroupMessage::Text),
            _ => GroupData::parse(data).map(GroupMessage::Data),
        };
        if let Ok(message) = message {
            hook!(ctx, HOOK_ACTIONS, app::on_group(rx, channel, &message));
        }
    }
    match route(ctx, rx, packet) {
        Err(_) if channel.is_some() => Ok(Fate::Heard),
        routed => routed,
    }
}

fn open_group(ctx: &Ctx<'_, '_>, view: &Group<'_>, plain: &mut PlainBuf) -> Option<ChannelId> {
    let mut channels = ctx.cfg.channels().candidates(view.channel);
    channels.find_map(|(id, channel)| {
        let opened = open(&channel.secret, &view.sealed, plain);
        matches!(opened, Opened::Plain(_)).then_some(id)
    })
}

fn advert(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, packet: &Packet<'_>, turn: Turn<'_>) -> Result {
    let advert = Advert::parse(packet.payload).map_err(|_| DropReason::Malformed)?;
    let ids = ctx.cfg.ids();
    let mut own = IdentitySlot::ALL
        .into_iter()
        .filter_map(|slot| ids.get(slot));
    if own.any(|keys| *keys.public() == advert.key) {
        return Err(DropReason::Reflected);
    }
    // Nobody has signed the bytes after the first 32, so anyone could make new packets of it
    // that are valid, without end.
    if advert.has_excess() {
        return Err(DropReason::Malformed);
    }
    if let Some(fate) = is_first(ctx, rx, packet)? {
        return Ok(fate);
    }
    if let Turn::Checked(good) = turn
        && ctx.cfg.settings().usb_log >= UsbLog::Details
    {
        let hash = rx.hash;
        ctx.out.push(Action::Note(Note::Signature { hash, good }));
    }
    match turn {
        Turn::Checked(true) => {}
        Turn::Checked(false) => {
            mark(ctx, rx, SeenState::Handled);
            return Err(DropReason::BadSignature);
        }
        _ => {
            if hook!(ctx, 0, advert::precheck(rx, &advert)) == Precheck::Skip {
                mark(ctx, rx, SeenState::Handled);
                return Err(DropReason::NotForUs);
            }
            jobs::hold(ctx, rx, RxWait::Advert)?;
            return Ok(Fate::Heard);
        }
    }
    mark(ctx, rx, SeenState::Handled);
    hook!(ctx, HOOK_ACTIONS, advert::on_advert(rx, &advert));
    // It was good for something, even if it goes no further.
    Ok(route(ctx, rx, packet).unwrap_or(Fate::Heard))
}

// ---- Packets for us ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Opening {
    /// It is delivered and marked.
    Done,
    /// It waits for a secret.
    Held,
    /// It was for somebody else with the same first byte, or it is broken or forged.
    No,
}

fn open_addressed(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    packet: &Packet<'_>,
    turn: Turn<'_>,
) -> Result<Opening> {
    let view = Addressed::parse(packet.payload).map_err(|_| DropReason::Malformed)?;
    let Some(to) = rx.to else {
        return Ok(Opening::No);
    };
    // Both directions share one key, so a packet of ours would open if somebody sends it back
    // with its two addresses exchanged.
    if rx.from != RxOrigin::Internal && ctx.sent.contains(&view.sealed) {
        mark(ctx, rx, SeenState::Handled);
        return Err(DropReason::Reflected);
    }
    let after = match turn {
        Turn::Secret(peer) => Some(peer),
        _ => None,
    };
    let mut plain = PlainBuf::new();
    match find_sender(ctx, to, &view, after, &mut plain) {
        Found::Sender(key) => {
            mark(ctx, rx, SeenState::Handled);
            let peer = peer(ctx, to, key);
            deliver(ctx, rx, packet.payload_type, &peer, plain.as_slice())?;
            Ok(Opening::Done)
        }
        Found::NoSecret(peer) => {
            jobs::hold(ctx, rx, RxWait::Secret(peer))?;
            Ok(Opening::Held)
        }
        Found::Nobody => {
            count_failed(ctx, to);
            Ok(Opening::No)
        }
    }
}

enum Found {
    Sender(PublicKey),
    /// It can be from this node, but the secret shared with it is not known yet.
    NoSecret(PeerId),
    Nobody,
}

/// Tries everybody whose key starts like that of the sender. `after` is the one whose secret was
/// asked for last. Nobody is asked for twice, so this comes to an end.
fn find_sender(
    ctx: &Ctx<'_, '_>,
    to: IdentitySlot,
    view: &Addressed<'_>,
    after: Option<PeerId>,
    plain: &mut PlainBuf,
) -> Found {
    let other = other(to);
    let own = identity(ctx, other)
        .filter(|keys| keys.public().node_hash() == view.from)
        .map(|keys| PeerMatch {
            id: PeerId::Own(other),
            key: keys.public(),
            secret: ctx.cfg.ids().pair_secret(),
        });
    let mut asked = after.is_some();
    let mut missing = None;
    for peer in own
        .into_iter()
        .chain(peers(ctx.contacts, ctx.clients, to, view.from))
    {
        if let Some(secret) = peer.secret {
            if let Opened::Plain(_) = open(secret, &view.sealed, plain) {
                return Found::Sender(*peer.key);
            }
        } else if !asked && missing.is_none() && view.sealed.can_open() {
            missing = (!jobs::is_bad(ctx, peer.key)).then_some(peer.id);
        }
        if Some(peer.id) == after {
            asked = false;
        }
    }
    missing.map_or(Found::Nobody, Found::NoSecret)
}

const fn other(slot: IdentitySlot) -> IdentitySlot {
    match slot {
        IdentitySlot::Endpoint => IdentitySlot::Relay,
        IdentitySlot::Relay => IdentitySlot::Endpoint,
    }
}

/// Everything that the owner of this key is to one of our identities.
fn peer(ctx: &Ctx<'_, '_>, to: IdentitySlot, key: PublicKey) -> Peer {
    let other = other(to);
    let own = identity(ctx, other);
    Peer {
        key,
        contact: (to == IdentitySlot::Endpoint)
            .then(|| ctx.contacts.find(&key))
            .flatten(),
        client: ctx.clients.find(to, &key),
        own: own
            .is_some_and(|keys| *keys.public() == key)
            .then_some(other),
    }
}

fn count_failed(ctx: &mut Ctx<'_, '_>, to: IdentitySlot) {
    let [endpoint, relay] = &mut ctx.health.counters.failed_checks;
    let count = match to {
        IdentitySlot::Endpoint => endpoint,
        IdentitySlot::Relay => relay,
    };
    *count = count.saturating_add(1);
}

fn open_anonymous(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    packet: &Packet<'_>,
    turn: Turn<'_>,
) -> Result<Opening> {
    let view = Anon::parse(packet.payload).map_err(|_| DropReason::Malformed)?;
    let Some(to) = rx.to else {
        return Ok(Opening::No);
    };
    let from = peer(ctx, to, view.from);
    let secret = from.ids().find_map(|id| jobs::secret(ctx, id)).cloned();
    let secret = match (secret, turn) {
        (Some(secret), _) => Some(secret),
        (None, Turn::Exchanged(secret)) => secret.cloned(),
        (None, Turn::Secret(_)) => None,
        _ if jobs::is_bad(ctx, &view.from) || !view.sealed.can_open() => None,
        _ => {
            // For a node that has a row, the secret is kept there, and needed once only.
            let wait = from.ids().next().map_or(RxWait::Anonymous, RxWait::Secret);
            jobs::hold(ctx, rx, wait)?;
            return Ok(Opening::Held);
        }
    };
    let mut plain = PlainBuf::new();
    let Some(secret) =
        secret.filter(|secret| matches!(open(secret, &view.sealed, &mut plain), Opened::Plain(_)))
    else {
        count_failed(ctx, to);
        return Ok(Opening::No);
    };
    mark(ctx, rx, SeenState::Handled);
    hook!(ctx, 0, mailbox::on_heard(&view.from));
    hook!(
        ctx,
        HOOK_ACTIONS,
        server::on_anonymous(rx, &view.from, &secret, plain.as_slice())
    );
    Ok(Opening::Done)
}

/// Hands on what `peer` has sent to us. An error means that it cannot be read.
fn deliver(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    kind: PayloadType,
    peer: &Peer,
    data: &[u8],
) -> Result<()> {
    hook!(ctx, 0, mailbox::on_heard(&peer.key));
    match kind {
        PayloadType::Path => {
            let path = PathReturn::parse(data).map_err(|_| DropReason::Malformed)?;
            deliver_path(ctx, rx, peer, &path);
        }
        PayloadType::Response => {
            let _ = hook!(ctx, HOOK_ACTIONS, send::on_response(rx, peer, data));
        }
        PayloadType::Req => {
            let for_app = rx.to == Some(IdentitySlot::Endpoint) || peer.client.is_some();
            if hook!(ctx, MANY_ACTIONS, server::on_request(rx, peer, data)) == Handled::No
                && for_app
            {
                hook!(ctx, MANY_ACTIONS, app::on_request(rx, peer, data));
            }
        }
        _ => {
            let text = Text::parse(data).map_err(|_| DropReason::Malformed)?;
            if hook!(ctx, MANY_ACTIONS, server::on_text(rx, peer, &text)) == Handled::No
                && rx.to == Some(IdentitySlot::Endpoint)
            {
                deliver_text(ctx, rx, peer, &text);
            }
        }
    }
    Ok(())
}

fn deliver_text(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, text: &Text<'_>) {
    let confirmed = match hook!(ctx, FEW_ACTIONS, ack::on_text(rx, peer, text)) {
        Repeat::Again => true,
        Repeat::First => {
            hook!(ctx, HOOK_ACTIONS, app::on_text(rx, peer, text)) == TextResult::Accepted
        }
    };
    if confirmed {
        hook!(ctx, FEW_ACTIONS, ack::confirm(rx, peer, text));
    }
}

/// The path first, and then what came with it. After that, the other node gets its path to us.
fn deliver_path(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, path: &PathReturn<'_>) {
    let to = peer
        .own
        .map(PeerId::Own)
        .or(peer.contact.map(PeerId::Contact));
    let reply = match to {
        Some(_) => hook!(ctx, FEW_ACTIONS, path::on_path(rx, peer, path)),
        None => PathReply::None,
    };
    if peer.client.is_some() {
        hook!(ctx, FEW_ACTIONS, server::on_path(rx, peer, path));
    }
    if let Some(ack) = path.ack() {
        let _ = hook!(ctx, FEW_ACTIONS, ack::on_ack(rx, ack));
    } else if let Some(response) = path.response() {
        let _ = hook!(ctx, HOOK_ACTIONS, send::on_response(rx, peer, response));
    }
    if let (PathReply::Reciprocal, Some(to), true) = (reply, to, rx.flood) {
        let mut random = [0; 4];
        ctx.rng.fill_bytes(&mut random);
        let sending = Sending {
            owner: TxOwner::Reply,
            way: Way::Direct(path.path),
            delay: RECIPROCAL_DELAY,
            expects: TxExpects::Nothing,
            sign: false,
        };
        // Without room it is not sent. The next flood from there leads here again.
        let _ = reply::path_return(ctx, to, rx.path, PathExtra::Nothing(random), &sending);
    }
}

// ---- Packets that were kept for the check of a signature ----

/// Opens a packet again, with the same checks as the first time, for
/// [`jobs::verify`](crate::jobs::verify). `None` if the sender or our key is gone.
pub(crate) fn reopen<T>(
    ctx: &mut Ctx<'_, '_>,
    row: &RxRow,
    check: Check,
    then: impl FnOnce(&mut Ctx<'_, '_>, &jobs::Opened<'_>) -> T,
) -> Option<T> {
    let arrival = Arrival::from_held(ctx, row);
    let packet = Packet::parse(arrival.frame).ok()?;
    let view = Addressed::parse(packet.payload).ok()?;
    let mut rx = arrival.facts(ctx, &packet);
    let to = find(ctx, view.to)?;
    rx.to = Some(to);
    let mut plain = PlainBuf::new();
    let Found::Sender(key) = find_sender(ctx, to, &view, None, &mut plain) else {
        return None;
    };
    let opened = jobs::Opened {
        check,
        rx,
        peer: peer(ctx, to, key),
        data: plain.as_slice(),
    };
    Some(then(ctx, &opened))
}

#[cfg(test)]
pub(crate) mod tests;
