//! Numbers for records, reserved in blocks so that not every record costs an extra write.
//!
//! Two pages take turns. A page is erased while the other holds the highest reservation, so no
//! power cut can lose it. Each reservation is written twice, because a damaged item is
//! skipped without a word, and the one before it would give numbers out again.

use embedded_storage_async::nor_flash::{MultiwriteNorFlash, NorFlash};

use crate::Error;
use crate::page::{self, Append, Place, Step};

/// Numbers reserved at a time.
pub const BLOCK: u32 = 64;
/// Pages used here.
pub const PAGES: u32 = 2;

#[derive(Debug)]
pub struct Numbers {
    places: [Place; PAGES as usize],
    /// Which page has the highest reservation.
    active: Option<usize>,
    next: u32,
    /// The first number that is not reserved.
    limit: u32,
}

impl Numbers {
    pub fn new<F: NorFlash>(start: u32) -> Self {
        let place = |start| Place {
            start,
            tail: 0,
            limit: 4,
            oversized: None,
        };
        Self {
            places: [place(start), place(start + F::ERASE_SIZE as u32)],
            active: None,
            next: 1,
            limit: 1,
        }
    }

    /// Finds the highest reservation.
    pub async fn load<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
        buffer: &mut [u8],
    ) -> Result<Option<u32>, Error<F::Error>> {
        self.active = None;
        let mut highest = None;
        for (index, place) in self.places.iter_mut().enumerate() {
            place.tail = page::find_tail(flash, place.start).await?;
            page::visit(flash, place, buffer, |item| {
                let limit = item.try_into().ok().map(u32::from_le_bytes);
                if limit > highest {
                    highest = limit;
                    self.active = Some(index);
                }
                Step::Next
            })
            .await?;
        }
        Ok(highest)
    }

    /// Goes on from here. Everything below must count as used.
    pub fn start_at(&mut self, number: u32) {
        self.next = number.max(1);
        self.limit = self.next;
    }

    pub fn limit(&self) -> u32 {
        self.limit
    }

    /// A number that was never returned before.
    pub async fn take<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
    ) -> Result<u32, Error<F::Error>> {
        if self.next >= self.limit {
            let limit = self.next.checked_add(BLOCK).ok_or(Error::OutOfNumbers)?;
            self.reserve(flash, limit).await?;
            self.limit = limit;
        }
        let number = self.next;
        self.next += 1;
        Ok(number)
    }

    /// Whether the flash can still erase, tried on the page that is not needed.
    pub async fn can_erase<F: MultiwriteNorFlash>(&mut self, flash: &mut F) -> bool {
        let spare = match self.active {
            Some(0) => self.places.last_mut(),
            Some(_) => self.places.first_mut(),
            None => None,
        };
        let Some(place) = spare else {
            return false;
        };
        let end = place.start + F::ERASE_SIZE as u32;
        let erased = flash.erase(place.start, end).await.is_ok();
        if erased {
            place.tail = 0;
        }
        erased
    }

    async fn reserve<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
        limit: u32,
    ) -> Result<(), Error<F::Error>> {
        if let Some(active) = self.active
            && self.write(flash, active, limit).await?
        {
            return Ok(());
        }
        let candidates = match self.active {
            // The page in use is the last resort, if the other is worn out. If the power fails
            // then, the pages of records show which numbers to avoid.
            Some(0) => [Some(1), Some(0)],
            Some(_) => [Some(0), Some(1)],
            None => [Some(0), Some(1)],
        };
        let mut error = Error::NotWritten;
        for index in candidates.into_iter().flatten() {
            let Some(place) = self.places.get_mut(index) else {
                continue;
            };
            let end = place.start + F::ERASE_SIZE as u32;
            if let Err(cause) = flash.erase(place.start, end).await {
                error = Error::Flash(cause);
                continue;
            }
            place.tail = 0;
            if self.write(flash, index, limit).await? {
                self.active = Some(index);
                return Ok(());
            }
        }
        Err(error)
    }

    /// False if the page has no room, or did not take it.
    async fn write<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
        index: usize,
        limit: u32,
    ) -> Result<bool, Error<F::Error>> {
        let Some(place) = self.places.get_mut(index) else {
            return Ok(false);
        };
        for _ in 0..2 {
            if page::append(flash, place, &limit.to_le_bytes()).await? == Append::Failed {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
