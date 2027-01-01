//! A queue in flash that keeps an application's records until they are confirmed, across
//! resets and power cuts.
//!
//! ```
//! # use amigo_flash_mock::MockFlash;
//! # use amigo_outbox::{Outbox, Seq, ThinOlder};
//! # embassy_futures::block_on(async {
//! # let flash = MockFlash::new(64 * 1024, 1);
//! // Room in RAM for 16 pages and for records of up to 240 bytes.
//! let mut outbox = Outbox::<_, _, 16, 256>::open(flash, 0..0x10000, ThinOlder::new()).await?;
//! outbox.push(Some(1_800_000_000), b"snow 112 cm").await?;
//!
//! let mut buffer = [0; 240];
//! let mut last = Seq::START;
//! while let Some(record) = outbox.next_after(last, &mut buffer).await? {
//!     last = record.seq;
//!     // Send it. When the receiver has answered:
//!     outbox.confirm(last).await?;
//! }
//! # Ok::<(), amigo_outbox::Error<amigo_flash_mock::MockError>>(())
//! # }).unwrap();
//! ```
//!
//! # What is kept
//!
//! - A record is safe once [`Outbox::push`] returns `Ok`. If the power fails before that, it is
//!   either there or not, and never in part.
//! - Its number is never given to another record, also when the queue is empty.
//! - When the flash is full, a [`FullPolicy`] chooses what goes. [`Stats::removed`] counts it.
//! - If the power fails while the records that stay are copied, the interrupted copy takes up
//!   room until its page is erased. After many such cuts in a row, more of the oldest records are
//!   removed than the policy chose. They are counted too, and new records are still accepted.
//! - Records lost to damaged flash are counted in [`Stats::damaged`].
//!
//! # Use of flash
//!
//! The first two pages hold reserved numbers, the others records. The records inside one page
//! are a queue of `sequential-storage`, which finds torn and damaged records. The pages
//! themselves are managed here, because that library can lose records or refuse new ones after
//! an interrupted erase: it cannot tell a partly erased page from one in use.
//!
//! Only [`Outbox::push`] erases, and only pages that hold no waiting record.

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod format;
mod numbers;
mod outbox;
mod policy;

pub use outbox::{Error, Outbox, Record, Stats};
pub use policy::{DropOldest, FullPolicy, RecordInfo, RefuseNew, ThinOlder};

/// Bytes that one record takes in flash besides its own.
pub const RECORD_OVERHEAD: usize = amigo_pages::ITEM_OVERHEAD + format::RECORD_HEADER;

/// The number of a record. Later records have higher numbers, but not always the next one:
/// some are skipped at each start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Seq(pub u32);

impl Seq {
    /// Before every record.
    pub const START: Self = Self(0);
}
