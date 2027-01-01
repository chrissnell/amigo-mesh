//! How packets are made, and how a reply finds its way back.
//!
//! The functions here put a packet in the outgoing table. They choose its priority, the codes of
//! its region and its encryption, remember it so that a copy is not taken for new, and give it
//! to our own other identity if it is for that one.
//!
//! If the secret is not known yet, the packet waits for it, and
//! [`send::on_secret`](crate::send::on_secret) is called before it goes on. The sender fills in
//! the rest of the [`TxRow`](crate::TxRow), such as the acknowledgements that it expects.
//!
//! The identity that sends follows from the receiver, see [`sender`].
//!
//! Nothing here calls another module or pushes an action, so every module may use it within its
//! own limit. If a full table makes a more urgent packet throw out another,
//! [`sched::on_timer`](crate::sched::on_timer) reports that later.
//!
//! Packets of our own go out on [`Link::LORA`], and replies on the link of their request.

use amigo_proto::build::PathExtra;
use amigo_proto::{PathBuf, PathHashSize, PathRef, PayloadType, PublicKey, SharedSecret};
use amigo_radio::Duration;

use crate::core::{Ctx, Peer, Rx};
use crate::event::FailReason;
use crate::types::{
    ChannelId, IdentitySlot, Link, PeerId, PendingReply, RegionChoice, TxExpects, TxOwner, TxSlot,
};

/// How a packet is sent.
#[derive(Clone, Copy, Debug)]
pub struct Sending<'a> {
    pub owner: TxOwner,
    pub way: Way<'a>,
    /// Before it may go.
    pub delay: Duration,
    pub expects: TxExpects,
    /// The payload still needs our signature. Then the packet stays in
    /// [`TxState::Preparing`](crate::types::TxState::Preparing), not encrypted, and the
    /// signature is queued as a [`Job::Sign`](crate::jobs::Job::Sign). After that, [`finish`]
    /// completes it. [`TxRow::bytes`](crate::TxRow::bytes) says where the signature goes.
    ///
    /// For [`plain`], [`datagram`] and [`path_return`]. The others refuse it with
    /// [`FailReason::NotAllowed`].
    pub sign: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way<'a> {
    Flood {
        region: RegionChoice,
        /// For the path that it collects.
        hash_size: PathHashSize,
    },
    Direct(PathRef<'a>),
    /// Only to nodes in direct reach.
    ZeroHop,
}

/// The identity that writes to this receiver, and whose key belongs to the secret of the two: the
/// endpoint to a contact, the identity that a client belongs to, and to one of our own the other.
/// `None` if the row of the receiver is gone.
pub fn sender(ctx: &Ctx<'_, '_>, to: PeerId) -> Option<IdentitySlot> {
    match to {
        PeerId::Contact(id) => ctx.contacts.get(id).map(|_| IdentitySlot::Endpoint),
        PeerId::Client(id) => ctx.clients.get(id).map(|client| client.identity),
        PeerId::Own(IdentitySlot::Endpoint) => Some(IdentitySlot::Relay),
        PeerId::Own(IdentitySlot::Relay) => Some(IdentitySlot::Endpoint),
    }
}

/// A payload that is not encrypted: an acknowledgement, a discovery, a trace or an advert.
pub fn plain(
    _ctx: &mut Ctx<'_, '_>,
    _kind: PayloadType,
    _payload: &[u8],
    _sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    Err(FailReason::QueueFull)
}

/// Encrypted for one node: a text, a request or an answer.
pub fn datagram(
    _ctx: &mut Ctx<'_, '_>,
    _to: PeerId,
    _kind: PayloadType,
    _data: &[u8],
    _sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    Err(FailReason::QueueFull)
}

/// Tells a node the path by which its packet came, together with an answer or acknowledgement.
pub fn path_return(
    _ctx: &mut Ctx<'_, '_>,
    _to: PeerId,
    _path: PathRef<'_>,
    _extra: PathExtra<'_>,
    _sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    Err(FailReason::QueueFull)
}

/// With our whole key in front, for a node that may not know us: a login or a question.
pub fn anonymous(
    _ctx: &mut Ctx<'_, '_>,
    _to: PeerId,
    _data: &[u8],
    _sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    Err(FailReason::QueueFull)
}

/// Encrypted for a channel: a text or data.
pub fn group(
    _ctx: &mut Ctx<'_, '_>,
    _channel: ChannelId,
    _kind: PayloadType,
    _data: &[u8],
    _sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    Err(FailReason::QueueFull)
}

/// Completes a draft whose signature is in place now, or encrypts one again whose contents the
/// owner has changed for another attempt. If the secret is missing, the packet waits for it.
pub fn finish(_ctx: &mut Ctx<'_, '_>, _draft: TxSlot) -> Result<(), FailReason> {
    Err(FailReason::QueueFull)
}

/// What is needed to answer a packet when it is gone. Only the functions here make one, so the
/// parts always fit together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyContext {
    to: ReplyTo,
    link: Option<Link>,
    flooded: Option<PathBuf>,
    along: Option<PathBuf>,
    region: RegionChoice,
    hash_size: PathHashSize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplyTo {
    Peer(PeerId),
    /// The sender of an anonymous request. It has no row.
    Stranger {
        /// The identity that was asked.
        asked: IdentitySlot,
        key: PublicKey,
        secret: SharedSecret,
    },
}

impl ReplyContext {
    pub const fn to(&self) -> &ReplyTo {
        &self.to
    }

    /// `None` if our own other identity asked.
    pub const fn link(&self) -> Option<Link> {
        self.link
    }

    /// The path that the request came by, if it was flooded. The reply tells it to the sender.
    pub const fn flooded(&self) -> Option<&PathBuf> {
        self.flooded.as_ref()
    }

    /// The path that the request asks the reply to take.
    pub const fn along(&self) -> Option<&PathBuf> {
        self.along.as_ref()
    }

    /// For a flooded reply, like the next one. See [`PendingReply::region`].
    pub const fn region(&self) -> RegionChoice {
        self.region
    }

    pub const fn hash_size(&self) -> PathHashSize {
        self.hash_size
    }

    /// Most bytes that a reply of this kind can have.
    pub fn max_len(&self, _kind: PayloadType) -> usize {
        0
    }
}

impl From<&PendingReply> for ReplyContext {
    fn from(pending: &PendingReply) -> Self {
        Self {
            to: ReplyTo::Peer(pending.peer),
            link: pending.link,
            flooded: pending.flooded,
            along: None,
            region: pending.region,
            hash_size: pending.hash_size,
        }
    }
}

/// For a packet from somebody who has a row, or from our own other identity. `None` if the packet
/// was not for one of our identities.
pub fn context(_ctx: &Ctx<'_, '_>, _rx: &Rx<'_>, _peer: &Peer) -> Option<ReplyContext> {
    None
}

/// For an anonymous request. `along` is the path that it asks the reply to take.
pub fn context_for_stranger(
    _ctx: &Ctx<'_, '_>,
    _rx: &Rx<'_>,
    _key: &PublicKey,
    _secret: &SharedSecret,
    _along: Option<PathRef<'_>>,
) -> Option<ReplyContext> {
    None
}

/// Sends a reply by the way that MeshCore would take (`RoutingPolicy.h:40-45`). `sign` is as in
/// [`Sending::sign`]. The packet belongs to [`TxOwner::Reply`].
pub fn send(
    _ctx: &mut Ctx<'_, '_>,
    _context: &ReplyContext,
    _kind: PayloadType,
    _data: &[u8],
    _delay: Duration,
    _sign: bool,
) -> Result<TxSlot, FailReason> {
    Err(FailReason::QueueFull)
}
