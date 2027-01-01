//! One page, seen by `sequential-storage` as a queue of its own.

use core::fmt;

use embedded_storage_async::nor_flash::{
    ErrorType, MultiwriteNorFlash, NorFlash, NorFlashError, NorFlashErrorKind, ReadNorFlash,
};
use sequential_storage::cache::{Cache, Uncached};
use sequential_storage::queue::{QueueConfig, QueueStorage};

use crate::page::{self, ITEM_OVERHEAD, Page, Position};
use crate::{Error, WORD};

/// The page always looks partly filled, and refuses to be erased. Address 0 is a made-up start
/// marker. The items from `from` on follow, then a made-up end marker.
pub struct View<'a, F, const META: usize> {
    flash: &'a mut F,
    page: &'a mut Page<META>,
    /// Offset of the first item to show.
    from: u16,
    /// Offset of the header that was read last.
    header: u16,
    /// Where data of 8 bytes is, if the header before it says so.
    data: Option<usize>,
}

type PageQueue<'a, F, const META: usize> =
    QueueStorage<View<'a, F, META>, Cache<Uncached, Uncached, Uncached>>;

impl<'a, F: MultiwriteNorFlash, const META: usize> View<'a, F, META> {
    const END_MARKER: u32 = (Self::ERASE_SIZE - WORD) as u32;

    pub fn queue(
        flash: &'a mut F,
        page: &'a mut Page<META>,
        from: Position,
    ) -> Result<PageQueue<'a, F, META>, Error<F::Error>> {
        if !Page::<META>::supports::<F>() {
            return Err(Error::BadLayout);
        }
        let config =
            QueueConfig::try_new(0..Self::ERASE_SIZE as u32).map_err(|_| Error::BadLayout)?;
        let view = View {
            flash,
            page,
            from: from.0,
            header: from.0,
            data: None,
        };
        Ok(QueueStorage::new(view, config, Cache::new_uncached()))
    }

    pub fn last_header(&self) -> Position {
        Position(self.header)
    }

    /// Offset among the items, if `at` is not a marker.
    fn offset(&self, at: u32) -> Option<usize> {
        let offset = at.checked_sub(WORD as u32)?;
        (at < Self::END_MARKER).then_some(offset as usize + usize::from(self.from))
    }

    fn address(&self, offset: usize) -> u32 {
        self.page.start + (META + offset) as u32
    }

    /// Changes what looks like a header, so that the library cannot be misled. Zeros are not a
    /// valid header, and make it look for the next one word by word.
    fn check_header(&mut self, offset: usize, bytes: &mut [u8]) {
        let [a, b, c, d, low, high, _, _] = *bytes else {
            return;
        };
        self.header = offset as u16;
        self.data = None;
        if offset >= usize::from(self.page.tail) {
            return;
        }
        let length = u16::from_le_bytes([low, high]);
        let end = offset + ITEM_OVERHEAD + usize::from(length).next_multiple_of(WORD);
        if bytes.iter().all(|byte| *byte == 0xFF) {
            // After a damaged length, these may be data of the damaged item. The library would
            // take them for the end of the page, and hide the items after it.
            bytes.fill(0);
        } else if length > self.page.longest {
            // What an interrupted erase leaves can look like a header. The library would ask for
            // a larger buffer, each time.
            let shortest = self.page.oversized.unwrap_or(length).min(length);
            self.page.oversized = Some(shortest);
            bytes.fill(0);
        } else if end > Page::<META>::room::<F>() {
            // The library does not know where the page ends if it does not see the beginning.
            bytes.fill(0);
        } else if usize::from(length).next_multiple_of(WORD) == ITEM_OVERHEAD
            && [a, b, c, d] != [0; 4]
        {
            self.data = Some(offset + ITEM_OVERHEAD);
        }
    }
}

impl<F: NorFlash, const META: usize> ErrorType for View<'_, F, META> {
    type Error = ViewError<F::Error>;
}

impl<F: MultiwriteNorFlash, const META: usize> ReadNorFlash for View<'_, F, META> {
    const READ_SIZE: usize = WORD;

    async fn read(&mut self, at: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        let Some(offset) = self.offset(at) else {
            bytes.fill(if at == Self::END_MARKER { 0xFF } else { 0 });
            return Ok(());
        };
        if offset + bytes.len() > Page::<META>::room::<F>() {
            // Beyond the page, because it does not begin with its first item.
            bytes.fill(0xFF);
            return Ok(());
        }
        let address = self.address(offset);
        self.flash
            .read(address, bytes)
            .await
            .map_err(ViewError::Flash)?;

        // Data of 8 bytes is read in the same way as a header, but only directly after its own.
        // After a header that is not valid, the library reads that one again, or 4 bytes later.
        if bytes.len() == ITEM_OVERHEAD && self.data != Some(offset) {
            self.check_header(offset, bytes);
        }
        Ok(())
    }

    fn capacity(&self) -> usize {
        Self::ERASE_SIZE
    }
}

impl<F: MultiwriteNorFlash, const META: usize> NorFlash for View<'_, F, META> {
    const WRITE_SIZE: usize = WORD;
    const ERASE_SIZE: usize = Page::<META>::room::<F>() + 2 * WORD;

    async fn erase(&mut self, _: u32, _: u32) -> Result<(), Self::Error> {
        Err(ViewError::Refused)
    }

    async fn write(&mut self, at: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        let Some(offset) = self.offset(at) else {
            return Err(ViewError::Refused);
        };
        let end = offset + bytes.len();
        if end > Page::<META>::room::<F>() {
            return Err(ViewError::Refused);
        }
        self.page.tail = self.page.tail.max(end as u16);
        let address = self.address(offset);
        match page::write(self.flash, address, bytes).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(ViewError::NotWritten),
            Err(Error::Flash(error)) => Err(ViewError::Flash(error)),
            Err(_) => Err(ViewError::Refused),
        }
    }
}

impl<F: MultiwriteNorFlash, const META: usize> MultiwriteNorFlash for View<'_, F, META> {}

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

pub fn from_library<E>(error: sequential_storage::Error<ViewError<E>>) -> Error<E> {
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
