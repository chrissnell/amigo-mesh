//! Signed commands and who may send them.
//!
//! Everything else in MeshCore rests on a check of two bytes. A command that is signed by somebody
//! on this list, and that has a number higher than the last, is proof. It is carried out once, even
//! over a loss of power: its number is saved first, and only then is it delivered.
//!
//! **One save at a time.** All signers share one record. If two saves ran beside each other and
//! only one went well, the record would have a number whose command was never carried out.
//! So [`State::saving`] is what is under way, and everything else waits in
//! [`State::commands`] or [`State::edit`].

use amigo_proto::{
    Addressed, Packet, PathReturn, PayloadType, PlainBuf, PublicKey, Response, Signature,
};
use amigo_radio::{Duration, Instant};
use rand_chacha::rand_core::Rng;

use crate::app::{self, Answer};
use crate::command::{self, Answered, CommandError, CommandId, Reply};
use crate::config::BootState;
use crate::core::{Ctx, FEW_ACTIONS, HOOK_ACTIONS, Peer, Rx, RxOrigin, hook};
use crate::crypto::{KeyError, Opened as Decrypted, open};
use crate::envelope::{self, Request, SIGNATURE, Stale, Status};
use crate::event::{Action, Area, FailReason, Outcome, PersistClass, PersistError, RecordKey};
use crate::jobs::{self, Check, Job, NoSecret, Opened, Signed, ToSign, ToVerify};
use crate::limits::{ERASE_TIME, REPLY_TIME};
use crate::neighbour::keep;
use crate::reply;
use crate::sched::{self, TxResult};
use crate::send;
use crate::tables::{Full, Placed};
use crate::trial::{self, Confirm};
use crate::types::{
    ClientId, DropReason, EpochSecs, IdentitySlot, InboxKind, InboxRow, InboxState, Origin, PeerId,
    PendingReply, PersistOwner, PersistToken, Port, ReplyHandle, RxSlot, RxWait, SignerId,
    SignerList, SignerRow, SignerSource, Slot, Trust, TxOwner, TxSlot, TxState,
};

/// A change of the list by a command. A removed signer is found by the start of its key too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignerEdit<'a> {
    Add(&'a PublicKey),
    /// The start of a key, never empty, like the next one.
    Remove(&'a [u8]),
    /// Frees the row of a removed signer.
    Clear(&'a [u8]),
}

// ---- State ----

/// What this module keeps.
#[derive(Debug)]
pub struct State {
    /// The list as it is being saved. Without a save it has no meaning.
    next: SignerList,
    saving: Option<(PersistToken, Saving)>,
    /// One verified command of each signer, by its row, until its number is saved.
    commands: [Option<Waiting>; SignerList::ROWS],
    edit: Option<Editing>,
    /// Text commands that are answered later.
    asked: [Option<Asked>; State::ASKED],
    /// Answers to text commands, until they are sent.
    answers: [Option<(TxSlot, Origin, u32)>; State::ASKED],
    /// The next pair of signer and identity whose client row is to be looked at.
    next_pin: u8,
    pin_at: Instant,
    /// Other nodes that have told us the last number that they accepted.
    known: [Option<(PublicKey, u32)>; State::KNOWN],
    next_known: usize,
}

#[derive(Clone, Copy, Debug)]
enum Saving {
    Command(SignerId),
    Edit,
}

/// A command whose signature is good.
#[derive(Clone, Copy, Debug)]
struct Waiting {
    /// Also in its [`InboxState`].
    token: PersistToken,
    number: u32,
    signature: [u8; 4],
    port: Port,
    inbox: RxSlot,
    reply: ReplyHandle,
    /// For [`app::use_time`].
    peer: Peer,
}

#[derive(Clone, Copy, Debug)]
struct Editing {
    id: CommandId,
    what: Change,
    /// Client rows that were pinned for a new signer.
    pinned: [Option<ClientId>; 2],
    /// Of those, the ones without a secret.
    missing: [Option<ClientId>; 2],
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Add(PublicKey),
    Remove(SignerId),
    Clear(SignerId),
}

#[derive(Clone, Copy, Debug)]
struct Asked {
    id: CommandId,
    row: Slot<PendingReply>,
    origin: Origin,
    number: u32,
}

impl State {
    /// As many as there can be requests without an answer.
    const ASKED: usize = crate::limits::PENDING_REPLIES;
    const KNOWN: usize = 4;
    const PINS: u8 = 2 * 8;

    pub fn new(_boot: &BootState, now: Instant) -> Self {
        Self {
            next: SignerList::EMPTY,
            saving: None,
            commands: [None; SignerList::ROWS],
            edit: None,
            asked: [None; Self::ASKED],
            answers: [None; Self::ASKED],
            next_pin: 0,
            pin_at: now,
            known: [None; Self::KNOWN],
            next_known: 0,
        }
    }

    /// Whether a save can begin.
    fn has_work(&self) -> bool {
        let edit = self.edit.is_some_and(|edit| edit.missing == [None; 2]);
        self.saving.is_none() && (edit || self.commands.iter().any(Option::is_some))
    }
}

fn row(list: &SignerList, id: SignerId) -> Option<&SignerRow> {
    list.rows.get(usize::from(id.0))?.as_ref()
}

fn rows(list: &SignerList) -> impl Iterator<Item = (SignerId, &SignerRow)> {
    let rows = (0..).map(SignerId).zip(&list.rows);
    rows.filter_map(|(id, row)| Some((id, row.as_ref()?)))
}

/// Who may give commands with this key.
fn find(list: &SignerList, key: &PublicKey) -> Option<SignerId> {
    let mut active = rows(list).filter(|(_, row)| !row.removed);
    active.find_map(|(id, row)| (row.key == *key).then_some(id))
}

/// Numbers up to this one are refused.
fn last_number(list: &SignerList, id: SignerId) -> u32 {
    row(list, id).map_or(u32::MAX, |row| row.last_number.max(list.floor))
}

// ---- Time ----

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(state: &State) -> Option<Instant> {
    if state.has_work() {
        return Some(Instant::from_micros(0));
    }
    (state.next_pin < State::PINS).then_some(state.pin_at)
}

/// Does one thing that is due.
pub fn on_timer(ctx: &mut Ctx<'_, '_>) {
    if ctx.m.signer.has_work() {
        save_next(ctx);
    } else if ctx.m.signer.pin_at <= ctx.now {
        pin_next(ctx);
    }
}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(ctx: &mut Ctx<'_, '_>, area: Area) {
    if area == Area::Identity {
        // A new identity needs rows for the signers, and a new key has made the secrets wrong.
        (ctx.m.signer.next_pin, ctx.m.signer.pin_at) = (0, ctx.now);
    }
}

// ---- Client rows of signers ----

/// The keys of both identities that are there.
fn identities(ctx: &Ctx<'_, '_>) -> [Option<(IdentitySlot, PublicKey)>; 2] {
    IdentitySlot::ALL.map(|slot| Some((slot, *ctx.cfg.ids().get(slot)?.public())))
}

/// Sees to the rows until there is a secret to calculate: a signer can send to either identity, and
/// needs a secret with each before that. The rows of a signer in the code are not saved, and no
/// secret survives a new key.
fn pin_next(ctx: &mut Ctx<'_, '_>) {
    const RETRY: Duration = Duration::from_secs(1);
    while ctx.m.signer.next_pin < State::PINS {
        let result = pin(ctx, ctx.m.signer.next_pin);
        if result == Err(Full) {
            ctx.m.signer.pin_at = ctx.now + RETRY;
            return;
        }
        ctx.m.signer.next_pin += 1;
        if result == Ok(true) {
            return;
        }
    }
}

/// Whether a secret was asked for, or `Err` if that has to wait.
fn pin(ctx: &mut Ctx<'_, '_>, pair: u8) -> Result<bool, Full> {
    let signer = row(ctx.signers, SignerId(pair / 2)).copied();
    let ids = identities(ctx);
    let identity = ids.get(usize::from(pair % 2)).copied().flatten();
    let (Some(signer), Some((identity, _))) = (signer, identity) else {
        return Ok(false);
    };
    if ids.iter().flatten().any(|(_, own)| *own == signer.key) {
        return Ok(false);
    }
    if signer.removed {
        // One that is no longer in the code.
        unpin(ctx, identity, &signer.key);
        return Ok(false);
    }
    // Without a free row, this signer cannot send to this identity.
    let Ok(placed) = ctx.clients.pin(identity, &signer.key) else {
        return Ok(false);
    };
    let id = placed.slot();
    let has_secret = ctx.clients.get(id).is_some_and(|row| row.secret.is_some());
    if has_secret || jobs::is_bad(ctx, &signer.key) {
        return Ok(false);
    }
    jobs::request(ctx, Job::Secret(PeerId::Client(id)))?;
    Ok(true)
}

fn unpin(ctx: &mut Ctx<'_, '_>, identity: IdentitySlot, key: &PublicKey) {
    if let Some(id) = ctx.clients.find(identity, key) {
        ctx.clients.unpin(id);
    }
}

// ---- Changes of the list ----

/// Changes the list for a command. `Ok` if it is being saved: then
/// [`command::on_done`](crate::command::on_done) follows, when the secrets for a new signer are
/// known too. Only for commands at the node, or of a signer. No more than one action.
pub fn edit(
    ctx: &mut Ctx<'_, '_>,
    id: CommandId,
    edit: SignerEdit<'_>,
) -> Result<(), CommandError> {
    if ctx.m.signer.edit.is_some() {
        return Err(CommandError::Busy);
    }
    let editing = match edit {
        SignerEdit::Add(key) => add(ctx, id, key)?,
        SignerEdit::Remove(start) => {
            let (signer, row) = by_prefix(ctx.signers, start)?;
            if row.source == SignerSource::Code && !row.removed {
                return Err(CommandError::NotAllowed);
            }
            drop_commands(ctx, signer);
            Editing::new(id, Change::Remove(signer))
        }
        SignerEdit::Clear(start) => {
            let (signer, row) = by_prefix(ctx.signers, start)?;
            if !row.removed {
                return Err(CommandError::NotRemoved);
            }
            drop_commands(ctx, signer);
            drop_answers(ctx, signer);
            Editing::new(id, Change::Clear(signer))
        }
    };
    ctx.m.signer.edit = Some(editing);
    save_next(ctx);
    Ok(())
}

impl Editing {
    const fn new(id: CommandId, what: Change) -> Self {
        Self {
            id,
            what,
            pinned: [None; 2],
            missing: [None; 2],
        }
    }
}

fn by_prefix(list: &SignerList, start: &[u8]) -> Result<(SignerId, SignerRow), CommandError> {
    let mut found = rows(list).filter(|(_, row)| row.key.starts_with(start));
    match (found.next(), found.next()) {
        (None, _) => Err(CommandError::NotFound),
        (Some((id, row)), None) => Ok((id, *row)),
        (Some(_), Some(_)) => Err(CommandError::Ambiguous),
    }
}

/// Makes the client rows first, because without a secret the signer could send nothing, and a key
/// that gives no secret proves nothing.
fn add(ctx: &mut Ctx<'_, '_>, id: CommandId, key: &PublicKey) -> Result<Editing, CommandError> {
    let ids = identities(ctx);
    if ids.iter().flatten().any(|(_, own)| own == key) {
        return Err(CommandError::NotAllowed);
    }
    let list = &ctx.signers.rows;
    if !list.iter().any(|row| row.is_none_or(|row| row.key == *key)) {
        return Err(CommandError::Full);
    }
    if jobs::is_bad(ctx, key) {
        return Err(CommandError::Key(KeyError::BadKey));
    }
    let mut editing = Editing::new(id, Change::Add(*key));
    let places = editing.pinned.iter_mut().zip(&mut editing.missing);
    let mut result = Ok(());
    for ((identity, _), (pinned, missing)) in ids.into_iter().flatten().zip(places) {
        let was_pinned = ctx
            .clients
            .find(identity, key)
            .and_then(|id| ctx.clients.get(id))
            .is_some_and(|row| row.pinned);
        let placed = ctx.clients.pin(identity, key);
        let Ok(client) = placed.as_ref().map(Placed::slot) else {
            result = Err(CommandError::Full);
            break;
        };
        *pinned = (!was_pinned).then_some(client);
        if ctx
            .clients
            .get(client)
            .is_some_and(|row| row.secret.is_some())
        {
            continue;
        }
        *missing = Some(client);
        if jobs::request(ctx, Job::Secret(PeerId::Client(client))) == Err(Full) {
            result = Err(CommandError::Busy);
            break;
        }
    }
    if let Err(why) = result {
        undo(ctx, &editing);
        return Err(why);
    }
    Ok(editing)
}

/// Takes back the client rows of a signer that is not added after all.
fn undo(ctx: &mut Ctx<'_, '_>, editing: &Editing) {
    for client in editing.pinned.into_iter().flatten() {
        ctx.clients.unpin(client);
    }
}

/// Drops the command of a signer that waits to be saved. No answer: there is nobody any more who
/// may have one. Those that wait for the check of their signature end in [`to_verify`].
fn drop_commands(ctx: &mut Ctx<'_, '_>, signer: SignerId) {
    let place = ctx.m.signer.commands.get_mut(usize::from(signer.0));
    if let Some(waiting) = place.and_then(Option::take) {
        ctx.inbox.take(waiting.inbox);
        app::forget(ctx, waiting.reply.row);
    }
}

/// Drops the text commands that are not answered yet, because the next signer in this row must not
/// be taken for the one that sent them.
fn drop_answers(ctx: &mut Ctx<'_, '_>, signer: SignerId) {
    let is_his =
        |origin: &Origin| matches!(origin, Origin::Signed { signer: id, .. } if *id == signer);
    let state = &mut ctx.m.signer;
    for answer in &mut state.answers {
        answer.take_if(|(_, origin, _)| is_his(origin));
    }
    for i in 0..State::ASKED {
        let asked = ctx.m.signer.asked.get_mut(i);
        if let Some(asked) = asked.and_then(|asked| asked.take_if(|asked| is_his(&asked.origin))) {
            app::forget(ctx, asked.row);
        }
    }
}

/// The secret shared with this client is known, or there is none. For every client, as in
/// [`server::on_secret`](crate::server::on_secret). At most
/// [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_secret(ctx: &mut Ctx<'_, '_>, client: ClientId, result: Result<(), NoSecret>) {
    let Some(editing) = ctx.m.signer.edit.as_mut() else {
        return;
    };
    let mut missing = editing.missing.iter_mut();
    let Some(place) = missing.find(|place| **place == Some(client)) else {
        return;
    };
    *place = None;
    let why = match result {
        Ok(()) => {
            save_next(ctx);
            return;
        }
        Err(NoSecret::BadKey) => CommandError::Key(KeyError::BadKey),
        Err(NoSecret::Gone) => CommandError::Busy,
    };
    end_edit(ctx, Err(why));
}

fn end_edit(ctx: &mut Ctx<'_, '_>, result: Result<(), CommandError>) {
    let Some(editing) = ctx.m.signer.edit.take() else {
        return;
    };
    let ids = identities(ctx).into_iter().flatten();
    // A signer that removes itself gets the reply by the row that is then freed.
    hook!(ctx, FEW_ACTIONS, command::on_done(editing.id, result));
    match (editing.what, result) {
        (_, Err(_)) => undo(ctx, &editing),
        (Change::Remove(signer), Ok(())) => {
            if let Some(key) = row(ctx.signers, signer).map(|row| row.key) {
                ids.for_each(|(identity, _)| unpin(ctx, identity, &key));
            }
        }
        (Change::Add(_) | Change::Clear(_), Ok(())) => {}
    }
}

// ---- Saves ----

/// The list to save. While a command's number is being saved, it is in here, but not in the list
/// in use.
pub fn to_save<'a>(state: &'a State, in_use: &'a SignerList) -> &'a SignerList {
    match state.saving {
        Some(_) => &state.next,
        None => in_use,
    }
}

/// Begins the next save, if there is something to save and none is under way. One action at most.
fn save_next(ctx: &mut Ctx<'_, '_>) {
    if !ctx.m.signer.has_work() {
        return;
    }
    let mut next = *ctx.signers;
    let edit = ctx.m.signer.edit;
    let edit = edit.filter(|edit| edit.missing == [None; 2]);
    let (token, what) = if let Some(edit) = edit {
        let start = ctx.time.steady(ctx.now).0.max(next.floor);
        change(&mut next, edit.what, start);
        let token = PersistToken {
            owner: PersistOwner::Signer,
            number: ctx.number(),
        };
        (token, Saving::Edit)
    } else {
        let commands = (0..).map(SignerId).zip(&ctx.m.signer.commands);
        let oldest = commands
            .filter_map(|(id, waiting)| Some((id, waiting.as_ref()?)))
            .min_by_key(|(_, waiting)| waiting.token.number);
        let Some((id, waiting)) = oldest else {
            return;
        };
        if let Some(Some(row)) = next.rows.get_mut(usize::from(id.0)) {
            (row.last_number, row.last_signature) = (waiting.number, waiting.signature);
        }
        (waiting.token, Saving::Command(id))
    };
    let state = &mut ctx.m.signer;
    (state.next, state.saving) = (next, Some((token, what)));
    ctx.out.push(Action::Persist {
        token,
        key: RecordKey::Signers,
        class: PersistClass::Critical,
    });
}

/// `start` is for a new signer. It is the time, so that what the same key has sent before its row was
/// cleared stays refused: numbers follow the clock. If the clock of the signer is behind, it learns
/// this number from the answer to its first command.
fn change(list: &mut SignerList, what: Change, start: u32) {
    match what {
        Change::Add(key) => {
            let known = list.rows.iter_mut().flatten().find(|row| row.key == key);
            if let Some(row) = known {
                // Its number stays, so that its old commands stay refused.
                if row.removed {
                    (row.source, row.removed) = (SignerSource::Operator, false);
                }
                return;
            }
            if let Some(free) = list.rows.iter_mut().find(|row| row.is_none()) {
                *free = Some(SignerRow {
                    key,
                    source: SignerSource::Operator,
                    removed: false,
                    last_number: start,
                    last_signature: [0; 4],
                });
            }
        }
        Change::Remove(id) => {
            if let Some(Some(row)) = list.rows.get_mut(usize::from(id.0)) {
                row.removed = true;
            }
        }
        Change::Clear(id) => {
            if let Some(row) = list.rows.get_mut(usize::from(id.0)) {
                *row = None;
            }
        }
    }
}

/// The result of a save for [`PersistOwner::Signer`](crate::PersistOwner::Signer). A command that
/// waits for it is carried out only if the row still has the signer that sent it, and is not
/// removed.
///
/// A text command goes to [`command::on_line`](crate::command::on_line), and after that to
/// [`trial::on_confirm`](crate::trial::on_confirm), in this order. At most
/// [`MANY_ACTIONS`](crate::core::MANY_ACTIONS).
pub fn on_persisted(ctx: &mut Ctx<'_, '_>, token: PersistToken, result: Result<(), PersistError>) {
    // Nothing waits for the times of requests, which this module saves too.
    let Some((_, what)) = ctx.m.signer.saving.take_if(|(saving, _)| *saving == token) else {
        return;
    };
    if result.is_ok() {
        *ctx.signers = ctx.m.signer.next;
    }
    match what {
        Saving::Edit => end_edit(ctx, result.map_err(CommandError::Save)),
        Saving::Command(signer) => {
            let place = ctx.m.signer.commands.get_mut(usize::from(signer.0));
            // It is gone if its signer was removed in the meantime.
            let waiting = place.and_then(|place| place.take_if(|waiting| waiting.token == token));
            let Some(waiting) = waiting else {
                return;
            };
            if result.is_ok() {
                carry_out(ctx, signer, &waiting);
            } else {
                ctx.inbox.take(waiting.inbox);
                app::finish(ctx, waiting.reply.row, Status::Busy, &[], false);
            }
        }
    }
}

// ---- Commands for us ----

/// Commands for this port that wait to be saved.
pub(crate) fn waiting_for(ctx: &Ctx<'_, '_>, port: Port) -> usize {
    let commands = ctx.m.signer.commands.iter().flatten();
    commands.filter(|waiting| waiting.port == port).count()
}

/// A request with a signature, which is not checked yet. Its direction is right.
pub(crate) fn on_command(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, peer: &Peer, request: &Request<'_>) {
    let Some(signer) = find(ctx.signers, &peer.key) else {
        app::refuse(ctx, rx, peer, request.tag, Status::Refused);
        return;
    };
    let is_text = core::str::from_utf8(request.data).is_ok();
    let listener = app::takes_command(ctx, request.port);
    if listener == Err(Status::NoListener) || (request.port == Port::ADMIN && !is_text) {
        app::refuse(ctx, rx, peer, request.tag, Status::NoListener);
        return;
    }
    // A replay, which costs nothing here. The last command itself can also be an honest repeat,
    // after the answer to it is forgotten.
    let (number, last) = (request.number, last_number(ctx.signers, signer));
    let time = EpochSecs(request.tag);
    let old = match time.cmp(&app::last_request(ctx, peer)) {
        core::cmp::Ordering::Less => number <= Some(last),
        core::cmp::Ordering::Equal => number < Some(last),
        core::cmp::Ordering::Greater => false,
    };
    if old {
        return;
    }
    if jobs::verify(ctx, rx, Check::Command(signer)) == Err(Full) {
        app::refuse(ctx, rx, peer, request.tag, Status::Busy);
    }
}

/// What to check in a packet that [`jobs::verify`](crate::jobs::verify) has kept. `None` if that
/// is not wanted any more, and then nothing follows. The signer is the sender, so its key has to
/// be that of the row in [`Check::Command`](crate::jobs::Check::Command).
pub fn to_verify(ctx: &Ctx<'_, '_>, opened: &Opened<'_>) -> Option<ToVerify> {
    let peer = &opened.peer;
    let ours = ctx.cfg.ids().get(opened.rx.to?)?.public();
    match opened.check {
        Check::Command(signer) => {
            let row = row(ctx.signers, signer)?;
            if row.removed || row.key != peer.key {
                return None;
            }
            let (request, signature) = Request::parse(opened.data).ok()?;
            Some(ToVerify {
                by: row.key,
                bytes: request.signed_bytes(ours, &peer.key)?,
                signature: signature?,
            })
        }
        Check::Answer(contact) => {
            if peer.contact != Some(contact) {
                return None;
            }
            let (tag, stale) = stale_in(opened)?;
            let port = sent_command(ctx, send::waits_for(ctx, peer, tag)?)?;
            Some(ToVerify {
                by: peer.key,
                bytes: Stale::signed_bytes(&peer.key, ours, port, tag, stale.last)?,
                signature: stale.signature,
            })
        }
    }
}

/// The signature in this packet is good. Called right after [`to_verify`]. At most
/// [`MANY_ACTIONS`](crate::core::MANY_ACTIONS).
pub fn on_verified(ctx: &mut Ctx<'_, '_>, opened: &Opened<'_>) {
    let (rx, peer) = (&opened.rx, &opened.peer);
    let signer = match opened.check {
        Check::Command(signer) => signer,
        Check::Answer(_) => {
            if let Some((tag, stale)) = stale_in(opened)
                && let Some(slot) = send::waits_for(ctx, peer, tag)
            {
                let outcome = learn(ctx, &peer.key, stale.last);
                hook!(ctx, 1, send::end(slot, outcome));
            }
            return;
        }
    };
    let Ok((request, Some(signature))) = Request::parse(opened.data) else {
        return;
    };
    let Some(number) = request.number else {
        return;
    };
    let tag = request.tag;
    // Another attempt can have been checked before this one.
    if app::repeat_answer(ctx, rx, peer, tag) {
        return;
    }
    let [a, b, c, d, ..] = signature.0;
    let signature = [a, b, c, d];
    let last = last_number(ctx.signers, signer);
    if number <= last {
        let same = row(ctx.signers, signer)
            .is_some_and(|row| (row.last_number, row.last_signature) == (number, signature));
        if same {
            app::refuse(ctx, rx, peer, tag, Status::Repeat);
        } else {
            tell_stale(ctx, rx, peer, &request, last);
        }
        return;
    }
    if let Err(status) = app::takes_command(ctx, request.port) {
        app::refuse(ctx, rx, peer, tag, status);
        return;
    }
    let waits = ctx.m.signer.commands.get(usize::from(signer.0));
    let accepted = match waits {
        Some(None) => accept(ctx, rx, peer, signer, &request, number, signature),
        _ => None,
    };
    if accepted.is_none() {
        app::refuse(ctx, rx, peer, tag, Status::Busy);
    }
}

/// Keeps a new command until its number is saved. `None` without room, and then nothing is used
/// up.
fn accept(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    peer: &Peer,
    signer: SignerId,
    request: &Request<'_>,
    number: u32,
    signature: [u8; 4],
) -> Option<()> {
    let row = app::message(ctx, rx, peer, InboxKind::Port(request.port), request.data)?;
    if !app::has_inbox(ctx) {
        return None;
    }
    let reply = app::reserve(ctx, rx, peer, request)?;
    let token = PersistToken {
        owner: PersistOwner::Signer,
        number: ctx.number(),
    };
    let row = InboxRow {
        state: InboxState::Saving(token),
        sent_at: Some(EpochSecs(request.tag)),
        tag: request.tag,
        reply: Some(reply),
        ..row
    };
    let Some(inbox) = keep(ctx, row) else {
        app::forget(ctx, reply.row);
        return None;
    };
    let place = ctx.m.signer.commands.get_mut(usize::from(signer.0))?;
    *place = Some(Waiting {
        token,
        number,
        signature,
        port: request.port,
        inbox,
        reply,
        peer: *peer,
    });
    save_next(ctx);
    Some(())
}

/// The number of this command is saved, and is in the list in use.
fn carry_out(ctx: &mut Ctx<'_, '_>, signer: SignerId, command: &Waiting) {
    let (row, peer) = (command.reply.row, &command.peer);
    let time = ctx.inbox.get(command.inbox).and_then(|row| row.sent_at);
    if let Some(time) = time {
        app::use_time(ctx, peer, time);
    }
    if command.port == Port::ADMIN {
        on_line(ctx, signer, command, time);
        return;
    }
    // The application can have stopped while the number was being saved.
    if app::takes_command(ctx, command.port) == Err(Status::NoListener) {
        ctx.inbox.take(command.inbox);
        app::finish(ctx, row, Status::NoListener, &[], false);
        return;
    }
    let want_reply = app::pending(ctx, row).is_some_and(|row| row.want_reply);
    let Some(message) = ctx.inbox.get_mut(command.inbox) else {
        return;
    };
    message.state = InboxState::Delivered;
    message.trust = Trust::Signed;
    message.reply = want_reply.then_some(command.reply);
    ctx.out.push(Action::Deliver(command.inbox));
    app::use_room(ctx, command.port);
    if want_reply {
        app::on_delivered(ctx, row, ctx.now + REPLY_TIME);
    } else {
        app::finish(ctx, row, Status::Received, &[], false);
    }
}

// ---- Text commands ----

fn on_line(ctx: &mut Ctx<'_, '_>, signer: SignerId, command: &Waiting, sent_at: Option<EpochSecs>) {
    let Some(message) = ctx.inbox.take(command.inbox) else {
        return;
    };
    let line = core::str::from_utf8(message.data.as_slice()).unwrap_or_default();
    let origin = Origin::Signed {
        signer,
        identity: command.reply.identity,
    };
    let row = command.reply.row;
    let mut text = Reply::new("");
    let answered = hook!(
        ctx,
        HOOK_ACTIONS,
        command::on_line(origin, sent_at, line, &mut text)
    );
    let number = command.number;
    match answered {
        Answered::Now(_) => answer_line(ctx, row, origin, number, &text),
        Answered::Later(id) => {
            // The command itself gives up earlier, and says so.
            app::on_delivered(ctx, row, ctx.now + ERASE_TIME + REPLY_TIME);
            let mut asked = ctx.m.signer.asked.iter_mut();
            if let Some(free) = asked.find(|asked| asked.is_none()) {
                *free = Some(Asked {
                    id,
                    row,
                    origin,
                    number,
                });
            }
        }
    }
    let what = Confirm::Command {
        number: Some(number),
    };
    hook!(ctx, FEW_ACTIONS, trial::on_confirm(what, origin));
}

/// The late reply to a signed text command, see
/// [`Answered::Later`](crate::command::Answered::Later). Empty if there is none.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_command_done(ctx: &mut Ctx<'_, '_>, id: CommandId, reply: &Reply) {
    let mut asked = ctx.m.signer.asked.iter_mut();
    let found = asked.find_map(|asked| asked.take_if(|asked| asked.id == id));
    if let Some(asked) = found {
        answer_line(ctx, asked.row, asked.origin, asked.number, reply);
    }
}

fn answer_line(
    ctx: &mut Ctx<'_, '_>,
    row: Slot<PendingReply>,
    origin: Origin,
    number: u32,
    text: &Reply,
) {
    let data = text.as_str();
    let status = match data {
        "" => Status::Received,
        _ => Status::Reply,
    };
    let limit = app::pending(ctx, row).map_or(0, |row| row.limit);
    let whole = data.floor_char_boundary(limit.into());
    let more = text.is_cut() || whole < data.len();
    let data = data.as_bytes().get(..whole).unwrap_or_default();
    let sent = app::finish(ctx, row, status, data, more);
    let answers = &mut ctx.m.signer.answers;
    let gone = |answer: &Option<(TxSlot, Origin, u32)>| {
        answer.is_none_or(|(slot, ..)| ctx.tx.rows.get(slot).is_none())
    };
    if let (Some(slot), Some(place)) = (sent, answers.iter_mut().find(|answer| gone(answer))) {
        *place = Some((slot, origin, number));
    }
}

/// The time on the radio has ended for a packet of [`TxOwner::Reply`](crate::TxOwner::Reply), which
/// can be one of ours. The row is freed afterwards. At most
/// [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_tx_result(ctx: &mut Ctx<'_, '_>, slot: TxSlot, result: TxResult) {
    let mut answers = ctx.m.signer.answers.iter_mut();
    let found = answers.find_map(|answer| answer.take_if(|(sent, ..)| *sent == slot));
    if let (Some((_, origin, number)), TxResult::Done) = (found, result) {
        hook!(ctx, 0, trial::on_reply_sent(origin, number));
    }
}

// ---- Numbers that are too low ----

/// Tells a signer the last number, with our signature.
fn tell_stale(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    peer: &Peer,
    request: &Request<'_>,
    last: u32,
) -> Option<TxSlot> {
    let context = reply::context(ctx, rx, peer)?;
    let data = envelope::Reply {
        tag: request.tag,
        status: Status::Stale,
        more: false,
        data: &Stale::draft(last, request.port),
    };
    let data = data.encode().ok()?;
    let kind = PayloadType::Response;
    reply::send(ctx, &context, kind, data.as_slice(), app::REPLY_DELAY, true).ok()
}

/// A signer's request was answered with [`Status::Stale`]. Anybody could make us give up a command
/// with that, so it needs the signature of the other node. One check at a time, or false answers
/// could fill the queue.
pub(crate) fn on_stale(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    peer: &Peer,
    request: TxSlot,
    answer: &envelope::Reply<'_>,
) -> Answer {
    let (Some(stale), Some(_)) = (Stale::parse(answer.data), sent_command(ctx, request)) else {
        return Answer::Invalid;
    };
    if rx.from == RxOrigin::Internal {
        // From our own other identity. Nobody else could have put it there.
        return Answer::End(learn(ctx, &peer.key, stale.last));
    }
    let Some(contact) = peer.contact else {
        return Answer::Invalid;
    };
    let mut held = ctx.jobs.held.values().iter().flatten();
    if held.any(|row| row.wait == RxWait::Answer(contact)) {
        return Answer::Checking;
    }
    match jobs::verify(ctx, rx, Check::Answer(contact)) {
        Ok(()) => Answer::Checking,
        Err(Full) => Answer::Invalid,
    }
}

/// The tag of an answer that a number was too low, alone or with a path.
fn stale_in(opened: &Opened<'_>) -> Option<(u32, Stale)> {
    let packet = Packet::parse(opened.rx.frame).ok()?;
    let data = match packet.payload_type {
        PayloadType::Path => PathReturn::parse(opened.data).ok()?.response()?,
        _ => opened.data,
    };
    let reply = envelope::Reply::parse(data).filter(|reply| reply.status == Status::Stale)?;
    Some((reply.tag, Stale::parse(reply.data)?))
}

/// The port of a signed command of ours that waits for its answer.
fn sent_command(ctx: &Ctx<'_, '_>, slot: TxSlot) -> Option<Port> {
    let row = ctx.tx.rows.get(slot)?;
    let packet = Packet::parse(row.bytes.as_slice()).ok()?;
    if let TxState::Preparing { .. } = row.state {
        return None;
    }
    let sealed = Addressed::parse(packet.payload).ok()?.sealed;
    let mut plain = PlainBuf::new();
    let Decrypted::Plain(data) = open(jobs::secret(ctx, row.peer?)?, &sealed, &mut plain) else {
        return None;
    };
    let (request, _) = Request::parse(data).ok()?;
    request.number.map(|_| request.port)
}

/// The other node has accepted this number already, so the next one to it is higher.
fn learn(ctx: &mut Ctx<'_, '_>, node: &PublicKey, last: u32) -> Outcome {
    let state = &mut ctx.m.signer;
    let mut known = state.known.iter_mut().flatten();
    if let Some((_, number)) = known.find(|(key, _)| key == node) {
        *number = last.max(*number);
    } else {
        if let Some(oldest) = state.known.get_mut(state.next_known) {
            *oldest = Some((*node, last));
        }
        state.next_known = (state.next_known + 1) % State::KNOWN;
    }
    Outcome::Failed(FailReason::Stale { last })
}

/// The number of a new command of ours. It follows the time, which never goes back, also over a
/// restart. Only a node that has told us a higher one gets more, because otherwise that node could
/// use up the numbers for all others.
pub(crate) fn next_number(ctx: &mut Ctx<'_, '_>, to: &PublicKey, time: EpochSecs) -> u32 {
    let mut known = ctx.m.signer.known.iter_mut().flatten();
    match known.find(|(key, _)| key == to) {
        Some((_, last)) => {
            *last = last.saturating_add(1).max(time.0);
            *last
        }
        None => time.0,
    }
}

// ---- Signatures of our own ----

/// What to sign for a signed command, or for the answer that a number is too old. `None` if that is
/// not wanted any more. See [`Job::Sign`](crate::jobs::Job::Sign).
pub fn to_sign(ctx: &Ctx<'_, '_>, slot: TxSlot) -> Option<ToSign> {
    let row = ctx.tx.rows.get(slot)?;
    let peer = row.peer?;
    let by = reply::sender(ctx, peer)?;
    let (ours, theirs) = (ctx.cfg.ids().get(by)?.public(), jobs::key(ctx, peer)?);
    let packet = Packet::parse(row.bytes.as_slice()).ok()?;
    let bytes: Signed = match packet.payload_type {
        PayloadType::Req => {
            // The place of the signature is not there yet.
            let mut data = PlainBuf::from_slice(packet.payload).ok()?;
            data.extend(&[0; SIGNATURE]).ok()?;
            let (request, _) = Request::parse(data.as_slice()).ok()?;
            request.signed_bytes(theirs, ours)?
        }
        kind => {
            // The command was opened with this secret. Without it, our key has changed since.
            jobs::secret(ctx, peer)?;
            let data = match kind {
                PayloadType::Path => PathReturn::parse(packet.payload).ok()?.response()?,
                _ => packet.payload,
            };
            let tag = Response::parse(data).ok()?.tag;
            let stale = Stale::parse(envelope::Reply::parse(data)?.data)?;
            Stale::signed_bytes(ours, theirs, stale.drafted_port(), tag, stale.last)?
        }
    };
    Some(ToSign { by, bytes })
}

/// The signature for it. This puts it in its place and calls
/// [`reply::finish`](crate::reply::finish).
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_signed(ctx: &mut Ctx<'_, '_>, slot: TxSlot, signature: &Signature) {
    let mut random = [0];
    ctx.rng.fill_bytes(&mut random);
    let signed = put_signature(ctx, slot, signature, random).ok_or(FailReason::TooLarge);
    let Err(why) = signed.and_then(|()| reply::finish(ctx, slot)) else {
        return;
    };
    match ctx.tx.rows.get(slot).map(|row| row.owner) {
        Some(TxOwner::Send(_)) => hook!(ctx, 1, send::end(slot, Outcome::Failed(why))),
        _ => {
            ctx.tx.rows.take(slot);
        }
    }
}

/// An answer gets a random byte behind it, where nobody reads. Without that, the answer to another
/// attempt would be the same packet, and relays would drop it as a copy.
fn put_signature(
    ctx: &mut Ctx<'_, '_>,
    slot: TxSlot,
    signature: &Signature,
    random: [u8; 1],
) -> Option<()> {
    let row = ctx.tx.rows.get_mut(slot)?;
    let packet = Packet::parse(row.bytes.as_slice()).ok()?;
    let (before, after): (_, &[u8]) = match packet.payload_type {
        PayloadType::Req => (packet.payload, &[]),
        _ => {
            let before = packet.payload.len().checked_sub(SIGNATURE)?;
            (packet.payload.get(..before)?, &random)
        }
    };
    let mut payload = PlainBuf::from_slice(before).ok()?;
    payload.extend(&signature.0).ok()?;
    payload.extend(after).ok()?;
    let payload = payload.as_slice();
    row.bytes = sched::write(&Packet { payload, ..packet })?;
    Some(())
}

/// The signature in this packet is wrong, so nothing in it may be used. Called right after
/// [`to_verify`]. At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_bad_signature(ctx: &mut Ctx<'_, '_>, _opened: &Opened<'_>) {
    let dropped = &mut ctx.health.counters.dropped;
    if let Some(count) = dropped.get_mut(DropReason::BadSignature as usize) {
        *count = count.saturating_add(1);
    }
}

#[cfg(test)]
mod tests;
