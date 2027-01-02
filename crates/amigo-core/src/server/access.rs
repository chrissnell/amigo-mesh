//! The rights of clients, their paths, and when their rows are saved.

use amigo_proto::{PathReturn, PublicKey};
use amigo_radio::{Duration, Instant};

use crate::command;
use crate::command::{CommandError, CommandId};
use crate::core::{Ctx, FEW_ACTIONS, HOOK_ACTIONS, hook};
use crate::crypto::KeyError;
use crate::event::{Action, Area, Note, PersistClass, PersistError, RecordKey};
use crate::jobs::{self, Job, NoSecret};
use crate::tables::{Full, Lookup, Placed};
use crate::types::{
    ClientEntry, ClientId, ClientRole, ClientRow, IdentitySlot, OldPath, PeerId, Permissions,
    PersistOwner,
};

/// From a change to its save, so that several need only one
/// (`LAZY_CONTACTS_WRITE_DELAY`, `simple_repeater/MyMesh.cpp:75`).
const SAVE_DELAY: Duration = Duration::from_secs(5);
/// Before another try, if storage has failed.
const RETRY: Duration = Duration::from_secs(600);

// ---- Saves ----

/// Rows that are to be saved, and saves that have no result yet.
#[derive(Debug)]
pub(super) struct Saves {
    /// One bit for each row.
    rows: [u32; 8],
    /// Only of requests. Those of commands are saved at once.
    times: bool,
    due: Option<Instant>,
    /// The numbers of the saves that run, and what each is for.
    running: [Option<(u32, ClientRow)>; HOOK_ACTIONS],
    /// The newest save of the times.
    running_times: Option<u32>,
}

impl Saves {
    pub const fn new() -> Self {
        Self {
            rows: [0; 8],
            times: false,
            due: None,
            running: [None; HOOK_ACTIONS],
            running_times: None,
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        // Then the next result is waited for.
        let free = self.running.iter().any(Option::is_none);
        self.due.filter(|_| free)
    }

    fn mark(&mut self, row: ClientRow, due: Instant) {
        if let Some(bits) = self.rows.get_mut(usize::from(row.0 / 32)) {
            *bits |= 1 << (row.0 % 32);
        }
        self.due.get_or_insert(due);
    }

    fn take_row(&mut self) -> Option<ClientRow> {
        let (index, bits) = (0_u8..).zip(&mut self.rows).find(|(_, bits)| **bits != 0)?;
        let bit = bits.trailing_zeros();
        *bits &= !(1 << bit);
        u8::try_from(bit)
            .ok()
            .map(|bit| ClientRow(index * 32 + bit))
    }
}

/// Saves a row after some seconds.
pub(super) fn save_later(ctx: &mut Ctx<'_, '_>, client: ClientId) {
    let due = ctx.now + SAVE_DELAY;
    ctx.m.server.saves.mark(ClientRow(client.index()), due);
}

/// Saves the time of a request after some seconds, for a client whose row is saved too.
pub(super) fn save_times_later(ctx: &mut Ctx<'_, '_>, client: ClientId) {
    if ctx.clients.get(client).is_some_and(is_saved) {
        let saves = &mut ctx.m.server.saves;
        saves.times = true;
        saves.due.get_or_insert(ctx.now + SAVE_DELAY);
    }
}

/// Saves the time of a command at once, before the command can restart the node. One action.
pub(super) fn save_times(ctx: &mut Ctx<'_, '_>) {
    persist_times(ctx, PersistClass::Prompt);
}

fn persist_times(ctx: &mut Ctx<'_, '_>, class: PersistClass) {
    let token = ctx.persist(PersistOwner::Server, RecordKey::Replay, class);
    let saves = &mut ctx.m.server.saves;
    saves.times = false;
    saves.running_times = Some(token.number);
}

/// Asks for the saves that are due. At most [`HOOK_ACTIONS`].
pub(super) fn save_due(ctx: &mut Ctx<'_, '_>) {
    let due = ctx.m.server.saves.next_deadline();
    if due.is_none_or(|due| due > ctx.now) {
        return;
    }
    for place in 0..HOOK_ACTIONS {
        let saves = &mut ctx.m.server.saves;
        if saves.running.get(place).is_none_or(Option::is_some) {
            continue;
        }
        let Some(row) = saves.take_row() else {
            // After the rows, because the times belong to clients that are there.
            if saves.times {
                persist_times(ctx, PersistClass::Lazy);
            }
            ctx.m.server.saves.due = None;
            return;
        };
        let (key, class) = (RecordKey::Client(row), PersistClass::Prompt);
        let token = ctx.persist(PersistOwner::Server, key, class);
        if let Some(place) = ctx.m.server.saves.running.get_mut(place) {
            *place = Some((token.number, row));
        }
    }
}

/// The result of a save. At most [`HOOK_ACTIONS`].
pub(super) fn on_persisted(ctx: &mut Ctx<'_, '_>, number: u32, result: Result<(), PersistError>) {
    if let Some(Change {
        stage: Stage::Saving(saving),
        ..
    }) = ctx.m.server.change
        && saving == number
    {
        end_change(ctx, result.map_err(CommandError::Save));
        return;
    }
    let retry = ctx.now + RETRY;
    let saves = &mut ctx.m.server.saves;
    let mut running = saves.running.iter_mut();
    let is_it = |save: &mut (u32, ClientRow)| save.0 == number;
    let row = running
        .find_map(|save| save.take_if(is_it))
        .map(|(_, row)| row);
    let times = saves.running_times.take_if(|times| *times == number);
    if result.is_ok() {
        return;
    }
    let failed = match (row, times) {
        (Some(row), _) => {
            saves.mark(row, retry);
            RecordKey::Client(row)
        }
        (None, Some(_)) => {
            saves.times = true;
            saves.due.get_or_insert(retry);
            RecordKey::Replay
        }
        (None, None) => return,
    };
    ctx.out.push(Action::Note(Note::SaveFailed(failed)));
}

/// A row with a shared password is never saved (`ClientACL.cpp:64`).
pub(super) fn is_saved(client: &ClientEntry) -> bool {
    client.pinned || client.permissions.0 != 0 && !client.shared_login
}

// ---- Rights given by a command ----

/// A change of rights that is being carried out.
#[derive(Clone, Copy, Debug)]
pub(super) struct Change {
    id: CommandId,
    client: ClientId,
    stage: Stage,
    undo: Undo,
}

#[derive(Clone, Copy, Debug)]
enum Stage {
    /// The secret is being calculated.
    Secret,
    /// The save with this number runs.
    Saving(u32),
}

/// What to do if it fails.
#[derive(Clone, Copy, Debug)]
enum Undo {
    /// Rights that were taken stay taken.
    Nothing,
    /// The client was not there.
    Remove,
    Restore {
        permissions: Permissions,
        shared_login: bool,
    },
}

/// `ClientACL.cpp:129-153`
pub(super) fn set_permissions(
    ctx: &mut Ctx<'_, '_>,
    id: CommandId,
    identity: IdentitySlot,
    key: &[u8],
    permissions: Permissions,
) -> Result<(), CommandError> {
    if ctx.m.server.change.is_some() {
        return Err(CommandError::Busy);
    }
    if ctx.cfg.ids().get(identity).is_none() {
        return Err(CommandError::NotAllowed);
    }
    let (client, undo) = if permissions.role() == ClientRole::Guest {
        let client = match ctx.clients.by_prefix(identity, key) {
            Lookup::Unique(client) => client,
            Lookup::Unknown => return Err(CommandError::NotFound),
            Lookup::Ambiguous => return Err(CommandError::Ambiguous),
        };
        ctx.clients.revoke(client);
        (client, Undo::Nothing)
    } else {
        let key = <[u8; 32]>::try_from(key).map_err(|_| CommandError::Key(KeyError::BadKey))?;
        grant(ctx, identity, &PublicKey(key), permissions)?
    };
    let change = Change {
        id,
        client,
        stage: Stage::Secret,
        undo,
    };
    let knows_secret = jobs::secret(ctx, PeerId::Client(client)).is_some();
    if knows_secret || matches!(undo, Undo::Nothing) {
        save_change(ctx, change);
    } else if let Err(Full) = jobs::request(ctx, Job::Secret(PeerId::Client(client))) {
        take_back(ctx, &change);
        return Err(CommandError::Busy);
    } else {
        ctx.m.server.change = Some(change);
    }
    Ok(())
}

fn grant(
    ctx: &mut Ctx<'_, '_>,
    identity: IdentitySlot,
    key: &PublicKey,
    permissions: Permissions,
) -> Result<(ClientId, Undo), CommandError> {
    let known = ctx.clients.find(identity, key);
    let known = known.and_then(|id| ctx.clients.get(id));
    let undo = known.map_or(Undo::Remove, |client| Undo::Restore {
        permissions: client.permissions,
        shared_login: client.shared_login,
    });
    let placed = ctx.clients.grant(identity, key, permissions);
    let placed = placed.map_err(|Full| CommandError::Full)?;
    // Otherwise it would be the first to go when the table is full.
    let now = ctx.time.calendar(ctx.now);
    if let Some(client) = ctx.clients.get_mut(placed.slot())
        && !matches!(placed, Placed::Known(_))
    {
        client.last_active = now;
    }
    Ok((placed.slot(), undo))
}

/// One action.
fn save_change(ctx: &mut Ctx<'_, '_>, change: Change) {
    let key = RecordKey::Client(ClientRow(change.client.index()));
    // A removed admin must not come back after a restart.
    let token = ctx.persist(PersistOwner::Server, key, PersistClass::Critical);
    ctx.m.server.change = Some(Change {
        stage: Stage::Saving(token.number),
        ..change
    });
}

fn take_back(ctx: &mut Ctx<'_, '_>, change: &Change) {
    match change.undo {
        Undo::Nothing => {}
        Undo::Remove => ctx.clients.revoke(change.client),
        Undo::Restore {
            permissions,
            shared_login,
        } => {
            if let Some(client) = ctx.clients.get_mut(change.client) {
                (client.permissions, client.shared_login) = (permissions, shared_login);
            }
        }
    }
    // Storage may have the new row, or still that of a client who made room.
    save_later(ctx, change.client);
}

/// At most [`FEW_ACTIONS`].
pub(super) fn on_secret(ctx: &mut Ctx<'_, '_>, client: ClientId, result: Result<(), NoSecret>) {
    let waits =
        |change: &mut Change| change.client == client && matches!(change.stage, Stage::Secret);
    let Some(change) = ctx.m.server.change.take_if(waits) else {
        return;
    };
    let error = match result {
        Ok(()) => return save_change(ctx, change),
        Err(NoSecret::BadKey) => CommandError::Key(KeyError::BadKey),
        Err(NoSecret::Gone) => CommandError::NotFound,
    };
    take_back(ctx, &change);
    hook!(ctx, FEW_ACTIONS, command::on_done(change.id, Err(error)));
}

/// At most [`HOOK_ACTIONS`].
fn end_change(ctx: &mut Ctx<'_, '_>, result: Result<(), CommandError>) {
    let Some(change) = ctx.m.server.change.take() else {
        return;
    };
    if result.is_err() {
        take_back(ctx, &change);
        let row = ClientRow(change.client.index());
        let failed = Note::SaveFailed(RecordKey::Client(row));
        ctx.out.push(Action::Note(failed));
    }
    ctx.changed(Area::Clients);
    hook!(ctx, FEW_ACTIONS, command::on_done(change.id, result));
}

// ---- Paths ----

/// Takes the new path. The old one is kept until something shows that the new one works, because
/// nobody checks whether this is an old packet that somebody sends again
/// (`simple_repeater/MyMesh.cpp:901-919`).
pub(super) fn on_path(ctx: &mut Ctx<'_, '_>, id: ClientId, path: &PathReturn<'_>) {
    let now = ctx.time.calendar(ctx.now);
    let Some(client) = ctx.clients.get_mut(id) else {
        return;
    };
    client.last_active = now;
    let old = client.path.replace(path.path.into());
    if old == client.path {
        return;
    }
    if let Some(path) = old {
        keep_old_path(ctx, OldPath { client: id, path });
    }
    if ctx.clients.get(id).is_some_and(is_saved) {
        save_later(ctx, id);
    }
}

/// An older one of the same client stays, because only that one is known to work.
fn keep_old_path(ctx: &mut Ctx<'_, '_>, old: OldPath) {
    let clients = &*ctx.clients;
    let places = &mut *ctx.old_paths;
    for place in places.iter_mut() {
        place.take_if(|kept| clients.get(kept.client).is_none());
    }
    if places
        .iter()
        .flatten()
        .any(|kept| kept.client == old.client)
    {
        return;
    }
    // They stay in the order of their age. If none is empty, the oldest goes.
    if let Some(empty) = places.iter().position(Option::is_none)
        && let Some(older) = places.get_mut(..=empty)
    {
        older.rotate_right(1);
    }
    places.rotate_left(1);
    if let Some(last) = places.last_mut() {
        *last = Some(old);
    }
}

fn take_old_path(ctx: &mut Ctx<'_, '_>, client: ClientId) -> Option<OldPath> {
    let mut places = ctx.old_paths.iter_mut();
    places.find_map(|place| place.take_if(|old| old.client == client))
}

/// The client has found a way to us, or has to find a new one.
pub(super) fn forget_old_path(ctx: &mut Ctx<'_, '_>, client: ClientId) {
    take_old_path(ctx, client);
}

/// The client did not get our reply by its new path, so the old one is used again.
pub(super) fn restore_old_path(ctx: &mut Ctx<'_, '_>, id: ClientId) {
    if let Some(old) = take_old_path(ctx, id)
        && let Some(client) = ctx.clients.get_mut(id)
    {
        client.path = Some(old.path);
    }
}
