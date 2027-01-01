//! How packets are made, and how a reply finds its way back.
//!
//! The functions here put a packet in the outgoing table. They choose its priority, the codes of
//! its region and its encryption, remember it so that a copy is not taken for new, and give it
//! to our own other identity if it is for that one.
//!
//! If the secret is not known yet, the packet waits for it, and
//! [`send::on_secret`](crate::send::on_secret) is called before it goes on. The sender fills in
//! the rest of the [`TxRow`](crate::TxRow), such as the acknowledgements that it expects.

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

/// A payload that is complete, such as an acknowledgement or a discovery.
pub fn plain(
    _ctx: &mut Ctx<'_, '_>,
    _kind: PayloadType,
    _payload: &[u8],
    _sending: &Sending<'_>,
) -> Result<TxSlot, FailReason> {
    Err(FailReason::QueueFull)
}

/// A payload with room for a signature that is still to be made. It stays in
/// [`TxState::Preparing`](crate::types::TxState::Preparing) until [`finish`].
pub fn unsigned(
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
    _from: IdentitySlot,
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
    _from: IdentitySlot,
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
    _from: IdentitySlot,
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
/// owner has changed for another attempt.
pub fn finish(_ctx: &mut Ctx<'_, '_>, _draft: TxSlot) -> Result<(), FailReason> {
    Err(FailReason::QueueFull)
}

/// What is needed to answer a packet when it is gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyContext {
    pub to: ReplyTo,
    /// The identity that was asked.
    pub from: IdentitySlot,
    /// `None` if our own other identity asked.
    pub link: Option<Link>,
    /// The path that the request came by, if it was flooded. The reply tells it to the sender.
    pub flooded: Option<PathBuf>,
    /// The path that the request asks the reply to take.
    pub along: Option<PathBuf>,
    /// For a flooded reply, like the next one. See [`PendingReply::region`].
    pub region: RegionChoice,
    pub hash_size: PathHashSize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplyTo {
    Peer(PeerId),
    /// The sender of an anonymous request. It has no row.
    Stranger(PublicKey, SharedSecret),
}

impl ReplyContext {
    /// Most bytes that a reply of this kind can have.
    pub fn max_len(&self, _kind: PayloadType) -> usize {
        0
    }
}

impl From<&PendingReply> for ReplyContext {
    fn from(pending: &PendingReply) -> Self {
        Self {
            to: ReplyTo::Peer(pending.peer),
            from: pending.identity,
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

/// Sends a reply by the way that MeshCore would take (`RoutingPolicy.h:40-45`).
pub fn send(
    _ctx: &mut Ctx<'_, '_>,
    _context: &ReplyContext,
    _kind: PayloadType,
    _data: &[u8],
    _delay: Duration,
) -> Result<TxSlot, FailReason> {
    Err(FailReason::QueueFull)
}
