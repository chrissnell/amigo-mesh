//! Traces.

use amigo_proto::Trace;
use amigo_radio::Instant;

use crate::config::BootState;
use crate::core::{Ctx, Rx};
use crate::event::{Area, SendRequest};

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

/// A trace that ends here, every copy, whoever started it. The signal strengths are in
/// [`Rx::frame`], see [`Packet::trace_snrs`](amigo_proto::Packet::trace_snrs).
pub fn on_end(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _trace: &Trace<'_>) {}

/// An application sends a trace. The token gets one outcome.
pub fn on_send(_ctx: &mut Ctx<'_, '_>, _request: &SendRequest<'_>) {}
