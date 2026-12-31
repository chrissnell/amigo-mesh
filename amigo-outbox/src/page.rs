//! One page of flash at a time, seen by `sequential-storage` as a queue of its own.
//!
//! The library marks pages as open or closed in their first and last word, and draws wrong
//! conclusions from a page whose erase was interrupted. [`View`] shows it a single page that is
//! always partly filled, and refuses to erase. So the library only frames, checks and clears
//! items. Which pages are in use, and when they are erased, is decided in `outbox`.

use core::fmt;

use embedded_storage_async::nor_flash::{
    ErrorType, MultiwriteNorFlash, NorFlash, NorFlashError, NorFlashErrorKind, ReadNorFlash,
};
use sequential_storage::cache::Cache;
use sequential_storage::queue::{QueueConfig, QueueStorage};

use crate::Error;
use crate::format::META_SIZE;

const WORD: usize = 4;
/// Length and checksums, before each item. Checked in a test.
pub const ITEM_OVERHEAD: usize = 8;
/// Largest piece read at once for a check.
const CHUNK: usize = 64;

/// Flash that an item of this length takes.
pub const fn item_size(len: usize) -> usize {
    ITEM_OVERHEAD + len.next_multiple_of(WORD)
}

/// Bytes for items in one page.
pub const fn page_room<F: NorFlash>() -> usize {
    F::ERASE_SIZE - META_SIZE as usize
}

/// What to do after an item was seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Next,
    /// Clear this one, then go on.
    Clear,
    /// Leave this one in the buffer.
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Append {
    Stored,
    /// It does not fit, or the flash did not take it. The page is best left alone.
    Failed,
}

/// Where a page is, and how far it has been written.
#[derive(Debug, Clone, Copy)]
pub struct Place {
    pub start: u32,
    /// Bytes from the start of the item area to the end of the last word that is not blank.
    pub tail: u16,
    /// Longest item that can be there.
    pub limit: u16,
    /// The shortest of what looks like the lengths of longer ones. Those were skipped.
    pub oversized: Option<u16>,
}

pub async fn read<F: NorFlash>(
    flash: &mut F,
    address: u32,
    bytes: &mut [u8],
) -> Result<(), Error<F::Error>> {
    flash.read(address, bytes).await.map_err(Error::Flash)
}

/// Writes, and reads it back. False if the flash holds something else, as it does when the
/// place was not blank or is worn out.
pub async fn write<F: NorFlash>(
    flash: &mut F,
    address: u32,
    bytes: &[u8],
) -> Result<bool, F::Error> {
    flash.write(address, bytes).await?;
    let mut address = address;
    for wanted in bytes.chunks(CHUNK) {
        let mut found = [0; CHUNK];
        let Some(found) = found.get_mut(..wanted.len()) else {
            return Ok(false);
        };
        flash.read(address, found).await?;
        if found != wanted {
            return Ok(false);
        }
        address += wanted.len() as u32;
    }
    Ok(true)
}

/// Finds [`Place::tail`], from the end of the page backwards.
pub async fn find_tail<F: NorFlash>(flash: &mut F, start: u32) -> Result<u16, Error<F::Error>> {
    let items = start + META_SIZE;
    let mut end = page_room::<F>();
    while end > 0 {
        let from = end.saturating_sub(CHUNK);
        let mut chunk = [0; CHUNK];
        let Some(chunk) = chunk.get_mut(..end - from) else {
            break;
        };
        read(flash, items + from as u32, chunk).await?;
        if let Some(last) = chunk.iter().rposition(|byte| *byte != 0xFF) {
            return Ok((from + (last + 1).next_multiple_of(WORD)) as u16);
        }
        end = from;
    }
    Ok(0)
}

/// Result of [`visit`].
pub struct Visited<E> {
    /// Length of the item it stopped at. Its bytes are in the buffer.
    pub stopped: Option<usize>,
    /// If an item could not be cleared. The others were.
    pub not_cleared: Option<Error<E>>,
}

/// Shows each readable item to `see`.
pub async fn visit<F: MultiwriteNorFlash>(
    flash: &mut F,
    place: &mut Place,
    buffer: &mut [u8],
    mut see: impl FnMut(&[u8]) -> Step,
) -> Result<Visited<F::Error>, Error<F::Error>> {
    let mut not_cleared = None;
    let mut queue = View::queue(flash, place)?;
    let mut items = queue.iter().await.map_err(from_library)?;
    while let Some(item) = items.next(buffer).await.map_err(from_library)? {
        match see(&item) {
            Step::Next => {}
            Step::Clear => {
                if let Err(error) = item.pop().await {
                    not_cleared = Some(from_library(error));
                }
            }
            Step::Stop => {
                return Ok(Visited {
                    stopped: Some(item.len()),
                    not_cleared,
                });
            }
        }
    }
    Ok(Visited {
        stopped: None,
        not_cleared,
    })
}

pub async fn append<F: MultiwriteNorFlash>(
    flash: &mut F,
    place: &mut Place,
    item: &[u8],
) -> Result<Append, Error<F::Error>> {
    use sequential_storage::Error as Library;
    let mut queue = View::queue(flash, place)?;
    match queue.push(item, false).await {
        Ok(()) => Ok(Append::Stored),
        Err(
            Library::FullStorage
            | Library::Storage {
                value: ViewError::Refused | ViewError::NotWritten,
                ..
            },
        ) => Ok(Append::Failed),
        Err(error) => Err(from_library(error)),
    }
}

/// Bytes left for items.
pub async fn room_left<F: MultiwriteNorFlash>(
    flash: &mut F,
    place: &mut Place,
) -> Result<usize, Error<F::Error>> {
    let tail = usize::from(place.tail);
    let mut queue = View::queue(flash, place)?;
    let left = queue.space_left().await.map_err(from_library)? as usize;
    // The library also counts a page whose items are all cleared as empty.
    Ok(left.min(page_room::<F>().saturating_sub(tail)))
}

fn from_library<E>(error: sequential_storage::Error<ViewError<E>>) -> Error<E> {
    use sequential_storage::Error as Library;
    match error {
        Library::Storage {
            value: ViewError::Flash(error),
            ..
        } => Error::Flash(error),
        Library::Storage {
            value: ViewError::NotWritten,
            ..
        } => Error::NotWritten,
        Library::BufferTooSmall(needed) => Error::BufferTooSmall { needed },
        _ => Error::Library,
    }
}

#[derive(Debug)]
pub enum ViewError<E> {
    Flash(E),
    NotWritten,
    Refused,
}

impl<E: fmt::Debug> NorFlashError for ViewError<E> {
    fn kind(&self) -> NorFlashErrorKind {
        NorFlashErrorKind::Other
    }
}

/// Its address 0 is a made-up start marker. The items follow, then a made-up end marker.
struct View<'a, F> {
    flash: &'a mut F,
    place: &'a mut Place,
}

type PageQueue<'a, F> = QueueStorage<
    View<'a, F>,
    Cache<
        sequential_storage::cache::Uncached,
        sequential_storage::cache::Uncached,
        sequential_storage::cache::Uncached,
    >,
>;

impl<'a, F: MultiwriteNorFlash> View<'a, F> {
    const END_MARKER: u32 = (Self::ERASE_SIZE - WORD) as u32;

    fn queue(flash: &'a mut F, place: &'a mut Place) -> Result<PageQueue<'a, F>, Error<F::Error>> {
        let config =
            QueueConfig::try_new(0..Self::ERASE_SIZE as u32).map_err(|_| Error::BadLayout)?;
        let view = View { flash, place };
        Ok(QueueStorage::new(view, config, Cache::new_uncached()))
    }

    /// Offset among the items.
    fn offset(at: u32) -> Option<u32> {
        at.checked_sub(WORD as u32)
    }

    fn address(&self, offset: u32) -> u32 {
        self.place.start + META_SIZE + offset
    }
}

impl<F: NorFlash> ErrorType for View<'_, F> {
    type Error = ViewError<F::Error>;
}

impl<F: MultiwriteNorFlash> ReadNorFlash for View<'_, F> {
    const READ_SIZE: usize = WORD;

    async fn read(&mut self, at: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        let Some(offset) = Self::offset(at) else {
            bytes.fill(0);
            return Ok(());
        };
        if at == Self::END_MARKER {
            bytes.fill(0xFF);
            return Ok(());
        }
        let address = self.address(offset);
        self.flash
            .read(address, bytes)
            .await
            .map_err(ViewError::Flash)?;

        // Our items are never 8 bytes long, so this is a header. Zeros are not a valid one, and
        // make the library look for the next item word by word.
        if let [.., low, high, _, _] = *bytes
            && bytes.len() == ITEM_OVERHEAD
            && offset < u32::from(self.place.tail)
        {
            let length = u16::from_le_bytes([low, high]);
            if bytes.iter().all(|byte| *byte == 0xFF) {
                // After a damaged length, these may be data of the damaged record. The library
                // would take them for the end of the page, and hide the records after it.
                bytes.fill(0);
            } else if length > self.place.limit {
                // What an interrupted erase leaves can look like a header. The library would
                // ask for a larger buffer, each time.
                let shortest = self.place.oversized.unwrap_or(length).min(length);
                self.place.oversized = Some(shortest);
                bytes.fill(0);
            }
        }
        Ok(())
    }

    fn capacity(&self) -> usize {
        Self::ERASE_SIZE
    }
}

impl<F: MultiwriteNorFlash> NorFlash for View<'_, F> {
    const WRITE_SIZE: usize = WORD;
    const ERASE_SIZE: usize = page_room::<F>() + 2 * WORD;

    async fn erase(&mut self, _: u32, _: u32) -> Result<(), Self::Error> {
        Err(ViewError::Refused)
    }

    async fn write(&mut self, at: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        let offset = match Self::offset(at) {
            Some(offset) if at < Self::END_MARKER => offset,
            _ => return Err(ViewError::Refused),
        };
        let end = offset as usize + bytes.len();
        self.place.tail = self.place.tail.max(end as u16);
        let address = self.address(offset);
        match write(self.flash, address, bytes).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(ViewError::NotWritten),
            Err(error) => Err(ViewError::Flash(error)),
        }
    }
}

impl<F: MultiwriteNorFlash> MultiwriteNorFlash for View<'_, F> {}
