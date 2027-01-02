//! Loads everything when the node starts, and saves what changes.
//!
//! Two sides share a [`Saver`]. The loop that owns the core never waits for the flash. The task
//! that writes, [`Saver::run`], never sees the core:
//!
//! 1. The loop passes each request on with [`Saver::request`].
//! 2. When the turn of a record comes, the loop gets [`Notice::Wanted`], and answers at once with
//!    [`Saver::supply`]. So changes that follow each other closely are written once.
//! 3. When it is written, the loop gets [`Notice::Persisted`] for each request.
//!
//! Before a planned restart or sleep, call [`Saver::flush`] and go on as usual until
//! [`Saver::flushed`] says that it is done.
//!
//! Private keys and passwords are in the two buffers here only while they are loaded or saved.

use core::cell::RefCell;

use amigo_core::event::{ContactMeta, PersistClass, PersistError, RecordKey, RecordRef};
use amigo_core::{ContactRow, IdentitySlot, MetaDigest, PersistToken};
use amigo_proto::PublicKey;
use amigo_radio::Instant;
use embassy_futures::select::select;
use embassy_futures::yield_now;
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embedded_storage_async::nor_flash::MultiwriteNorFlash;
use heapless::{Deque, Vec};
use zeroize::Zeroize;

use super::boot::rev_in;
pub use super::boot::{ChaCha20Rng, Conditions, Report, Restore, SeedableRng, Started};
use super::decide::Read;
use super::flash::FlashError;
use super::gate::Refused;
use super::names::{MANY_NAMES, NameQueue};
use super::queue::{Flushed, Outcome, SaveQueue, StorageFault, TRY_PAUSE};
use super::record::*;
pub use super::reset::{ResetError, ResetForm};
use super::store::Loaded;
pub use super::stores::Partitions;
use super::stores::{Area, BUFFER_SIZE, CORE_RECORDS, Stores, Wiped};
use crate::radio_task::Time;

/// Requests without an answer, with those whose answer the loop has not taken yet.
pub const MAX_OPEN: usize = 16;
/// Records that wait to be written.
const MAX_WAITING: usize = 48;
/// An answer for each open request, one of each other notice, and the stamps of two identities.
const MAX_NOTICES: usize = MAX_OPEN + 4;

/// Something for the loop that owns the core. Handle each before asking for the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// Tell the core.
    Persisted {
        token: PersistToken,
        result: Result<(), PersistError>,
    },
    /// Call [`Saver::supply`] with this record as it is now.
    Wanted(Key),
    /// The factory reset has ended. Restart the node, also after an error, unless it is
    /// [`ResetError::Unreadable`].
    Reset(Result<(), ResetError>),
}

/// The contents of a record.
#[derive(Clone, Copy)]
pub enum Value<'a> {
    Core(RecordRef<'a>),
    Boot(&'a BootRecord),
    Crash(&'a CrashRecord<'a>),
    Event(&'a EventRecord),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Item {
    Record(Key),
    /// Copy what is in the core areas to the last known good settings.
    LastKnownGood(RecordKey),
}

enum Pending {
    Notice(Notice),
    /// The core uses this identity from now on, so secrets of clients belong to it.
    Stamp(IdentitySlot, u32),
}

struct State {
    queue: SaveQueue<Item, PersistToken, MAX_WAITING, MAX_OPEN>,
    names: NameQueue,
    pending: Deque<Pending, MAX_NOTICES>,
    /// Answers in `pending`.
    answers: usize,
    /// Asked for with this revision, and not supplied yet.
    wanted: Option<(Key, u32)>,
    identity_revs: [u32; 2],
    reset: Option<ResetForm>,
    /// Nothing in the core areas may be written until the next start.
    blocked: bool,
    /// A factory reset has erased everything, or has begun to and failed.
    was_reset: bool,
    given_up: u32,
}

/// What [`Saver::supply`] has left, and its length. `None` if it did not fit.
type Supplied = Option<usize>;

/// Everything that is kept in flash, except what the application keeps itself. `CONTACT_KEYS` must
/// be twice `CONTACTS`.
pub struct Saver<M: RawMutex, F, const CONTACTS: usize, const CONTACT_KEYS: usize> {
    state: BlockingMutex<M, RefCell<State>>,
    stores: Mutex<M, Stores<F, CONTACTS, CONTACT_KEYS>>,
    value: Mutex<M, [u8; BUFFER_SIZE]>,
    supplied: Signal<M, Supplied>,
    for_loop: Signal<M, ()>,
    for_task: Signal<M, ()>,
}

/// Erases the value buffer at the end, when nobody has it any more.
struct WipeLater<'a, M: RawMutex>(&'a Mutex<M, [u8; BUFFER_SIZE]>);

impl<M: RawMutex> Drop for WipeLater<'_, M> {
    fn drop(&mut self) {
        if let Ok(mut value) = self.0.try_lock() {
            value.zeroize();
        }
    }
}

impl State {
    fn notify(&mut self, notice: Notice) {
        // There is room for all that can be there at once.
        let _ = self.pending.push_back(Pending::Notice(notice));
    }

    /// Takes back a question that nobody waits for any more.
    fn forget_wanted(&mut self) {
        self.wanted = None;
        for _ in 0..self.pending.len() {
            if let Some(pending) = self.pending.pop_front()
                && !matches!(pending, Pending::Notice(Notice::Wanted(_)))
            {
                let _ = self.pending.push_back(pending);
            }
        }
    }

    fn finish(&mut self, now: Instant, outcome: Outcome) {
        let answer = self.queue.finish(now, outcome);
        for token in answer.tokens {
            let result = answer.result;
            self.answers += 1;
            self.notify(Notice::Persisted { token, result });
        }
    }
}

impl<M, F, E, const CONTACTS: usize, const CONTACT_KEYS: usize> Saver<M, F, CONTACTS, CONTACT_KEYS>
where
    M: RawMutex,
    F: MultiwriteNorFlash<Error = FlashError<E>>,
{
    pub fn new(partitions: Partitions<F>) -> Self {
        Self {
            state: BlockingMutex::new(RefCell::new(State {
                queue: SaveQueue::new(),
                names: NameQueue::new(),
                pending: Deque::new(),
                answers: 0,
                wanted: None,
                identity_revs: [0; 2],
                reset: None,
                blocked: true,
                was_reset: false,
                given_up: 0,
            })),
            stores: Mutex::new(Stores::new(partitions)),
            value: Mutex::new([0; BUFFER_SIZE]),
            supplied: Signal::new(),
            for_loop: Signal::new(),
            for_task: Signal::new(),
        }
    }

    /// Loads and repairs everything. To be called once, before anything else here.
    ///
    /// `rng` is `None` if there is no noise for random numbers. Then no identity is created.
    /// `restore` puts each record in the tables of the core. `pause` waits between two tries to
    /// use the flash, for [`RETRY_PAUSE`](super::probe::RETRY_PAUSE).
    ///
    /// What cannot be loaded or saved is in the [`Report`], and the node starts all the same. If
    /// [`BootState::keys`](amigo_core::BootState::keys) has nothing for an identity that it needs,
    /// it must not transmit as that one.
    ///
    /// Older firmware keeps records of newer firmware that it does not know, but only until it
    /// erases the page that they are in.
    pub async fn start(
        &self,
        conditions: Conditions<'_>,
        rng: Option<&mut ChaCha20Rng>,
        restore: &mut Restore<'_>,
        now: Instant,
        mut pause: impl AsyncFnMut(),
    ) -> Started {
        let mut stores = self.stores.lock().await;
        let mut value = self.value.lock().await;
        let mut dirty: Vec<RecordKey, CORE_RECORDS> = Vec::new();
        let (started, identity_revs) = stores
            .start(
                conditions,
                rng,
                restore,
                &mut Wiped(&mut *value),
                &mut dirty,
                &mut pause,
            )
            .await;
        self.with(|state| {
            state.identity_revs = identity_revs;
            state.blocked = stores.closed || !stores.writable.core;
            state.given_up = stores.given_up;
            for key in dirty {
                let item = Item::Record(Key::Core(key));
                let _ = state
                    .queue
                    .request_silently(now, item, PersistClass::Prompt);
            }
        });
        started
    }

    // ---- For the loop that owns the core ----

    /// Passes on that the core wants a record saved. `meta` is the value of a
    /// [`RecordKey::ContactMeta`], which the core does not keep, and is copied here.
    ///
    /// After an error, tell the core at once. There will be no [`Notice::Persisted`] then.
    pub fn request(
        &self,
        now: Instant,
        token: PersistToken,
        key: RecordKey,
        class: PersistClass,
        meta: Option<&ContactMeta<'_>>,
    ) -> Result<(), PersistError> {
        let result = self.with(|state| {
            let name = match (key, meta) {
                (RecordKey::ContactMeta(row), Some(meta)) => Some((row, meta)),
                // Too late to copy it. The next advert brings it again.
                (RecordKey::ContactMeta(_), None) => return Err(PersistError::Full),
                _ => None,
            };
            let is_name =
                |item: &Item| matches!(item, Item::Record(Key::Core(RecordKey::ContactMeta(_))));
            if state.answers + state.queue.open() >= MAX_OPEN {
                state.queue.start_soon(now, |_| true);
                return Err(PersistError::Full);
            }
            if let Some((row, meta)) = name
                && !state.names.has_room(row, meta)
            {
                state.queue.start_soon(now, is_name);
                return Err(PersistError::Full);
            }
            let item = Item::Record(Key::Core(key));
            state.queue.request(now, item, class, token)?;
            if let Some((row, meta)) = name {
                // There is room, as seen above.
                let _ = state.names.add(row, meta);
                if state.names.len() >= MANY_NAMES {
                    state.queue.start_soon(now, is_name);
                }
            }
            Ok(())
        });
        self.for_task.signal(());
        result
    }

    /// The same for a record that the core does not know: starts, crashes and events.
    pub fn request_own(
        &self,
        now: Instant,
        key: Key,
        class: PersistClass,
    ) -> Result<(), PersistError> {
        self.request_silently(now, Item::Record(key), class)
    }

    /// Copies the saved settings, regions or channels to the last known good ones. Only when the
    /// node has worked with them for a while. Passwords go there by themselves.
    pub fn request_last_known_good(
        &self,
        now: Instant,
        key: RecordKey,
    ) -> Result<(), PersistError> {
        let has_copy = Key::Core(key)
            .kind()
            .is_some_and(|kind| kind.has_last_known_good());
        if !has_copy {
            return Err(PersistError::Refused);
        }
        self.request_silently(now, Item::LastKnownGood(key), PersistClass::Prompt)
    }

    fn request_silently(
        &self,
        now: Instant,
        item: Item,
        class: PersistClass,
    ) -> Result<(), PersistError> {
        let result = self.with(|state| state.queue.request_silently(now, item, class));
        self.for_task.signal(());
        result
    }

    /// Erases everything. [`Notice::Reset`] says when it is done. From then on nothing is saved,
    /// and the node must be restarted.
    pub fn request_reset(&self, form: ResetForm) {
        self.with(|state| state.reset = Some(form));
        self.for_task.signal(());
    }

    /// The next notice. The one before must have been handled. May be dropped at any time.
    pub async fn next_notice(&self) -> Notice {
        loop {
            if let Some(notice) = self.try_notice() {
                return notice;
            }
            self.for_loop.wait().await;
        }
    }

    /// Like [`Saver::next_notice`], without waiting.
    pub fn try_notice(&self) -> Option<Notice> {
        self.with(|state| {
            loop {
                match state.pending.pop_front()? {
                    Pending::Notice(notice) => {
                        if matches!(notice, Notice::Persisted { .. }) {
                            state.answers = state.answers.saturating_sub(1);
                        }
                        return Some(notice);
                    }
                    // Whatever came before it has been handled.
                    Pending::Stamp(slot, rev) => {
                        if let Some(stamp) = state.identity_revs.get_mut(slot as usize) {
                            *stamp = rev;
                        }
                    }
                }
            }
        })
    }

    /// The answer to [`Notice::Wanted`]. It is ignored if the record is not wanted any more.
    pub fn supply(&self, key: Key, value: Value<'_>) {
        // What a supplied record depends on.
        let asked = self.with(|state| {
            let (_, rev) = state.wanted.take_if(|(wanted, _)| *wanted == key)?;
            let identity_rev = match &value {
                Value::Core(RecordRef::Client(Some(client))) => {
                    state.identity_revs.get(client.identity as usize).copied()
                }
                _ => None,
            };
            let name_waits = match (key, &value) {
                (
                    Key::Core(RecordKey::Contact(row)),
                    Value::Core(RecordRef::Contact(Some(contact))),
                ) => state
                    .names
                    .get(row)
                    .is_some_and(|name| name.as_meta().key == contact.key),
                _ => false,
            };
            Some((rev, identity_rev.unwrap_or(0), name_waits))
        });
        let Some((rev, identity_rev, name_waits)) = asked else {
            return;
        };
        // The task has left the buffer while it waits for this.
        let length = self.value.try_lock().ok().and_then(|mut buffer| {
            let bytes = encode(key, value, identity_rev, name_waits, rev, &mut *buffer);
            bytes.ok().map(<[u8]>::len)
        });
        self.supplied.signal(length);
    }

    /// Writes everything that waits at once.
    pub fn flush(&self, now: Instant) {
        self.with(|state| state.queue.flush(now));
        self.for_task.signal(());
    }

    /// How far [`Saver::flush`] is. All answers must have been taken too, because the core may
    /// ask for more when it gets them.
    pub fn flushed(&self) -> Flushed {
        self.with(|state| {
            if state.pending.is_empty() {
                state.queue.flushed()
            } else {
                Flushed::NotYet
            }
        })
    }

    /// What is wrong with the flash now.
    pub fn fault(&self) -> Option<StorageFault> {
        self.with(|state| {
            if state.blocked {
                Some(StorageFault::NoSaves)
            } else {
                state.queue.fault()
            }
        })
    }

    /// Whether others may change the flash now. Saves and a factory reset go first. An error after
    /// a factory reset, when nothing may be written until the node starts again.
    pub(crate) fn leaves_flash(&self, now: Instant) -> Result<bool, Refused> {
        self.with(|state| {
            if state.was_reset {
                return Err(Refused);
            }
            let is_due = state.queue.next_due().is_some_and(|due| due <= now);
            Ok(state.reset.is_none() && !state.queue.is_writing() && !is_due)
        })
    }

    /// How many records were lost while the node runs, because the page with them could not be read
    /// when it was needed for new ones.
    pub fn given_up(&self) -> u32 {
        self.with(|state| state.given_up)
    }

    /// The name and position of a contact, if they are known. Not for the loop that owns the
    /// core, because it waits for the flash.
    pub async fn name<R>(
        &self,
        row: ContactRow,
        key: &PublicKey,
        see: impl FnOnce(&ContactMeta<'_>) -> R,
    ) -> Option<R> {
        let waiting = self.with(|state| {
            let name = state.names.get(row);
            name.filter(|name| name.as_meta().key == *key).cloned()
        });
        let mut stores = self.stores.lock().await;
        if let Some(mut name) = waiting {
            if name.position.is_none() {
                name.position = saved_position(&mut stores, row, key).await;
            }
            return Some(see(&name.as_meta()));
        }
        let record = Key::Core(RecordKey::ContactMeta(row));
        let loaded = stores.look_at_contact(record, |bytes| match read_contact_meta(bytes) {
            Read::Found { value, .. } => value.of(key).map(|meta| see(&meta)),
            _ => None,
        });
        loaded.await.ok().flatten()
    }

    // ---- The task that writes ----

    /// Writes whatever is due, for ever. May be dropped: a record that was being written is then
    /// written again later.
    pub async fn run(&self, time: &impl Time) -> ! {
        loop {
            if self.step(time).await {
                // Others want to use the flash too.
                yield_now().await;
                continue;
            }
            let woken = self.for_task.wait();
            match self.next_due() {
                Some(due) => {
                    select(time.wait_until(due), woken).await;
                }
                None => woken.await,
            }
        }
    }

    /// When [`Saver::step`] will have something to do.
    pub fn next_due(&self) -> Option<Instant> {
        self.with(|state| state.queue.next_due())
    }

    /// Writes one record, or does a factory reset. False if nothing is due.
    pub async fn step(&self, time: &impl Time) -> bool {
        let now = time.now();
        let (item, reset) = self.with(|state| {
            if state.queue.is_writing() {
                // The last call was dropped.
                state.forget_wanted();
                state.finish(now, Outcome::Failed);
            }
            match state.reset {
                Some(form) => (None, Some(form)),
                None => (state.queue.start(now), None),
            }
        });
        if let Some(form) = reset {
            let result = self.reset(form, time).await;
            self.with(|state| {
                state.reset = None;
                state.notify(Notice::Reset(result));
            });
            self.for_loop.signal(());
            return true;
        }
        let Some(item) = item else { return false };

        let (outcome, stamp) = self.save(item, time).await;
        self.with(|state| {
            state.finish(time.now(), outcome);
            if let Some((slot, rev)) = stamp {
                let _ = state.pending.push_back(Pending::Stamp(slot, rev));
            }
        });
        self.for_loop.signal(());
        true
    }

    async fn reset(&self, form: ResetForm, time: &impl Time) -> Result<(), ResetError> {
        let mut stores = self.stores.lock().await;
        let mut value = self.value.lock().await;
        let mut pause = async || time.wait_until(time.now() + TRY_PAUSE).await;
        let result = stores
            .factory_reset(form, &mut Wiped(&mut *value), &mut pause)
            .await;
        self.with(|state| {
            state.blocked |= stores.closed;
            state.was_reset |= stores.closed;
        });
        result
    }

    async fn save(&self, item: Item, time: &impl Time) -> (Outcome, Option<(IdentitySlot, u32)>) {
        match item {
            Item::Record(Key::Core(RecordKey::ContactMeta(row))) => {
                (self.save_name(row).await, None)
            }
            Item::Record(key) => {
                let (outcome, rev) = self.save_record(key).await;
                let stamp = match key {
                    Key::Core(RecordKey::Identity(slot))
                        if matches!(outcome, Outcome::Saved | Outcome::OneCopy) =>
                    {
                        Some((slot, rev))
                    }
                    _ => None,
                };
                (outcome, stamp)
            }
            Item::LastKnownGood(key) => (self.save_last_known_good(key, time).await, None),
        }
    }

    async fn save_record(&self, key: Key) -> (Outcome, u32) {
        let rev = {
            let mut stores = self.stores.lock().await;
            if !stores.may_write(key) {
                return (Outcome::Refused, 0);
            }
            // Also if the last try failed: nobody knows what is in flash then.
            stores.next_rev(key)
        };
        self.supplied.reset();
        // Also if this is dropped after the value has come.
        let _wipe = WipeLater(&self.value);
        self.with(|state| {
            state.wanted = Some((key, rev));
            state.notify(Notice::Wanted(key));
        });
        self.for_loop.signal(());
        // Meanwhile the stores are free for others.
        let length = self.supplied.wait().await;

        let value = self.value.lock().await;
        let Some(bytes) = length.and_then(|length| value.get(..length)) else {
            return (Outcome::NoRoom, rev);
        };
        let mut stores = self.stores.lock().await;
        let outcome = stores.write(key, bytes).await;
        self.note(&stores);
        (outcome, rev)
    }

    async fn save_name(&self, row: ContactRow) -> Outcome {
        let Some(mut name) = self.with(|state| state.names.get(row).cloned()) else {
            return Outcome::Saved;
        };
        let key = Key::Core(RecordKey::ContactMeta(row));
        let mut stores = self.stores.lock().await;
        if !stores.may_write(key) {
            return Outcome::Refused;
        }
        if name.position.is_none() {
            let owner = name.as_meta().key;
            name.position = saved_position(&mut stores, row, &owner).await;
        }
        let rev = stores.next_rev(key);
        let mut bytes = [0; 256];
        let outcome = match encode_contact_meta(&name.as_meta(), rev, &mut bytes) {
            Ok(bytes) => stores.write(key, bytes).await,
            Err(_) => Outcome::NoRoom,
        };
        if matches!(outcome, Outcome::Saved | Outcome::NoRoom) {
            self.with(|state| state.names.remove(name.number()));
        }
        self.note(&stores);
        outcome
    }

    async fn save_last_known_good(&self, key: RecordKey, time: &impl Time) -> Outcome {
        let key = Key::Core(key);
        let mut pause = async || time.wait_until(time.now() + TRY_PAUSE).await;
        let mut stores = self.stores.lock().await;
        if !stores.may_write(key) {
            return Outcome::Refused;
        }
        let mut value = self.value.lock().await;
        let mut value = Wiped(&mut *value);
        // Most of the time nothing has changed since the last copy.
        let saved = stores.fetch(Area::LastKnownGood, key, &mut value, &mut pause);
        let saved = match saved.await {
            Ok(Loaded::Found(bytes)) => rev_in(bytes),
            _ => None,
        };
        if saved == Some(stores.last_rev(key)) {
            return Outcome::Saved;
        }
        // Both have it, unless the last save reached only one.
        let newest = stores.last_rev(key);
        for area in [Area::A, Area::B] {
            let Ok(Loaded::Found(bytes)) = stores.fetch(area, key, &mut value, &mut pause).await
            else {
                continue;
            };
            if rev_in(bytes) != Some(newest) {
                continue;
            }
            let outcome = stores.write_to(Area::LastKnownGood, key, bytes).await;
            self.note(&stores);
            return match outcome {
                // The others can be saved.
                Outcome::Failed => Outcome::OneCopy,
                outcome => outcome,
            };
        }
        // The last save has failed, so what is in flash may not be what the node uses.
        Outcome::Refused
    }

    fn note(&self, stores: &Stores<F, CONTACTS, CONTACT_KEYS>) {
        self.with(|state| state.given_up = stores.given_up);
    }

    fn with<R>(&self, change: impl FnOnce(&mut State) -> R) -> R {
        self.state.lock(|state| change(&mut state.borrow_mut()))
    }
}

/// The last known position, if this node has told one.
async fn saved_position<F, E, const CONTACTS: usize, const CONTACT_KEYS: usize>(
    stores: &mut Stores<F, CONTACTS, CONTACT_KEYS>,
    row: ContactRow,
    key: &PublicKey,
) -> Option<amigo_proto::Position>
where
    F: MultiwriteNorFlash<Error = FlashError<E>>,
{
    let record = Key::Core(RecordKey::ContactMeta(row));
    let loaded = stores.look_at_contact(record, |bytes| match read_contact_meta(bytes) {
        Read::Found { value, .. } => value.of(key)?.position,
        _ => None,
    });
    loaded.await.ok().flatten()
}

fn encode<'b>(
    key: Key,
    value: Value<'_>,
    identity_rev: u32,
    name_waits: bool,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    if !fits(key, &value) {
        return Err(EncodeError::NoSuchRow);
    }
    let record = match value {
        Value::Core(record) => record,
        Value::Boot(boot) => return encode_boot(boot, rev, buffer),
        Value::Crash(crash) => return encode_crash(crash, rev, buffer),
        Value::Event(event) => return encode_event(event, rev, buffer),
    };
    match record {
        RecordRef::Identity(identity) => encode_identity(identity, rev, buffer),
        RecordRef::Settings(settings) => encode_settings(settings, rev, buffer),
        RecordRef::Access(access) => encode_access(access, rev, buffer),
        RecordRef::Regions { meta, rows } => encode_regions(meta, rows, rev, buffer),
        RecordRef::Channels { rows, changed } => encode_channels(rows, changed, rev, buffer),
        RecordRef::Signers(signers) => encode_signers(signers, rev, buffer),
        RecordRef::ClockMark(mark) => encode_clock_mark(mark, rev, buffer),
        RecordRef::Client(client) => encode_client(client, identity_rev, rev, buffer),
        RecordRef::Replay(clients) => encode_replay(clients, rev, buffer),
        RecordRef::Contact(Some(contact)) if name_waits => {
            // If the power fails now, the name is lost. Then the next advert must be saved.
            let mut contact = contact.clone();
            contact.meta = MetaDigest::NONE;
            encode_contact(Some(&contact), rev, buffer)
        }
        RecordRef::Contact(contact) => encode_contact(contact, rev, buffer),
        // Copied when it was requested.
        RecordRef::ContactMeta(_) => Err(EncodeError::NoSuchRow),
    }
}

/// Whether this is a value of that record, and not by mistake one of another.
fn fits(key: Key, value: &Value<'_>) -> bool {
    use {RecordKey as K, RecordRef as R};
    match (key, value) {
        (Key::Boot, Value::Boot(_))
        | (Key::Crash(_), Value::Crash(_))
        | (Key::Event(_), Value::Event(_)) => true,
        (Key::Core(key), Value::Core(value)) => matches!(
            (key, value),
            (K::Identity(_), R::Identity(_))
                | (K::Settings, R::Settings(_))
                | (K::Access, R::Access(_))
                | (K::Regions, R::Regions { .. })
                | (K::Channels, R::Channels { .. })
                | (K::Signers, R::Signers(_))
                | (K::ClockMark, R::ClockMark(_))
                | (K::Client(_), R::Client(_))
                | (K::Replay, R::Replay(_))
                | (K::Contact(_), R::Contact(_))
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;
    use core::pin::pin;

    use amigo_core::config::{BoardLimits, NodeConfig, Profile, StartKind};
    use amigo_core::event::IdentityRecord;
    use amigo_core::{EpochSecs, PersistOwner};
    use amigo_flash_mock::{Fault, MockFlash, Operation, SECTOR_SIZE};
    use amigo_radio::{Clock, Dbm, Hertz, RadioState};
    use embassy_futures::{block_on, poll_once};

    use super::super::driver::Simulated;
    use super::super::flash::{FlashArbiter, NoopRawMutex};
    use super::super::gate::AlwaysPermit;
    use super::*;

    struct Jumping(Cell<u64>);

    impl Clock for Jumping {
        fn now(&self) -> Instant {
            Instant::from_micros(self.0.get())
        }
    }

    impl Time for Jumping {
        async fn wait_until(&self, at: Instant) {
            self.0.set(self.0.get().max(at.as_micros()));
        }
    }

    const CONFIG: NodeConfig = NodeConfig {
        profile: Profile::Sensor,
        relay_allowed: false,
        sleeps: false,
        board: BoardLimits {
            min_frequency: Hertz(863_000_000),
            max_frequency: Hertz(928_000_000),
            min_power: Dbm::from_whole(-9),
            max_power: Dbm::from_whole(27),
            default_power: Dbm::from_whole(20),
            fem_rx_gain: false,
            fem_tx_gain: false,
            adc_multiplier: false,
        },
        settings: &[],
        channels: &[],
        signers: &[],
        contacts: &[],
        version: "1",
        board_name: "test",
        build_date: "today",
        build_time: EpochSecs(1),
    };

    /// After loads, saves, errors, and a save that was dropped in the middle.
    #[test]
    fn no_private_key_stays_in_the_buffers() {
        const SECTOR: u32 = SECTOR_SIZE as u32;
        for broken in [None, Some(Operation::Write), Some(Operation::Read)] {
            let mut chip = MockFlash::new(10 * SECTOR_SIZE, 1);
            for round in 0..2 {
                if let Some(operation) = broken.filter(|_| round == 1) {
                    chip.inject(Fault {
                        operation,
                        range: 0..4 * SECTOR,
                        times: None,
                    });
                }
                let arbiter: FlashArbiter<NoopRawMutex, _, _> =
                    FlashArbiter::new(Simulated(&mut chip), AlwaysPermit);
                let part = |n: u32| {
                    let range = 2 * n * SECTOR..2 * (n + 1) * SECTOR;
                    arbiter.partition(range).unwrap()
                };
                let saver: Saver<NoopRawMutex, _, 2, 4> = Saver::new(Partitions {
                    core_a: part(0),
                    core_b: part(1),
                    last_known_good: part(2),
                    contacts: part(3),
                    diagnostics: part(4),
                    others: Vec::new(),
                });
                let are_clear = || {
                    let value = saver.value.try_lock().unwrap();
                    let stores = saver.stores.try_lock().unwrap();
                    value.iter().chain(&stores.scratch).all(|byte| *byte == 0)
                };
                let conditions = Conditions {
                    config: CONFIG,
                    image_confirmed: true,
                    time: None,
                    airtime: None,
                    radio: RadioState::Starting,
                    start: StartKind::PowerOn,
                    sleep: None,
                    past: None,
                    crash: None,
                };
                let time = Jumping(Cell::new(0));
                let started = block_on(saver.start(
                    conditions,
                    Some(&mut ChaCha20Rng::seed_from_u64(1)),
                    &mut |_| Ok(()),
                    time.now(),
                    async || {},
                ));
                assert!(are_clear());
                let Some(keys) = &started.boot.keys[0] else {
                    assert_eq!(broken, Some(Operation::Read));
                    continue;
                };

                let key = RecordKey::Identity(IdentitySlot::Endpoint);
                let token = PersistToken {
                    owner: PersistOwner::Core,
                    number: 1,
                };
                let class = PersistClass::Critical;
                saver.request(time.now(), token, key, class, None).unwrap();
                let value = Value::Core(RecordRef::Identity(Some(IdentityRecord {
                    keys,
                    created: EpochSecs(1),
                })));
                let record = Key::Core(key);
                {
                    let mut step = pin!(saver.step(&time));
                    assert!(poll_once(step.as_mut()).is_pending());
                    assert_eq!(saver.try_notice(), Some(Notice::Wanted(record)));
                    saver.supply(record, value);
                    let value = saver.value.try_lock().unwrap();
                    assert!(value.iter().any(|byte| *byte != 0));
                }
                // It was dropped, with the value in the buffer.
                assert!(are_clear());

                block_on(saver.step(&time));
                block_on(time.wait_until(time.now() + TRY_PAUSE));
                let mut step = pin!(saver.step(&time));
                assert!(poll_once(step.as_mut()).is_pending());
                assert_eq!(saver.try_notice(), Some(Notice::Wanted(record)));
                saver.supply(record, value);
                assert!(block_on(step));
                assert!(are_clear());
                let fault = broken.filter(|_| round == 1);
                assert_eq!(saver.try_notice().is_some(), fault.is_none());
            }
        }
    }
}
