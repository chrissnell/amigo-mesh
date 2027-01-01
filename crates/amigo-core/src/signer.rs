//! Signed commands and who may send them.

use amigo_proto::{PublicKey, Signature};
use amigo_radio::Instant;

use crate::command::{CommandError, CommandId, Reply};
use crate::config::BootState;
use crate::core::Ctx;
use crate::event::{Area, PersistError};
use crate::jobs::{NoSecret, Opened, ToSign, ToVerify};
use crate::sched::TxResult;
use crate::types::{ClientId, PersistToken, SignerList, TxSlot};

/// A change of the list by a command. A removed signer is found by the start of its key too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignerEdit<'a> {
    Add(&'a PublicKey),
    /// The start of a key, never empty, like the next one.
    Remove(&'a [u8]),
    /// Frees the row of a removed signer.
    Clear(&'a [u8]),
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

/// Changes the list for a command. `Ok` if it is being saved: then
/// [`command::on_done`](crate::command::on_done) follows, when the secrets for a new signer are
/// known too. Only for commands at the node, or of a signer. No more than one action.
pub fn edit(
    _ctx: &mut Ctx<'_, '_>,
    _id: CommandId,
    _edit: SignerEdit<'_>,
) -> Result<(), CommandError> {
    Err(CommandError::Unsupported)
}

/// What to check in a packet that [`jobs::verify`](crate::jobs::verify) has kept. `None` if that
/// is not wanted any more, and then nothing follows. The signer is the sender, so its key has to
/// be that of the row in [`Check::Command`](crate::jobs::Check::Command).
pub fn to_verify(_ctx: &Ctx<'_, '_>, _opened: &Opened<'_>) -> Option<ToVerify> {
    None
}

/// The signature in this packet is good. Called right after [`to_verify`]. At most [`MANY_ACTIONS`](crate::core::MANY_ACTIONS).
pub fn on_verified(_ctx: &mut Ctx<'_, '_>, _opened: &Opened<'_>) {}

/// The signature in this packet is wrong, so nothing in it may be used. Called right after
/// [`to_verify`]. At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_bad_signature(_ctx: &mut Ctx<'_, '_>, _opened: &Opened<'_>) {}

/// The secret shared with this client is known, or there is none. For every client, as in
/// [`server::on_secret`](crate::server::on_secret). At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_secret(_ctx: &mut Ctx<'_, '_>, _client: ClientId, _result: Result<(), NoSecret>) {}

/// What to sign for a signed command, or for the answer that a number is too old. `None` if that is
/// not wanted any more. See [`Job::Sign`](crate::jobs::Job::Sign).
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

/// The result of a save for [`PersistOwner::Signer`](crate::PersistOwner::Signer). A command that
/// waits for it is carried out only if the row still has the signer that sent it, and is not
/// removed.
///
/// A text command goes to [`command::on_line`](crate::command::on_line), and after that to
/// [`trial::on_confirm`](crate::trial::on_confirm), in this order. At most [`MANY_ACTIONS`](crate::core::MANY_ACTIONS).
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
