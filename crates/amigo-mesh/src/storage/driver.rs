//! The flash chip itself.

use core::fmt;

use embassy_futures::block_on;
use embedded_storage_async::nor_flash::NorFlash;

use super::layout::SECTOR_SIZE;

/// Smallest unit of a read or a write, in bytes.
pub const WORD_SIZE: usize = 4;
/// Most bytes read or written by one operation. The chip programs pages of this size.
pub const MAX_TRANSFER: usize = 256;
/// The same in words.
pub const MAX_WORDS: usize = MAX_TRANSFER / WORD_SIZE;

/// Reads and changes the flash, one short operation for each call.
///
/// Addresses count from the start of the chip. They are multiples of [`WORD_SIZE`], or of
/// [`SECTOR_SIZE`] for an erase, and nobody asks for more than [`MAX_WORDS`] at once. Words have
/// the byte order of memory. A call blocks until the chip has finished, and must not be made
/// inside a critical section.
pub trait FlashDriver {
    type Error: fmt::Debug;

    /// Size of the chip in bytes.
    fn capacity(&self) -> u32;

    fn read(&mut self, address: u32, words: &mut [u32]) -> Result<(), Self::Error>;

    /// Clears bits. A bit that is 0 already stays 0.
    fn write(&mut self, address: u32, words: &[u32]) -> Result<(), Self::Error>;

    /// Sets all bits of one sector.
    fn erase_sector(&mut self, address: u32) -> Result<(), Self::Error>;
}

/// Uses simulated flash as a [`FlashDriver`]. It also takes a `&mut` to one, so that a test can
/// look at the flash afterwards.
#[derive(Debug, Clone)]
pub struct Simulated<F>(pub F);

impl<F: NorFlash> FlashDriver for Simulated<F> {
    type Error = F::Error;

    fn capacity(&self) -> u32 {
        u32::try_from(self.0.capacity()).unwrap_or(u32::MAX)
    }

    fn read(&mut self, address: u32, words: &mut [u32]) -> Result<(), F::Error> {
        let mut address = address;
        for part in words.chunks_mut(MAX_WORDS) {
            let mut buffer = [0; MAX_TRANSFER];
            let (bytes, _) = buffer.split_at_mut(size_of_val(part));
            block_on(self.0.read(address, bytes))?;
            copy_to_words(bytes, part);
            address += bytes.len() as u32;
        }
        Ok(())
    }

    fn write(&mut self, address: u32, words: &[u32]) -> Result<(), F::Error> {
        let mut address = address;
        for part in words.chunks(MAX_WORDS) {
            let mut buffer = [0; MAX_TRANSFER];
            let (bytes, _) = buffer.split_at_mut(size_of_val(part));
            copy_to_bytes(part, bytes);
            block_on(self.0.write(address, bytes))?;
            address += bytes.len() as u32;
        }
        Ok(())
    }

    fn erase_sector(&mut self, address: u32) -> Result<(), F::Error> {
        block_on(self.0.erase(address, address.saturating_add(SECTOR_SIZE)))
    }
}

pub(super) fn copy_to_words(bytes: &[u8], words: &mut [u32]) {
    for (word, bytes) in words.iter_mut().zip(bytes.as_chunks().0) {
        *word = u32::from_ne_bytes(*bytes);
    }
}

pub(super) fn copy_to_bytes(words: &[u32], bytes: &mut [u8]) {
    for (bytes, word) in bytes.as_chunks_mut().0.iter_mut().zip(words) {
        *bytes = word.to_ne_bytes();
    }
}

#[cfg(feature = "esp32s3")]
pub use esp::{EspFlash, EspFlashError};

#[cfg(feature = "esp32s3")]
mod esp {
    use core::fmt;

    use esp_hal::Blocking;
    use esp_hal::flash::{Error, Flash, flash_mmu_drom_entries, flash_mmu_entry_offset};

    use super::{FlashDriver, SECTOR_SIZE};

    /// The cache maps flash in pages of this size.
    const MAPPED_PAGE: u32 = 0x1_0000;

    /// The flash that the program runs from.
    ///
    /// Each operation stops the caches, interrupts and the other core, reads included. The words
    /// must be in internal RAM.
    #[derive(Debug)]
    pub struct EspFlash<'d>(Flash<'d, Blocking>);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum EspFlashError {
        /// This part holds the running program, so it cannot be changed.
        InUse,
        Driver(Error),
    }

    impl fmt::Display for EspFlashError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::InUse => f.write_str("this part of the flash holds the running program"),
                Self::Driver(error) => error.fmt(f),
            }
        }
    }

    impl core::error::Error for EspFlashError {}

    impl<'d> EspFlash<'d> {
        pub fn new(flash: Flash<'d, Blocking>) -> Self {
            Self(flash)
        }
    }

    /// Whether the cache maps any of these bytes. On this chip one table serves both code and
    /// data, so the entries of the data window cover both.
    fn is_mapped(address: u32, length: u32) -> bool {
        let end = address.saturating_add(length);
        flash_mmu_drom_entries()
            .filter_map(flash_mmu_entry_offset)
            .any(|page| page < end && address < page.saturating_add(MAPPED_PAGE))
    }

    impl FlashDriver for EspFlash<'_> {
        type Error = EspFlashError;

        fn capacity(&self) -> u32 {
            u32::try_from(self.0.capacity()).unwrap_or(u32::MAX)
        }

        fn read(&mut self, address: u32, words: &mut [u32]) -> Result<(), EspFlashError> {
            self.0.read(address, words).map_err(EspFlashError::Driver)
        }

        fn write(&mut self, address: u32, words: &[u32]) -> Result<(), EspFlashError> {
            if is_mapped(address, size_of_val(words) as u32) {
                return Err(EspFlashError::InUse);
            }
            // SAFETY: no code or constant is mapped from this range, as checked above.
            unsafe { self.0.write(address, words) }.map_err(EspFlashError::Driver)
        }

        fn erase_sector(&mut self, address: u32) -> Result<(), EspFlashError> {
            if is_mapped(address, SECTOR_SIZE) {
                return Err(EspFlashError::InUse);
            }
            let end = address.saturating_add(SECTOR_SIZE);
            // SAFETY: as in `write`.
            unsafe { self.0.erase(address, end) }.map_err(EspFlashError::Driver)
        }
    }
}
