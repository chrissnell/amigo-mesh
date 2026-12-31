//! Pages of flash for stores that must survive a power cut at any moment.
//!
//! `sequential-storage` finds torn and damaged items well, but it knows a page only by a marker
//! at each end. After an interrupted erase it can take a partly erased page for a blank one, or
//! for the newest. Then it loses what it accepts, or refuses everything. So here it only frames
//! and checks the items inside one [`Page`], and it can never erase. Pages are told apart by a
//! [`Head`] with a rising number and a checksum, which is written after the erase has finished.
//!
//! This crate has no store. A store decides what its items mean, which pages it still needs, and
//! when to erase one. The rules that make it safe:
//!
//! 1. Use only pages for which [`Page::read_head`] finds a head. Any other page is free, whatever
//!    is in it.
//! 2. Write only to the page with the highest generation, see [`newest`].
//! 3. Erase only the oldest page in use, or a free one. Everything still wanted in it must
//!    already be in a newer page. If the power fails between, both have it, and the newer page
//!    counts.
//! 4. Take a free page into use only with [`Page::create`], with a generation above all others.
//! 5. An erase that was interrupted early can leave the head and some of the items. So a note
//!    that something was removed is also wanted, for as long as the page may hold what it is
//!    about. Without it, that would be back.
//! 6. After an error, or if a future was dropped before it finished, read the pages again.
//!
//! To move what is wanted out of the oldest page in one pass:
//!
//! ```
//! # use amigo_flash_mock::{MockFlash, MockError};
//! # use amigo_pages::{Append, Error, Head, Page, Position};
//! # type Result<T> = core::result::Result<T, Error<MockError>>;
//! # async fn example(flash: &mut MockFlash) -> Result<()> {
//! # let head = Head { generation: Head::FIRST_GENERATION, page: 0, longest: 100, words: [0; 5] };
//! # let mut oldest = Page::<64>::create(flash, 0, 1, &head).await?.unwrap();
//! # oldest.append(flash, b"wanted").await?;
//! # oldest.append(flash, b"old").await?;
//! # let mut newest = Page::<64>::create(flash, 4096, 1, &head).await?.unwrap();
//! # let wanted = |item: &[u8], _: Position| item != b"old";
//! let mut buffer = [0; 100];
//! let mut from = Position::START;
//! while let Some(found) = oldest.next(flash, from, &mut buffer).await? {
//!     from = found.after;
//!     let item = &buffer[..found.len];
//!     if wanted(item, found.at) && newest.append(flash, item).await? == Append::Failed {
//!         // Another page is needed. `oldest` must not be erased yet.
//!     }
//! }
//! # let found = newest.next(flash, Position::START, &mut buffer).await?.unwrap();
//! # assert_eq!(&buffer[..found.len], b"wanted");
//! # assert!(newest.next(flash, found.after, &mut buffer).await?.is_none());
//! # Ok(())
//! # }
//! # embassy_futures::block_on(example(&mut MockFlash::new(8192, 1))).unwrap();
//! ```

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use core::fmt;

mod head;
mod page;
mod view;

pub use head::{Head, in_turn, newest, oldest_first};
pub use page::{
    Append, Found, HEADS_SIZE, ITEM_OVERHEAD, Page, Position, Step, Visited, item_size, read, write,
};

/// Reads and writes are of multiples of this many bytes, at multiples of it.
pub const WORD: usize = 4;

/// Why an operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error<E> {
    /// The flash driver returned an error.
    Flash(E),
    /// The flash took a write, but holds something else.
    NotWritten,
    /// The item is longer than the page was opened for.
    TooLong {
        /// Longest item possible.
        max: usize,
    },
    /// The buffer is shorter than the longest item that may be in the page.
    BufferTooSmall {
        /// Size that is enough.
        needed: usize,
    },
    /// This flash or this size of a page is not supported, see [`Page::supports`].
    BadLayout,
    /// `sequential-storage` failed in a way that is not expected.
    Library,
}

impl<E: fmt::Debug> fmt::Display for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flash(error) => write!(f, "flash error: {error:?}"),
            Self::NotWritten => f.write_str("the flash did not keep what was written"),
            Self::TooLong { max } => write!(f, "longer than {max} bytes"),
            Self::BufferTooSmall { needed } => write!(f, "the buffer needs {needed} bytes"),
            Self::BadLayout => f.write_str("this flash is not supported"),
            Self::Library => f.write_str("unexpected error in the storage library"),
        }
    }
}

impl<E: fmt::Debug> core::error::Error for Error<E> {}
