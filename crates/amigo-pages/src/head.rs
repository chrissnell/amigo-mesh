use crate::WORD;

/// Says that a page is in use. It is written twice, after the erase of the page has finished. So
/// a page that has one was erased completely before anything was written to it. Its next erase may have been
/// interrupted before it reached the head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    /// Higher than that of every page opened before. At least [`Head::FIRST_GENERATION`].
    pub generation: u32,
    /// Which page of the store this is, counted from 0. A head that was meant for another place
    /// is not accepted.
    pub page: u16,
    /// Longest item that whoever fills this page may store.
    pub longest: u16,
    /// For the store.
    pub words: [u32; 5],
}

impl Head {
    /// Bytes in flash, of one copy.
    pub const SIZE: usize = 32;
    /// Lower generations are never found in flash. A store can use 0 for "not in use", as
    /// [`newest`] and [`oldest_first`] do, and 1 for a purpose of its own.
    pub const FIRST_GENERATION: u32 = 2;

    /// `format` is a number that each kind of store chooses for itself, and changes when it
    /// changes what it writes. A head with another one is not accepted.
    pub fn encode(&self, format: u8) -> [u8; Self::SIZE] {
        let place = u32::from(self.page) | u32::from(self.longest) << 16;
        let words = [self.generation, place].into_iter().chain(self.words);
        let mut bytes = [0; Self::SIZE];
        let mut crc = Crc::new(format);
        let (chunks, _) = bytes.as_chunks_mut::<WORD>();
        let mut chunks = chunks.iter_mut();
        for (word, chunk) in words.zip(&mut chunks) {
            *chunk = word.to_le_bytes();
            crc.add(chunk);
        }
        if let Some(last) = chunks.next() {
            *last = crc.finish().to_le_bytes();
        }
        bytes
    }

    /// `None` if it is damaged, torn, or of another format.
    pub fn decode(bytes: &[u8; Self::SIZE], format: u8) -> Option<Self> {
        let (chunks, _) = bytes.as_chunks::<WORD>();
        let words: &[[u8; WORD]; 8] = chunks.try_into().ok()?;
        let [data @ .., crc] = words;
        let mut check = Crc::new(format);
        data.iter().for_each(|word| check.add(word));
        if check.finish() != u32::from_le_bytes(*crc) {
            return None;
        }
        let [generation, place, words @ ..] = data.map(u32::from_le_bytes);
        let [a, b, c, d] = place.to_le_bytes();
        (generation >= Self::FIRST_GENERATION).then_some(Self {
            generation,
            page: u16::from_le_bytes([a, b]),
            longest: u16::from_le_bytes([c, d]),
            words,
        })
    }
}

/// The page with the highest generation. 0 means that a page is not in use.
pub fn newest(generations: impl IntoIterator<Item = u32>) -> Option<usize> {
    generations
        .into_iter()
        .enumerate()
        .filter(|(_, generation)| *generation > 0)
        .max_by_key(|(_, generation)| *generation)
        .map(|(index, _)| index)
}

/// The pages in use, in the order in which they were opened. An item in a later one is newer.
/// `generation` returns 0 for a page that is not in use.
///
/// Needs no memory, but calls `generation` for each of `count` pages at each step.
pub fn oldest_first(
    count: usize,
    generation: impl Fn(usize) -> u32,
) -> impl Iterator<Item = usize> {
    let mut last = (0, usize::MAX);
    core::iter::from_fn(move || {
        last = (0..count)
            .map(|index| (generation(index), index))
            .filter(|page| *page > last)
            .min()?;
        Some(last.1)
    })
}

/// All pages, beginning with the one after `current`. Taking the first free one in this order
/// wears pages evenly.
pub fn in_turn(current: Option<usize>, count: usize) -> impl Iterator<Item = usize> {
    let first = current.map_or(0, |current| current + 1).min(count);
    (first..count).chain(0..first)
}

/// CRC-32, as in Ethernet and zip.
struct Crc(u32);

impl Crc {
    fn new(format: u8) -> Self {
        let mut crc = Self(u32::MAX);
        crc.add(&[format]);
        crc
    }

    fn add(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u32::from(*byte);
            for _ in 0..8 {
                let carry = self.0 & 1;
                self.0 = (self.0 >> 1) ^ (0xEDB8_8320 * carry);
            }
        }
    }

    fn finish(&self) -> u32 {
        !self.0
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;

    const HEAD: Head = Head {
        generation: 77,
        page: 0x1234,
        longest: 1024,
        words: [5, 4, 3, 2, 640],
    };

    #[test]
    fn crc_matches_the_standard() {
        let mut crc = Crc::new(b'1');
        crc.add(b"23456789");
        assert_eq!(crc.finish(), 0xCBF4_3926);
    }

    #[test]
    fn head_round_trips_and_every_flipped_bit_is_found() {
        let bytes = HEAD.encode(1);
        assert_eq!(Head::decode(&bytes, 1), Some(HEAD));
        assert_eq!(Head::decode(&bytes, 2), None);
        for bit in 0..bytes.len() * 8 {
            let mut bytes = bytes;
            bytes[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(Head::decode(&bytes, 1), None);
        }
        for format in 0..=255 {
            assert_eq!(Head::decode(&[0xFF; 32], format), None);
            assert_eq!(Head::decode(&[0; 32], format), None);
        }
    }

    #[test]
    fn low_generations_are_not_accepted() {
        for generation in 0..4 {
            let head = Head { generation, ..HEAD };
            let found = Head::decode(&head.encode(1), 1);
            assert_eq!(found, (generation >= 2).then_some(head));
        }
    }

    #[test]
    fn pages_are_ordered_by_generation() {
        let generations = [7, 0, 3, 9, 1, 0];
        let order: Vec<_> = oldest_first(6, |index| generations[index]).collect();
        assert_eq!(order, [4, 2, 0, 3]);
        assert_eq!(newest(generations), Some(3));
        assert_eq!(oldest_first(3, |_| 0).count(), 0);
        assert_eq!(newest([0, 0]), None);
        // Equal ones do not occur in flash, except for the store's own 1.
        assert_eq!(oldest_first(3, |_| 1).collect::<Vec<_>>(), [0, 1, 2]);
    }

    #[test]
    fn every_page_has_its_turn() {
        let turns = |current| in_turn(current, 4).collect::<Vec<_>>();
        assert_eq!(turns(None), [0, 1, 2, 3]);
        assert_eq!(turns(Some(1)), [2, 3, 0, 1]);
        assert_eq!(turns(Some(3)), [0, 1, 2, 3]);
    }
}
