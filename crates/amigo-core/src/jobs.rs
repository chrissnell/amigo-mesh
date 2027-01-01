//! The queue for slow work with keys.
//!
//! One public-key operation takes up to 66 ms on the chip, so each is a job, and
//! [`Core::work`](crate::core::Core::work) does one at a time. Only this module does such
//! operations. The modules say what to do, and get the result through a function of theirs.

use amigo_proto::{Buf, PublicKey, Signature};
use amigo_radio::Instant;

use crate::command::parse::TypedKey;
use crate::core::{Ctx, Peer, Rx};
use crate::tables::Full;
use crate::types::{ContactId, IdentitySlot, PeerId, Rows, RxRow, SignerId, Slot, TxSlot};

/// A received packet that waits.
pub type HeldId = Slot<RxRow>;

/// Received packets that wait, and the work that is to be done.
#[derive(Debug)]
pub struct Jobs<'r> {
    pub held: Rows<'r, RxRow>,
}

/// What to do. Packets name it by their row, so that nothing is copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Job {
    /// The secret shared with this node. Ends in its row, or for our own other identity in
    /// [`Identities::pair_secret`](crate::change::Identities::pair_secret). Then
    /// [`send::on_secret`](crate::send::on_secret) is called for each packet that waits for it,
    /// and for a client also [`server::on_secret`](crate::server::on_secret) and
    /// [`signer::on_secret`](crate::signer::on_secret). Asked for twice, it is done once.
    Secret(PeerId),
    /// The signature of this outgoing packet, for one that was queued with
    /// [`Sending::sign`](crate::reply::Sending::sign). `to_sign` and `on_signed` are called of
    /// [`advert`](crate::advert) for an advert, whoever owns it, else of
    /// [`signer`](crate::signer). If there is nothing to sign any more, the packet is dropped. A
    /// send ends with [`FailReason::NoKey`](crate::event::FailReason::NoKey) then.
    Sign(TxSlot),
    /// One try to make a new key for [`roles::on_key`](crate::roles::on_key).
    NewKey(IdentitySlot),
    /// The public key that belongs to this private key, for the same.
    ImportKey(IdentitySlot, TypedKey),
}

/// Something whose signature [`signer`](crate::signer) wants to know to be good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    /// A command of this signer.
    ///
    /// The number of a row does not say who is in it. Another signer can be there when the job
    /// runs, and again when its save has ended. So [`signer::to_verify`](crate::signer::to_verify)
    /// takes the key from the row and compares it with that of the sender,
    /// [`signer::on_persisted`](crate::signer::on_persisted) looks at the row again, and commands
    /// that wait are dropped when their row changes.
    Command(SignerId),
    /// This contact's answer to a command of ours.
    Answer(ContactId),
}

/// A received packet that is open again after it was kept for a job.
///
/// The pipeline opens it, with the same checks as the first time, so nobody else has to.
#[derive(Clone, Copy, Debug)]
pub struct Opened<'a> {
    pub check: Check,
    pub rx: Rx<'a>,
    pub peer: Peer,
    /// The contents, still with their padding.
    pub data: &'a [u8],
}

/// The bytes that a signature covers.
///
/// The longest are those of a signed command: 90 bytes of fixed fields and 90 of data.
pub type Signed = Buf<192>;

/// What to sign, and with which key.
#[derive(Clone, Debug)]
pub struct ToSign {
    pub by: IdentitySlot,
    pub bytes: Signed,
}

#[derive(Clone, Debug)]
pub struct ToVerify {
    pub by: PublicKey,
    pub bytes: Signed,
    pub signature: Signature,
}

/// Why there is no secret for a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoSecret {
    /// The other node's key cannot be used.
    BadKey,
    /// The other node is no longer in its table.
    Gone,
}

impl<'r> Jobs<'r> {
    pub const fn new(held: Rows<'r, RxRow>) -> Self {
        Self { held }
    }

    /// When a held packet is due. Jobs have no time: they are done when nothing else is to do.
    pub fn next_deadline(&self) -> Option<Instant> {
        None
    }
}

/// How many packets [`run`] tells in one call about a secret.
pub const SECRETS_TOLD: usize = 4;

/// Queues a job. Without room it is refused, and nothing waits.
pub fn request(_ctx: &mut Ctx<'_, '_>, _job: Job) -> Result<(), Full> {
    Err(Full)
}

/// Keeps a received packet and queues the check of a signature in it.
///
/// When its turn comes, all in one call: the packet is opened again,
/// [`signer::to_verify`](crate::signer::to_verify) says what to check, and then
/// [`signer::on_verified`](crate::signer::on_verified) or
/// [`signer::on_bad_signature`](crate::signer::on_bad_signature) is called.
pub fn verify(_ctx: &mut Ctx<'_, '_>, _rx: &Rx<'_>, _check: Check) -> Result<(), Full> {
    Err(Full)
}

/// Does the most urgent job, and what follows from it. False if there is none. At most
/// [`RECEIVE_ACTIONS`](crate::core::RECEIVE_ACTIONS).
///
/// More packets can wait for one secret than can end in one call. So each call tells
/// [`SECRETS_TOLD`] of them, and the others follow in the next ones, before the next job.
pub fn run(_ctx: &mut Ctx<'_, '_>) -> bool {
    false
}
