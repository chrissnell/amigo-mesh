//! Whether to relay a packet.

use amigo_proto::{Packet, PathHashSize, PathRef, PayloadType, PublicKey, Route, TransportCode};

use crate::settings::{LoopDetect, Settings};
use crate::types::{DropReason, RegionId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayDecision {
    Relay,
    /// It was for us, so nobody else needs it.
    Opened,
    No(DropReason),
}

/// What is known about a received packet besides its contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelayFacts<'a> {
    /// The key of the identity that relays.
    pub own: &'a PublicKey,
    /// Relaying is on, and not paused.
    pub relaying: bool,
    /// We could decrypt it. Group messages do not count, because others read them too.
    pub opened: bool,
    /// From [`Regions::of_packet`](crate::region::Regions::of_packet).
    pub region: Option<RegionId>,
}

/// Decides about a packet as it was received, so without our hash in its path
/// (`Mesh.cpp:344-357`, `simple_repeater/MyMesh.cpp:562-587`).
///
/// That its type may be relayed at all, and that a direct packet has us as its next hop, must be
/// clear already. Only the first two rules are for direct packets.
pub fn relay_decision(
    packet: &Packet<'_>,
    facts: &RelayFacts<'_>,
    settings: &Settings,
) -> RelayDecision {
    if facts.opened {
        return RelayDecision::Opened;
    }
    let reason = if packet.route.is_flood() {
        // Unlike MeshCore, this refuses a path with 63 hops too. One more does not fit the
        // field for the count.
        if packet.path.path_len().push().is_err() {
            Some(DropReason::PathFull)
        } else if !facts.relaying {
            Some(DropReason::RelayOff)
        } else if over_hop_limit(packet, settings) {
            Some(DropReason::HopLimit)
        } else if facts.region.is_none() {
            Some(DropReason::Region)
        } else if is_looped(packet.path, facts.own, settings.loop_detect) {
            Some(DropReason::Loop)
        } else {
            None
        }
    } else {
        (!facts.relaying).then_some(DropReason::RelayOff)
    };
    reason.map_or(RelayDecision::Relay, RelayDecision::No)
}

/// Whether a flood has come too far to be relayed (`RoutingPolicy.h:15-23`). A limit of 0
/// relays nothing.
pub fn over_hop_limit(packet: &Packet<'_>, settings: &Settings) -> bool {
    let hops = packet.path.count();
    let reached = |limit: u8| hops >= limit.into();
    let unscoped = matches!(
        packet.route,
        Route::Flood | Route::TransportFlood([TransportCode([0, 0]), _])
    );
    reached(settings.flood_max)
        || unscoped && reached(settings.flood_max_unscoped)
        || packet.payload_type == PayloadType::Advert && reached(settings.flood_max_advert)
}

/// Whether a flood has passed us too often (`simple_repeater/MyMesh.cpp:524-539`). Other nodes
/// can have the same short hash, so a few matches are allowed for those.
pub fn is_looped(path: PathRef<'_>, own: &PublicKey, detect: LoopDetect) -> bool {
    let limit = match (detect, path.hash_size()) {
        (LoopDetect::Off, _) => return false,
        (LoopDetect::Minimal, PathHashSize::One) => 4,
        (LoopDetect::Minimal, PathHashSize::Two) | (LoopDetect::Moderate, PathHashSize::One) => 2,
        (LoopDetect::Minimal, PathHashSize::Three)
        | (LoopDetect::Moderate, PathHashSize::Two | PathHashSize::Three)
        | (LoopDetect::Strict, _) => 1,
    };
    path.hashes().filter(|hash| hash.matches(own)).count() >= limit
}
