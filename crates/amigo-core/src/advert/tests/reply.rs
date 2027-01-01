//! The smallest [`crate::reply`] that the tests of adverts, searches and traces can do with, so
//! that they depend on no scheduler and no job.

use amigo_proto::{Packet, PathHashSize, PathRef, PayloadType, Route};

use crate::core::Ctx;
use crate::event::FailReason;
pub(crate) use crate::reply::{Sending, Way};
use crate::types::{Link, RegionChoice, ShortBytes, TxRow, TxSlot, TxState};

pub(crate) fn plain(
    ctx: &mut Ctx<'_, '_>,
    kind: PayloadType,
    payload: &[u8],
    sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    let free = ctx.tx.rows.values().iter().position(Option::is_none);
    let free = u8::try_from(free.ok_or(FailReason::QueueFull)?).unwrap();
    let (route, path, region) = match sending.way {
        Way::Flood { region, hash_size } => {
            let route = ctx.cfg.regions().flood_route(region, kind, payload);
            let route = route.ok_or(FailReason::UnknownRegion)?;
            (route, PathRef::empty(hash_size), region)
        }
        Way::Direct(path) => (Route::Direct, path, RegionChoice::None),
        Way::ZeroHop => {
            let path = PathRef::empty(PathHashSize::One);
            (Route::Direct, path, RegionChoice::None)
        }
    };
    let packet = Packet::new(route, kind, path, payload).unwrap();
    let row = TxRow {
        state: TxState::Preparing {
            not_before: ctx.now + sending.delay,
        },
        owner: sending.owner,
        link: Link::LORA,
        priority: 0,
        order: ctx.number(),
        peer: None,
        region,
        attempt: 0,
        attempts_left: 0,
        auto_route: false,
        expects: sending.expects,
        deadline: None,
        acks: [amigo_proto::AckCode([0; 4]); 4],
        bytes: write(&packet),
    };
    let slot = ctx.tx.rows.put(free, row).unwrap();
    if !sending.sign {
        finish(ctx, slot)?;
    }
    Ok(slot)
}

pub(crate) fn finish(ctx: &mut Ctx<'_, '_>, draft: TxSlot) -> Result<(), FailReason> {
    let row = ctx.tx.rows.get_mut(draft).unwrap();
    let TxState::Preparing { not_before } = row.state else {
        panic!("{row:?}");
    };
    let mut packet = Packet::parse(row.bytes.as_slice()).unwrap();
    if packet.route.is_flood() {
        let regions = ctx.cfg.regions();
        let route = regions.flood_route(row.region, packet.payload_type, packet.payload);
        packet.route = route.ok_or(FailReason::UnknownRegion)?;
    }
    let bytes = write(&packet);
    row.bytes = bytes;
    row.state = TxState::Waiting {
        not_before,
        blocked_since: None,
    };
    Ok(())
}

pub(crate) fn write(packet: &Packet<'_>) -> ShortBytes<{ amigo_radio::MAX_FRAME }> {
    let mut frame = [0; amigo_radio::MAX_FRAME];
    let len = packet.write(&mut frame).unwrap();
    ShortBytes::new(&frame[..len]).unwrap()
}
