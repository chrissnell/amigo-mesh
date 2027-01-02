//! Messages held until their receiver is heard.

use amigo_proto::PublicKey;
use amigo_radio::Instant;

use crate::config::BootState;
use crate::core::{Ctx, Handled};
use crate::event::{Area, Outcome, PowerState, SendRequest};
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

/// `Yes` if the message was held, and has its outcome now. `No` for one that was let go: then
/// [`send::on_cancel`](crate::send::on_cancel) ends it.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_cancel(_ctx: &mut Ctx<'_, '_>, _token: SendToken) -> Handled {
    Handled::No
}

/// How any send ended, before the application is told. `Yes` if the message is held again, for
/// another try, and then the application is not told.
///
/// Called by [`Ctx::outcome`], so also while this module calls
/// [`send::on_send`](crate::send::on_send). A message that is let go must therefore be marked
/// before, and its contents copied out of the state. `Duplicate` is about another message with
/// the same token. No actions.
pub fn on_outcome(_ctx: &mut Ctx<'_, '_>, _token: SendToken, _outcome: Outcome) -> Handled {
    Handled::No
}

/// This node is awake. Called by [`advert::on_advert`](crate::advert::on_advert) for a valid
/// advert that is newer than the last one, because anybody can send an old one again, and by the
/// pipeline for a packet that the node's key opened. Only marks what is held for it. [`on_timer`]
/// lets it go, one message in each call. No actions.
pub fn on_heard(_ctx: &mut Ctx<'_, '_>, _key: &PublicKey) {}

/// Before sleep, held messages end with `ShuttingDown`. Those that do not fit in this call follow
/// in [`on_timer`].
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_power(_ctx: &mut Ctx<'_, '_>, _state: PowerState) {}
