//! Acknowledgements.

use amigo_proto::{AckCode, Text};
use amigo_radio::Instant;

use crate::config::BootState;
use crate::core::{Ctx, Handled, Peer, Rx};
use crate::event::Area;

/// Whether a text was there before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repeat {
    First,
    /// Another attempt of a text that was delivered. It is confirmed again, and not delivered.
    Again,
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

/// Every acknowledgement that is heard, also one for others, possibly several times, and one that
/// comes together with a path. `Yes` if it was ours. Then it is not relayed.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_ack(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _ack: AckCode) -> Handled {
    Handled::No
}

/// A text to the endpoint that [`server`](crate::server) did not take, before
/// [`app::on_text`](crate::app::on_text).
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_text(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _peer: &Peer, _text: &Text<'_>) -> Repeat {
    Repeat::First
}

/// Confirms a text: after `First` if the application has accepted it, and after every `Again`.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn confirm(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _peer: &Peer, _text: &Text<'_>) {}
