//! Shares the flash between stores that know nothing of each other.
//!
//! [`FlashArbiter`] owns the driver. Each store gets a [`Partition`], which reaches only its own
//! part. Long requests are split into operations of one sector or at most 256 bytes. Each
//! change waits for a permit of its own, so the radio can work in between.

use core::fmt;
use core::ops::Range;

use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::mutex::Mutex;
use embedded_storage_async::nor_flash::{
    ErrorType, MultiwriteNorFlash, NorFlash, NorFlashError, NorFlashErrorKind, ReadNorFlash,
};

pub use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, NoopRawMutex};
use zeroize::Zeroize;

use super::driver::{
    FlashDriver, MAX_TRANSFER, MAX_WORDS, WORD_SIZE, copy_to_bytes, copy_to_words,
};
use super::gate::{FlashOp, QuietGate, Refused};
use super::layout::SECTOR_SIZE;

const SECTOR: usize = SECTOR_SIZE as usize;

/// Why an operation on a [`Partition`] failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashError<E> {
    /// Reads and writes must be in words of 4 bytes, erases in sectors of 4 KB.
    NotAligned,
    /// It would leave the partition.
    OutOfBounds,
    /// The gate did not permit it. Of a long request, the first operations may be done.
    Refused,
    /// Somebody else goes first. Nothing was done. Only the store of the applications gets this.
    NotNow,
    Driver(E),
}

impl<E: fmt::Debug> fmt::Display for FlashError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAligned => f.write_str("address or length is not aligned"),
            Self::OutOfBounds => f.write_str("outside the partition"),
            Self::Refused => Refused.fmt(f),
            Self::NotNow => f.write_str("somebody else uses the flash"),
            Self::Driver(error) => write!(f, "flash error: {error:?}"),
        }
    }
}

impl<E: fmt::Debug> core::error::Error for FlashError<E> {}

impl<E: fmt::Debug> NorFlashError for FlashError<E> {
    fn kind(&self) -> NorFlashErrorKind {
        match self {
            Self::NotAligned => NorFlashErrorKind::NotAligned,
            Self::OutOfBounds => NorFlashErrorKind::OutOfBounds,
            Self::Refused | Self::NotNow | Self::Driver(_) => NorFlashErrorKind::Other,
        }
    }
}

/// The range is not whole sectors, or not inside the flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadRange;

impl fmt::Display for BadRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a range of whole sectors in this flash")
    }
}

impl core::error::Error for BadRange {}

/// The only owner of the flash driver.
///
/// `M` is `CriticalSectionRawMutex` if partitions are used from more than one thread or
/// executor. On the chip, the arbiter must be in internal RAM, because it holds the buffer that
/// the driver copies through.
pub struct FlashArbiter<M: RawMutex, D, G> {
    capacity: u32,
    gate: G,
    // Never held across an `await`, so nobody waits longer than one operation for it.
    shared: Mutex<M, Shared<D>>,
}

struct Shared<D> {
    driver: D,
    /// The driver takes only aligned words in internal RAM. Callers have bytes anywhere.
    buffer: [u32; MAX_WORDS],
}

impl<M: RawMutex, D: FlashDriver, G: QuietGate> FlashArbiter<M, D, G> {
    pub fn new(driver: D, gate: G) -> Self {
        Self {
            capacity: driver.capacity(),
            gate,
            shared: Mutex::new(Shared {
                driver,
                buffer: [0; MAX_WORDS],
            }),
        }
    }

    /// A handle for this part of the flash. Two stores must not get the same part: the arbiter
    /// does not check that.
    pub fn partition(&self, range: Range<u32>) -> Result<Partition<'_, M, D, G>, BadRange> {
        let aligned =
            range.start.is_multiple_of(SECTOR_SIZE) && range.end.is_multiple_of(SECTOR_SIZE);
        if !aligned || range.start > range.end || range.end > self.capacity {
            return Err(BadRange);
        }
        Ok(Partition {
            arbiter: self,
            start: range.start,
            size: range.end - range.start,
        })
    }
}

/// One part of the flash. Its addresses start at 0.
///
/// If the future of a write or an erase is dropped, some of its operations may be done, as after
/// a power cut. A single operation is never interrupted by that.
pub struct Partition<'a, M: RawMutex, D, G> {
    arbiter: &'a FlashArbiter<M, D, G>,
    start: u32,
    size: u32,
}

impl<M: RawMutex, D: FlashDriver, G: QuietGate> Partition<'_, M, D, G> {
    /// The address in the whole flash.
    fn check(&self, offset: u32, length: usize, unit: usize) -> Result<u32, FlashError<D::Error>> {
        if !(offset as usize).is_multiple_of(unit) || !length.is_multiple_of(unit) {
            return Err(FlashError::NotAligned);
        }
        u32::try_from(length)
            .ok()
            .and_then(|length| offset.checked_add(length))
            .filter(|end| *end <= self.size)
            .map(|_| self.start + offset)
            .ok_or(FlashError::OutOfBounds)
    }

    /// Waits for the permit first, so that others can use the flash until it is there. `may` is
    /// asked when nobody else can change the flash any more before this operation is done.
    async fn change(
        &self,
        op: FlashOp,
        may: impl Fn() -> bool,
        run: impl FnOnce(&mut Shared<D>) -> Result<(), D::Error>,
    ) -> Result<(), FlashError<D::Error>> {
        let _permit = self
            .arbiter
            .gate
            .permit(op)
            .await
            .map_err(|Refused| FlashError::Refused)?;
        let mut shared = self.arbiter.shared.lock().await;
        if !may() {
            return Err(FlashError::NotNow);
        }
        run(&mut shared).map_err(FlashError::Driver)
    }

    /// Like `erase`, but asks `may` before each sector, and ends with [`FlashError::NotNow`] if it
    /// says no.
    pub(crate) async fn erase_if(
        &self,
        from: u32,
        to: u32,
        may: impl Fn() -> bool,
    ) -> Result<(), FlashError<D::Error>> {
        let length = to.checked_sub(from).ok_or(FlashError::OutOfBounds)?;
        let start = self.check(from, length as usize, SECTOR)?;
        // One request for 64 KB would make the driver erase a whole block in one long stall.
        for address in (start..start + length).step_by(SECTOR) {
            self.change(FlashOp::Erase, &may, |shared| {
                shared.driver.erase_sector(address)
            })
            .await?;
        }
        Ok(())
    }

    /// The same for `write`, before each operation.
    pub(crate) async fn write_if(
        &self,
        offset: u32,
        bytes: &[u8],
        may: impl Fn() -> bool,
    ) -> Result<(), FlashError<D::Error>> {
        let mut address = self.check(offset, bytes.len(), WORD_SIZE)?;
        let mut rest = bytes;
        while !rest.is_empty() {
            // Up to the end of the chip's page, so that it programs only one each time.
            let in_page = address as usize % MAX_TRANSFER;
            let (part, later) = rest.split_at(rest.len().min(MAX_TRANSFER - in_page));
            self.change(FlashOp::Write, &may, |Shared { driver, buffer }| {
                let (words, _) = buffer.split_at_mut(part.len() / WORD_SIZE);
                copy_to_words(part, words);
                let result = driver.write(address, words);
                words.zeroize();
                result
            })
            .await?;
            address += part.len() as u32;
            rest = later;
        }
        Ok(())
    }
}

impl<M: RawMutex, D: FlashDriver, G> ErrorType for Partition<'_, M, D, G> {
    type Error = FlashError<D::Error>;
}

impl<M: RawMutex, D: FlashDriver, G: QuietGate> ReadNorFlash for Partition<'_, M, D, G> {
    const READ_SIZE: usize = WORD_SIZE;

    async fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        let mut address = self.check(offset, bytes.len(), WORD_SIZE)?;
        for part in bytes.chunks_mut(MAX_TRANSFER) {
            let mut shared = self.arbiter.shared.lock().await;
            let Shared { driver, buffer } = &mut *shared;
            let (words, _) = buffer.split_at_mut(part.len() / WORD_SIZE);
            let result = driver.read(address, words);
            if result.is_ok() {
                copy_to_bytes(words, part);
            }
            // It may have been a part of a private key.
            words.zeroize();
            result.map_err(FlashError::Driver)?;
            address += part.len() as u32;
        }
        Ok(())
    }

    fn capacity(&self) -> usize {
        self.size as usize
    }
}

impl<M: RawMutex, D: FlashDriver, G: QuietGate> NorFlash for Partition<'_, M, D, G> {
    const WRITE_SIZE: usize = WORD_SIZE;
    const ERASE_SIZE: usize = SECTOR;

    async fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        self.erase_if(from, to, || true).await
    }

    async fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        self.write_if(offset, bytes, || true).await
    }
}

/// The chip allows a second write to a word, which can clear more bits.
impl<M: RawMutex, D: FlashDriver, G: QuietGate> MultiwriteNorFlash for Partition<'_, M, D, G> {}

#[cfg(test)]
mod tests {
    use amigo_flash_mock::{Fault, MockFlash, Operation};
    use embassy_futures::block_on;

    use super::super::driver::Simulated;
    use super::super::gate::AlwaysPermit;
    use super::*;

    /// What passes through may be a part of a private key.
    #[test]
    fn the_buffer_is_erased_after_each_operation() {
        let mut flash = MockFlash::new(2 * SECTOR, 1);
        for operation in [Operation::Read, Operation::Write] {
            flash.inject(Fault {
                operation,
                range: 1024..1028,
                times: None,
            });
        }
        let arbiter: FlashArbiter<NoopRawMutex, _, _> =
            FlashArbiter::new(Simulated(&mut flash), AlwaysPermit);
        let mut part = arbiter.partition(0..SECTOR_SIZE).unwrap();
        let is_clear = || {
            let shared = arbiter.shared.try_lock().unwrap();
            shared.buffer.iter().all(|word| *word == 0)
        };
        for offset in [0, 1024] {
            assert_eq!(
                block_on(part.write(offset, &[0x55; 300])).is_ok(),
                offset == 0
            );
            assert!(is_clear());
            let mut bytes = [0; 300];
            assert_eq!(block_on(part.read(offset, &mut bytes)).is_ok(), offset == 0);
            assert!(is_clear());
        }
    }
}
