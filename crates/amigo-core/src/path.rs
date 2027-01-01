//! Learning and forgetting paths.

use amigo_proto::PathReturn;
use amigo_radio::Instant;

use crate::config::BootState;
use crate::core::{Ctx, Peer, Rx};
use crate::event::Area;

/// What else to do about a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathReply {
    None,
    /// Tell the other node our path to it, too.
    Reciprocal,
}

/// What this module keeps.
#[derive(Debug)]
pub struct State {}

impl State {
    pub fn new(_boot: &BootState, _now: Instant) -> Self {
        Self {}
    }
}

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(_state: &State) -> Option<Instant> {
    None
}

/// Does one thing that is due.
pub fn on_timer(_ctx: &mut Ctx<'_, '_>) {}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(_ctx: &mut Ctx<'_, '_>, _area: Area) {}

/// A contact, or our own other identity, tells the path to itself. What came with it is handled
/// afterwards, and then the pipeline sends ours in return, if this says so.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_path(
    _ctx: &mut Ctx<'_, '_>,
    _rx: &Rx<'_>,
    _peer: &Peer,
    _path: &PathReturn<'_>,
) -> PathReply {
    PathReply::None
}
