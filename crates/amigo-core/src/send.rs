//! Sending, retries and outcomes.

use amigo_radio::{Instant, RadioState};

use crate::config::BootState;
use crate::core::{Ctx, Handled, Peer, Rx};
use crate::event::{Area, PowerState, SendRequest};
use crate::jobs::NoSecret;
use crate::sched::{Outgoing, TxResult};
use crate::types::{SendToken, TxSlot};

/// What this module keeps.
#[derive(Debug)]
pub struct State {}

impl State {
    pub fn new(_boot: &BootState, _now: Instant) -> Self {
        Self {}
    }
}

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(_state: &State, _tx: &Outgoing<'_>) -> Option<Instant> {
    None
}

/// Does one thing that is due.
pub fn on_timer(_ctx: &mut Ctx<'_, '_>) {}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(_ctx: &mut Ctx<'_, '_>, _area: Area) {}

/// Sends a message, but not an advert, a search or a trace: those go to [`advert`](crate::advert),
/// [`neighbour`](crate::neighbour) and [`trace`](crate::trace). Called after
/// [`mailbox::offer`](crate::mailbox::offer) has left it, and by the mailbox when it lets one go.
///
/// Every send ends in one [`Action::Outcome`](crate::Action::Outcome), now or later.
pub fn on_send(_ctx: &mut Ctx<'_, '_>, _request: &SendRequest<'_>) {}

/// Ends a send with `Cancelled`, if it has no outcome yet.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_cancel(_ctx: &mut Ctx<'_, '_>, _token: SendToken) {}

/// The time on the radio has ended for a packet of [`TxOwner::Send`](crate::TxOwner::Send). Its row
/// is still there, and this frees it or lets it wait for an answer.
pub fn on_tx_result(_ctx: &mut Ctx<'_, '_>, _slot: TxSlot, _result: TxResult) {}

/// The secret is known for which this packet was waiting, or there is none. If it is known, the
/// packet goes on without help. If not, this ends the send and frees the row.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_secret(_ctx: &mut Ctx<'_, '_>, _slot: TxSlot, _result: Result<(), NoSecret>) {}

/// An answer to a request, alone or together with a path. `data` still has its padding. `No` if
/// nobody waits for it.
pub fn on_response(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _peer: &Peer, _data: &[u8]) -> Handled {
    Handled::No
}

/// A copy of a packet that we sent is heard, whatever its hop count. Before a direct packet that
/// is not for us is dropped.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_echo(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>) {}

/// If it is [`RadioState::Failed`], every send ends with `RadioFailed`. Those that do not fit
/// in this call follow in [`on_timer`].
pub fn on_radio_state(_ctx: &mut Ctx<'_, '_>, _state: RadioState) {}

/// Without permission to send, sends end with `LowPower`, and before sleep with `ShuttingDown`.
/// Those
/// that do not fit in this call follow in [`on_timer`].
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_power(_ctx: &mut Ctx<'_, '_>, _state: PowerState) {}
