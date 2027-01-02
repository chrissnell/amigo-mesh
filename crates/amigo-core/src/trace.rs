//! Traces.

use amigo_proto::{
    Buf, BuildError, Packet, PathHashSize, PathRef, PayloadBuf, PayloadType, Trace, TraceHashSize,
};
use amigo_radio::{Duration, Instant};
use rand_chacha::rand_core::Rng;

use crate::advert::sender;
use crate::config::BootState;
use crate::core::{Ctx, Rx, hook};
use crate::event::{Area, Body, FailReason, Outcome, SendRequest};
use crate::neighbour::{self, one_byte, random_tag};
use crate::types::{
    IdentitySlot, InboxKind, InboxRow, TxExpects, TxOwner, TxSlot, TxState, Uptime,
};
use crate::{reply, send};

/// Traces that wait for their return at once.
const PENDING: usize = 4;
/// More signal strengths than this have no room in the length of a path (`Mesh.cpp:43`).
const MAX_HOPS: usize = 63;

/// What this module keeps.
#[derive(Debug)]
pub struct State {
    pending: [Option<Pending>; PENDING],
}

/// Ends with its packet, see [`is_open`].
#[derive(Clone, Copy, Debug)]
struct Pending {
    tag: u32,
    slot: TxSlot,
    from: IdentitySlot,
}

impl State {
    pub fn new(_boot: &BootState, _now: Instant) -> Self {
        Self {
            pending: [None; PENDING],
        }
    }
}

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(_state: &State) -> Option<Instant> {
    // The time for the answer is over when `send` ends the packet.
    None
}

/// Does one thing that is due.
pub fn on_timer(_ctx: &mut Ctx<'_, '_>) {}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(_ctx: &mut Ctx<'_, '_>, _area: Area) {}

/// Whether the send of this trace has no outcome yet.
fn is_open(ctx: &Ctx<'_, '_>, pending: &Pending) -> bool {
    let row = ctx.tx.rows.get(pending.slot);
    row.is_some_and(|row| matches!(row.owner, TxOwner::Send(_)))
}

/// A trace that ends here, every copy, whoever started it. The signal strengths are in
/// [`Rx::frame`], see [`Packet::trace_snrs`](amigo_proto::Packet::trace_snrs).
///
/// Every node that hears the last hop gets here, so most of them are not ours. If the inbox is
/// full, the send goes on waiting, as if nothing had come back.
pub fn on_end(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, trace: &Trace<'_>) {
    let pending = ctx.m.trace.pending.iter().flatten().copied();
    let mut ours = pending.filter(|one| one.tag == trace.tag && is_open(ctx, one));
    let Some(pending) = ours.next() else {
        return;
    };
    if !is_same(ctx, pending.slot, trace) {
        return;
    }
    let Some(data) = results(rx, trace) else {
        return;
    };
    let kind = InboxKind::Trace {
        hash_size: trace.hash_size(),
    };
    let row = neighbour::unproven(rx, pending.from, kind, data.as_slice());
    let row = row.map(|row| InboxRow {
        tag: trace.tag,
        ..row
    });
    let Some(answer) = row.and_then(|row| neighbour::keep(ctx, row)) else {
        return;
    };
    for place in &mut ctx.m.trace.pending {
        if place.is_some_and(|one| one.slot == pending.slot) {
            *place = None;
        }
    }
    hook!(ctx, 1, send::end(pending.slot, Outcome::Replied(answer)));
}

/// Whether this is the trace in the packet, and that has been on air.
fn is_same(ctx: &Ctx<'_, '_>, slot: TxSlot, trace: &Trace<'_>) -> bool {
    ctx.tx.rows.get(slot).is_some_and(|row| {
        let was_sent = matches!(
            row.state,
            TxState::Transmitting { .. } | TxState::AwaitingAck { .. }
        );
        let packet = Packet::parse(row.bytes.as_slice());
        was_sent
            && packet
                .is_ok_and(|packet| Trace::parse(packet.payload).is_ok_and(|ours| ours == *trace))
    })
}

/// The route, the signal strength at each hop, and ours.
fn results(rx: &Rx<'_>, trace: &Trace<'_>) -> Option<Buf<{ InboxRow::DATA }>> {
    let snrs = Packet::parse(rx.frame).ok()?.trace_snrs()?;
    if snrs.len() != trace.route().len() / trace.hash_size().len() {
        return None;
    }
    let mut data = Buf::new();
    data.extend(trace.route()).ok()?;
    data.extend(snrs).ok()?;
    data.extend(&one_byte(rx.snr).to_le_bytes()).ok()?;
    Some(data)
}

/// An application sends a trace. This gives the token an outcome at once, or a packet of
/// [`TxOwner::Send`](crate::TxOwner::Send) that expects an answer. Keep its slot: when the trace
/// comes back, [`send::end`](crate::send::end) takes it. [`send`](crate::send) ends all others,
/// and then the slot is outdated.
pub fn on_send(ctx: &mut Ctx<'_, '_>, request: &SendRequest<'_>) {
    if let Err(why) = try_send(ctx, request) {
        ctx.outcome(request.token, Outcome::Failed(why));
    }
}

fn try_send(ctx: &mut Ctx<'_, '_>, request: &SendRequest<'_>) -> Result<(), FailReason> {
    let Body::Trace { route, hash_size } = request.body else {
        return Err(FailReason::NotAllowed);
    };
    if send::in_use(ctx, request.token) {
        return Err(FailReason::Duplicate);
    }
    sender(ctx, request.from)?;
    let tag = random_tag(ctx);
    let code = ctx.rng.next_u32();
    let payload = build(tag, code, route, hash_size)?;
    let pending = &ctx.m.trace.pending;
    let is_free = |one: &Option<Pending>| one.is_none_or(|one| !is_open(ctx, &one));
    let place = pending.iter().position(is_free);
    let place = place.ok_or(FailReason::QueueFull)?;
    let sending = reply::Sending {
        owner: TxOwner::Send(request.token),
        // The path collects the signal strengths, and the route is in the payload.
        way: reply::Way::Direct(PathRef::empty(PathHashSize::One)),
        delay: Duration::ZERO,
        expects: TxExpects::Reply,
        sign: false,
    };
    let slot = reply::plain(ctx, PayloadType::Trace, payload.as_slice(), &sending)?;
    let deadline = request.options.deadline;
    if let Some(row) = ctx.tx.rows.get_mut(slot) {
        row.deadline = deadline.map(|deadline| Uptime::at(ctx.now + deadline));
    }
    if let Some(place) = ctx.m.trace.pending.get_mut(place) {
        *place = Some(Pending {
            tag,
            slot,
            from: request.from,
        });
    }
    Ok(())
}

fn build(
    tag: u32,
    code: u32,
    route: &[u8],
    hash_size: TraceHashSize,
) -> Result<PayloadBuf, FailReason> {
    // A trace without a route would end at whoever hears it first, and never come back.
    if route.is_empty() {
        return Err(FailReason::NotAllowed);
    }
    if route.len() / hash_size.len() > MAX_HOPS {
        return Err(FailReason::TooLarge);
    }
    Trace::new(tag, code, hash_size.flags(), route)
        .and_then(|trace| trace.to_payload())
        .map_err(|error| match error {
            BuildError::TooLarge => FailReason::TooLarge,
            _ => FailReason::NotAllowed,
        })
}

#[cfg(test)]
mod tests;
