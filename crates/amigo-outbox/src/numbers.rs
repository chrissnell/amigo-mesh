//! Numbers for records, reserved in blocks so that not every record costs an extra write.
//!
//! Two pages take turns. A page is erased while the other holds the highest reservation, so no
//! power cut can lose it. Each reservation is written twice, because a damaged item is
//! skipped without a word, and the one before it would give numbers out again.

use amigo_pages::{Append, Step};
use embedded_storage_async::nor_flash::{MultiwriteNorFlash, NorFlash};

use crate::Error;
use crate::format::Page;

/// Numbers reserved at a time.
pub const BLOCK: u32 = 64;
/// Pages used here.
pub const PAGES: u32 = 2;

/// Length of an entry.
const ENTRY: u16 = 4;

#[derive(Debug)]
pub struct Numbers {
    pages: [Page; PAGES as usize],
    starts: [u32; PAGES as usize],
    /// Which page has the highest reservation.
    active: Option<usize>,
    next: u32,
    /// The first number that is not reserved.
    limit: u32,
}

impl Numbers {
    pub fn new<F: NorFlash>(start: u32) -> Self {
        let starts = [start, start + F::ERASE_SIZE as u32];
        Self {
            starts,
            pages: starts.map(|start| Page::restore(start, 0, ENTRY)),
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
        let pages = self.starts.iter().zip(&mut self.pages);
        for (index, (start, page)) in pages.enumerate() {
            *page = Page::load(flash, *start, ENTRY).await?;
            page.visit(flash, buffer, |item| {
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
        match self.active {
            Some(0) => self.erase(flash, 1).await.is_ok(),
            Some(_) => self.erase(flash, 0).await.is_ok(),
            None => false,
        }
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
            if let Err(cause) = self.erase(flash, index).await {
                error = cause;
                continue;
            }
            if self.write(flash, index, limit).await? {
                self.active = Some(index);
                return Ok(());
            }
        }
        Err(error)
    }

    async fn erase<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
        index: usize,
    ) -> Result<(), Error<F::Error>> {
        if let (Some(start), Some(page)) = (self.starts.get(index), self.pages.get_mut(index)) {
            *page = Page::erase(flash, *start, ENTRY).await?;
        }
        Ok(())
    }

    /// False if the page has no room, or did not take it.
    async fn write<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
        index: usize,
        limit: u32,
    ) -> Result<bool, Error<F::Error>> {
        let Some(page) = self.pages.get_mut(index) else {
            return Ok(false);
        };
        for _ in 0..2 {
            if page.append(flash, &limit.to_le_bytes()).await? == Append::Failed {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
