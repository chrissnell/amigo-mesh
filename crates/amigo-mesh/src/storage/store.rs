//! Values by key, in a few pages of flash. Every store of the node is one of these.
//!
//! A save adds an item behind the others, and the last item of a key counts. When the newest page
//! is full, a new one is built: the oldest page in use gives it the values that still count, the
//! new value follows, and the head comes last. A page without a head is not in use. So a power
//! cut at any moment leaves either the old value or the new one, for this key and all others.
//! Only then is the oldest page no longer needed. It is erased when the next page is built.
//!
//! | Bytes of an item | Contents |
//! |---|---|
//! | 2 | Key |
//! | 2 | How many different keys the store had |
//! | n | Value |
//!
//! The second field shows whether a value that is missing was lost or never written.
//!
//! A store never forgets a key. What is removed is saved with a value that says so, and that
//! value is kept like any other: an erase that was interrupted can leave parts of the erased
//! page, and an earlier value in there must not count again.
//!
//! Keys that the caller does not name are the exception. After a return to older firmware, there
//! may be values of newer firmware that it does not know. They are counted, but not copied, so
//! they are lost when their page is erased.
//!
//! After damage, an older value of a key can come back without an error. Records for which that
//! matters are kept in two stores, with a revision number.

use core::fmt;
use core::ops::Range;

use amigo_pages::{
    Append, HEADS_SIZE, Head, NewPage, Page as Pages, Position, in_turn, item_size, newest,
    oldest_first,
};
use embedded_storage_async::nor_flash::MultiwriteNorFlash;

use super::probe::READ_TRIES;

type Page = Pages<HEADS_SIZE>;

/// Changes with the format of the items.
const FORMAT: u8 = 2;
/// Bytes in each item before the value. A buffer needs them besides the longest value.
pub const VALUE_OFFSET: usize = 4;
/// Tries to store an item in one page, if the flash holds something else afterwards.
const APPEND_TRIES: usize = 2;
/// Instead of the number of a page.
const NONE: u8 = u8::MAX;

/// Flash that a value takes.
pub const fn value_size(len: usize) -> usize {
    item_size(VALUE_OFFSET + len)
}

/// Why an operation on a [`MapStore`] failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StoreError<E> {
    /// The flash could not be read or changed. After a failed save, the value may be the old or
    /// the new one. The next operation reads the store again.
    Flash(E),
    /// The flash took a write, but holds something else. It may be worn out.
    NotWritten,
    /// No room, because all of it is taken by values that count. Nothing was changed.
    Full,
    /// The value does not fit in the buffer, or in a page.
    TooLong { max: usize },
    /// There is an item that is longer than the buffer. Newer firmware may have written it, so
    /// nothing here may be used or changed.
    Newer {
        /// A buffer of this size is enough.
        needed: usize,
    },
    /// The buffer is shorter than the one the store was opened with.
    BufferTooSmall { needed: usize },
    /// The store was not made for this key.
    UnknownKey,
    /// The flash or the list of keys does not suit the store.
    BadLayout,
    /// The storage library failed in a way that is not expected.
    Library,
}

impl<E: fmt::Debug> fmt::Display for StoreError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flash(error) => write!(f, "flash error: {error:?}"),
            Self::NotWritten => f.write_str("the flash did not keep what was written"),
            Self::Full => f.write_str("the store is full"),
            Self::TooLong { max } => write!(f, "longer than {max} bytes"),
            Self::Newer { needed } => write!(f, "holds an item of up to {needed} bytes"),
            Self::BufferTooSmall { needed } => write!(f, "the buffer needs {needed} bytes"),
            Self::UnknownKey => f.write_str("the store has no such key"),
            Self::BadLayout => f.write_str("the flash or the keys do not suit the store"),
            Self::Library => f.write_str("unexpected error in the storage library"),
        }
    }
}

impl<E: fmt::Debug> core::error::Error for StoreError<E> {}

impl<E> From<amigo_pages::Error<E>> for StoreError<E> {
    fn from(error: amigo_pages::Error<E>) -> Self {
        use amigo_pages::Error;
        match error {
            Error::Flash(error) => Self::Flash(error),
            Error::NotWritten => Self::NotWritten,
            Error::TooLong { max } => Self::TooLong {
                max: max.saturating_sub(VALUE_OFFSET),
            },
            Error::BufferTooSmall { needed } => Self::BufferTooSmall { needed },
            Error::BadLayout => Self::BadLayout,
            _ => Self::Library,
        }
    }
}

type Result<T, F> =
    core::result::Result<T, StoreError<<F as embedded_storage_async::nor_flash::ErrorType>::Error>>;

/// The result of [`MapStore::load`]. A flash that cannot be read gives an error instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loaded<'a> {
    Found(&'a [u8]),
    /// Nothing shows that this key ever had a value. If the store has no page in use although its
    /// flash is not blank, everything may be lost.
    NeverWritten,
    /// It has no value, and at least one key that had one is missing. It may be this one.
    Lost,
}

/// What [`MapStore::open`] found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    /// Keys with a value.
    pub keys: u16,
    /// Keys that had a value and have none now.
    pub lost: u16,
    /// Items with a key that the store was not made for, for example from newer firmware. They
    /// are lost when their page is erased.
    pub unknown: u32,
    /// 0 if the store was never used, or if nothing in it can be read.
    pub pages_in_use: u8,
}

/// What [`MapStore::save`] did besides saving the value.
#[must_use = "values may have been given up"]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Saved {
    /// Values of other keys that had to be given up since the last save that succeeded. It is
    /// always 0 unless the flash was damaged: the newest copy of such a value could not be read,
    /// and there was no room to keep an older one. Loading it now gives [`Loaded::Lost`]. If the
    /// erase that followed failed, a value can be counted again.
    pub given_up: u32,
}

#[derive(Debug, Clone, Copy)]
struct PageState {
    /// 0 if the page is not in use.
    generation: u32,
    tail: u16,
}

const FREE: PageState = PageState {
    generation: 0,
    tail: 0,
};

/// A store that fills the whole `flash`, such as a partition, with at most `PAGES` pages. It must
/// have at least 2.
///
/// `KEYS` is the number of all keys in the list. Each takes 3 bytes of RAM, and each page 8.
///
/// Operations need a buffer with room for the longest value and [`VALUE_OFFSET`] more. Several
/// stores can share one, as long as it is not shorter than when the store was opened.
///
/// If a future is dropped before it finished, that is like a power cut. The store can be used
/// further.
pub struct MapStore<F, const PAGES: usize, const KEYS: usize> {
    flash: F,
    keys: &'static [Range<u16>],
    pages: [PageState; PAGES],
    // Two arrays, because together a pair would take 4 bytes.
    key_page: [u8; KEYS],
    key_at: [Position; KEYS],
    /// Different keys that had a value.
    known: u16,
    longest: u16,
    /// Not reported to the caller yet.
    given_up: u32,
    /// Whether the fields above, but for the last, agree with the flash.
    ready: bool,
}

impl<F: MultiwriteNorFlash, const PAGES: usize, const KEYS: usize> MapStore<F, PAGES, KEYS> {
    /// Does not use the flash yet. `keys` must not overlap, and be the same or more in later
    /// firmware.
    pub const fn new(flash: F, keys: &'static [Range<u16>]) -> Self {
        Self {
            flash,
            keys,
            pages: [FREE; PAGES],
            key_page: [NONE; KEYS],
            key_at: [Position::START; KEYS],
            known: 0,
            longest: 0,
            given_up: 0,
            ready: false,
        }
    }

    /// Reads the whole store once, and changes nothing.
    ///
    /// `see` gets the values on the way, so that they need not be read again. It can get several
    /// for one key, of which the last one counts. After an error, everything it got is void.
    pub async fn open(
        &mut self,
        buffer: &mut [u8],
        mut see: impl FnMut(u16, &[u8]),
    ) -> Result<Summary, F> {
        self.ready = false;
        let count = self.count()?;
        let longest = Page::longest_item::<F>(buffer.len());
        if longest <= VALUE_OFFSET {
            return Err(StoreError::BufferTooSmall {
                needed: VALUE_OFFSET + 4,
            });
        }
        self.longest = longest as u16;
        self.known = 0;
        self.key_page = [NONE; KEYS];
        self.pages = [FREE; PAGES];

        for (index, state) in self.pages.iter_mut().enumerate().take(count) {
            let start = address::<F>(index);
            let head = Page::read_head(&mut self.flash, start, index as u16, FORMAT).await?;
            if let Some(head) = head {
                let page = Page::load(&mut self.flash, start, self.longest).await?;
                *state = PageState {
                    generation: head.generation,
                    tail: page.tail(),
                };
            }
        }

        let mut summary = Summary::default();
        let pages = self.pages;
        for index in oldest_first(count, |index| generation(&pages, index)) {
            summary.pages_in_use += 1;
            let mut page = self.page(index);
            let mut from = Position::START;
            while let Some(found) = page.next(&mut self.flash, from, buffer).await? {
                from = found.after;
                let Some((key, known, value)) = buffer.get(..found.len).and_then(split) else {
                    continue;
                };
                let Some(slot) = self.slot(key) else {
                    summary.unknown += 1;
                    continue;
                };
                self.known = self.known.max(known);
                self.set_place(slot, index, found.at);
                see(key, value);
            }
            let lengths = page.check_lengths(&mut self.flash, index as u16, FORMAT);
            lengths.await.map_err(|error| match error {
                amigo_pages::Error::BufferTooSmall { needed } => StoreError::Newer { needed },
                other => other.into(),
            })?;
        }
        summary.keys = self.present();
        self.known = self.known.max(summary.keys);
        summary.lost = self.known - summary.keys;
        self.ready = true;
        Ok(summary)
    }

    /// Like [`MapStore::open`], but tries again after an error of the flash. `pause` is as for
    /// [`super::probe::probe`]. `see` starts from the beginning again each time.
    pub async fn open_with_retries(
        &mut self,
        buffer: &mut [u8],
        mut see: impl FnMut(u16, &[u8]),
        mut pause: impl AsyncFnMut(),
    ) -> Result<Summary, F> {
        let mut tries = 1;
        loop {
            match self.open(buffer, &mut see).await {
                Err(StoreError::Flash(_)) if tries < READ_TRIES => {
                    tries += 1;
                    pause().await;
                }
                result => return result,
            }
        }
    }

    /// The last value of a key.
    pub async fn load<'b>(&mut self, key: u16, buffer: &'b mut [u8]) -> Result<Loaded<'b>, F> {
        let slot = self.slot(key).ok_or(StoreError::UnknownKey)?;
        let mut len = None;
        // If an item can no longer be read, what is left is found by reading everything again.
        for _ in 0..2 {
            self.make_ready(buffer).await?;
            let Some((index, at)) = self.place(slot) else {
                break;
            };
            let found = self.page(index).next(&mut self.flash, at, buffer).await?;
            if let Some(found) = found
                && found.at == at
                && let Some((found_key, ..)) = buffer.get(..found.len).and_then(split)
                && found_key == key
            {
                len = Some(found.len);
                break;
            }
            self.ready = false;
        }
        let value = len.and_then(|len| buffer.get(VALUE_OFFSET..len));
        Ok(match value {
            Some(value) => Loaded::Found(value),
            None if self.ready && self.known == self.present() => Loaded::NeverWritten,
            None => Loaded::Lost,
        })
    }

    /// Shows the last value of each key, in no special order.
    pub async fn visit(
        &mut self,
        buffer: &mut [u8],
        mut see: impl FnMut(u16, &[u8]),
    ) -> Result<(), F> {
        self.make_ready(buffer).await?;
        for index in 0..self.count()? {
            if generation(&self.pages, index) == 0 {
                continue;
            }
            let mut from = Position::START;
            while let Some((found, _)) = self.next_wanted(index, from, buffer).await? {
                from = found.after;
                if let Some((key, _, value)) = buffer.get(..found.len).and_then(split) {
                    see(key, value);
                }
            }
        }
        Ok(())
    }

    /// Saves a value. When this returns `Ok`, it was read back.
    ///
    /// Most saves write one item. When a page is full, one more page is read, and one is erased.
    /// If the store is nearly full, this can repeat for each page.
    pub async fn save(&mut self, key: u16, value: &[u8], buffer: &mut [u8]) -> Result<Saved, F> {
        let slot = self.slot(key).ok_or(StoreError::UnknownKey)?;
        self.make_ready(buffer).await?;
        let len = VALUE_OFFSET + value.len();
        if len > usize::from(self.longest) {
            return Err(StoreError::TooLong {
                max: usize::from(self.longest) - VALUE_OFFSET,
            });
        }
        let is_new = self.place(slot).is_none();
        let known = self.known.max(self.present() + u16::from(is_new));

        let current = newest(self.pages.iter().map(|page| page.generation));
        if let Some(index) = current
            && usize::from(self.page(index).tail()) + item_size(len) <= Page::room::<F>()
        {
            self.ready = false;
            let mut page = self.page(index);
            let item = join(buffer, key, known, value).ok_or(StoreError::Library)?;
            let stored = append(&mut self.flash, &mut page, item).await?;
            self.keep_tail(index, &page);
            if let Some(at) = stored {
                self.known = known;
                self.set_place(slot, index, at);
                self.ready = true;
                return Ok(self.saved());
            }
        }

        let given_up = self.empty_oldest(buffer).await?;
        // If this fails, the values that would be given up are still there.
        self.ready &= given_up == 0;
        let last_source = self.find_source(slot, item_size(len), buffer).await?;
        self.ready = false;
        self.given_up = self.given_up.saturating_add(given_up);
        self.known = known;
        loop {
            let (target, source) = self.next_step()?;
            let is_last = source == last_source;
            let new = is_last.then_some((slot, key, value));
            self.build(target, source, new, buffer).await?;
            if is_last {
                self.ready = true;
                return Ok(self.saved());
            }
        }
    }

    fn saved(&mut self) -> Saved {
        Saved {
            given_up: core::mem::take(&mut self.given_up),
        }
    }

    /// Erases everything, and forgets every key. Not for repairs: a store repairs itself page by
    /// page. After an error, some pages may be left.
    pub async fn erase(&mut self) -> Result<(), F> {
        self.ready = false;
        self.given_up = 0;
        for index in 0..self.count()? {
            let start = address::<F>(index);
            let end = start + F::ERASE_SIZE as u32;
            let erased = self.flash.erase(start, end).await;
            erased.map_err(StoreError::Flash)?;
        }
        Ok(())
    }

    /// To look at the flash before the store is opened.
    pub(super) fn flash(&mut self) -> &mut F {
        &mut self.flash
    }

    /// Gives the flash back.
    pub fn close(self) -> F {
        self.flash
    }

    // ---- Pages ----

    /// The page to build next, and the one that must give up its values so that a page can be
    /// erased after that. There is none as long as another page is free.
    fn next_step(&self) -> Result<(usize, Option<usize>), F> {
        let count = self.count()?;
        let is_free = |index: &usize| generation(&self.pages, *index) == 0;
        let mut in_use = oldest_first(count, |index| generation(&self.pages, index));
        let current = newest(self.pages.iter().map(|page| page.generation));
        let target = in_turn(current, count)
            .find(is_free)
            .or_else(|| in_use.next())
            .ok_or(StoreError::Library)?;
        let another = (0..count).any(|index| index != target && is_free(&index));
        Ok((target, if another { None } else { in_use.next() }))
    }

    /// The first page that leaves enough room in a new page for an item of `size`, if its values
    /// go there except that of `slot`. The pages before it must give up theirs first.
    async fn find_source(
        &mut self,
        slot: usize,
        size: usize,
        buffer: &mut [u8],
    ) -> Result<Option<usize>, F> {
        let (_, Some(first)) = self.next_step()? else {
            return Ok(None);
        };
        let from = generation(&self.pages, first);
        let pages = self.pages;
        let in_use = oldest_first(self.count()?, |index| generation(&pages, index));
        for index in in_use.filter(|index| generation(&pages, *index) >= from) {
            let mut needed = size;
            let mut from = Position::START;
            while let Some((found, other)) = self.next_wanted(index, from, buffer).await? {
                from = found.after;
                if other != slot {
                    needed += item_size(found.len);
                }
            }
            if needed <= Page::room::<F>() {
                return Ok(Some(index));
            }
        }
        Err(StoreError::Full)
    }

    /// Fills a page and then takes it into use.
    async fn build(
        &mut self,
        target: usize,
        source: Option<usize>,
        new: Option<(usize, u16, &[u8])>,
        buffer: &mut [u8],
    ) -> Result<(), F> {
        if self
            .key_page
            .iter()
            .any(|page| usize::from(*page) == target)
        {
            return Err(StoreError::Library);
        }
        let last = self.pages.iter().map(|page| page.generation).max();
        let generation = last.unwrap_or(0).max(Head::FIRST_GENERATION - 1) + 1;
        if let Some(state) = self.pages.get_mut(target) {
            *state = FREE;
        }
        let start = address::<F>(target);
        let head = Head {
            generation,
            page: target as u16,
            longest: self.longest,
            words: [0; 5],
        };
        let page = Page::prepare(&mut self.flash, start, FORMAT, &head).await?;
        let mut page = page.ok_or(StoreError::NotWritten)?;

        if let Some(source) = source {
            let mut from = Position::START;
            while let Some((found, slot)) = self.next_wanted(source, from, buffer).await? {
                from = found.after;
                if new.is_some_and(|(new, ..)| new == slot) {
                    continue;
                }
                let item = buffer.get_mut(..found.len).ok_or(StoreError::Library)?;
                set_known(item, self.known);
                let at = fill(&mut self.flash, &mut page, item).await?;
                self.set_place(slot, target, at);
            }
        }
        if let Some((slot, key, value)) = new {
            let item = join(buffer, key, self.known, value).ok_or(StoreError::Library)?;
            let at = fill(&mut self.flash, &mut page, item).await?;
            self.set_place(slot, target, at);
        }

        // The page is complete. If this fails, one copy of the head may be good, and then the page
        // counts. The next operation reads all heads again, so the page after it gets a higher
        // generation.
        let page = page.take_into_use(&mut self.flash).await?;
        let page = page.ok_or(StoreError::NotWritten)?;
        if let Some(state) = self.pages.get_mut(target) {
            state.generation = generation;
        }
        self.keep_tail(target, &page);
        Ok(())
    }

    /// Without a free page, nothing that counts is in the oldest one, unless a newer copy was
    /// damaged. Then what counts now is an older value. It goes to the newest page if there is
    /// room, and is given up otherwise, because the store could never save again. Returns how many
    /// were given up.
    async fn empty_oldest(&mut self, buffer: &mut [u8]) -> Result<u32, F> {
        let count = self.count()?;
        if (0..count).any(|index| generation(&self.pages, index) == 0) {
            return Ok(0);
        }
        let pages = self.pages;
        let oldest = oldest_first(count, |index| generation(&pages, index)).next();
        let current = newest(pages.iter().map(|page| page.generation));
        let (Some(oldest), Some(current)) = (oldest, current) else {
            return Err(StoreError::Library);
        };
        let mut given_up = 0;
        let mut from = Position::START;
        while let Some((found, slot)) = self.next_wanted(oldest, from, buffer).await? {
            self.ready = false;
            from = found.after;
            let mut page = self.page(current);
            let item = buffer.get(..found.len).ok_or(StoreError::Library)?;
            let stored = append(&mut self.flash, &mut page, item).await?;
            self.keep_tail(current, &page);
            match stored {
                Some(at) => self.set_place(slot, current, at),
                None => {
                    given_up += 1;
                    if let Some(page) = self.key_page.get_mut(slot) {
                        *page = NONE;
                    }
                }
            }
        }
        self.ready = true;
        Ok(given_up)
    }

    /// The next item of a page that is the last one of its key, and the slot of the key.
    async fn next_wanted(
        &mut self,
        index: usize,
        from: Position,
        buffer: &mut [u8],
    ) -> Result<Option<(amigo_pages::Found, usize)>, F> {
        let mut page = self.page(index);
        let mut from = from;
        while let Some(found) = page.next(&mut self.flash, from, buffer).await? {
            from = found.after;
            let key = buffer.get(..found.len).and_then(split);
            if let Some(slot) = key.and_then(|(key, ..)| self.slot(key))
                && self.place(slot) == Some((index, found.at))
            {
                return Ok(Some((found, slot)));
            }
        }
        Ok(None)
    }

    async fn make_ready(&mut self, buffer: &mut [u8]) -> Result<(), F> {
        if !self.ready {
            self.open(buffer, |_, _| {}).await?;
        }
        let needed = usize::from(self.longest);
        if buffer.len() < needed {
            return Err(StoreError::BufferTooSmall { needed });
        }
        Ok(())
    }

    fn count(&self) -> Result<usize, F> {
        let count = self.flash.capacity() / F::ERASE_SIZE;
        let keys: usize = self.keys.iter().map(ExactSizeIterator::len).sum();
        let suits = Page::supports::<F>()
            && (2..=PAGES).contains(&count)
            && count < usize::from(NONE)
            && keys <= KEYS;
        if suits {
            Ok(count)
        } else {
            Err(StoreError::BadLayout)
        }
    }

    fn page(&self, index: usize) -> Page {
        let tail = self.pages.get(index).map_or(0, |page| page.tail);
        Page::restore(address::<F>(index), tail, self.longest)
    }

    fn keep_tail(&mut self, index: usize, page: &Page) {
        if let Some(state) = self.pages.get_mut(index) {
            state.tail = page.tail();
        }
    }

    // ---- Keys ----

    /// Where the key is in the arrays.
    fn slot(&self, key: u16) -> Option<usize> {
        let mut before = 0;
        for range in self.keys {
            if range.contains(&key) {
                return Some(before + usize::from(key - range.start));
            }
            before += range.len();
        }
        None
    }

    fn place(&self, slot: usize) -> Option<(usize, Position)> {
        let page = self.key_page.get(slot).filter(|page| **page != NONE)?;
        Some((usize::from(*page), *self.key_at.get(slot)?))
    }

    fn set_place(&mut self, slot: usize, page: usize, position: Position) {
        if let (Some(key_page), Some(at)) = (self.key_page.get_mut(slot), self.key_at.get_mut(slot))
        {
            *key_page = page as u8;
            *at = position;
        }
    }

    fn present(&self) -> u16 {
        self.key_page.iter().filter(|page| **page != NONE).count() as u16
    }
}

fn generation(pages: &[PageState], index: usize) -> u32 {
    pages.get(index).map_or(0, |page| page.generation)
}

fn address<F: MultiwriteNorFlash>(index: usize) -> u32 {
    (index * F::ERASE_SIZE) as u32
}

async fn append<F: MultiwriteNorFlash>(
    flash: &mut F,
    page: &mut Page,
    item: &[u8],
) -> Result<Option<Position>, F> {
    for _ in 0..APPEND_TRIES {
        if let Append::Stored(at) = page.append(flash, item).await? {
            return Ok(Some(at));
        }
    }
    Ok(None)
}

/// Like [`append`], for a page that must be complete before it is taken into use.
async fn fill<F: MultiwriteNorFlash>(
    flash: &mut F,
    page: &mut NewPage<HEADS_SIZE>,
    item: &[u8],
) -> Result<Position, F> {
    for _ in 0..APPEND_TRIES {
        if let Append::Stored(at) = page.append(flash, item).await? {
            return Ok(at);
        }
    }
    Err(StoreError::NotWritten)
}

fn split(item: &[u8]) -> Option<(u16, u16, &[u8])> {
    let ([a, b, c, d], value) = item.split_first_chunk()?;
    let (key, known) = (u16::from_le_bytes([*a, *b]), u16::from_le_bytes([*c, *d]));
    Some((key, known, value))
}

fn join<'b>(buffer: &'b mut [u8], key: u16, known: u16, value: &[u8]) -> Option<&'b [u8]> {
    let item = buffer.get_mut(..VALUE_OFFSET + value.len())?;
    let (head, rest) = item.split_first_chunk_mut::<2>()?;
    *head = key.to_le_bytes();
    rest.get_mut(2..)?.copy_from_slice(value);
    set_known(item, known);
    Some(item)
}

fn set_known(item: &mut [u8], known: u16) {
    if let Some(field) = item.get_mut(2..VALUE_OFFSET) {
        field.copy_from_slice(&known.to_le_bytes());
    }
}
