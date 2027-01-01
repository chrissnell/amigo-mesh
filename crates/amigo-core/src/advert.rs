//! Adverts, ours and those of others.

use amigo_proto::{Advert, Signature};
use amigo_radio::{Duration, Instant};

use crate::config::BootState;
use crate::core::{Ctx, Rx};
use crate::event::{Area, FailReason, PersistError, SendRequest};
use crate::jobs::ToSign;
use crate::sched::TxResult;
use crate::types::{AdvertTimers, IdentitySlot, PersistToken, TxSlot};

/// Whether the signature of an advert is worth checking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Precheck {
    Verify,
    /// We would neither learn from it nor relay it.
    Skip,
}

/// How far an advert goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    ZeroHop,
    Flood,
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

/// Before an advert takes a job.
pub fn precheck(_ctx: &Ctx<'_, '_>, _rx: &Rx<'_>, _advert: &Advert<'_>) -> Precheck {
    Precheck::Verify
}

/// An advert with a valid signature, before it is relayed. This is also where neighbours are
/// learned.
pub fn on_advert(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _advert: &Advert<'_>) {}

/// An application sends our advert. This gives the token an outcome at once, or a packet of
/// [`TxOwner::Send`](crate::TxOwner::Send) that expects nothing. [`send`](crate::send) ends it
/// when it is sent.
pub fn on_send(_ctx: &mut Ctx<'_, '_>, _request: &SendRequest<'_>) {}

/// Sends the advert of an identity, for a command. One that waits already for the same scope is
/// enough.
pub fn request(
    _ctx: &mut Ctx<'_, '_>,
    _from: IdentitySlot,
    _scope: Scope,
    _delay: Duration,
) -> Result<(), FailReason> {
    Err(FailReason::QueueFull)
}

/// What to sign for an advert of ours, whoever owns it. `None` if it is not wanted any more. See
/// [`Job::Sign`](crate::jobs::Job::Sign).
pub fn to_sign(_ctx: &Ctx<'_, '_>, _slot: TxSlot) -> Option<ToSign> {
    None
}

/// The signature for it. This puts it in its place and calls
/// [`reply::finish`](crate::reply::finish).
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_signed(_ctx: &mut Ctx<'_, '_>, _slot: TxSlot, _signature: &Signature) {}

/// The time on the radio has ended for a packet of [`TxOwner::Advert`](crate::TxOwner::Advert).
/// Its row is still there, and this frees it.
pub fn on_tx_result(_ctx: &mut Ctx<'_, '_>, _slot: TxSlot, _result: TxResult) {}

/// The result of a save for [`PersistOwner::Contacts`](crate::PersistOwner::Contacts), also of a
/// path. After a failure, the next advert has to be saved again, see
/// [`MetaDigest::NONE`](crate::MetaDigest::NONE).
pub fn on_persisted(
    _ctx: &mut Ctx<'_, '_>,
    _token: PersistToken,
    _result: Result<(), PersistError>,
) {
}

/// Time until the next adverts, for the snapshot before a sleep.
pub fn timers(_state: &State, _now: Instant) -> [AdvertTimers; 2] {
    [AdvertTimers::default(); 2]
}
