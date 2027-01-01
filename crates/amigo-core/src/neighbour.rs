//! Neighbours and discovery.

use amigo_radio::Instant;

use crate::config::BootState;
use crate::core::{Ctx, Rx};
use crate::event::{Area, FailReason, SendRequest};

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

/// A control packet: a search, or an answer to ours. Copies are not left out.
pub fn on_control(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _data: &[u8]) {}

/// An application searches for nodes. This gives the token an outcome at once, or a packet of
/// [`TxOwner::Send`](crate::TxOwner::Send) that expects nothing. [`send`](crate::send) ends it
/// when it is sent. Answers are accepted for some time after that.
pub fn on_send(_ctx: &mut Ctx<'_, '_>, _request: &SendRequest<'_>) {}

/// Searches for repeaters, for the command `discover.neighbors`. Nothing is reported later.
pub fn discover(_ctx: &mut Ctx<'_, '_>) -> Result<(), FailReason> {
    Err(FailReason::QueueFull)
}
