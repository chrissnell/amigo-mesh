use embedded_storage_async::nor_flash::{MultiwriteNorFlash, NorFlash};

use crate::view::{View, ViewError, from_library};
use crate::{Error, Head, WORD};

/// The two copies of the head, at the start of each page.
pub const HEADS_SIZE: usize = 2 * Head::SIZE;
/// Length and checksums, before each item.
pub const ITEM_OVERHEAD: usize = 8;
/// Largest piece read at once for a check.
const CHUNK: usize = 64;

/// Flash that an item of this length takes.
pub const fn item_size(len: usize) -> usize {
    ITEM_OVERHEAD + len.next_multiple_of(WORD)
}

/// What to do after an item was seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Go on.
    Next,
    /// Clear this one, then go on. It is not found again.
    Clear,
    /// Leave this one in the buffer, and return.
    Stop,
}

/// Result of [`Page::append`].
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Append {
    /// It is in flash at this position, and was read back.
    Stored(Position),
    /// It does not fit, or the flash did not take it. Trying again uses the place after the bad
    /// one, if [`Page::room_left`] is still enough.
    Failed,
}

/// Result of [`Page::visit`].
#[derive(Debug)]
pub struct Visited<E> {
    /// Length of the item it stopped at. Its bytes are in the buffer.
    pub stopped: Option<usize>,
    /// If an item could not be cleared. The others were.
    pub not_cleared: Option<Error<E>>,
}

/// Where an item is in its page. It stays valid until the page is erased.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position(pub(crate) u16);

impl Position {
    /// Before the first item.
    pub const START: Self = Self(0);
}

/// An item found by [`Page::next`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found {
    /// Its length. Its bytes are at the start of the buffer.
    pub len: usize,
    /// Where it is. `next` from here finds it again.
    pub at: Position,
    /// Where to go on.
    pub after: Position,
}

/// One page of flash. It starts with `META` bytes that the store manages, of which the first
/// [`HEADS_SIZE`] are for the head. Items follow.
///
/// It holds no flash, only 10 bytes about the page. To save RAM, a store can keep
/// [`Page::tail`] alone and make the page again with [`Page::restore`].
#[derive(Debug, Clone, Copy)]
pub struct Page<const META: usize> {
    pub(crate) start: u32,
    pub(crate) tail: u16,
    pub(crate) longest: u16,
    pub(crate) oversized: Option<u16>,
}

impl<const META: usize> Page<META> {
    // ---- Sizes ----

    /// Whether pages of this size work on this flash. If not, no operation does.
    pub const fn supports<F: NorFlash>() -> bool {
        META >= HEADS_SIZE
            && META.is_multiple_of(WORD)
            && F::ERASE_SIZE >= 1024
            && F::ERASE_SIZE <= 32768
            && F::ERASE_SIZE.is_multiple_of(WORD)
            && META + item_size(WORD) <= F::ERASE_SIZE
            && WORD.is_multiple_of(F::WRITE_SIZE)
            && WORD.is_multiple_of(F::READ_SIZE)
    }

    /// Bytes for items. Each takes [`item_size`].
    pub const fn room<F: NorFlash>() -> usize {
        F::ERASE_SIZE.saturating_sub(META)
    }

    /// Longest item for a page and a buffer of this many bytes.
    pub const fn longest_item<F: NorFlash>(buffer: usize) -> usize {
        let page = Self::room::<F>().saturating_sub(ITEM_OVERHEAD);
        let len = if buffer < page { buffer } else { page };
        len / WORD * WORD
    }

    // ---- Beginning with a page ----

    /// A page that is in use. Reads it from the end, up to the last word that is not blank.
    /// `longest` is the longest item that may be stored or read.
    pub async fn load<F: NorFlash>(
        flash: &mut F,
        start: u32,
        longest: u16,
    ) -> Result<Self, Error<F::Error>> {
        let items = start + META as u32;
        let mut end = Self::room::<F>();
        while end > 0 {
            let from = end.saturating_sub(CHUNK);
            let mut chunk = [0; CHUNK];
            let Some(chunk) = chunk.get_mut(..end - from) else {
                break;
            };
            read(flash, items + from as u32, chunk).await?;
            if let Some(last) = chunk.iter().rposition(|byte| *byte != 0xFF) {
                let tail = from + (last + 1).next_multiple_of(WORD);
                return Ok(Self::restore(start, tail as u16, longest));
            }
            end = from;
        }
        Ok(Self::restore(start, 0, longest))
    }

    /// The same page again, without reading. `tail` must be what [`Page::tail`] returned after
    /// the last operation on it. With a lower one, damage can hide items.
    pub const fn restore(start: u32, tail: u16, longest: u16) -> Self {
        Self {
            start,
            tail,
            longest,
            oversized: None,
        }
    }

    /// Erases a page, without giving it a head.
    pub async fn erase<F: NorFlash>(
        flash: &mut F,
        start: u32,
        longest: u16,
    ) -> Result<Self, Error<F::Error>> {
        let end = start + F::ERASE_SIZE as u32;
        flash.erase(start, end).await.map_err(Error::Flash)?;
        Ok(Self::restore(start, 0, longest))
    }

    /// Erases a page and takes it into use. `None` if the flash did not keep the head: the page
    /// is worn out.
    pub async fn create<F: NorFlash>(
        flash: &mut F,
        start: u32,
        format: u8,
        head: &Head,
    ) -> Result<Option<Self>, Error<F::Error>> {
        if !Self::supports::<F>() {
            return Err(Error::BadLayout);
        }
        let page = Self::erase(flash, start, head.longest).await?;
        let written = write_head(flash, start, &head.encode(format)).await?;
        Ok(written.then_some(page))
    }

    /// Erases a page that is to be filled before it is taken into use, and checks that it is
    /// blank. `None` if it is not: the page is worn out. The head is only written by
    /// [`NewPage::take_into_use`].
    pub async fn prepare<F: NorFlash>(
        flash: &mut F,
        start: u32,
        format: u8,
        head: &Head,
    ) -> Result<Option<NewPage<META>>, Error<F::Error>> {
        if !Self::supports::<F>() {
            return Err(Error::BadLayout);
        }
        let page = Self::erase(flash, start, head.longest).await?;
        for offset in (0..F::ERASE_SIZE).step_by(CHUNK) {
            let mut chunk = [0; CHUNK];
            let len = CHUNK.min(F::ERASE_SIZE - offset);
            let Some(chunk) = chunk.get_mut(..len) else {
                break;
            };
            read(flash, start + offset as u32, chunk).await?;
            if chunk.iter().any(|byte| *byte != 0xFF) {
                return Ok(None);
            }
        }
        Ok(Some(NewPage {
            page,
            head: head.encode(format),
            complete: true,
        }))
    }

    /// The head of the page at `start`, which is number `index` of its store. `None` if the page
    /// is not in use. One of the two copies is enough.
    pub async fn read_head<F: NorFlash>(
        flash: &mut F,
        start: u32,
        index: u16,
        format: u8,
    ) -> Result<Option<Head>, Error<F::Error>> {
        for copy in 0..2 {
            let mut bytes = [0; Head::SIZE];
            read(flash, start + copy * Head::SIZE as u32, &mut bytes).await?;
            if let Some(head) = Head::decode(&bytes, format)
                && head.page == index
            {
                return Ok(Some(head));
            }
        }
        Ok(None)
    }

    /// How far it is written: bytes from the end of `META` to the end of the last word that is
    /// not blank.
    pub const fn tail(&self) -> u16 {
        self.tail
    }

    // ---- Items ----

    /// Shows each readable item to `see`, in the order they were stored. Damaged ones are left
    /// out, without an error. `buffer` must have room for the longest item that may be there.
    pub async fn visit<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
        buffer: &mut [u8],
        see: impl FnMut(&[u8]) -> Step,
    ) -> Result<Visited<F::Error>, Error<F::Error>> {
        let (visited, _) = self.walk(flash, Position::START, buffer, see).await?;
        Ok(visited)
    }

    /// The first readable item at or after `from`. Between two calls other pages can be used,
    /// for example to copy the item there.
    pub async fn next<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
        from: Position,
        buffer: &mut [u8],
    ) -> Result<Option<Found>, Error<F::Error>> {
        let (visited, at) = self.walk(flash, from, buffer, |_| Step::Stop).await?;
        Ok(visited.stopped.map(|len| Found {
            len,
            at,
            after: Position(at.0.saturating_add(item_size(len) as u16)),
        }))
    }

    /// Also returns the position of the last item.
    async fn walk<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
        from: Position,
        buffer: &mut [u8],
        mut see: impl FnMut(&[u8]) -> Step,
    ) -> Result<(Visited<F::Error>, Position), Error<F::Error>> {
        let needed = self.max::<F>().next_multiple_of(WORD);
        if buffer.len() < needed {
            return Err(Error::BufferTooSmall { needed });
        }
        let mut visited = Visited {
            stopped: None,
            not_cleared: None,
        };
        let mut queue = View::queue(flash, self, from)?;
        let mut items = queue.iter().await.map_err(from_library)?;
        while let Some(item) = items.next(buffer).await.map_err(from_library)? {
            match see(&item) {
                Step::Next => {}
                Step::Clear => {
                    if let Err(error) = item.pop().await {
                        visited.not_cleared = Some(from_library(error));
                    }
                }
                Step::Stop => {
                    visited.stopped = Some(item.len());
                    break;
                }
            }
        }
        let (view, _) = queue.destroy();
        Ok((visited, view.last_header()))
    }

    /// Stores an item behind the others.
    pub async fn append<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
        item: &[u8],
    ) -> Result<Append, Error<F::Error>> {
        use sequential_storage::Error as Library;
        let max = self.max::<F>();
        if item.len() > max {
            return Err(Error::TooLong { max });
        }
        let mut queue = View::queue(flash, self, Position::START)?;
        match queue.push(item, false).await {
            // The library read the blank header there before it wrote.
            Ok(()) => Ok(Append::Stored(queue.destroy().0.last_header())),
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

    /// Bytes left for items. Each takes [`item_size`].
    pub async fn room_left<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
    ) -> Result<usize, Error<F::Error>> {
        let tail = usize::from(self.tail);
        let mut queue = View::queue(flash, self, Position::START)?;
        let left = queue.space_left().await.map_err(from_library)? as usize;
        // The library also counts a page whose items are all cleared as empty.
        Ok(left.min(Self::room::<F>().saturating_sub(tail)))
    }

    /// After all items were visited: fails if some were skipped because they are longer than
    /// this page was opened for. That happens if the program now uses a smaller buffer than the
    /// one that filled the page. `index` and `format` are as for [`Page::read_head`].
    pub async fn check_lengths<F: NorFlash>(
        &self,
        flash: &mut F,
        index: u16,
        format: u8,
    ) -> Result<(), Error<F::Error>> {
        if let Some(length) = self.oversized
            && let Some(head) = Self::read_head(flash, self.start, index, format).await?
            && length <= head.longest
        {
            return Err(Error::BufferTooSmall {
                needed: head.longest.into(),
            });
        }
        Ok(())
    }

    fn max<F: NorFlash>(&self) -> usize {
        usize::from(self.longest).min(Self::longest_item::<F>(usize::MAX))
    }
}

/// A page that is being filled and is not in use yet, from [`Page::prepare`]. Until
/// [`NewPage::take_into_use`] it has no head, so after a power cut it is a free page, whatever is
/// in it. Then it is erased and filled again, and torn items take no room for good.
///
/// Dropping it has the same effect as a power cut.
#[must_use = "it does not count until it is taken into use"]
#[derive(Debug)]
pub struct NewPage<const META: usize> {
    page: Page<META>,
    head: [u8; Head::SIZE],
    /// False if an operation failed or was dropped, so that something may be missing.
    complete: bool,
}

impl<const META: usize> NewPage<META> {
    /// As [`Page::append`]. After an error the page can no longer be taken into use.
    pub async fn append<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
        item: &[u8],
    ) -> Result<Append, Error<F::Error>> {
        let complete = core::mem::replace(&mut self.complete, false);
        let result = self.page.append(flash, item).await?;
        self.complete = complete;
        Ok(result)
    }

    /// As [`Page::room_left`].
    pub async fn room_left<F: MultiwriteNorFlash>(
        &mut self,
        flash: &mut F,
    ) -> Result<usize, Error<F::Error>> {
        self.page.room_left(flash).await
    }

    /// Writes the head. From then on the page is the newest, so everything that it is to have at
    /// the start must be in it: an item for which `append` returned [`Append::Failed`] is not.
    ///
    /// `None` if the flash did not keep the head: the page is worn out. The next start may still
    /// find it in use, because one copy is enough. So if another page is taken instead, it needs
    /// a higher generation than this one had. After an error, read the pages again.
    pub async fn take_into_use<F: NorFlash>(
        self,
        flash: &mut F,
    ) -> Result<Option<Page<META>>, Error<F::Error>> {
        if !self.complete {
            return Err(Error::Incomplete);
        }
        let written = write_head(flash, self.page.start, &self.head).await?;
        Ok(written.then_some(self.page))
    }
}

/// Writes both copies. False if the flash did not keep one.
async fn write_head<F: NorFlash>(
    flash: &mut F,
    start: u32,
    head: &[u8; Head::SIZE],
) -> Result<bool, Error<F::Error>> {
    for copy in 0..2 {
        if !write(flash, start + copy * Head::SIZE as u32, head).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Reads from anywhere, for the bytes that the store manages.
pub async fn read<F: NorFlash>(
    flash: &mut F,
    address: u32,
    bytes: &mut [u8],
) -> Result<(), Error<F::Error>> {
    flash.read(address, bytes).await.map_err(Error::Flash)
}

/// Writes, and reads it back. False if the flash holds something else, as it does when the place
/// was not blank or is worn out.
pub async fn write<F: NorFlash>(
    flash: &mut F,
    address: u32,
    bytes: &[u8],
) -> Result<bool, Error<F::Error>> {
    flash.write(address, bytes).await.map_err(Error::Flash)?;
    let mut address = address;
    for wanted in bytes.chunks(CHUNK) {
        let mut found = [0; CHUNK];
        let Some(found) = found.get_mut(..wanted.len()) else {
            return Ok(false);
        };
        read(flash, address, found).await?;
        if found != wanted {
            return Ok(false);
        }
        address += wanted.len() as u32;
    }
    Ok(true)
}
