//! The queue for slow work with keys.
//!
//! One public-key operation takes up to 66 ms on the chip, so each is a job, and
//! [`Core::work`](crate::core::Core::work) does one at a time. Only this module does such
//! operations. The modules say what to do, and get the result through a function of theirs.

#![allow(
    clippy::disallowed_methods,
    reason = "this is the only place for work with public keys, but for the start"
)]

use amigo_proto::{
    Advert, Anon, Buf, Packet, PacketHash, PayloadType, PublicKey, SharedSecret, Signature,
    hash_input,
};
use amigo_radio::{Db, Dbm, Duration, Instant};

use crate::command::parse::TypedKey;
use crate::core::{
    Ctx, FEW_ACTIONS, HOOK_ACTIONS, MANY_ACTIONS, Peer, RECEIVE_ACTIONS, Rx, RxOrigin, hook,
};
use crate::crypto::{KeyError, packet_hash, verify as is_signed};
use crate::event::{FailReason, Outcome};
use crate::pipeline::{self, Turn};
use crate::tables::Full;
use crate::types::{
    ContactId, DropReason, IdentityKeys, IdentitySlot, Link, PeerId, Rows, RxRow, RxWait,
    ShortBytes, SignerId, Slot, TxOwner, TxSlot, TxState,
};
use crate::{advert, reply, roles, send, server, signer};

/// A received packet that waits.
pub type HeldId = Slot<RxRow>;

/// Received packets that wait, and the work that is to be done.
#[derive(Debug)]
pub struct Jobs<'r> {
    pub held: Rows<'r, RxRow>,
    order: u32,
    /// Secrets that somebody asked for, the oldest first.
    secrets: Queue<PeerId, SECRETS>,
    /// The secret that packets are being told about.
    told: Option<Told>,
    /// Signatures and keys of our own.
    own: Queue<Job, OWN>,
    /// Keys with which no secret can be calculated. The newest take the places of the oldest.
    bad: [Option<PublicKey>; BAD_KEYS],
    next_bad: usize,
    anonymous: Limit,
    adverts: Limit,
    /// New keys in a row that could not be used.
    useless: u8,
    operations: u32,
}

/// More than the outgoing packets that may wait for one.
const SECRETS: usize = 8;
const OWN: usize = 4;
/// A point of the curve that gives no secret has one of very few values.
const BAD_KEYS: usize = 8;
/// Tries for one new key. That all of them fail has a chance of 1 in 10^123.
const TRIES: u8 = 64;

// Anybody can send these two without end, and each costs one operation: 35 ms for an anonymous
// request, 40 ms for an advert at 240 MHz. An advert can also make a contact, whose first packet
// costs another 35 ms. So sustained work of this kind takes
//
//     35 / 3 + (40 + 35) / 1.5 = 62 ms in each second,
//
// which is less than a tenth of one core.
const ANONYMOUS: (u32, Duration) = (4, Duration::from_millis(3_000));
const ADVERTS: (u32, Duration) = (8, Duration::from_millis(1_500));

/// So many at once, and then one in each interval.
#[derive(Debug)]
struct Limit {
    /// When all of them are allowed again.
    full_at: Instant,
}

impl Limit {
    fn allow(&mut self, (burst, every): (u32, Duration), now: Instant) -> bool {
        let used_until = self.full_at.max(now);
        if used_until.since(now) > every * burst.saturating_sub(1) {
            return false;
        }
        self.full_at = used_until + every;
        true
    }
}

#[derive(Debug)]
struct Told {
    peer: PeerId,
    result: Result<(), NoSecret>,
    /// The modules that keep clients know it.
    modules: bool,
}

/// A short queue. The first entry is the oldest.
#[derive(Debug)]
struct Queue<T, const N: usize>([Option<T>; N]);

impl<T: PartialEq, const N: usize> Queue<T, N> {
    const fn new() -> Self {
        Self([const { None }; N])
    }

    fn contains(&self, item: &T) -> bool {
        self.0.iter().flatten().any(|other| other == item)
    }

    /// What is there already is not added again.
    fn add(&mut self, item: T) -> Result<(), Full> {
        if self.contains(&item) {
            return Ok(());
        }
        let free = self.0.iter_mut().find(|place| place.is_none());
        *free.ok_or(Full)? = Some(item);
        Ok(())
    }

    fn remove(&mut self, item: &T) {
        let at = self.0.iter().position(|other| other.as_ref() == Some(item));
        if let Some(from) = at.and_then(|at| self.0.get_mut(at..))
            && let Some(first) = from.first_mut()
        {
            *first = None;
            from.rotate_left(1);
        }
    }

    fn take(&mut self) -> Option<T> {
        let first = self.0.first_mut()?.take();
        self.0.rotate_left(1);
        first
    }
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
        Self {
            held,
            order: 0,
            secrets: Queue::new(),
            told: None,
            own: Queue::new(),
            bad: [None; BAD_KEYS],
            next_bad: 0,
            anonymous: Limit {
                full_at: Instant::from_micros(0),
            },
            adverts: Limit {
                full_at: Instant::from_micros(0),
            },
            useless: 0,
            operations: 0,
        }
    }

    /// When a held packet is due. Jobs have no time: they are done when nothing else is to do.
    pub fn next_deadline(&self) -> Option<Instant> {
        let held = self.held.values().iter().flatten();
        held.filter_map(due).min()
    }

    /// The held packet to go on with now, without a job.
    pub(crate) fn next_due(&self, now: Instant) -> Option<HeldId> {
        let held = self.held.iter();
        held.filter_map(|(id, row)| Some((due(row)?, row.order, id)))
            .filter(|(due, ..)| *due <= now)
            .min_by_key(|(due, order, _)| (*due, *order))
            .map(|(.., id)| id)
    }

    /// Operations with public keys since the start. Wraps around.
    pub const fn operations(&self) -> u32 {
        self.operations
    }

    const fn count(&mut self) {
        self.operations = self.operations.wrapping_add(1);
    }

    fn mark_bad(&mut self, key: &PublicKey) {
        if let Some(place) = self.bad.get_mut(self.next_bad) {
            *place = Some(*key);
        }
        self.next_bad = (self.next_bad + 1) % BAD_KEYS;
    }

    fn oldest(&self, lane: Lane) -> Option<(HeldId, &RxRow)> {
        let held = self.held.iter();
        held.filter(|(_, row)| Lane::of(row.wait) == Some(lane))
            .min_by_key(|(_, row)| row.order)
    }
}

fn due(row: &RxRow) -> Option<Instant> {
    match row.wait {
        RxWait::Until(due) => Some(due),
        RxWait::Internal => Some(Instant::from_micros(0)),
        _ => None,
    }
}

// ---- Held packets ----

/// What held packets wait for, as far as rows are kept free for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Signed,
    Secret,
    Anonymous,
    Advert,
}

impl Lane {
    /// One row each. Adverts have none, as anyone can fill the table with them.
    const RESERVED: [Self; 3] = [Self::Signed, Self::Secret, Self::Anonymous];

    const fn of(wait: RxWait) -> Option<Self> {
        match wait {
            RxWait::Command(_) | RxWait::Answer(_) => Some(Self::Signed),
            RxWait::Secret(_) => Some(Self::Secret),
            RxWait::Anonymous => Some(Self::Anonymous),
            RxWait::Advert => Some(Self::Advert),
            RxWait::Until(_) | RxWait::Internal => None,
        }
    }
}

/// A packet to keep.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ToHold<'a> {
    pub link: Option<Link>,
    pub hash: PacketHash,
    pub snr: Db,
    pub rssi: Dbm,
    pub frame: &'a [u8],
}

/// Takes a row, if those that are left are enough for what rows are kept free for.
fn keep(ctx: &mut Ctx<'_, '_>, packet: &ToHold<'_>, wait: RxWait) -> Result<(), Full> {
    let held = &ctx.jobs.held;
    let rows = held.values();
    let free = rows.iter().filter(|row| row.is_none()).count();
    let lane = Lane::of(wait);
    let unused = Lane::RESERVED.into_iter().filter(|reserved| {
        let mut waits = rows.iter().flatten().map(|row| Lane::of(row.wait));
        Some(*reserved) != lane && !waits.any(|lane| lane == Some(*reserved))
    });
    if free <= unused.count() {
        return Err(Full);
    }
    let index = (0..=u8::MAX)
        .zip(rows)
        .find_map(|(index, row)| row.is_none().then_some(index))
        .ok_or(Full)?;
    let frame = ShortBytes::new(packet.frame).ok_or(Full)?;
    let jobs = &mut *ctx.jobs;
    jobs.order = jobs.order.wrapping_add(1);
    let row = RxRow {
        link: packet.link,
        wait,
        order: jobs.order,
        hash: packet.hash,
        snr: packet.snr,
        rssi: packet.rssi,
        frame,
    };
    jobs.held.put(index, row).map(|_| ()).ok_or(Full)
}

/// What became of a flood that is to wait, because others may have heard it better.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delayed {
    Yes,
    /// Another copy waits already. The one that is due first stays.
    Repeat,
    NoRoom,
}

pub(crate) fn delay(ctx: &mut Ctx<'_, '_>, packet: &ToHold<'_>, until: Instant) -> Delayed {
    let delayed = |row: &RxRow| match row.wait {
        RxWait::Until(due) => Some(due),
        _ => None,
    };
    let other = ctx
        .jobs
        .held
        .iter()
        .find_map(|(id, row)| Some((id, delayed(row).filter(|_| row.hash == packet.hash)?)));
    if let Some((id, due)) = other {
        if until < due
            && let Some(row) = ctx.jobs.held.get_mut(id)
            && let Some(frame) = ShortBytes::new(packet.frame)
        {
            (row.link, row.snr, row.rssi) = (packet.link, packet.snr, packet.rssi);
            (row.wait, row.frame) = (RxWait::Until(until), frame);
        }
        return Delayed::Repeat;
    }
    // Half of the table at most.
    let rows = ctx.jobs.held.values();
    if rows.iter().flatten().filter_map(delayed).count() >= rows.len() / 2 {
        return Delayed::NoRoom;
    }
    match keep(ctx, packet, RxWait::Until(until)) {
        Ok(()) => Delayed::Yes,
        Err(Full) => Delayed::NoRoom,
    }
}

/// Keeps a packet for a job. One that is refused is not marked as seen, so that a later copy has
/// another chance.
pub(crate) fn hold(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, wait: RxWait) -> Result<(), DropReason> {
    let link = match rx.from {
        RxOrigin::Air(link) => Some(link),
        RxOrigin::Internal => None,
    };
    let now = ctx.now;
    let jobs = &mut *ctx.jobs;
    let allowed = match wait {
        _ if link.is_none() => true,
        RxWait::Anonymous => jobs.anonymous.allow(ANONYMOUS, now),
        RxWait::Advert => jobs.adverts.allow(ADVERTS, now),
        _ => true,
    };
    if !allowed {
        return Err(DropReason::OverLimit);
    }
    let packet = ToHold {
        link,
        hash: rx.hash,
        snr: rx.snr,
        rssi: rx.rssi,
        frame: rx.frame,
    };
    keep(ctx, &packet, wait).map_err(|Full| DropReason::HeldFull)
}

/// Whether a copy of this packet waits for a job.
pub(crate) fn is_pending(ctx: &Ctx<'_, '_>, hash: &PacketHash) -> bool {
    let mut held = ctx.jobs.held.values().iter().flatten();
    held.any(|row| row.hash == *hash && row.link.is_some() && Lane::of(row.wait).is_some())
}

/// Gives an outgoing packet to our own other identity. It goes on in the next call.
pub(crate) fn deliver_to_own(ctx: &mut Ctx<'_, '_>, slot: TxSlot) -> Result<(), Full> {
    let bytes = ctx.tx.rows.get(slot).ok_or(Full)?.bytes.clone();
    let packet = Packet::parse(bytes.as_slice()).map_err(|_| Full)?;
    let packet = ToHold {
        link: None,
        hash: packet_hash(&hash_input::packet(&packet)),
        snr: Db(0),
        rssi: Dbm(0),
        frame: bytes.as_slice(),
    };
    keep(ctx, &packet, RxWait::Internal)
}

// ---- Secrets ----

/// The secret shared with a node, if it is known.
pub(crate) fn secret<'c>(ctx: &'c Ctx<'_, '_>, peer: PeerId) -> Option<&'c SharedSecret> {
    match peer {
        PeerId::Contact(id) => ctx.contacts.get(id)?.secret.as_ref(),
        PeerId::Client(id) => ctx.clients.get(id)?.secret.as_ref(),
        PeerId::Own(_) => ctx.cfg.ids().pair_secret(),
    }
}

/// The key of a node, if its row is still there.
pub(crate) fn key<'c>(ctx: &'c Ctx<'_, '_>, peer: PeerId) -> Option<&'c PublicKey> {
    match peer {
        PeerId::Contact(id) => ctx.contacts.get(id).map(|contact| &contact.key),
        PeerId::Client(id) => ctx.clients.get(id).map(|client| &client.key),
        PeerId::Own(slot) => ctx.cfg.ids().get(slot).map(IdentityKeys::public),
    }
}

/// Whether it was tried in vain to calculate a secret with this key.
pub(crate) fn is_bad(ctx: &Ctx<'_, '_>, key: &PublicKey) -> bool {
    ctx.jobs.bad.iter().flatten().any(|bad| bad == key)
}

/// One operation, if the key was not tried before.
fn exchange(ctx: &mut Ctx<'_, '_>, by: IdentitySlot, key: &PublicKey) -> Option<SharedSecret> {
    if is_bad(ctx, key) {
        return None;
    }
    let keys = ctx.cfg.ids().get(by)?;
    ctx.jobs.count();
    let secret = keys.exchange(key).ok();
    if secret.is_none() {
        ctx.jobs.mark_bad(key);
    }
    secret
}

/// Calculates a secret, unless it is known, and puts it in its row.
fn find_secret(ctx: &mut Ctx<'_, '_>, peer: PeerId) -> Result<(), NoSecret> {
    let key = *key(ctx, peer).ok_or(NoSecret::Gone)?;
    if secret(ctx, peer).is_some() {
        return Ok(());
    }
    let by = reply::sender(ctx, peer).ok_or(NoSecret::Gone)?;
    if ctx.cfg.ids().get(by).is_none() {
        return Err(NoSecret::Gone);
    }
    let secret = exchange(ctx, by, &key).ok_or(NoSecret::BadKey)?;
    match peer {
        PeerId::Contact(id) => {
            let row = ctx.contacts.get_mut(id).ok_or(NoSecret::Gone)?;
            row.secret = Some(secret);
        }
        PeerId::Client(id) => {
            let row = ctx.clients.get_mut(id).ok_or(NoSecret::Gone)?;
            row.secret = Some(secret);
        }
        PeerId::Own(_) => ctx.cfg.set_pair_secret(secret),
    }
    Ok(())
}

// ---- Jobs ----

/// How many packets [`run`] tells in one call about a secret.
pub const SECRETS_TOLD: usize = 4;

/// Queues a job. Without room it is refused, and nothing waits.
///
/// A new key is also refused, once, if the last 64 were of no use. That is no accident, but a
/// fault of the random numbers.
pub fn request(ctx: &mut Ctx<'_, '_>, job: Job) -> Result<(), Full> {
    let jobs = &mut *ctx.jobs;
    match job {
        Job::Secret(peer) => jobs.secrets.add(peer),
        Job::NewKey(_) if jobs.useless >= TRIES => {
            jobs.useless = 0;
            Err(Full)
        }
        job => jobs.own.add(job),
    }
}

/// Keeps a received packet and queues the check of a signature in it.
///
/// When its turn comes, all in one call: the packet is opened again,
/// [`signer::to_verify`](crate::signer::to_verify) says what to check, and then
/// [`signer::on_verified`](crate::signer::on_verified) or
/// [`signer::on_bad_signature`](crate::signer::on_bad_signature) is called.
pub fn verify(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, check: Check) -> Result<(), Full> {
    let wait = match check {
        Check::Command(signer) => RxWait::Command(signer),
        Check::Answer(contact) => RxWait::Answer(contact),
    };
    hold(ctx, rx, wait).map_err(|_| Full)
}

/// Does the most urgent job, and what follows from it. False if there is none. At most
/// [`RECEIVE_ACTIONS`](crate::core::RECEIVE_ACTIONS).
///
/// More packets can wait for one secret than can end in one call. So each call tells
/// [`SECRETS_TOLD`] of them, and the others follow in the next ones, before the next job.
pub fn run(ctx: &mut Ctx<'_, '_>) -> bool {
    if let Some(told) = ctx.jobs.told.take() {
        tell(ctx, told);
        return true;
    }
    if let Some(id) = ctx.jobs.oldest(Lane::Signed).map(|(id, _)| id) {
        check(ctx, id);
        return true;
    }
    // A packet names its secret itself, so it needs no place in the queue.
    let held = ctx.jobs.oldest(Lane::Secret);
    let held = held.and_then(|(id, row)| match row.wait {
        RxWait::Secret(peer) => Some((id, peer)),
        _ => None,
    });
    if let Some((id, peer)) = held {
        let result = find_secret(ctx, peer);
        ctx.jobs.secrets.remove(&peer);
        ctx.jobs.told = Some(Told {
            peer,
            result,
            modules: false,
        });
        hook!(ctx, RECEIVE_ACTIONS, pipeline::resume(id));
        return true;
    }
    if let Some(peer) = ctx.jobs.secrets.take() {
        let result = find_secret(ctx, peer);
        let told = Told {
            peer,
            result,
            modules: false,
        };
        tell(ctx, told);
        return true;
    }
    if let Some(job) = ctx.jobs.own.take() {
        own_job(ctx, job);
        return true;
    }
    if let Some(id) = ctx.jobs.oldest(Lane::Anonymous).map(|(id, _)| id) {
        if let Some(row) = ctx.jobs.held.take(id) {
            let secret = exchange_anonymous(ctx, &row);
            pipeline::resume_row(ctx, &row, Turn::Exchanged(secret.as_ref()));
        }
        return true;
    }
    if let Some(id) = ctx.jobs.oldest(Lane::Advert).map(|(id, _)| id) {
        if let Some(row) = ctx.jobs.held.take(id) {
            let valid = is_valid_advert(ctx, &row);
            pipeline::resume_row(ctx, &row, Turn::Checked(valid));
        }
        return true;
    }
    false
}

/// Outgoing packets go on, or end, because of a secret.
fn tell(ctx: &mut Ctx<'_, '_>, told: Told) {
    let Told { peer, result, .. } = told;
    if let (PeerId::Client(client), false) = (peer, told.modules) {
        hook!(ctx, FEW_ACTIONS, server::on_secret(client, result));
        hook!(ctx, FEW_ACTIONS, signer::on_secret(client, result));
    }
    for _ in 0..SECRETS_TOLD {
        let waiting = ctx.tx.rows.iter().find_map(|(slot, row)| {
            let waits = matches!(row.state, TxState::Preparing { .. })
                && row.peer == Some(peer)
                && !ctx.jobs.own.contains(&Job::Sign(slot));
            waits.then_some((slot, row.owner))
        });
        let Some((slot, owner)) = waiting else {
            return;
        };
        if let TxOwner::Send(_) = owner {
            hook!(ctx, FEW_ACTIONS, send::on_secret(slot, result));
        }
        let Some(row) = ctx.tx.rows.get(slot) else {
            continue;
        };
        if !matches!(row.state, TxState::Preparing { .. }) {
            continue;
        }
        if result.is_err() || reply::finish(ctx, slot).is_err() {
            drop_draft(ctx, slot, FailReason::NoKey);
        } else if ctx.jobs.secrets.contains(&peer) {
            // Our key has changed since, so the secret is unknown again.
            return;
        }
    }
    ctx.jobs.told = Some(Told {
        modules: true,
        ..told
    });
}

/// Ends a packet that cannot be completed. One action at most.
fn drop_draft(ctx: &mut Ctx<'_, '_>, slot: TxSlot, why: FailReason) {
    let owner = ctx.tx.rows.take(slot).map(|row| row.owner);
    if let Some(TxOwner::Send(token)) = owner {
        ctx.outcome(token, Outcome::Failed(why));
    }
}

fn check(ctx: &mut Ctx<'_, '_>, id: HeldId) {
    let Some(row) = ctx.jobs.held.take(id) else {
        return;
    };
    let check = match row.wait {
        RxWait::Command(signer) => Check::Command(signer),
        RxWait::Answer(contact) => Check::Answer(contact),
        _ => return,
    };
    pipeline::reopen(ctx, &row, check, |ctx, opened| {
        let Some(wanted) = hook!(ctx, 0, signer::to_verify(opened)) else {
            return;
        };
        ctx.jobs.count();
        if is_signed(&wanted.by, &[wanted.bytes.as_slice()], &wanted.signature) {
            hook!(ctx, MANY_ACTIONS, signer::on_verified(opened));
        } else {
            hook!(ctx, FEW_ACTIONS, signer::on_bad_signature(opened));
        }
    });
}

fn own_job(ctx: &mut Ctx<'_, '_>, job: Job) {
    match job {
        // These have a queue of their own.
        Job::Secret(_) => {}
        Job::Sign(slot) => sign(ctx, slot),
        Job::NewKey(slot) => {
            let other = match slot {
                IdentitySlot::Endpoint => IdentitySlot::Relay,
                IdentitySlot::Relay => IdentitySlot::Endpoint,
            };
            let other = ctx.cfg.ids().get(other);
            let avoid = other.map(|keys| keys.public().node_hash());
            ctx.jobs.count();
            let keys = IdentityKeys::try_create(ctx.rng, avoid).ok_or(KeyError::Reserved);
            ctx.jobs.useless = match keys {
                Ok(_) => 0,
                Err(_) => ctx.jobs.useless.saturating_add(1),
            };
            hook!(ctx, HOOK_ACTIONS, roles::on_key(slot, keys));
        }
        Job::ImportKey(slot, private) => {
            ctx.jobs.count();
            let keys = IdentityKeys::from_private(&private.0);
            hook!(ctx, HOOK_ACTIONS, roles::on_key(slot, keys));
        }
    }
}

fn sign(ctx: &mut Ctx<'_, '_>, slot: TxSlot) {
    // It can have ended in the meantime.
    let Some(row) = ctx.tx.rows.get(slot) else {
        return;
    };
    let packet = Packet::parse(row.bytes.as_slice());
    let advert = packet.is_ok_and(|packet| packet.payload_type == PayloadType::Advert);
    let wanted = match advert {
        true => hook!(ctx, 0, advert::to_sign(slot)),
        false => hook!(ctx, 0, signer::to_sign(slot)),
    };
    let signature = wanted.and_then(|wanted| {
        let keys = ctx.cfg.ids().get(wanted.by)?;
        ctx.jobs.count();
        Some(keys.sign(&[wanted.bytes.as_slice()]))
    });
    match signature {
        None => drop_draft(ctx, slot, FailReason::NoKey),
        Some(signature) if advert => {
            hook!(ctx, FEW_ACTIONS, advert::on_signed(slot, &signature));
        }
        Some(signature) => hook!(ctx, FEW_ACTIONS, signer::on_signed(slot, &signature)),
    }
}

fn exchange_anonymous(ctx: &mut Ctx<'_, '_>, row: &RxRow) -> Option<SharedSecret> {
    let packet = Packet::parse(row.frame.as_slice()).ok()?;
    let request = Anon::parse(packet.payload).ok()?;
    let to = ctx.cfg.ids().find(request.to)?;
    exchange(ctx, to, &request.from)
}

fn is_valid_advert(ctx: &mut Ctx<'_, '_>, row: &RxRow) -> bool {
    let Ok(packet) = Packet::parse(row.frame.as_slice()) else {
        return false;
    };
    let Ok(advert) = Advert::parse(packet.payload) else {
        return false;
    };
    ctx.jobs.count();
    let message = hash_input::advert_message(&advert.key, advert.timestamp, advert.app_data());
    message.is_ok_and(|message| is_signed(&advert.key, &[message.as_slice()], &advert.signature))
}

#[cfg(test)]
mod tests;
