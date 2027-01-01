//! The smallest [`crate::reply`] that these tests can do with, so that they depend on no scheduler
//! and no job. Packets are encrypted as on air.

use amigo_proto::build::{self, PathExtra};
use amigo_proto::{
    Addressed, Anon, Buf, Group, Packet, PathRef, PayloadType, PlainBuf, Route, hash_input,
};

use crate::core::{Ctx, Peer, Rx};
use crate::crypto::{packet_hash, seal};
use crate::event::FailReason;
pub(crate) use crate::reply::{ReplyContext, Sending, Way, sender};
use crate::types::{
    ChannelId, Link, PeerId, PendingReply, Port, RegionChoice, SeenState, ShortBytes, TxRow,
    TxSlot, TxState,
};

type Queued = Result<TxSlot, FailReason>;

pub(crate) fn plain(
    ctx: &mut Ctx<'_, '_>,
    kind: PayloadType,
    payload: &[u8],
    sending: &Sending<'_>,
) -> Queued {
    let slot = put(ctx, None, kind, payload, sending)?;
    complete(ctx, slot, payload)?;
    Ok(slot)
}

pub(crate) fn datagram(
    ctx: &mut Ctx<'_, '_>,
    to: PeerId,
    kind: PayloadType,
    data: &[u8],
    sending: &Sending<'_>,
) -> Queued {
    let slot = put(ctx, Some(to), kind, data, sending)?;
    if !sending.sign {
        finish(ctx, slot)?;
    }
    Ok(slot)
}

pub(crate) fn path_return(
    ctx: &mut Ctx<'_, '_>,
    to: PeerId,
    path: PathRef<'_>,
    extra: PathExtra<'_>,
    sending: &Sending<'_>,
) -> Queued {
    let data = build::path_return(path, extra).map_err(|_| FailReason::TooLarge)?;
    datagram(ctx, to, PayloadType::Path, data.as_slice(), sending)
}

pub(crate) fn anonymous(
    ctx: &mut Ctx<'_, '_>,
    to: PeerId,
    data: &[u8],
    sending: &Sending<'_>,
) -> Queued {
    datagram(ctx, to, PayloadType::AnonReq, data, sending)
}

pub(crate) fn group(
    ctx: &mut Ctx<'_, '_>,
    channel: ChannelId,
    kind: PayloadType,
    data: &[u8],
    sending: &Sending<'_>,
) -> Queued {
    let row = ctx.cfg.channels().get(channel).unwrap();
    let mut out = PlainBuf::new();
    let sealed = seal(&row.secret, data, &mut out).unwrap();
    let channel = row.hash;
    let payload = Group { channel, sealed }.to_payload().unwrap();
    plain(ctx, kind, payload.as_slice(), sending)
}

pub(crate) fn finish(ctx: &mut Ctx<'_, '_>, draft: TxSlot) -> Result<(), FailReason> {
    let row = ctx.tx.rows.get(draft).unwrap();
    assert!(matches!(row.state, TxState::Preparing { .. }));
    let to = row.peer.unwrap();
    let (key, secret) = match to {
        PeerId::Contact(id) => {
            let contact = ctx.contacts.get(id).unwrap();
            (contact.key, contact.secret.clone())
        }
        PeerId::Own(id) => {
            let key = *ctx.cfg.ids().get(id).unwrap().public();
            (key, ctx.cfg.ids().pair_secret().cloned())
        }
        PeerId::Client(_) => panic!("no test writes to a client"),
    };
    let Some(secret) = secret else {
        return Ok(());
    };
    let from = sender(ctx, to).unwrap();
    let from = *ctx.cfg.ids().get(from).unwrap().public();
    let packet = Packet::parse(row.bytes.as_slice()).unwrap();
    let mut out = PlainBuf::new();
    let sealed = seal(&secret, packet.payload, &mut out).unwrap();
    let to = key.node_hash();
    let payload = if packet.payload_type == PayloadType::AnonReq {
        Anon { to, from, sealed }.to_payload()
    } else {
        let from = from.node_hash();
        Addressed { to, from, sealed }.to_payload()
    };
    complete(ctx, draft, payload.unwrap().as_slice())
}

pub(crate) fn context(ctx: &Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer) -> Option<ReplyContext> {
    let pending = PendingReply {
        peer: peer.ids().next()?,
        identity: rx.to?,
        link: Some(Link::LORA),
        port: Port(0),
        tag: 0,
        limit: 0,
        until: ctx.now,
        flooded: None,
        region: RegionChoice::Default,
        hash_size: ctx.cfg.settings().path_hash_size(),
        want_reply: false,
    };
    Some(ReplyContext::from(&pending))
}

fn put(
    ctx: &mut Ctx<'_, '_>,
    peer: Option<PeerId>,
    kind: PayloadType,
    data: &[u8],
    sending: &Sending<'_>,
) -> Queued {
    let free = ctx.tx.rows.values().iter().position(Option::is_none);
    let free = u8::try_from(free.ok_or(FailReason::QueueFull)?).unwrap();
    let size = ctx.cfg.settings().path_hash_size();
    let (route, path, region) = match sending.way {
        Way::Flood { region, hash_size } => {
            let route = ctx.cfg.regions().flood_route(region, kind, data);
            let route = route.ok_or(FailReason::UnknownRegion)?;
            (route, PathRef::empty(hash_size), region)
        }
        Way::Direct(path) => (Route::Direct, path, RegionChoice::None),
        Way::ZeroHop => (Route::Direct, PathRef::empty(size), RegionChoice::None),
    };
    let row = TxRow {
        state: TxState::Preparing {
            not_before: ctx.now + sending.delay,
        },
        owner: sending.owner,
        link: Link::LORA,
        priority: 0,
        order: ctx.number(),
        peer,
        region,
        attempt: 0,
        attempts_left: 0,
        auto_route: false,
        expects: sending.expects,
        deadline: None,
        acks: [amigo_proto::AckCode([0; 4]); 4],
        bytes: frame(route, kind, path, data),
    };
    Ok(ctx.tx.rows.put(free, row).unwrap())
}

fn complete(ctx: &mut Ctx<'_, '_>, slot: TxSlot, payload: &[u8]) -> Result<(), FailReason> {
    let row = ctx.tx.rows.get_mut(slot).unwrap();
    let TxState::Preparing { not_before } = row.state else {
        panic!("{row:?}");
    };
    let draft = Packet::parse(row.bytes.as_slice()).unwrap();
    let (kind, flood) = (draft.payload_type, draft.route.is_flood());
    let route = match flood {
        true => ctx.cfg.regions().flood_route(row.region, kind, payload),
        false => Some(draft.route),
    };
    let route = route.ok_or(FailReason::UnknownRegion)?;
    let bytes = frame(route, kind, draft.path, payload);
    row.bytes = bytes;
    row.state = TxState::Waiting {
        not_before,
        blocked_since: None,
    };
    let packet = Packet::parse(row.bytes.as_slice()).unwrap();
    let hash = packet_hash(&hash_input::packet(&packet));
    ctx.seen.mark(&hash, SeenState::Own, ctx.now);
    Ok(())
}

fn frame(
    route: Route,
    kind: PayloadType,
    path: PathRef<'_>,
    payload: &[u8],
) -> ShortBytes<{ amigo_radio::MAX_FRAME }> {
    let payload = Buf::<184>::from_slice(payload).unwrap();
    let packet = Packet::new(route, kind, path, payload.as_slice()).unwrap();
    let mut out = [0; amigo_proto::MAX_FRAME];
    let len = packet.write(&mut out).unwrap();
    ShortBytes::new(&out[..len]).unwrap()
}
