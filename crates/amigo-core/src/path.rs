//! Learning and forgetting paths.

use amigo_proto::build::PathExtra;
use amigo_proto::{PathBuf, PathRef, PathReturn};
use amigo_radio::{Duration, Instant};
use rand_chacha::rand_core::Rng;

use crate::config::BootState;
use crate::core::{Ctx, Peer, Rx};
use crate::event::{Area, PersistClass, RecordKey};
#[cfg(not(test))]
use crate::reply;
#[cfg(test)]
use crate::send::tests::reply;
use crate::types::{ContactId, ContactRow, PeerId, PersistOwner, TxExpects, TxOwner};

/// Before a path is told again (`BaseChatMesh.cpp:401`).
const REPEAT_DELAY: Duration = Duration::from_millis(3000);

/// What else to do about a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathReply {
    None,
    /// Tell the other node our path to it, too.
    Reciprocal,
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

/// A contact, or our own other identity, tells the path to itself. What came with it is handled
/// afterwards, and then the pipeline sends ours in return, if this says so.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
///
/// The new path always replaces the old one, even if it is longer: it is the one that works now
/// (`BaseChatMesh.cpp:364-370`). If this came by a flood, the other node does not know its path to
/// us yet. A direct one ends the exchange (`Mesh.cpp:173-178`).
pub fn on_path(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    peer: &Peer,
    path: &PathReturn<'_>,
) -> PathReply {
    let Some(contact) = peer.contact else {
        return PathReply::None;
    };
    let now = ctx.time.steady(ctx.now);
    ctx.contacts.heard(contact, now);
    set(ctx, contact, Some(path.path.into()));
    if rx.flood {
        PathReply::Reciprocal
    } else {
        PathReply::None
    }
}

/// The path to this node. `None` if it is not known, and for our own other identity, which needs
/// none.
pub fn known(ctx: &Ctx<'_, '_>, to: PeerId) -> Option<PathBuf> {
    match to {
        PeerId::Contact(id) => ctx.contacts.get(id)?.path,
        PeerId::Client(id) => ctx.clients.get(id)?.path,
        PeerId::Own(_) => None,
    }
}

/// The path to this contact does not work any more. At most
/// [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn forget(ctx: &mut Ctx<'_, '_>, contact: ContactId) {
    set(ctx, contact, None);
}

/// Saves a path only if it differs, and without haste: a lost one is learned again.
fn set(ctx: &mut Ctx<'_, '_>, contact: ContactId, path: Option<PathBuf>) {
    let Some(row) = ctx.contacts.get_mut(contact).filter(|row| row.path != path) else {
        return;
    };
    row.path = path;
    let key = RecordKey::Contact(ContactRow(contact.index()));
    ctx.persist(PersistOwner::Contacts, key, PersistClass::Lazy);
    ctx.changed(Area::Contacts);
}

/// This node has answered us by a flood. If we know the path to it, it has not got its path to us,
/// so this tells it again, along ours (`BaseChatMesh.cpp:345-348,388-402`). `came_by` is the path
/// that the flood has taken. No actions.
///
/// Without room in the table nothing is sent. Its next flood leads here again.
pub(crate) fn repeat_reciprocal(ctx: &mut Ctx<'_, '_>, to: PeerId, came_by: PathRef<'_>) {
    let Some(path) = known(ctx, to) else {
        return;
    };
    let mut random = [0; 4];
    ctx.rng.fill_bytes(&mut random);
    let sending = reply::Sending {
        owner: TxOwner::Reply,
        way: reply::Way::Direct(path.as_ref()),
        delay: REPEAT_DELAY,
        expects: TxExpects::Nothing,
        sign: false,
    };
    let _ = reply::path_return(ctx, to, came_by, PathExtra::Nothing(random), &sending);
}

#[cfg(test)]
mod tests;
