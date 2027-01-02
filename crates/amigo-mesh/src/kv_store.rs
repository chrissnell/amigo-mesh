//! The values of the applications, in a store of their own.
//!
//! An application leaves its request in [`AppResources`](crate::handle::AppResources). [`run`]
//! takes one after the other. It runs beside the task that saves for the node, and that one goes
//! first: see [`AfterSaves`].
//!
//! [`MapStore`] has numbers as keys. Each number here is a place for any value, and the name is
//! saved with the value:
//!
//! | Bytes | Contents |
//! |---|---|
//! | 1 | 1: a value. 0: it was removed, and nothing follows |
//! | 1, 1 | Length of the application's name and of the key |
//! | up to 15, up to 16 | The application's name, and the key |
//! | n | Value |

use core::ops::Range;

use amigo_pages::{HEADS_SIZE, Page};
use amigo_radio::{Duration, Instant};
use embassy_futures::yield_now;
use embassy_sync::blocking_mutex::raw::RawMutex;
use embedded_storage_async::nor_flash::{ErrorType, MultiwriteNorFlash, NorFlash, ReadNorFlash};

use crate::handle::{Kv, KvError, KvRequests, Operation};
use crate::radio_task::Time;
use crate::storage::driver::{FlashDriver, MAX_TRANSFER, WORD_SIZE};
use crate::storage::flash::{FlashError, Partition};
use crate::storage::gate::{QuietGate, Refused};
use crate::storage::layout::SECTOR_SIZE;
use crate::storage::probe::RETRY_PAUSE;
use crate::storage::saver::Saver;
use crate::storage::store::{Loaded, MapStore, StoreError, VALUE_OFFSET, value_size};

/// Values of all applications together.
const PLACES: usize = 128;
/// Of a longer partition, the rest is not used.
const MAX_PAGES: usize = 16;
const NUMBERS: Range<u16> = 0..PLACES as u16;
static KEYS: [Range<u16>; 1] = [NUMBERS];

const VALUE: u8 = 1;
const REMOVED: u8 = 0;
const FIXED: usize = 3;
const MAX_ITEM: usize = FIXED + Kv::MAX_APP + Kv::MAX_KEY + Kv::MAX_VALUE;

/// How often to look whether the node has finished its saves.
const LOOK: Duration = Duration::from_millis(5);
/// Reads before others get a turn. 16 take about a millisecond.
const MOST_READS: u8 = 16;

// ---- One request ----

/// A name, and maybe a value, as they are saved.
pub(crate) struct Item {
    bytes: [u8; MAX_ITEM],
    head: usize,
    len: usize,
}

impl Item {
    const EMPTY: Self = Self {
        bytes: [0; MAX_ITEM],
        head: 0,
        len: 0,
    };

    /// False if something is too long.
    pub(crate) fn fill(&mut self, app: &str, key: &str, value: &[u8]) -> bool {
        self.head = FIXED + app.len() + key.len();
        self.len = self.head + value.len();
        let Some(bytes) = self.bytes.get_mut(..self.len) else {
            self.len = 0;
            return false;
        };
        let lengths = [VALUE, app.len() as u8, key.len() as u8];
        let parts = [&lengths, app.as_bytes(), key.as_bytes(), value];
        for (to, from) in bytes.iter_mut().zip(parts.into_iter().flatten()) {
            *to = *from;
        }
        true
    }

    fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or_default()
    }

    fn name(&self) -> &[u8] {
        self.bytes.get(..self.head).unwrap_or_default()
    }
}

/// Splits what was saved into name and value. `None` if there is no value.
fn split(saved: &[u8]) -> Option<(&[u8], &[u8])> {
    let [VALUE, app, key, ..] = saved else {
        return None;
    };
    saved.split_at_checked(FIXED + usize::from(*app) + usize::from(*key))
}

// ---- The store ----

#[derive(Clone, Copy)]
struct Place {
    /// Of the name, so that only few names are read to find one. 0 if there is no value.
    hash: u32,
    /// Flash that it takes. 0 if the place was never used.
    size: u16,
}

impl Place {
    const UNUSED: Self = Self { hash: 0, size: 0 };

    fn of(saved: &[u8]) -> Self {
        Self {
            hash: split(saved).map_or(0, |(name, _)| hash(name)),
            size: value_size(saved.len()) as u16,
        }
    }
}

/// FNV-1a, and never 0.
fn hash(name: &[u8]) -> u32 {
    let step = |hash: u32, byte: &u8| (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193);
    name.iter().fold(0x811C_9DC5, step) | 1
}

/// What is used of a partition.
pub(crate) fn used(partition: &Range<u32>) -> Range<u32> {
    let most = MAX_PAGES as u32 * SECTOR_SIZE;
    partition.start..partition.end.min(partition.start.saturating_add(most))
}

pub(crate) struct Values<F> {
    store: MapStore<F, MAX_PAGES, PLACES>,
    places: [Place; PLACES],
    /// Whether `places` agrees with the flash.
    ready: bool,
    /// The values together may take this much. Less than the flash has, so that a page can always
    /// be emptied. See [`room`].
    room: usize,
    work: [u8; VALUE_OFFSET + MAX_ITEM.next_multiple_of(4)],
}

/// What values may take in this many pages.
///
/// To write, the store needs a page in use whose values leave room for the longest item. If all
/// together take no more than this, one of the `pages - 1` in use must be such a page, however they
/// are spread. So each value can always be replaced or removed. It also means that one erased page
/// gives room for at least the longest item, which limits the wear.
pub(crate) const fn room<F: NorFlash>(pages: usize) -> usize {
    let page = Page::<HEADS_SIZE>::room::<F>();
    pages.saturating_sub(1) * page.saturating_sub(value_size(MAX_ITEM))
}

type Result<T, F> = core::result::Result<T, StoreError<<F as ErrorType>::Error>>;

impl<F: MultiwriteNorFlash> Values<F> {
    /// Does not use the flash yet.
    pub(crate) fn new(flash: F) -> Self {
        let room = room::<F>(flash.capacity() / F::ERASE_SIZE);
        Self {
            store: MapStore::new(flash, &KEYS),
            places: [Place::UNUSED; PLACES],
            ready: false,
            room,
            work: [0; VALUE_OFFSET + MAX_ITEM.next_multiple_of(4)],
        }
    }

    async fn make_ready(&mut self, pause: &mut impl AsyncFnMut()) -> Result<(), F> {
        if self.ready {
            return Ok(());
        }
        self.places = [Place::UNUSED; PLACES];
        let places = &mut self.places;
        let see = |number, saved: &[u8]| {
            if let Some(place) = places.get_mut(usize::from(number)) {
                *place = Place::of(saved);
            }
        };
        self.store
            .open_with_retries(&mut self.work, see, pause)
            .await?;
        self.ready = true;
        Ok(())
    }

    /// The first place with this name, and the range of the value in `work`.
    async fn find(
        &mut self,
        name: &[u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Result<Option<(usize, Range<usize>)>, F> {
        let wanted = hash(name);
        // A damaged item shows an older one, which can have another name. Then everything is read
        // again, once.
        for _ in 0..2 {
            self.make_ready(pause).await?;
            for number in 0..PLACES {
                if self.places.get(number).is_none_or(|it| it.hash != wanted) {
                    continue;
                }
                let loaded = self.store.load(number as u16, &mut self.work).await?;
                let found = match loaded {
                    Loaded::Found(saved) => split(saved),
                    Loaded::NeverWritten | Loaded::Lost => None,
                };
                match found {
                    Some((found, value)) if found == name => {
                        let start = VALUE_OFFSET + name.len();
                        return Ok(Some((number, start..start + value.len())));
                    }
                    Some((other, _)) if hash(other) == wanted => {}
                    _ => {
                        self.ready = false;
                        break;
                    }
                }
            }
            if self.ready {
                break;
            }
        }
        Ok(None)
    }

    pub(crate) async fn get(
        &mut self,
        item: &Item,
        pause: &mut impl AsyncFnMut(),
    ) -> Result<Option<&[u8]>, F> {
        let found = self.find(item.name(), pause).await?;
        Ok(found.and_then(|(_, value)| self.work.get(value)))
    }

    pub(crate) async fn set(
        &mut self,
        item: &Item,
        pause: &mut impl AsyncFnMut(),
    ) -> Result<(), F> {
        let found = self.find(item.name(), pause).await?;
        self.make_ready(pause).await?;
        let new = item.bytes().get(item.head..);
        if let Some((_, value)) = &found
            && self.work.get(value.clone()) == new
        {
            return Ok(());
        }
        // After damage, an older value with another name can come back in a place that was used
        // before. So these are the last choice.
        let place = |wanted: fn(&Place) -> bool| self.places.iter().position(wanted);
        let number = found
            .map(|(number, _)| number)
            .or_else(|| place(|place| place.size == 0))
            .or_else(|| place(|place| place.hash == 0))
            .ok_or(StoreError::Full)?;
        let size = value_size(item.len);
        let old = self.places.get(number).map_or(0, |it| usize::from(it.size));
        let all: usize = self.places.iter().map(|it| usize::from(it.size)).sum();
        if size > old && all - old + size > self.room {
            return Err(StoreError::Full);
        }
        self.save(number, item.bytes()).await
    }

    /// Also an older one that came back after damage.
    pub(crate) async fn remove(
        &mut self,
        item: &Item,
        pause: &mut impl AsyncFnMut(),
    ) -> Result<(), F> {
        for _ in 0..PLACES {
            let Some((number, _)) = self.find(item.name(), pause).await? else {
                break;
            };
            self.save(number, &[REMOVED]).await?;
        }
        Ok(())
    }

    async fn save(&mut self, number: usize, bytes: &[u8]) -> Result<(), F> {
        // Also if this is dropped, nobody knows what is in flash.
        let was_ready = core::mem::take(&mut self.ready);
        let saved = self.store.save(number as u16, bytes, &mut self.work);
        match saved.await {
            Ok(saved) => self.ready = was_ready && saved.given_up == 0,
            Err(StoreError::Full) => {
                self.ready = was_ready;
                return Err(StoreError::Full);
            }
            Err(error) => return Err(error),
        }
        if let Some(place) = self.places.get_mut(number) {
            *place = Place::of(bytes);
        }
        Ok(())
    }
}

// ---- The task ----

/// Carries out what the applications ask for.
pub(crate) async fn run<F: MultiwriteNorFlash>(
    requests: KvRequests,
    flash: F,
    time: &impl Time,
) -> ! {
    let mut values = Values::new(flash);
    let mut item = Item::EMPTY;
    let pause = Duration::from_micros(RETRY_PAUSE.as_micros() as u64);
    let pause = &mut async || time.wait_until(time.now() + pause).await;
    loop {
        let (number, operation) = requests.next(&mut item).await;
        let result = match operation {
            Operation::Get => values.get(&item, pause).await,
            Operation::Set => values.set(&item, pause).await.map(|()| None),
            Operation::Remove => values.remove(&item, pause).await.map(|()| None),
        };
        requests.answer(
            number,
            result.map_err(|error: StoreError<_>| match error {
                StoreError::Full => KvError::Full,
                _ => KvError::Flash,
            }),
        );
        yield_now().await;
    }
}

/// Says when the applications may use the flash.
pub(crate) trait FlashTurn {
    /// Not while a save of the node waits. An error if nothing may be written any more.
    fn is_free(&self, now: Instant) -> core::result::Result<bool, Refused>;
}

impl<M, F, E, const CONTACTS: usize, const CONTACT_KEYS: usize> FlashTurn
    for Saver<M, F, CONTACTS, CONTACT_KEYS>
where
    M: RawMutex,
    F: MultiwriteNorFlash<Error = FlashError<E>>,
{
    fn is_free(&self, now: Instant) -> core::result::Result<bool, Refused> {
        self.leaves_flash(now)
    }
}

/// The flash, after the saves of the node and a factory reset.
///
/// Before each operation this waits until no save is due or being written. That is asked again
/// when the operation has its permit, and nobody else can change the flash until it is done. So a
/// save waits for at most one operation that has begun: to erase a sector, or to write up to 256
/// bytes. And a factory reset can be sure that nothing is written after it.
pub(crate) struct AfterSaves<'a, M: RawMutex, D, G, S, T> {
    flash: Partition<'a, M, D, G>,
    saves: &'a S,
    time: T,
    reads: u8,
}

impl<'a, M: RawMutex, D: FlashDriver, G: QuietGate, S: FlashTurn, T: Time>
    AfterSaves<'a, M, D, G, S, T>
{
    pub(crate) const fn new(flash: Partition<'a, M, D, G>, saves: &'a S, time: T) -> Self {
        Self {
            flash,
            saves,
            time,
            reads: 0,
        }
    }

    async fn turn(&self) -> core::result::Result<(), FlashError<D::Error>> {
        loop {
            let now = self.time.now();
            if self.saves.is_free(now).map_err(|_| FlashError::Refused)? {
                return Ok(());
            }
            self.time.wait_until(now + LOOK).await;
        }
    }

    fn may(&self) -> bool {
        self.saves.is_free(self.time.now()) == Ok(true)
    }
}

impl<M: RawMutex, D: FlashDriver, G, S, T> ErrorType for AfterSaves<'_, M, D, G, S, T> {
    type Error = FlashError<D::Error>;
}

impl<M: RawMutex, D: FlashDriver, G: QuietGate, S: FlashTurn, T: Time> ReadNorFlash
    for AfterSaves<'_, M, D, G, S, T>
{
    const READ_SIZE: usize = WORD_SIZE;

    async fn read(
        &mut self,
        offset: u32,
        bytes: &mut [u8],
    ) -> core::result::Result<(), Self::Error> {
        self.reads += 1;
        if self.reads >= MOST_READS {
            self.reads = 0;
            yield_now().await;
            self.turn().await?;
        }
        self.flash.read(offset, bytes).await
    }

    fn capacity(&self) -> usize {
        self.flash.capacity()
    }
}

impl<M: RawMutex, D: FlashDriver, G: QuietGate, S: FlashTurn, T: Time> NorFlash
    for AfterSaves<'_, M, D, G, S, T>
{
    const WRITE_SIZE: usize = WORD_SIZE;
    const ERASE_SIZE: usize = SECTOR_SIZE as usize;

    async fn erase(&mut self, from: u32, to: u32) -> core::result::Result<(), Self::Error> {
        let mut start = from;
        while start < to {
            self.turn().await?;
            let end = to.min(start + SECTOR_SIZE);
            match self.flash.erase_if(start, end, || self.may()).await {
                Err(FlashError::NotNow) => {}
                result => {
                    result?;
                    start = end;
                }
            }
        }
        Ok(())
    }

    async fn write(&mut self, offset: u32, bytes: &[u8]) -> core::result::Result<(), Self::Error> {
        let (mut offset, mut rest) = (offset, bytes);
        while !rest.is_empty() {
            self.turn().await?;
            // One operation, so that after `NotNow` nothing of it is done.
            let in_page = offset as usize % MAX_TRANSFER;
            let (part, later) = rest.split_at(rest.len().min(MAX_TRANSFER - in_page));
            match self.flash.write_if(offset, part, || self.may()).await {
                Err(FlashError::NotNow) => {}
                result => {
                    result?;
                    offset += part.len() as u32;
                    rest = later;
                }
            }
        }
        Ok(())
    }
}

impl<M: RawMutex, D: FlashDriver, G: QuietGate, S: FlashTurn, T: Time> MultiwriteNorFlash
    for AfterSaves<'_, M, D, G, S, T>
{
}

#[cfg(test)]
mod tests;
