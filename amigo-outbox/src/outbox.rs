//! Which pages are in use, and the operations on records.

use core::fmt;
use core::ops::Range;

use embedded_storage_async::nor_flash::MultiwriteNorFlash;

use crate::Seq;
use crate::format::{
    ABSENT, FIRST_GENERATION, HEAD_SIZE, HEADS, Head, Mark, NOTES, RECORD_HEADER, RESCUED,
    RecordHeader, SLOTS, STATES, SlotState,
};
use crate::numbers::{self, Numbers};
use crate::page::{self, Append, Place, Step, item_size, page_room};
use crate::policy::FullPolicy;

/// Pages of records that are needed: one being filled, and one free to thin into.
const MIN_PAGES: usize = 2;
const WORD: usize = 4;
/// Tries to write a record to one page, if the flash holds something else afterwards.
const APPEND_TRIES: usize = 3;

/// Why an operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error<E> {
    /// The flash driver returned an error. The outbox reads the flash again before its next
    /// operation, so it can be used further. After a failed `push`, the record may be there.
    Flash(E),
    /// The flash took a write, but holds something else.
    NotWritten,
    /// No room, and the policy refuses new records.
    Full,
    /// The record does not fit the buffer of the outbox, or a page.
    TooLong {
        /// Longest record possible.
        max: usize,
    },
    /// A stored record is longer than the buffer.
    BufferTooSmall {
        /// Size that is enough for this record.
        needed: usize,
    },
    /// The range does not suit: not whole pages of flash, fewer than 4 of them, more than
    /// `PAGES` + 2, or a flash with other sizes than this crate supports.
    BadLayout,
    /// All 4 billion numbers have been used.
    OutOfNumbers,
    /// `sequential-storage` failed in a way that is not expected.
    Library,
}

impl<E: fmt::Debug> fmt::Display for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flash(error) => write!(f, "flash error: {error:?}"),
            Self::NotWritten => f.write_str("the flash did not keep what was written"),
            Self::Full => f.write_str("full"),
            Self::TooLong { max } => write!(f, "longer than {max} bytes"),
            Self::BufferTooSmall { needed } => write!(f, "the buffer needs {needed} bytes"),
            Self::BadLayout => f.write_str("the flash range does not suit"),
            Self::OutOfNumbers => f.write_str("all numbers have been used"),
            Self::Library => f.write_str("unexpected error in the storage library"),
        }
    }
}

impl<E: fmt::Debug> core::error::Error for Error<E> {}

/// A record that is waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record<'a> {
    /// Its number, for [`Outbox::confirm`].
    pub seq: Seq,
    /// As given to `push`.
    pub time: Option<u32>,
    /// How many times it was kept when others were removed.
    pub level: u8,
    /// As given to `push`.
    pub bytes: &'a [u8],
}

/// Totals are since the flash was first used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Records not yet confirmed.
    pub waiting: u32,
    /// Lowest number that is waiting.
    pub oldest: Option<Seq>,
    /// Highest number that is waiting.
    pub newest: Option<Seq>,
    /// Records removed to make space.
    pub removed: u32,
    /// Records lost to damaged flash. If a whole page was lost, all of its records count,
    /// because it cannot be known which were confirmed. Damage that happens while running is
    /// counted at the next start, or earlier if it is noticed.
    pub damaged: u32,
}

/// What is known about a page of records without reading it.
#[derive(Debug, Clone, Copy)]
struct PageInfo {
    generation: u32,
    /// Lowest and highest number waiting in it.
    low: u32,
    high: u32,
    tail: u16,
    /// Records waiting in it.
    live: u8,
    /// It could not be erased or written. Tried again after the next scan.
    bad: bool,
}

impl PageInfo {
    const EMPTY: Self = Self {
        generation: ABSENT,
        low: u32::MAX,
        high: 0,
        tail: 0,
        live: 0,
        bad: false,
    };

    fn add(&mut self, seq: Seq) {
        self.low = self.low.min(seq.0);
        self.high = self.high.max(seq.0);
        self.live = self.live.saturating_add(1);
    }

    fn may_hold(&self, seq: Seq) -> bool {
        self.live > 0 && (self.low..=self.high).contains(&seq.0)
    }
}

/// The page being filled.
#[derive(Debug, Clone, Copy)]
struct Current {
    index: usize,
    /// Slots that hold or held a record.
    used: u32,
    next_slot: usize,
    /// Bytes left. 0 if nothing more may be written, for any reason.
    room: usize,
}

/// Slots of one page, as a set.
type Slots = u128;

fn slot_bit(slot: usize) -> Slots {
    1 << slot
}

/// Records in flash that stay until they are confirmed. See the [crate documentation](crate).
///
/// - `F`: the flash. Reads and writes are of at least 4 bytes, at multiples of 4. Bits that are
///   still 1 must be writable later in a word that has been written.
/// - `P`: what to do when it is full.
/// - `PAGES`: at least the number of flash pages, less 2. Each costs 16 bytes of RAM.
/// - `BUFFER`: at least the longest record plus 12, rounded up to a multiple of 4.
///
/// A future may be dropped before it finishes. The next operation then reads the flash again.
#[derive(Debug)]
pub struct Outbox<F, P, const PAGES: usize, const BUFFER: usize> {
    flash: F,
    policy: P,
    numbers: Numbers,
    /// Address of the first page of records.
    start: u32,
    page_count: usize,
    pages: [PageInfo; PAGES],
    buffer: [u8; BUFFER],
    current: Option<Current>,
    /// What the next head must build on.
    base: Head,
    /// Set if a note has already announced this page as the next one.
    announced: Option<usize>,
    removed: u32,
    damaged: u32,
    /// An operation did not finish, so the fields above may differ from the flash.
    stale: bool,
}

impl<F, P, const PAGES: usize, const BUFFER: usize> Outbox<F, P, PAGES, BUFFER>
where
    F: MultiwriteNorFlash,
    P: FullPolicy,
{
    /// Longest record that can be stored.
    pub const MAX_RECORD: usize = Self::LONGEST_ITEM.saturating_sub(RECORD_HEADER);

    const LONGEST_ITEM: usize = {
        let buffer = BUFFER / WORD * WORD;
        let page = (page_room::<F>() - page::ITEM_OVERHEAD) / WORD * WORD;
        if buffer < page { buffer } else { page }
    };

    const SUPPORTED: bool = F::ERASE_SIZE >= 1024
        && F::ERASE_SIZE <= 32768
        && WORD.is_multiple_of(F::WRITE_SIZE)
        && WORD.is_multiple_of(F::READ_SIZE)
        && BUFFER >= RECORD_HEADER + WORD;

    /// Reads everything once, and completes what a power cut interrupted. It never erases.
    ///
    /// `range` must have been erased, or used by an outbox with this same range.
    pub async fn open(flash: F, range: Range<u32>, policy: P) -> Result<Self, Error<F::Error>> {
        if !Self::SUPPORTED {
            return Err(Error::BadLayout);
        }
        let page_size = F::ERASE_SIZE as u32;
        let numbers_size = numbers::PAGES * page_size;
        let fits = range.start.is_multiple_of(page_size)
            && range.end.is_multiple_of(page_size)
            && range.end as usize <= flash.capacity();
        let page_count = range
            .end
            .checked_sub(range.start)
            .and_then(|size| size.checked_sub(numbers_size))
            .map_or(0, |size| (size / page_size) as usize);
        if !fits || !(MIN_PAGES..=PAGES).contains(&page_count) || page_count > usize::from(u16::MAX)
        {
            return Err(Error::BadLayout);
        }

        let mut outbox = Self {
            flash,
            policy,
            numbers: Numbers::new::<F>(range.start),
            start: range.start + numbers_size,
            page_count,
            pages: [PageInfo::EMPTY; PAGES],
            buffer: [0; BUFFER],
            current: None,
            base: Head::BEFORE_FIRST,
            announced: None,
            removed: 0,
            damaged: 0,
            stale: true,
        };
        outbox.scan().await?;
        Ok(outbox)
    }

    /// Gives the flash back.
    pub fn close(self) -> F {
        self.flash
    }

    /// The policy, for example to change it.
    pub fn policy_mut(&mut self) -> &mut P {
        &mut self.policy
    }

    /// Needs no flash access.
    pub fn stats(&self) -> Stats {
        let mut stats = Stats {
            removed: self.removed,
            damaged: self.damaged,
            ..Stats::default()
        };
        for info in self.pages.iter().filter(|info| info.live > 0) {
            let (low, high) = (Seq(info.low), Seq(info.high));
            stats.waiting += u32::from(info.live);
            stats.oldest = Some(stats.oldest.map_or(low, |oldest| oldest.min(low)));
            stats.newest = Some(stats.newest.map_or(high, |newest| newest.max(high)));
        }
        stats
    }

    /// Stores a record. `Ok` means that it is in flash.
    ///
    /// When a page is full this erases another, and when the outbox is full it first removes
    /// records, as the policy says.
    pub async fn push(&mut self, time: Option<u32>, bytes: &[u8]) -> Result<Seq, Error<F::Error>> {
        if bytes.len() > Self::MAX_RECORD {
            return Err(Error::TooLong {
                max: Self::MAX_RECORD,
            });
        }
        self.begin().await?;
        let result = self.push_inner(time, bytes).await;
        self.end(result)
    }

    /// The waiting record with the lowest number above `seq`, or `None`. Start with
    /// [`Seq::START`]. `buffer` receives the application's bytes.
    ///
    /// This is slow, because records are not in the order of their numbers after some were
    /// removed: it reads every page that may hold the next number.
    pub async fn next_after<'b>(
        &mut self,
        seq: Seq,
        buffer: &'b mut [u8],
    ) -> Result<Option<Record<'b>>, Error<F::Error>> {
        self.refresh().await?;
        let mut best: Option<(RecordHeader, usize)> = None;
        for index in 0..self.page_count {
            let info = self.info(index);
            let better = |found: Seq, best: &Option<(RecordHeader, usize)>| {
                found > seq && best.is_none_or(|(header, _)| found < header.seq)
            };
            if info.live == 0 || info.high <= seq.0 || best.is_some_and(|(b, _)| b.seq.0 < info.low)
            {
                continue;
            }
            self.each(index, |header, bytes| {
                if better(header.seq, &best) {
                    best = Some((header, bytes.len()));
                    if let Some(target) = buffer.get_mut(..bytes.len()) {
                        target.copy_from_slice(bytes);
                    }
                }
                Step::Next
            })
            .await?;
        }
        let Some((header, len)) = best else {
            return Ok(None);
        };
        let bytes = buffer
            .get(..len)
            .ok_or(Error::BufferTooSmall { needed: len })?;
        Ok(Some(Record {
            seq: header.seq,
            time: header.time,
            level: header.level,
            bytes,
        }))
    }

    /// Marks a record as delivered, in any order. False if it is not waiting.
    pub async fn confirm(&mut self, seq: Seq) -> Result<bool, Error<F::Error>> {
        self.begin().await?;
        let result = self.confirm_inner(seq).await;
        self.end(result)
    }

    /// Confirms every record up to and including `seq`. Returns how many there were.
    pub async fn confirm_through(&mut self, seq: Seq) -> Result<u32, Error<F::Error>> {
        self.begin().await?;
        let result = self.confirm_through_inner(seq).await;
        self.end(result)
    }

    // ---- Start and end of an operation ----

    async fn refresh(&mut self) -> Result<(), Error<F::Error>> {
        if self.stale {
            self.scan().await?;
        }
        Ok(())
    }

    async fn begin(&mut self) -> Result<(), Error<F::Error>> {
        self.refresh().await?;
        self.stale = true;
        Ok(())
    }

    fn end<T>(&mut self, result: Result<T, Error<F::Error>>) -> Result<T, Error<F::Error>> {
        self.stale = !matches!(result, Ok(_) | Err(Error::Full | Error::OutOfNumbers));
        result
    }

    // ---- Operations ----

    async fn push_inner(
        &mut self,
        time: Option<u32>,
        bytes: &[u8],
    ) -> Result<Seq, Error<F::Error>> {
        let len = RECORD_HEADER + bytes.len();
        // Another page is tried if one does not take the record.
        for _ in 0..3 {
            self.make_room(item_size(len)).await?;
            let header = RecordHeader {
                seq: Seq(self.numbers.take(&mut self.flash).await?),
                time,
                level: 0,
                slot: 0,
            };
            if let Some((_, target)) = self
                .buffer
                .get_mut(..len)
                .and_then(<[u8]>::split_first_chunk_mut::<RECORD_HEADER>)
            {
                target.copy_from_slice(bytes);
            }
            if self.append(header, len).await? {
                return Ok(header.seq);
            }
        }
        Err(Error::NotWritten)
    }

    async fn confirm_inner(&mut self, seq: Seq) -> Result<bool, Error<F::Error>> {
        for index in 0..self.page_count {
            if !self.info(index).may_hold(seq) {
                continue;
            }
            let slots = self.select(index, |header| header.seq == seq).await?;
            if slots != 0 {
                self.clear(index, slots, Mark::Done).await?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn confirm_through_inner(&mut self, seq: Seq) -> Result<u32, Error<F::Error>> {
        let mut count = 0;
        for index in 0..self.page_count {
            let info = self.info(index);
            if info.live == 0 || info.low > seq.0 {
                continue;
            }
            let slots = self.select(index, |header| header.seq <= seq).await?;
            self.clear(index, slots, Mark::Done).await?;
            count += slots.count_ones();
        }
        Ok(count)
    }

    // ---- One page ----

    fn info(&self, index: usize) -> PageInfo {
        self.pages.get(index).copied().unwrap_or(PageInfo::EMPTY)
    }

    fn info_mut(&mut self, index: usize) -> Option<&mut PageInfo> {
        self.pages.get_mut(index)
    }

    fn address(&self, index: usize) -> u32 {
        self.start + (index * F::ERASE_SIZE) as u32
    }

    fn place(&self, index: usize) -> Place {
        Place {
            start: self.address(index),
            tail: self.info(index).tail,
            limit: Self::LONGEST_ITEM as u16,
            oversized: None,
        }
    }

    async fn states(&mut self, index: usize) -> Result<[SlotState; SLOTS], Error<F::Error>> {
        let mut bytes = [0; SLOTS];
        let address = self.address(index) + STATES;
        page::read(&mut self.flash, address, &mut bytes).await?;
        Ok(bytes.map(SlotState))
    }

    /// Shows each waiting record of a page to `see`. The bytes of the one it stops at are left
    /// in the buffer, and its length is returned.
    async fn each(
        &mut self,
        index: usize,
        mut see: impl FnMut(RecordHeader, &[u8]) -> Step,
    ) -> Result<Option<usize>, Error<F::Error>> {
        let states = self.states(index).await?;
        let mut place = self.place(index);
        let visited = page::visit(&mut self.flash, &mut place, &mut self.buffer, |item| {
            match RecordHeader::split(item) {
                Some((header, bytes)) if !state_of(&states, header.slot).is_gone() => {
                    see(header, bytes)
                }
                _ => Step::Next,
            }
        })
        .await?;
        Ok(visited.stopped)
    }

    /// The slots of the waiting records for which `wanted` is true.
    async fn select(
        &mut self,
        index: usize,
        mut wanted: impl FnMut(&RecordHeader) -> bool,
    ) -> Result<Slots, Error<F::Error>> {
        let mut slots = 0;
        self.each(index, |header, _| {
            if wanted(&header) {
                slots |= slot_bit(header.slot.into());
            }
            Step::Next
        })
        .await?;
        Ok(slots)
    }

    /// Changes the state of slots. If the flash does not take it, only the counts suffer.
    async fn mark(
        &mut self,
        index: usize,
        slots: Slots,
        mark: Mark,
    ) -> Result<(), Error<F::Error>> {
        let address = self.address(index) + STATES;
        for first in (0..SLOTS).step_by(WORD) {
            if (slots >> first) & 0xF == 0 {
                continue;
            }
            let address = address + first as u32;
            let mut old = [0; WORD];
            page::read(&mut self.flash, address, &mut old).await?;
            let mut new = old;
            for (slot, state) in (first..).zip(&mut new) {
                if slots & slot_bit(slot) != 0 {
                    *state = SlotState(*state).with(mark).0;
                }
            }
            if new != old {
                page::write(&mut self.flash, address, &new)
                    .await
                    .map_err(Error::Flash)?;
            }
        }
        Ok(())
    }

    /// Ends the life of waiting records. The mark comes first and decides: if the power fails
    /// before the items are cleared, the next start clears them.
    async fn clear(
        &mut self,
        index: usize,
        slots: Slots,
        mark: Mark,
    ) -> Result<(), Error<F::Error>> {
        if slots == 0 {
            return Ok(());
        }
        self.mark(index, slots, mark).await?;
        if mark == Mark::Removed {
            self.removed = self.removed.saturating_add(slots.count_ones());
        }

        let states = self.states(index).await?;
        let before = self.info(index);
        let mut after = PageInfo {
            live: 0,
            ..PageInfo::EMPTY
        };
        let mut place = self.place(index);
        let visited = page::visit(&mut self.flash, &mut place, &mut self.buffer, |item| {
            let Some((header, _)) = RecordHeader::split(item) else {
                return Step::Next;
            };
            if slots & slot_bit(header.slot.into()) != 0 {
                return Step::Clear;
            }
            if !state_of(&states, header.slot).is_gone() {
                after.add(header.seq);
            }
            Step::Next
        })
        .await?;

        let expected = u32::from(before.live).saturating_sub(slots.count_ones());
        let lost = expected.saturating_sub(after.live.into());
        self.damaged = self.damaged.saturating_add(lost);
        if let Some(info) = self.info_mut(index) {
            *info = PageInfo {
                generation: before.generation,
                tail: place.tail,
                bad: before.bad,
                ..after
            };
        }
        visited.not_cleared.map_or(Ok(()), Err)
    }

    /// Writes the record that is in the buffer to the current page, behind `header`. False if
    /// the page did not take it.
    async fn append(
        &mut self,
        mut header: RecordHeader,
        len: usize,
    ) -> Result<bool, Error<F::Error>> {
        let Some(current) = self.current else {
            return Ok(false);
        };
        header.slot = current.next_slot as u8;
        if let Some((target, _)) = self.buffer.split_first_chunk_mut::<RECORD_HEADER>() {
            *target = header.encode();
        }
        let mut place = self.place(current.index);
        let Some(item) = self.buffer.get(..len) else {
            return Ok(false);
        };
        // A spot that does not take the record is skipped by the next try.
        let mut room = current.room;
        let mut stored = false;
        for _ in 0..APPEND_TRIES {
            if room < item_size(len) {
                break;
            }
            stored = page::append(&mut self.flash, &mut place, item).await? == Append::Stored;
            if stored {
                room -= item_size(len);
                break;
            }
            room = page::room_left(&mut self.flash, &mut place).await?;
        }
        if let Some(info) = self.info_mut(current.index) {
            info.tail = place.tail;
        }
        if !stored {
            self.current = Some(Current { room: 0, ..current });
            return Ok(false);
        }
        self.mark(current.index, slot_bit(current.next_slot), Mark::Stored)
            .await?;
        if let Some(info) = self.info_mut(current.index) {
            info.add(header.seq);
        }
        self.current = Some(Current {
            used: current.used + 1,
            next_slot: current.next_slot + 1,
            room,
            ..current
        });
        Ok(true)
    }

    /// Writes nothing more to the current page.
    fn seal(&mut self) {
        if let Some(current) = &mut self.current {
            current.room = 0;
        }
    }

    // ---- Space ----

    fn is_current(&self, index: usize) -> bool {
        self.current.is_some_and(|current| current.index == index)
    }

    fn is_free(&self, index: usize) -> bool {
        let info = self.info(index);
        info.live == 0 && !info.bad && !self.is_current(index)
    }

    fn free_pages(&self) -> usize {
        (0..self.page_count).filter(|i| self.is_free(*i)).count()
    }

    /// The page of waiting records that was opened first, besides the current one.
    fn oldest_page(&self) -> Option<usize> {
        (0..self.page_count)
            .filter(|index| !self.is_current(*index) && self.info(*index).live > 0)
            .min_by_key(|index| self.info(*index).generation)
    }

    /// Bytes and slots left in the current page.
    fn room(&self) -> (usize, usize) {
        self.current
            .map_or((0, 0), |c| (c.room, SLOTS.saturating_sub(c.next_slot)))
    }

    /// Makes the current page have room for an item of `need` bytes.
    ///
    /// At least one page stays free, so that there is always a place to copy records to. Only
    /// while thinning, or after a power cut then, is there none.
    async fn make_room(&mut self, need: usize) -> Result<(), Error<F::Error>> {
        let mut replaced = false;
        // Each turn opens or frees a page. This is more than can be necessary.
        for _ in 0..2 * self.page_count + 2 {
            let (room, slots) = self.room();
            let fits = room >= need && slots > 0;
            let free = self.free_pages();
            let refuse = self.policy.refuse_new();
            if free == 0
                && !refuse
                && let Some(oldest) = self.oldest_page()
            {
                self.thin(oldest, need).await?;
                continue;
            }
            if fits {
                return Ok(());
            }
            let current_is_live = self.current.is_some_and(|c| self.info(c.index).live > 0);
            if refuse && (free == 0 || (free == 1 && current_is_live)) {
                return Err(Error::Full);
            }
            if let Err(error) = self.open_page().await {
                // The only free page is bad. The oldest records must go to replace it, unless
                // the fault is not in that page alone: then nothing would be gained.
                let one_bad_page = !refuse && !replaced && self.free_pages() == 0;
                if !one_bad_page || !self.numbers.can_erase(&mut self.flash).await {
                    return Err(error);
                }
                replaced = true;
            }
        }
        Err(Error::NotWritten)
    }

    /// Empties a page: the policy chooses what is copied to the current page. If that
    /// would leave less than `need`, the oldest records go too.
    async fn thin(&mut self, oldest: usize, need: usize) -> Result<(), Error<F::Error>> {
        let (room, slots) = self.room();
        let (room, slots) = match (room.checked_sub(need), slots.checked_sub(1)) {
            (Some(room), Some(slots)) => (room, slots),
            _ => (room, slots),
        };

        let states = self.states(oldest).await?;
        let mut place = self.place(oldest);
        let (mut all, mut keep, mut size): (Slots, Slots, usize) = (0, 0, 0);
        let Self {
            flash,
            policy,
            buffer,
            ..
        } = self;
        page::visit(flash, &mut place, buffer, |item| {
            if let Some((header, bytes)) = RecordHeader::split(item)
                && !state_of(&states, header.slot).is_gone()
            {
                let bit = slot_bit(header.slot.into());
                all |= bit;
                if policy.keep(&header.info(bytes.len())) {
                    keep |= bit;
                    size += item_size(item.len());
                }
            }
            Step::Next
        })
        .await?;

        while keep != 0 && (size > room || keep.count_ones() as usize > slots) {
            let mut first: Option<(RecordHeader, usize)> = None;
            self.each(oldest, |header, bytes| {
                if keep & slot_bit(header.slot.into()) != 0
                    && first.is_none_or(|(first, _)| header.seq < first.seq)
                {
                    first = Some((header, item_size(RECORD_HEADER + bytes.len())));
                }
                Step::Next
            })
            .await?;
            let Some((header, item)) = first else {
                break;
            };
            keep &= !slot_bit(header.slot.into());
            size = size.saturating_sub(item);
        }
        self.clear(oldest, all & !keep, Mark::Removed).await?;

        // One at a time, so that a power cut leaves at most one record twice: the last one
        // written. The next start finds it there.
        while keep != 0 {
            let mut found = None;
            let len = self
                .each(oldest, |header, _| {
                    if keep & slot_bit(header.slot.into()) == 0 {
                        return Step::Next;
                    }
                    found = Some(header);
                    Step::Stop
                })
                .await?;
            let (Some(header), Some(len)) = (found, len) else {
                break;
            };
            let bit = slot_bit(header.slot.into());
            let copy = RecordHeader {
                level: header.level.saturating_add(1),
                ..header
            };
            if !self.append(copy, len).await? {
                // The caller calls this again, and it makes do with the room there is.
                return Ok(());
            }
            self.clear(oldest, bit, Mark::Done).await?;
            keep &= !bit;
        }

        // Records that became unreadable meanwhile must not hold on to the page.
        if self.info(oldest).live > 0 {
            let live = self.select(oldest, |_| true).await?;
            if live != 0 {
                return Err(Error::Library);
            }
            let info = self.info(oldest);
            self.damaged = self.damaged.saturating_add(info.live.into());
            if let Some(info) = self.info_mut(oldest) {
                info.live = 0;
            }
        }
        Ok(())
    }

    /// Erases a free page and makes it the current one.
    async fn open_page(&mut self) -> Result<(), Error<F::Error>> {
        let mut error = Error::NotWritten;
        while let Some(index) = self.next_free_page() {
            match self.try_open_page(index).await {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(cause) => error = cause,
            }
            self.abandon(index).await?;
            if let Some(info) = self.info_mut(index) {
                info.bad = true;
            }
        }
        Err(error)
    }

    /// A page that was not erased still has its counts, so they must not be in the total too.
    async fn abandon(&mut self, index: usize) -> Result<(), Error<F::Error>> {
        if self.announced != Some(index) {
            return Ok(());
        }
        if let Some(head) = self.read_head(index, HEADS).await?
            && usize::from(head.page) == index
            && head.generation < self.base.generation
        {
            let tally = Tally::of(&self.states(index).await?, 0);
            self.base.recycled = self.base.recycled.saturating_sub(tally.used);
            self.base.removed = self.base.removed.saturating_sub(tally.removed);
            self.base.damaged = self.base.damaged.saturating_sub(tally.damaged);
            if let Some(info) = self.info_mut(index) {
                info.generation = head.generation;
            }
        }
        Ok(())
    }

    /// In turn, so that pages wear evenly.
    fn next_free_page(&self) -> Option<usize> {
        let first = self.current.map_or(0, |current| current.index + 1);
        self.announced
            .into_iter()
            .chain((0..self.page_count).map(|offset| (first + offset) % self.page_count.max(1)))
            .find(|index| self.is_free(*index))
    }

    async fn try_open_page(&mut self, index: usize) -> Result<bool, Error<F::Error>> {
        if self.announced != Some(index) {
            let mut next = self.base;
            if let Some(current) = self.current
                && self.announced.is_none()
            {
                next.used = next.used.saturating_add(current.used);
            }
            next.generation = next.generation.saturating_add(1);
            next.page = index as u16;
            next.numbers = self.numbers.limit();
            next.longest = Self::LONGEST_ITEM as u16;
            if self.info(index).generation != ABSENT {
                let tally = Tally::of(&self.states(index).await?, 0);
                next.recycled = next.recycled.saturating_add(tally.used);
                next.removed = next.removed.saturating_add(tally.removed);
                next.damaged = next.damaged.saturating_add(tally.damaged);
            }
            if let Some(current) = self.current {
                self.write_note(current.index, &next).await?;
            }
            self.seal();
            self.base = next;
            self.announced = Some(index);
            if let Some(info) = self.info_mut(index) {
                info.generation = ABSENT;
            }
        }

        let start = self.address(index);
        let end = start + F::ERASE_SIZE as u32;
        self.flash.erase(start, end).await.map_err(Error::Flash)?;
        let head = self.base.encode();
        for offset in HEADS {
            if !page::write(&mut self.flash, start + offset, &head)
                .await
                .map_err(Error::Flash)?
            {
                return Ok(false);
            }
        }
        let generation = self.base.generation;
        if let Some(info) = self.info_mut(index) {
            *info = PageInfo {
                generation,
                ..PageInfo::EMPTY
            };
        }
        self.announced = None;
        self.current = Some(Current {
            index,
            used: 0,
            next_slot: 0,
            room: page_room::<F>(),
        });
        Ok(true)
    }

    /// Without a free place for it, the page is erased all the same: only the counts would be
    /// wrong if the power failed at that moment.
    async fn write_note(&mut self, index: usize, next: &Head) -> Result<(), Error<F::Error>> {
        for offset in NOTES {
            let address = self.address(index) + offset;
            let mut old = [0; HEAD_SIZE as usize];
            page::read(&mut self.flash, address, &mut old).await?;
            // Blank, or torn by a power cut while this same note was written.
            let bytes = next.encode();
            let fits = old.iter().zip(&bytes).all(|(old, new)| old & new == *new);
            if fits
                && page::write(&mut self.flash, address, &bytes)
                    .await
                    .map_err(Error::Flash)?
            {
                break;
            }
        }
        Ok(())
    }

    // ---- Reading everything ----

    /// Learns the state from the flash, and completes interrupted operations. These repairs may
    /// fail without harm, so that records can still be read from flash that no longer takes
    /// writes.
    async fn scan(&mut self) -> Result<(), Error<F::Error>> {
        self.stale = true;
        self.pages = [PageInfo::EMPTY; PAGES];
        self.current = None;
        self.announced = None;

        let mut newest: Option<(usize, Head)> = None;
        for index in 0..self.page_count {
            let Some(head) = self.read_head(index, HEADS).await? else {
                continue;
            };
            if usize::from(head.page) != index {
                continue;
            }
            if let Some(info) = self.info_mut(index) {
                info.generation = head.generation;
            }
            if newest.is_none_or(|(_, newest)| head.generation > newest.generation) {
                newest = Some((index, head));
            }
        }
        self.base = newest.map_or(Head::BEFORE_FIRST, |(_, head)| head);
        let mut noted = None;
        if let Some((index, _)) = newest {
            for offset in NOTES {
                let note = self.read_head(index, [offset; 2]).await?;
                if note.map(|note| note.generation) > noted.map(|note: Head| note.generation) {
                    noted = note;
                }
            }
        }

        let mut sum = Tally::default();
        let mut last_written: Option<(u32, usize, RecordHeader)> = None;
        for index in 0..self.page_count {
            let noted = noted.is_some_and(|note| usize::from(note.page) == index);
            let (tally, last) = self.scan_page(index, noted).await?;
            sum.add(&tally);
            if newest.is_some_and(|(newest, _)| newest == index) {
                self.current = Some(Current {
                    index,
                    used: tally.used,
                    next_slot: tally.next_slot,
                    room: 0,
                });
            }
            let generation = self.info(index).generation;
            if let Some(last) = last
                && last_written.is_none_or(|(newest, ..)| generation > newest)
            {
                last_written = Some((generation, index, last));
            }
        }

        let mut used = self.base.used;
        if let Some(note) = noted {
            self.base = note;
            used = note.used;
            let page = usize::from(note.page);
            if page < self.page_count && self.info(page).live == 0 {
                self.announced = Some(page);
            }
        } else if let Some(current) = self.current {
            used = used.saturating_add(current.used);
            let mut place = self.place(current.index);
            let room = page::room_left(&mut self.flash, &mut place).await?;
            self.current = Some(Current { room, ..current });
        }
        let missing = used
            .saturating_sub(self.base.recycled)
            .saturating_sub(sum.used);
        self.removed = self.base.removed.saturating_add(sum.removed);
        self.damaged = self
            .base
            .damaged
            .saturating_add(sum.damaged)
            .saturating_add(missing);

        if let Some((_, index, header)) = last_written
            && header.level > 0
        {
            self.clear_original(index, header.seq).await?;
        }
        self.load_numbers().await?;
        self.stale = false;
        Ok(())
    }

    /// The first valid one of two.
    async fn read_head(
        &mut self,
        index: usize,
        offsets: [u32; 2],
    ) -> Result<Option<Head>, Error<F::Error>> {
        let start = self.address(index);
        for offset in offsets {
            let mut bytes = [0; HEAD_SIZE as usize];
            page::read(&mut self.flash, start + offset, &mut bytes).await?;
            if let Some(head) = Head::decode(&bytes) {
                return Ok(Some(head));
            }
        }
        Ok(None)
    }

    /// Returns the counts, and the waiting record that was written last. `noted` means that the
    /// page was about to be erased.
    async fn scan_page(
        &mut self,
        index: usize,
        noted: bool,
    ) -> Result<(Tally, Option<RecordHeader>), Error<F::Error>> {
        let mut states = self.states(index).await?;
        let mut info = self.info(index);
        if info.generation == ABSENT && !states.iter().any(|state| state.is_used()) {
            return Ok((Tally::default(), None));
        }

        let mut place = self.place(index);
        place.tail = page::find_tail(&mut self.flash, place.start).await?;
        let mut live: Slots = 0;
        let mut last = None;
        page::visit(&mut self.flash, &mut place, &mut self.buffer, |item| {
            let Some((header, _)) = RecordHeader::split(item) else {
                return Step::Next;
            };
            if state_of(&states, header.slot).is_gone() {
                return Step::Clear;
            }
            live |= slot_bit(header.slot.into());
            info.add(header.seq);
            last = Some(header);
            Step::Next
        })
        .await?;
        info.tail = place.tail;
        // It is a record only if an outbox with a larger buffer filled this page.
        if let Some(length) = place.oversized
            && let Some(head) = self.read_head(index, HEADS).await?
            && length <= head.longest
        {
            return Err(Error::BufferTooSmall {
                needed: head.longest.into(),
            });
        }

        if live == 0 && (noted || info.generation == ABSENT) {
            if let Some(info) = self.info_mut(index) {
                *info = PageInfo::EMPTY;
            }
            return Ok((Tally::default(), None));
        }
        if info.generation == ABSENT {
            info.generation = RESCUED;
        }
        if let Some(target) = self.info_mut(index) {
            *target = info;
        }

        let mut repairs: [(Mark, Slots); 3] =
            [(Mark::Stored, 0), (Mark::Done, 0), (Mark::Removed, 0)];
        for (slot, state) in states.iter_mut().enumerate() {
            for &mut (mark, ref mut slots) in &mut repairs {
                let wanted = match mark {
                    Mark::Stored => live & slot_bit(slot) != 0,
                    Mark::Done | Mark::Removed => state.has(mark),
                };
                if wanted && state.with(mark).0 != state.0 {
                    *slots |= slot_bit(slot);
                    *state = state.with(mark);
                }
            }
        }
        for (mark, slots) in repairs {
            // May fail without harm.
            let _ = self.mark(index, slots, mark).await;
        }
        Ok((Tally::of(&states, live), last))
    }

    /// A power cut while thinning can leave a record in its old and its new page.
    async fn clear_original(&mut self, copy: usize, seq: Seq) -> Result<(), Error<F::Error>> {
        for index in 0..self.page_count {
            if index == copy || !self.info(index).may_hold(seq) {
                continue;
            }
            let slots = self.select(index, |header| header.seq == seq).await?;
            // May fail without harm.
            let _ = self.clear(index, slots, Mark::Done).await;
        }
        Ok(())
    }

    async fn load_numbers(&mut self) -> Result<(), Error<F::Error>> {
        let reserved = self.numbers.load(&mut self.flash, &mut self.buffer).await?;
        let mut next = reserved.unwrap_or(1);
        // A damaged reservation is not reported, so what the pages of records show counts too:
        // since the current page was opened, each of its records may have needed a block.
        if let Some(current) = self.current {
            let blocks = (current.used + 1).saturating_mul(numbers::BLOCK);
            next = next.max(self.base.numbers.saturating_add(blocks));
        }
        if let Some(newest) = self.stats().newest {
            let margin = if reserved.is_some() {
                1
            } else {
                numbers::BLOCK
            };
            next = next.max(newest.0.saturating_add(margin));
        }
        self.numbers.start_at(next);
        Ok(())
    }
}

fn state_of(states: &[SlotState; SLOTS], slot: u8) -> SlotState {
    states
        .get(usize::from(slot))
        .copied()
        .unwrap_or(SlotState::UNUSED)
}

/// Counts for one or more pages.
#[derive(Debug, Clone, Copy, Default)]
struct Tally {
    used: u32,
    removed: u32,
    damaged: u32,
    next_slot: usize,
}

impl Tally {
    /// `live` are the slots whose record can be read.
    fn of(states: &[SlotState; SLOTS], live: Slots) -> Self {
        let mut tally = Self::default();
        for (slot, state) in states.iter().enumerate() {
            if !state.is_used() {
                continue;
            }
            tally.used += 1;
            tally.next_slot = slot + 1;
            if state.has(Mark::Removed) {
                tally.removed += 1;
            } else if !state.is_gone() && live & slot_bit(slot) == 0 {
                tally.damaged += 1;
            }
        }
        tally
    }

    fn add(&mut self, other: &Self) {
        self.used += other.used;
        self.removed += other.removed;
        self.damaged += other.damaged;
    }
}

const _: () = assert!(FIRST_GENERATION > RESCUED && RESCUED > ABSENT);
