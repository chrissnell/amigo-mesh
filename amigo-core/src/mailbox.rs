//! Messages held until their receiver is heard.

use amigo_proto::PublicKey;
use amigo_radio::Instant;

use crate::config::BootState;
use crate::core::{Ctx, Handled};
use crate::event::{Area, PowerState, SendRequest};
use crate::types::SendToken;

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

/// Every message is offered here first. `Yes` keeps it for later, or refuses it with an outcome.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn offer(_ctx: &mut Ctx<'_, '_>, _request: &SendRequest<'_>) -> Handled {
    Handled::No
}

/// `Yes` if the message was held, and has its outcome now.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_cancel(_ctx: &mut Ctx<'_, '_>, _token: SendToken) -> Handled {
    Handled::No
}

/// This node is awake: it has sent a new advert with a valid signature, or a packet that its key
/// opened.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_heard(_ctx: &mut Ctx<'_, '_>, _key: &PublicKey) {}

/// Before sleep, held messages end with `ShuttingDown`. Those that do not fit in this call follow
/// in [`on_timer`].
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_power(_ctx: &mut Ctx<'_, '_>, _state: PowerState) {}
