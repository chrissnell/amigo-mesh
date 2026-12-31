//! What is written to flash, besides the framing of `sequential-storage`.
//!
//! ```text
//! page of records:  head | head again | note | note | state of 128 slots | records
//! ```
//!
//! - A **head** is written after the erase of its page has finished, so a page whose erase was
//!   interrupted is never taken for one in use. The page with the highest generation is the
//!   one being filled.
//! - A **note** is the head that the next page will get. It is written before that page is
//!   erased, so the counts of the erased page are not lost if the power fails then.
//! - A **slot** is the place of a record in its page. Its state says whether the record was
//!   stored, confirmed or removed. A record that was stored and is neither gone nor readable
//!   is damaged.

use crate::Seq;
use crate::policy::RecordInfo;

/// Also in the checksum of each head.
pub const VERSION: u8 = 1;

pub const HEAD_SIZE: u32 = amigo_pages::Head::SIZE as u32;
pub const NOTES: [u32; 2] = [2 * HEAD_SIZE, 3 * HEAD_SIZE];
pub const STATES: u32 = 4 * HEAD_SIZE;
pub const SLOTS: usize = 128;
/// Everything before the records.
pub const META_SIZE: usize = STATES as usize + SLOTS;

pub type Page = amigo_pages::Page<META_SIZE>;

/// Generation of a page without a head.
pub const ABSENT: u32 = 0;
/// Generation of a page that has lost its head, but still holds records.
pub const RESCUED: u32 = 1;
pub const FIRST_GENERATION: u32 = amigo_pages::Head::FIRST_GENERATION;

/// Totals are since the flash was first used, up to the moment this page was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    pub generation: u32,
    /// Where this page is.
    pub page: u16,
    /// Slots used in all pages.
    pub used: u32,
    /// Those of them whose page has been erased.
    pub recycled: u32,
    /// Records in erased pages that were removed to make space.
    pub removed: u32,
    /// Records in erased pages that were damaged.
    pub damaged: u32,
    /// Numbers below this were reserved. A second source, if the reservations are damaged.
    pub numbers: u32,
    /// Longest item that the outbox which filled this page could store.
    pub longest: u16,
}

impl Head {
    pub const BEFORE_FIRST: Self = Self {
        generation: FIRST_GENERATION - 1,
        page: 0,
        used: 0,
        recycled: 0,
        removed: 0,
        damaged: 0,
        numbers: 0,
        longest: 0,
    };

    pub fn encode(&self) -> [u8; HEAD_SIZE as usize] {
        amigo_pages::Head::from(self).encode(VERSION)
    }

    pub fn decode(bytes: &[u8; HEAD_SIZE as usize]) -> Option<Self> {
        amigo_pages::Head::decode(bytes, VERSION).map(Self::from)
    }
}

impl From<&Head> for amigo_pages::Head {
    fn from(head: &Head) -> Self {
        Self {
            generation: head.generation,
            page: head.page,
            longest: head.longest,
            words: [
                head.used,
                head.recycled,
                head.removed,
                head.damaged,
                head.numbers,
            ],
        }
    }
}

impl From<amigo_pages::Head> for Head {
    fn from(head: amigo_pages::Head) -> Self {
        let [used, recycled, removed, damaged, numbers] = head.words;
        Self {
            generation: head.generation,
            page: head.page,
            used,
            recycled,
            removed,
            damaged,
            numbers,
            longest: head.longest,
        }
    }
}

/// A change to a slot, as the bits it clears. More than one bit each, so that one damaged bit
/// cannot make a waiting record look confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Mark {
    Stored = 0b0000_0011,
    /// Confirmed, or copied to another page.
    Done = 0b0001_1100,
    /// Removed to make space.
    Removed = 0b1110_0000,
}

#[derive(Debug, Clone, Copy)]
pub struct SlotState(pub u8);

impl SlotState {
    pub const UNUSED: Self = Self(0xFF);

    pub fn with(self, mark: Mark) -> Self {
        Self(self.0 & !(mark as u8))
    }

    /// Whether the mark was made. One bit may be wrong, except in `Stored`: a readable record
    /// is there whatever its slot says.
    pub fn has(self, mark: Mark) -> bool {
        let cleared = (!self.0 & mark as u8).count_ones();
        match mark {
            Mark::Stored => cleared == 2,
            Mark::Done | Mark::Removed => cleared >= 2,
        }
    }

    pub fn is_gone(self) -> bool {
        self.has(Mark::Done) || self.has(Mark::Removed)
    }

    pub fn is_used(self) -> bool {
        self.has(Mark::Stored) || self.is_gone()
    }
}

pub const RECORD_HEADER: usize = 12;
const HAS_TIME: u8 = 1;

/// In front of the application's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordHeader {
    pub seq: Seq,
    pub time: Option<u32>,
    pub level: u8,
    pub slot: u8,
}

impl RecordHeader {
    pub fn encode(&self) -> [u8; RECORD_HEADER] {
        let [a, b, c, d] = self.seq.0.to_le_bytes();
        let [e, f, g, h] = self.time.unwrap_or(0).to_le_bytes();
        let flags = if self.time.is_some() { HAS_TIME } else { 0 };
        [
            a, b, c, d, e, f, g, h, VERSION, flags, self.level, self.slot,
        ]
    }

    /// The header and the application's bytes.
    pub fn split(item: &[u8]) -> Option<(Self, &[u8])> {
        let (header, bytes) = item.split_first_chunk::<RECORD_HEADER>()?;
        let [a, b, c, d, e, f, g, h, version, flags, level, slot] = *header;
        (version == VERSION && usize::from(slot) < SLOTS).then_some((
            Self {
                seq: Seq(u32::from_le_bytes([a, b, c, d])),
                time: (flags & HAS_TIME != 0).then_some(u32::from_le_bytes([e, f, g, h])),
                level,
                slot,
            },
            bytes,
        ))
    }

    pub fn info(&self, len: usize) -> RecordInfo {
        RecordInfo {
            seq: self.seq,
            time: self.time,
            level: self.level,
            len,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: Head = Head {
        generation: 77,
        page: 0x1234,
        used: 5,
        recycled: 4,
        removed: 3,
        damaged: 2,
        numbers: 640,
        longest: 1024,
    };

    #[test]
    fn head_round_trips_and_every_flipped_bit_is_found() {
        let bytes = HEAD.encode();
        assert_eq!(Head::decode(&bytes), Some(HEAD));
        for bit in 0..bytes.len() * 8 {
            let mut bytes = bytes;
            bytes[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(Head::decode(&bytes), None);
        }
        assert_eq!(Head::decode(&[0xFF; 32]), None);
        assert_eq!(Head::decode(&[0; 32]), None);
    }

    #[test]
    fn record_round_trips() {
        for time in [None, Some(0), Some(u32::MAX)] {
            let header = RecordHeader {
                seq: Seq(0x0102_0304),
                time,
                level: 9,
                slot: 127,
            };
            let mut item = header.encode().to_vec();
            item.extend(b"data");
            assert_eq!(
                RecordHeader::split(&item),
                Some((header, b"data".as_slice()))
            );
        }
        assert_eq!(RecordHeader::split(&[0; 11]), None);
    }

    #[test]
    fn one_wrong_bit_never_removes_a_waiting_record() {
        for state in [SlotState::UNUSED, SlotState::UNUSED.with(Mark::Stored)] {
            for bit in 0..8 {
                assert!(!SlotState(state.0 ^ (1 << bit)).is_gone());
            }
        }
        for mark in [Mark::Done, Mark::Removed] {
            let state = SlotState::UNUSED.with(Mark::Stored).with(mark);
            for bit in 0..8 {
                assert!(SlotState(state.0 ^ (1 << bit)).has(mark));
            }
        }
    }

    extern crate std;
}
