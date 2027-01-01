//! All stores of a node, and what is known about the records in them.

use core::ops::{Deref, DerefMut, Range};

use amigo_core::event::RecordKey;
use amigo_core::{ClientRow, IdentitySlot};
use embedded_storage_async::nor_flash::MultiwriteNorFlash;
use heapless::Vec;
use zeroize::Zeroize;

use super::decide::Contents;
use super::flash::FlashError;
use super::probe::{READ_TRIES, probe};
use super::queue::{Outcome, SAVE_TRIES};
use super::record::{
    CORE_KEYS, DIAGNOSTIC_KEYS, FormatRecord, Key, KnownKinds, LAST_KNOWN_GOOD_KEYS, MAX_CLIENTS,
    MAX_RECORD_SIZE, client_keys, contact_keys, contact_meta_keys, encode_format,
};
use super::store::{Loaded, MapStore, StoreError, VALUE_OFFSET};

/// Room for the longest record with what a store puts in front.
pub const BUFFER_SIZE: usize = MAX_RECORD_SIZE + VALUE_OFFSET;
/// Parts of the flash that only a factory reset uses here.
pub const MAX_OTHERS: usize = 4;

/// Records in a core area, without the clients. One of them is the format.
const SINGLES: usize = (CORE_KEYS.end - CORE_KEYS.start) as usize;
/// Clients that the table does not have are there too, so that none is forgotten.
pub(super) const CORE_RECORDS: usize = SINGLES + MAX_CLIENTS;
static CORE: [Range<u16>; 2] = [CORE_KEYS, client_keys(MAX_CLIENTS as u16)];
static LAST_KNOWN_GOOD: [Range<u16>; 1] = [LAST_KNOWN_GOOD_KEYS];

/// Pages of a core area, which is the longest of the four small stores.
const PAGES: usize = 16;
const CONTACT_PAGES: usize = 32;

/// The parts of the flash, as [`Layout`](super::layout::Layout) names them.
pub struct Partitions<F> {
    pub core_a: F,
    pub core_b: F,
    pub last_known_good: F,
    pub contacts: F,
    pub diagnostics: F,
    /// More that a factory reset erases, such as the store of the application and the outbox.
    /// Nothing else is done with them here.
    pub others: Vec<F, MAX_OTHERS>,
}

/// One of the small stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Area {
    A,
    B,
    LastKnownGood,
    Diagnostics,
}

/// A buffer that may hold a private key or a password. It is erased when this is dropped, so also
/// after an error, and if a future is dropped.
pub(super) struct Wiped<'b>(pub &'b mut [u8]);

impl Deref for Wiped<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.0
    }
}

impl DerefMut for Wiped<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.0
    }
}

impl Drop for Wiped<'_> {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// What may be written.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Writable {
    pub core: bool,
    pub last_known_good: bool,
    pub contacts: bool,
    pub diagnostics: bool,
}

type Small<F> = MapStore<F, PAGES, CORE_RECORDS>;

/// The stores. `CONTACT_KEYS` must be twice `CONTACTS`, because each contact has two records.
pub(super) struct Stores<F, const CONTACTS: usize, const CONTACT_KEYS: usize> {
    // All of one type, so that their code is there once.
    a: Small<F>,
    b: Small<F>,
    last_known_good: Small<F>,
    diagnostics: Small<F>,
    contacts: MapStore<F, CONTACT_PAGES, CONTACT_KEYS>,
    pub others: Vec<F, MAX_OTHERS>,
    pub scratch: [u8; BUFFER_SIZE],
    /// The highest revision seen of each record in the core areas.
    revs: [u32; CORE_RECORDS],
    /// The same for all records in other stores together.
    other_rev: u32,
    /// For the areas A, B and last known good. `None` if the store has none, or if it is not
    /// complete yet.
    pub formats: [Option<FormatRecord>; 3],
    /// Nothing until everything has been loaded.
    pub writable: Writable,
    /// After a factory reset nothing more is saved.
    pub closed: bool,
    /// See [`Saved::given_up`](super::store::Saved::given_up).
    pub given_up: u32,
}

impl<F, E, const CONTACTS: usize, const CONTACT_KEYS: usize> Stores<F, CONTACTS, CONTACT_KEYS>
where
    F: MultiwriteNorFlash<Error = FlashError<E>>,
{
    const CONTACT_RANGES: &'static [Range<u16>] = &[
        contact_keys(CONTACTS as u16),
        contact_meta_keys(CONTACTS as u16),
    ];

    const PAIRS_OF_KEYS: () = assert!(CONTACT_KEYS == 2 * CONTACTS, "each contact has two records");

    pub fn new(partitions: Partitions<F>) -> Self {
        let () = Self::PAIRS_OF_KEYS;
        Self {
            a: MapStore::new(partitions.core_a, &CORE),
            b: MapStore::new(partitions.core_b, &CORE),
            last_known_good: MapStore::new(partitions.last_known_good, &LAST_KNOWN_GOOD),
            diagnostics: MapStore::new(partitions.diagnostics, &DIAGNOSTIC_KEYS),
            contacts: MapStore::new(partitions.contacts, Self::CONTACT_RANGES),
            others: partitions.others,
            scratch: [0; BUFFER_SIZE],
            revs: [0; CORE_RECORDS],
            other_rev: 0,
            formats: [None; 3],
            writable: Writable::default(),
            closed: false,
            given_up: 0,
        }
    }

    // ---- Opening ----

    /// The flash of the three stores that decide how the node starts.
    pub fn important(&mut self) -> [&mut F; 3] {
        [self.a.flash(), self.b.flash(), self.last_known_good.flash()]
    }

    /// Opens a store that was probed. What cannot be opened counts as failed.
    pub async fn open(
        &mut self,
        area: Area,
        contents: Contents,
        pause: &mut impl AsyncFnMut(),
    ) -> Contents {
        if contents != Contents::Used {
            return contents;
        }
        let (store, scratch) = self.small(area);
        let mut scratch = Wiped(scratch);
        let opened = store.open_with_retries(&mut scratch, |_, _| {}, pause);
        match opened.await {
            Ok(_) => Contents::Used,
            Err(_) => Contents::Failed,
        }
    }

    pub async fn open_diagnostics(&mut self, pause: &mut impl AsyncFnMut()) -> Contents {
        let contents = probe(self.diagnostics.flash(), &mut *pause).await;
        self.open(Area::Diagnostics, contents, pause).await
    }

    /// Also says how many records are lost.
    pub async fn open_contacts(&mut self, pause: &mut impl AsyncFnMut()) -> (Contents, u16) {
        let contents = probe(self.contacts.flash(), &mut *pause).await;
        if contents != Contents::Used {
            return (contents, 0);
        }
        let mut scratch = Wiped(&mut self.scratch);
        let opened = self
            .contacts
            .open_with_retries(&mut scratch, |_, _| {}, pause);
        match opened.await {
            Ok(summary) => (Contents::Used, summary.lost),
            Err(_) => (Contents::Failed, 0),
        }
    }

    // ---- Reading ----

    /// Loads a record into the buffer. An error of the flash is tried again.
    pub async fn fetch<'v>(
        &mut self,
        area: Area,
        key: Key,
        value: &'v mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Result<Loaded<'v>, StoreError<FlashError<E>>> {
        fetch(self.small(area).0, key, value, pause).await
    }

    /// The same for the records of contacts.
    pub async fn fetch_contact<'v>(
        &mut self,
        key: Key,
        value: &'v mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Result<Loaded<'v>, StoreError<FlashError<E>>> {
        fetch(&mut self.contacts, key, value, pause).await
    }

    /// Like [`Stores::fetch_contact`], for a short look while the value buffer is in use.
    pub async fn look_at_contact<R>(
        &mut self,
        key: Key,
        see: impl FnOnce(&[u8]) -> Option<R>,
    ) -> Result<Option<R>, StoreError<FlashError<E>>> {
        let mut scratch = Wiped(&mut self.scratch);
        let loaded = self.contacts.load(key.number(), &mut scratch).await?;
        Ok(match loaded {
            Loaded::Found(bytes) => see(bytes),
            Loaded::NeverWritten | Loaded::Lost => None,
        })
    }

    // ---- Revisions ----

    /// Later saves get a higher one.
    pub fn saw_rev(&mut self, key: Key, rev: u32) {
        let highest = self.highest_rev(key);
        *highest = rev.max(*highest);
    }

    pub fn next_rev(&mut self, key: Key) -> u32 {
        let highest = self.highest_rev(key);
        *highest = highest.saturating_add(1);
        *highest
    }

    pub fn last_rev(&mut self, key: Key) -> u32 {
        *self.highest_rev(key)
    }

    fn highest_rev(&mut self, key: Key) -> &mut u32 {
        match slot(key).and_then(|slot| self.revs.get_mut(slot)) {
            Some(rev) => rev,
            None => &mut self.other_rev,
        }
    }

    // ---- Writing ----

    /// Whether a save of this record can be tried at all.
    pub fn may_write(&self, key: Key) -> bool {
        !self.closed
            && match key {
                Key::Core(RecordKey::Contact(_) | RecordKey::ContactMeta(_)) => {
                    self.writable.contacts
                }
                Key::Core(_) | Key::Format => self.writable.core,
                Key::Boot | Key::Reset | Key::Crash(_) | Key::Event(_) => self.writable.diagnostics,
            }
    }

    /// Writes a record to every store that has it: B first, and then A. If the power fails
    /// between the two, the higher revision is in B, and the next start repairs A.
    pub async fn write(&mut self, key: Key, bytes: &[u8]) -> Outcome {
        if !self.may_write(key) {
            return Outcome::Refused;
        }
        match key {
            Key::Core(RecordKey::Contact(_) | RecordKey::ContactMeta(_)) => {
                let mut scratch = Wiped(&mut self.scratch);
                let saved = self.contacts.save(key.number(), bytes, &mut scratch).await;
                if let Ok(saved) = saved {
                    self.given_up = self.given_up.saturating_add(saved.given_up);
                }
                Outcome::of_one(&saved)
            }
            Key::Core(_) | Key::Format => {
                let b = self.write_to(Area::B, key, bytes).await;
                let a = self.write_to(Area::A, key, bytes).await;
                let both = Outcome::of_two(a, b);
                let is_saved = matches!(both, Outcome::Saved | Outcome::OneCopy);
                // At once, or an old password could come back from there.
                if key == Key::Core(RecordKey::Access)
                    && is_saved
                    && self.write_to(Area::LastKnownGood, key, bytes).await != Outcome::Saved
                {
                    return Outcome::OneCopy;
                }
                both
            }
            Key::Boot | Key::Reset | Key::Crash(_) | Key::Event(_) => {
                self.write_to(Area::Diagnostics, key, bytes).await
            }
        }
    }

    /// Writes a record to one store, and notes there that it has this kind.
    pub async fn write_to(&mut self, area: Area, key: Key, bytes: &[u8]) -> Outcome {
        let allowed = match area {
            Area::A | Area::B => self.writable.core,
            Area::LastKnownGood => self.writable.last_known_good,
            Area::Diagnostics => self.writable.diagnostics,
        };
        if self.closed || !allowed {
            return Outcome::Refused;
        }
        let outcome = self.save(area, key, bytes).await;
        if outcome == Outcome::Saved
            && let Some(format) = self.format(area)
            && !format.known.contains(key)
        {
            let known = format.known.with(key);
            // If it fails, the next start does it.
            self.write_format(area, known).await;
        }
        outcome
    }

    /// Says which kinds of record a store has. To be called when it has them.
    pub async fn write_format(&mut self, area: Area, known: KnownKinds) -> Outcome {
        let rev = self.next_rev(Key::Format);
        let format = FormatRecord { known };
        let mut bytes = [0; 32];
        let Ok(bytes) = encode_format(&format, rev, &mut bytes) else {
            return Outcome::NoRoom;
        };
        let outcome = self.save(area, Key::Format, bytes).await;
        if outcome == Outcome::Saved
            && let Some(known) = self.formats.get_mut(area as usize)
        {
            *known = Some(format);
        }
        outcome
    }

    fn format(&self, area: Area) -> Option<FormatRecord> {
        self.formats.get(area as usize).copied().flatten()
    }

    /// Without a look at what may be written.
    pub(super) async fn save(&mut self, area: Area, key: Key, bytes: &[u8]) -> Outcome {
        let (store, scratch) = self.small(area);
        let saved = store.save(key.number(), bytes, &mut Wiped(scratch)).await;
        if let Ok(saved) = saved {
            self.given_up = self.given_up.saturating_add(saved.given_up);
        }
        Outcome::of_one(&saved)
    }

    /// Like [`Stores::write`], with all tries at once. For the time before the node runs.
    pub async fn write_now(
        &mut self,
        key: Key,
        bytes: &[u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Outcome {
        let mut tries = 1;
        loop {
            match self.write(key, bytes).await {
                Outcome::Failed | Outcome::OneCopy if tries < SAVE_TRIES => {
                    tries += 1;
                    pause().await;
                }
                outcome => return outcome,
            }
        }
    }

    /// The same for one store.
    pub async fn write_now_to(
        &mut self,
        area: Area,
        key: Key,
        bytes: &[u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Outcome {
        let mut tries = 1;
        loop {
            match self.write_to(area, key, bytes).await {
                Outcome::Failed if tries < SAVE_TRIES => {
                    tries += 1;
                    pause().await;
                }
                outcome => return outcome,
            }
        }
    }

    // ---- Erasing ----

    pub async fn erase(&mut self, area: Area) -> Result<(), StoreError<FlashError<E>>> {
        if let Some(format) = self.formats.get_mut(area as usize) {
            *format = None;
        }
        self.small(area).0.erase().await
    }

    pub async fn erase_contacts(&mut self) -> Result<(), StoreError<FlashError<E>>> {
        self.contacts.erase().await
    }

    fn small(&mut self, area: Area) -> (&mut Small<F>, &mut [u8]) {
        let store = match area {
            Area::A => &mut self.a,
            Area::B => &mut self.b,
            Area::LastKnownGood => &mut self.last_known_good,
            Area::Diagnostics => &mut self.diagnostics,
        };
        (store, &mut self.scratch)
    }
}

async fn fetch<
    'v,
    F: MultiwriteNorFlash<Error = FlashError<E>>,
    E,
    const P: usize,
    const K: usize,
>(
    store: &mut MapStore<F, P, K>,
    key: Key,
    value: &'v mut [u8],
    pause: &mut impl AsyncFnMut(),
) -> Result<Loaded<'v>, StoreError<FlashError<E>>> {
    let mut tries = 1;
    let len = loop {
        match store.load(key.number(), value).await {
            Ok(Loaded::Found(bytes)) => break bytes.len(),
            Ok(Loaded::NeverWritten) => return Ok(Loaded::NeverWritten),
            Ok(Loaded::Lost) => return Ok(Loaded::Lost),
            Err(StoreError::Flash(_)) if tries < READ_TRIES => {
                tries += 1;
                pause().await;
            }
            Err(error) => return Err(error),
        }
    };
    let value = value.get(VALUE_OFFSET..VALUE_OFFSET + len);
    value.map(Loaded::Found).ok_or(StoreError::Library)
}

/// The place of a record of the core areas in the arrays here.
pub(super) fn slot(key: Key) -> Option<usize> {
    match key {
        Key::Core(RecordKey::Client(ClientRow(row))) => {
            (usize::from(row) < MAX_CLIENTS).then_some(SINGLES + usize::from(row))
        }
        _ => CORE_KEYS
            .contains(&key.number())
            .then(|| usize::from(key.number() - CORE_KEYS.start)),
    }
}

/// Records of the core areas that are there once, in the order in which a new node writes them.
/// The passwords come first: if they are missing after a power cut, nobody can log in.
pub(super) const SINGLE_RECORDS: [RecordKey; SINGLES - 1] = [
    RecordKey::Access,
    RecordKey::Settings,
    RecordKey::Regions,
    RecordKey::Channels,
    RecordKey::Identity(IdentitySlot::Endpoint),
    RecordKey::Identity(IdentitySlot::Relay),
    RecordKey::ClockMark,
    RecordKey::Signers,
    RecordKey::Replay,
];

pub(super) fn client_rows() -> impl Iterator<Item = ClientRow> {
    (0..MAX_CLIENTS as u8).map(ClientRow)
}

/// Every record of the core areas, without the format.
pub(super) fn core_records() -> impl Iterator<Item = RecordKey> {
    SINGLE_RECORDS
        .into_iter()
        .chain(client_rows().map(RecordKey::Client))
}
