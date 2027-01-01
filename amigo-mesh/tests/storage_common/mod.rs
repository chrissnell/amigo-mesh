//! `AMIGO_STORAGE_SEEDS=n` tries n times as many patterns for each power cut.
#![allow(dead_code, reason = "each test file uses a part of this")]

pub mod node;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ops::Range;

use amigo_flash_mock::{MockError, MockFlash, Operation, SECTOR_SIZE};
use amigo_mesh::storage::store::{Loaded, MapStore, Saved, StoreError};
use embassy_futures::block_on;
use embedded_storage_async::nor_flash::{ErrorType, MultiwriteNorFlash, NorFlash, ReadNorFlash};

/// Two kinds of rows and two single records.
pub static KEYS: [Range<u16>; 3] = [1..3, 0x100..0x108, 0x1000..0x1006];
pub const KEY_COUNT: usize = 16;
/// Pages of the largest store in these tests, but for the large ones.
pub const PAGES: usize = 5;
pub const BUFFER: usize = 1200;

pub type Store<'f> = MapStore<&'f mut MockFlash, PAGES, KEY_COUNT>;
pub type Model = BTreeMap<u16, Vec<u8>>;
pub type Result<T> = core::result::Result<T, StoreError<MockError>>;

pub fn seeds(default: u64) -> u64 {
    default * std::env::var("AMIGO_STORAGE_SEEDS").map_or(1, |n| n.parse::<u64>().unwrap())
}

pub fn blank(pages: usize) -> MockFlash {
    MockFlash::new(pages * SECTOR_SIZE, 1)
}

pub fn store(flash: &mut MockFlash) -> Store<'_> {
    MapStore::new(flash, &KEYS)
}

/// For flash without damage, where nothing is ever given up.
pub fn save(store: &mut Store<'_>, key: u16, value: &[u8]) -> Result<()> {
    let saved = block_on(store.save(key, value, &mut [0; BUFFER]))?;
    assert_eq!(saved, Saved::default());
    Ok(())
}

pub fn load(store: &mut Store<'_>, key: u16) -> Result<Option<Vec<u8>>> {
    let mut buffer = [0; BUFFER];
    Ok(match block_on(store.load(key, &mut buffer))? {
        Loaded::Found(value) => Some(value.to_vec()),
        Loaded::NeverWritten | Loaded::Lost => None,
    })
}

pub fn all_keys() -> impl Iterator<Item = u16> {
    KEYS.iter().cloned().flatten()
}

/// Everything in the store, found in each of the three ways.
pub fn contents(store: &mut Store<'_>) -> Model {
    let loaded: Model = all_keys()
        .filter_map(|key| Some((key, load(store, key).unwrap()?)))
        .collect();

    let mut visited = Vec::new();
    let see = |key, value: &[u8]| visited.push((key, value.to_vec()));
    block_on(store.visit(&mut [0; BUFFER], see)).unwrap();
    assert_eq!(visited.len(), loaded.len(), "a key was shown twice");
    assert_eq!(visited.into_iter().collect::<Model>(), loaded);

    let mut opened = Model::new();
    let see = |key, value: &[u8]| {
        opened.insert(key, value.to_vec());
    };
    let summary = block_on(store.open(&mut [0; BUFFER], see)).unwrap();
    assert_eq!(opened, loaded);
    assert_eq!(usize::from(summary.keys), loaded.len());
    loaded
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

    /// Also ones that look like blank or cleared flash.
    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        match self.below(6) {
            0 => vec![0xFF; len],
            1 => vec![0; len],
            _ => (0..len).map(|_| self.below(256) as u8).collect(),
        }
    }

    pub fn change(&mut self, longest: u64) -> (u16, Vec<u8>) {
        let limit = [1, 10, 100, 100, longest + 1][self.below(5) as usize];
        let len = self.below(limit) as usize;
        let key = all_keys().nth(self.below(KEY_COUNT as u64) as usize);
        (key.unwrap(), self.bytes(len))
    }
}

/// Flash that a test can look at and change while a store has it. Writes that touch the range in
/// the cell are reported as done, but do nothing.
pub struct Shared<'a>(pub &'a RefCell<MockFlash>, pub &'a Cell<Option<(u32, u32)>>);

thread_local! {
    /// How many reads work, and how many fail after that.
    static READS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

/// Runs something while `fails` reads of [`Shared`] flash fail after `good` ones.
pub fn fail_some_reads(good: u64, fails: u64, run: impl FnOnce()) {
    READS.set((good, fails));
    run();
    READS.set((0, 0));
}

/// Runs something while only so many more reads of [`Shared`] flash work.
pub fn fail_reads_after(count: u64, run: impl FnOnce()) {
    fail_some_reads(count, u64::MAX, run);
}

impl ErrorType for Shared<'_> {
    type Error = MockError;
}

#[allow(clippy::await_holding_refcell_ref, reason = "the mock never waits")]
impl ReadNorFlash for Shared<'_> {
    const READ_SIZE: usize = MockFlash::READ_SIZE;

    async fn read(&mut self, offset: u32, bytes: &mut [u8]) -> core::result::Result<(), MockError> {
        match READS.get() {
            (0, 0) => {}
            (0, fails) => {
                READS.set((0, fails - 1));
                return Err(MockError::Injected(Operation::Read));
            }
            (good, fails) => READS.set((good - 1, fails)),
        }
        self.0.borrow_mut().read(offset, bytes).await
    }

    fn capacity(&self) -> usize {
        self.0.borrow().capacity()
    }
}

#[allow(clippy::await_holding_refcell_ref, reason = "the mock never waits")]
impl NorFlash for Shared<'_> {
    const WRITE_SIZE: usize = MockFlash::WRITE_SIZE;
    const ERASE_SIZE: usize = MockFlash::ERASE_SIZE;

    async fn erase(&mut self, from: u32, to: u32) -> core::result::Result<(), MockError> {
        self.0.borrow_mut().erase(from, to).await
    }

    async fn write(&mut self, offset: u32, bytes: &[u8]) -> core::result::Result<(), MockError> {
        let end = offset + bytes.len() as u32;
        if self
            .1
            .get()
            .is_some_and(|(from, to)| offset < to && from < end)
        {
            return Ok(());
        }
        self.0.borrow_mut().write(offset, bytes).await
    }
}

impl MultiwriteNorFlash for Shared<'_> {}
