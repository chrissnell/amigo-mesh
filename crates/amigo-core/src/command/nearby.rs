//! Adverts, and the repeaters in direct reach.

use amigo_radio::Duration;

use super::BUSY;
use super::reply::Reply;
use crate::advert::{self, Scope};
use crate::core::Ctx;
use crate::event::FailReason;
use crate::neighbour;
use crate::types::{IdentitySlot, NeighbourRow, Uptime};

/// For the reply to go out first (`CommonCLI.cpp:204`).
const ADVERT_DELAY: Duration = Duration::from_millis(1500);
/// No line begins after this many bytes (`MyMesh.cpp:1248`). One more always fits.
const NEIGHBOUR_LINES: usize = 134;

/// `advert` and `advert.zerohop`
pub(super) fn advert(ctx: &mut Ctx<'_, '_>, from: IdentitySlot, flood: bool, reply: &mut Reply) {
    let (scope, done) = if flood {
        (Scope::Flood, "OK - Advert sent")
    } else {
        (Scope::ZeroHop, "OK - zerohop advert sent")
    };
    let result = advert::request(ctx, from, scope, ADVERT_DELAY);
    reply.push(result.map_or_else(why_not, |()| done));
}

/// `discover.neighbors`
pub(super) fn discover(ctx: &mut Ctx<'_, '_>, reply: &mut Reply) {
    let result = neighbour::discover(ctx);
    reply.push(result.map_or_else(why_not, |()| "OK - Discover sent"));
}

/// MeshCore never says that nothing was sent.
const fn why_not(why: FailReason) -> &'static str {
    match why {
        FailReason::NotAllowed => "Error, relay is disabled",
        FailReason::NoKey => "Error, no identity",
        FailReason::NoFrequency => "Error, no frequency",
        FailReason::NoRandom => "Error, no random numbers",
        FailReason::QueueFull => BUSY,
        _ => "Error",
    }
}

/// `neighbors`: the start of the key, how many seconds ago it was heard, and four times the SNR,
/// the newest first (`MyMesh.cpp:1228-1270`).
pub(super) fn neighbours(ctx: &Ctx<'_, '_>, reply: &mut Reply) {
    let now = Uptime::at(ctx.now).as_secs();
    let age = |row: &NeighbourRow| now.saturating_sub(row.heard_at);
    let mut last = None;
    while reply.text().len() < NEIGHBOUR_LINES {
        // Those heard in the same second in the order of the table.
        let rows = (0_usize..).zip(ctx.neighbours.iter());
        let older = rows
            .map(|(place, row)| ((age(row), place), row))
            .filter(|(at, _)| last.is_none_or(|last| *at > last));
        let Some((at, row)) = older.min_by_key(|(at, _)| *at) else {
            break;
        };
        if last.is_some() {
            reply.push("\n");
        }
        last = Some(at);
        reply.push_hex(row.key.0.get(..4).unwrap_or_default());
        reply.push_args(format_args!(":{}:{}", at.0, neighbour::one_byte(row.snr)));
    }
    if last.is_none() {
        reply.push("-none-");
    }
}
