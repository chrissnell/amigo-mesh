//! `AMIGO_OUTBOX_SEEDS=n` tries n times as many patterns, as in the tests of the outbox.
#![allow(dead_code, reason = "each test file uses a part of this")]

use amigo_flash_mock::{MockError, MockFlash};
use amigo_pages::{Error, HEADS_SIZE, Head, Page, Position, Step};
use embassy_futures::block_on;

pub const META: usize = HEADS_SIZE;
pub const LONGEST: usize = 200;
pub const FORMAT: u8 = 9;

pub type Result<T> = core::result::Result<T, Error<MockError>>;
pub type Items = Vec<(Position, Vec<u8>)>;

pub fn seeds(default: u64) -> u64 {
    let factor = std::env::var("AMIGO_OUTBOX_SEEDS").map_or(1, |value| {
        value.parse().expect("AMIGO_OUTBOX_SEEDS: a number")
    });
    default * factor
}

/// SplitMix64.
pub struct Random(pub u64);

impl Random {
    pub fn below(&mut self, limit: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % limit
    }

    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        match self.below(6) {
            0 => vec![0xFF; len],
            1 => vec![0; len],
            _ => (0..len).map(|_| self.below(256) as u8).collect(),
        }
    }
}

pub fn head(generation: u32, page: u16) -> Head {
    Head {
        generation,
        page,
        longest: LONGEST as u16,
        words: [0; 5],
    }
}

pub fn visit(flash: &mut MockFlash, page: &mut Page<META>) -> Result<Vec<Vec<u8>>> {
    let mut items = vec![];
    let see = |item: &[u8]| {
        items.push(item.to_vec());
        Step::Next
    };
    block_on(page.visit(flash, &mut [0; LONGEST], see))?;
    Ok(items)
}

/// The same with `next`.
pub fn walk(flash: &mut MockFlash, page: &mut Page<META>) -> Result<Items> {
    let mut items = vec![];
    let mut buffer = [0; LONGEST];
    let mut from = Position::START;
    while let Some(found) = block_on(page.next(flash, from, &mut buffer))? {
        items.push((found.at, buffer[..found.len].to_vec()));
        from = found.after;
    }
    Ok(items)
}
