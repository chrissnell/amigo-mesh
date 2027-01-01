//! Relaying.

use amigo_proto::Packet;

use crate::core::{Ctx, Rx};
use crate::timing::DelayRange;
use crate::types::DropReason;

/// Whether to send a received packet on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relay {
    Yes { priority: u8, delay: DelayRange },
    No(DropReason),
}

/// Decides about a packet that we did not open, with
/// [`relay_decision`](crate::policy::relay_decision). Whether the node relays now says
/// [`roles::relay_mode`](crate::roles::relay_mode).
pub fn judge(_ctx: &Ctx<'_, '_>, _rx: &Rx<'_>, _packet: &Packet<'_>) -> Relay {
    Relay::No(DropReason::RelayOff)
}
