//! Sending, retries and outcomes.
//!
//! Every packet with the token of an application has [`TxOwner::Send`](crate::TxOwner::Send),
//! also a trace, a search or an advert that [`trace`](crate::trace),
//! [`neighbour`](crate::neighbour) or [`advert`](crate::advert) has put in the table. This module
//! alone ends them: after a cancellation, before sleep, without radio or power, when the time for
//! an answer is over, and with `Sent` if [`TxRow::expects`](crate::TxRow::expects) says that
//! nothing else comes. Whoever gets the answer calls [`end`]. So those three modules have no
//! function for any of this.

use amigo_radio::{Instant, RadioState};

use crate::config::BootState;
use crate::core::{Ctx, Handled, Peer, Rx};
use crate::event::{Area, Outcome, PowerState, SendRequest};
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
///
/// For [`Body::Port`](crate::event::Body::Port), [`Body::Signed`](crate::event::Body::Signed) and
/// [`Body::ChannelData`](crate::event::Body::ChannelData),
/// [`app::encode`](crate::app::encode) makes the contents.
pub fn on_send(_ctx: &mut Ctx<'_, '_>, _request: &SendRequest<'_>) {}

/// Ends the send of this packet, if it has no outcome yet, and frees its row. For whoever finds
/// out how it went: [`trace`](crate::trace) with an answer, or [`app`](crate::app) and
/// [`signer`](crate::signer) after the check of a signature. An outdated slot does nothing. At
/// most one action.
pub fn end(_ctx: &mut Ctx<'_, '_>, _slot: TxSlot, _outcome: Outcome) {}

/// The request with this tag that waits for an answer of this node. For an answer that had to
/// wait for the check of its signature.
pub fn waits_for(_ctx: &Ctx<'_, '_>, _peer: &Peer, _tag: u32) -> Option<TxSlot> {
    None
}

/// Ends a send with `Cancelled`, if it has no outcome yet.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_cancel(_ctx: &mut Ctx<'_, '_>, _token: SendToken) {}

/// The time on the radio has ended for a packet of [`TxOwner::Send`](crate::TxOwner::Send). Its row
/// is still there, and this frees it or lets it wait for an answer.
///
/// For a trace, the time to wait is that of a direct packet along its whole route.
pub fn on_tx_result(_ctx: &mut Ctx<'_, '_>, _slot: TxSlot, _result: TxResult) {}

/// The secret is known for which this packet was waiting, or there is none. If it is known, the
/// packet goes on without help. If not, this ends the send and frees the row.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_secret(_ctx: &mut Ctx<'_, '_>, _slot: TxSlot, _result: Result<(), NoSecret>) {}

/// An answer to a request, alone or together with a path. `data` still has its padding. `No` if
/// nobody waits for it. If the request was made by [`app::encode`](crate::app::encode),
/// [`app::read_answer`](crate::app::read_answer) says what the answer means.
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
