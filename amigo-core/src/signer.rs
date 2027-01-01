//! Signed commands and who may send them.

use amigo_proto::Signature;
use amigo_radio::Instant;

use crate::command::{CommandId, Reply};
use crate::config::BootState;
use crate::core::Ctx;
use crate::event::{Area, PersistError};
use crate::jobs::{HeldId, ToSign, ToVerify};
use crate::sched::TxResult;
use crate::types::{PersistToken, SignerList, TxSlot};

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

/// What to check in a packet that [`jobs::verify`](crate::jobs::verify) has kept. `None` if that
/// is not wanted any more: then the row is freed, and [`on_verified`] is not called.
pub fn to_verify(_ctx: &Ctx<'_, '_>, _held: HeldId) -> Option<ToVerify> {
    None
}

/// Whether the signature in a held packet is good. The row is freed afterwards.
pub fn on_verified(_ctx: &mut Ctx<'_, '_>, _held: HeldId, _good: bool) {}

/// What to sign for a signed command, or for the answer that a number is too old. `None` if that is
/// not wanted any more.
pub fn to_sign(_ctx: &Ctx<'_, '_>, _slot: TxSlot) -> Option<ToSign> {
    None
}

/// The signature for it. This puts it in its place and calls
/// [`reply::finish`](crate::reply::finish).
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_signed(_ctx: &mut Ctx<'_, '_>, _slot: TxSlot, _signature: &Signature) {}

/// The time on the radio has ended for a packet of [`TxOwner::Reply`](crate::TxOwner::Reply), which
/// can be one of ours. The row is freed afterwards. At most
/// [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_tx_result(_ctx: &mut Ctx<'_, '_>, _slot: TxSlot, _result: TxResult) {}

/// The result of a save for [`PersistOwner::Signer`](crate::PersistOwner::Signer).
pub fn on_persisted(
    _ctx: &mut Ctx<'_, '_>,
    _token: PersistToken,
    _result: Result<(), PersistError>,
) {
}

/// The late reply to a signed text command, see
/// [`Answered::Later`](crate::command::Answered::Later). Empty if there is none.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_command_done(_ctx: &mut Ctx<'_, '_>, _id: CommandId, _reply: &Reply) {}

/// The list to save. While a command's number is being saved, it is in here, but not in the list
/// in use.
pub fn to_save<'a>(_state: &'a State, in_use: &'a SignerList) -> &'a SignerList {
    in_use
}
