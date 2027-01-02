//! Relaying.

use amigo_proto::{Multipart, Packet, PathBuf, PayloadBuf, PayloadType, Route};
use amigo_radio::{Db, Duration};

use crate::core::{Ctx, Rx, RxOrigin};
use crate::policy::{RelayDecision, RelayFacts, relay_decision};
use crate::settings::{RelayMode, UsbLog};
use crate::timing::{DelayRange, ack_copies, multipart_ack_delay, relay_delay, relay_priority};
use crate::types::{DropReason, IdentitySlot, RegionChoice, TxExpects, TxOwner, TxRow, TxState};
use crate::{roles, sched};

/// Whether to send a received packet on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relay {
    Yes { priority: u8, delay: DelayRange },
    No(DropReason),
}

/// Decides about a packet that we did not open, with
/// [`relay_decision`](crate::policy::relay_decision). Whether the node relays now says
/// [`roles::relay_mode`](crate::roles::relay_mode).
pub fn judge(ctx: &Ctx<'_, '_>, rx: &Rx<'_>, packet: &Packet<'_>) -> Relay {
    match onward(ctx, rx, packet) {
        Ok((path, delay)) => Relay::Yes {
            priority: relay_priority(&with_path(packet, &path)),
            delay,
        },
        Err(reason) => Relay::No(reason),
    }
}

/// The path of the relayed packet, and the delay before it.
fn onward(
    ctx: &Ctx<'_, '_>,
    rx: &Rx<'_>,
    packet: &Packet<'_>,
) -> Result<(PathBuf, DelayRange), DropReason> {
    let settings = ctx.cfg.settings();
    let own = ctx.cfg.ids().get(IdentitySlot::Relay);
    let own = own.ok_or(DropReason::RelayOff)?.public();
    let facts = RelayFacts {
        own,
        // Without real random numbers, nothing is sent at all.
        relaying: roles::relay_mode(&ctx.m.roles, settings) == RelayMode::On
            && ctx.cfg.has_random(),
        opened: false,
        region: rx.region,
    };
    if let RelayDecision::No(reason) = relay_decision(packet, &facts, settings) {
        return Err(reason);
    }
    let lora = ctx.cfg.radio().lora;
    let mut path = PathBuf::from(packet.path);
    if packet.route.is_flood() {
        let hash = own.path_hash(packet.path.hash_size());
        path.push(hash).map_err(|_| DropReason::PathFull)?;
    } else if packet.payload_type == PayloadType::Trace {
        // One more than 63 does not fit the field for the count.
        path.push_snr(quarters(rx.snr))
            .map_err(|_| DropReason::PathFull)?;
    } else {
        path = packet
            .path
            .without_first()
            .ok_or(DropReason::NotForUs)?
            .into();
        // Any other direct packet counts with our hash, as it came (`Mesh.cpp:92-106`).
        return Ok((path, relay_delay(packet, &lora, settings)));
    }
    let delay = relay_delay(&with_path(packet, &path), &lora, settings);
    Ok((path, delay))
}

fn with_path<'a>(packet: &Packet<'a>, path: &'a PathBuf) -> Packet<'a> {
    Packet {
        path: path.as_ref(),
        ..*packet
    }
}

fn quarters(snr: Db) -> i8 {
    i8::try_from(snr.0.clamp(i8::MIN.into(), i8::MAX.into())).unwrap_or(0)
}

/// Queues a packet to send it on, if [`judge`] allows it. No actions.
pub(crate) fn forward(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    packet: &Packet<'_>,
) -> Result<(), DropReason> {
    let (path, delay) = onward(ctx, rx, packet)?;
    let delay = delay.pick(ctx.rng);
    queue(ctx, rx, &with_path(packet, &path), delay)
}

/// The same for an acknowledgement on a direct path. It goes out as a new packet without region
/// codes, and with [`multi_acks`](crate::Settings::multi_acks) also in extra copies
/// (`Mesh.cpp:359-402`).
///
/// `ack` is its payload. `remaining` is how many copies were still to follow, if it came in a
/// multipart packet. Copies and the plain acknowledgement count as different packets, so one of
/// each makes a relay send each of its own copies twice. That is also how MeshCore does it.
pub(crate) fn forward_ack(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    packet: &Packet<'_>,
    ack: &[u8],
    remaining: Option<u8>,
) -> Result<(), DropReason> {
    let (path, delay) = onward(ctx, rx, packet)?;
    let mut delay = delay.pick(ctx.rng);
    if let Some(remaining) = remaining {
        delay = multipart_ack_delay(delay, remaining);
    }
    let mut sent = Err(DropReason::QueueFull);
    for (remaining, delay) in ack_copies(ctx.cfg.settings().multi_acks, delay) {
        let (payload_type, payload) = if remaining == 0 {
            (PayloadType::Ack, PayloadBuf::from_slice(ack))
        } else {
            let copy = Multipart {
                remaining,
                inner_type: PayloadType::Ack,
                inner: ack,
            };
            (PayloadType::Multipart, copy.to_payload())
        };
        let Ok(payload) = payload else {
            continue;
        };
        let copy = Packet {
            route: Route::Direct,
            payload_type,
            path: path.as_ref(),
            payload: payload.as_slice(),
        };
        if queue(ctx, rx, &copy, delay).is_ok() {
            sent = Ok(());
        }
    }
    sent
}

/// It goes out on the link that it came by.
fn queue(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    packet: &Packet<'_>,
    delay: Duration,
) -> Result<(), DropReason> {
    let RxOrigin::Air(link) = rx.from else {
        return Err(DropReason::NotForUs);
    };
    let bytes = sched::write(packet).ok_or(DropReason::Malformed)?;
    let row = TxRow {
        state: TxState::Waiting {
            not_before: ctx.now + delay,
            blocked_since: None,
        },
        owner: TxOwner::Relay,
        link,
        priority: relay_priority(packet),
        order: 0,
        peer: None,
        region: RegionChoice::None,
        attempt: 0,
        attempts_left: 0,
        auto_route: false,
        expects: TxExpects::Nothing,
        deadline: None,
        acks: [amigo_proto::AckCode([0; 4]); 4],
        bytes,
    };
    let slot = sched::queue(ctx, row).map_err(|_| DropReason::QueueFull)?;
    if ctx.cfg.settings().usb_log >= UsbLog::Details
        && let Some(row) = ctx.tx.rows.get(slot)
    {
        ctx.tx.trail.on_queued(row.order, ctx.now);
    }
    Ok(())
}
