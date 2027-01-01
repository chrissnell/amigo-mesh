//! `sequential-storage` on the mock: that it works, and what it returns after damage.
//! The damage cases record the library's behaviour. If an update changes one of them, the code
//! that detects damage must be checked again.

use core::ops::Range;

use amigo_flash_mock::{Cut, Fault, MockError, MockFlash, Operation, SECTOR_SIZE};
use embassy_futures::block_on;
use sequential_storage::Error;
use sequential_storage::cache::Cache;
use sequential_storage::map::{MapConfig, MapStorage};
use sequential_storage::queue::{QueueConfig, QueueStorage};

const SIZE: usize = 4 * SECTOR_SIZE;
const RANGE: Range<u32> = 0..SIZE as u32;
const KEY: u16 = 7;
/// Length and checksums, before the key and the value.
const ITEM_HEADER: u32 = 8;

fn store(flash: &mut MockFlash, key: u16, value: &[u8]) -> Result<(), Error<MockError>> {
    let mut map = MapStorage::<u16, _, _>::new(flash, MapConfig::new(RANGE), Cache::new_uncached());
    block_on(map.store_item(&mut [0; 1024], &key, &value))
}

fn fetch(flash: &mut MockFlash, key: u16) -> Result<Option<Vec<u8>>, Error<MockError>> {
    let mut map = MapStorage::<u16, _, _>::new(flash, MapConfig::new(RANGE), Cache::new_uncached());
    let mut buffer = [0; 1024];
    let value = block_on(map.fetch_item::<&[u8]>(&mut buffer, &key))?;
    Ok(value.map(<[u8]>::to_vec))
}

fn holding(values: &[&[u8]]) -> MockFlash {
    let mut flash = MockFlash::new(SIZE, 1);
    for value in values {
        store(&mut flash, KEY, value).unwrap();
    }
    flash
}

/// Address of the last copy of `value`.
fn find(flash: &MockFlash, value: &[u8]) -> u32 {
    let mut windows = flash.bytes().windows(value.len());
    u32::try_from(windows.rposition(|w| w == value).unwrap()).unwrap()
}

#[test]
fn map_works_through_many_page_changes() {
    let mut flash = MockFlash::new(SIZE, 1);
    for round in 0..300_u32 {
        for key in 0..5_u16 {
            store(&mut flash, key, &[round.to_le_bytes(); 20].concat()).unwrap();
        }
    }
    for key in 0..5 {
        let expected = [299_u32.to_le_bytes(); 20].concat();
        assert_eq!(fetch(&mut flash, key).unwrap(), Some(expected));
    }
    assert_eq!(fetch(&mut flash, 5).unwrap(), None);
    assert!(flash.erase_counts().iter().all(|n| *n > 5));
    assert_eq!(flash.stats().impossible_words, 0);
}

#[test]
fn queue_works_with_second_writes_to_a_word() {
    let mut flash = MockFlash::new(SIZE, 1);
    let mut queue = QueueStorage::new(&mut flash, QueueConfig::new(RANGE), Cache::new_uncached());
    let mut buffer = [0; 64];
    for round in 0..1000_u32 {
        block_on(queue.push(&[round.to_le_bytes(); 8].concat(), false)).unwrap();
        block_on(queue.push(&[1, 2, 3], false)).unwrap();
        let first = block_on(queue.pop(&mut buffer)).unwrap().unwrap().to_vec();
        assert_eq!(first, [round.to_le_bytes(); 8].concat());
        let second = block_on(queue.pop(&mut buffer)).unwrap().unwrap().to_vec();
        assert_eq!(second, [1, 2, 3]);
    }
    assert!(block_on(queue.pop(&mut buffer)).unwrap().is_none());
    assert_eq!(flash.stats().impossible_words, 0);
}

#[test]
fn erased_flash_reads_as_none() {
    let mut flash = MockFlash::new(SIZE, 1);
    assert_eq!(fetch(&mut flash, KEY).unwrap(), None);

    let mut flash = holding(&[b"first"]);
    flash.blank(RANGE);
    assert_eq!(fetch(&mut flash, KEY).unwrap(), None);
}

#[test]
fn damaged_data_bit_returns_older_value() {
    let mut flash = holding(&[b"first", b"second", b"third"]);
    let address = find(&flash, b"third");
    flash.flip_bit(address, 3);
    assert_eq!(fetch(&mut flash, KEY).unwrap().unwrap(), b"second");
}

#[test]
fn damaged_length_returns_older_value() {
    let mut flash = holding(&[b"first", b"second", b"third"]);
    let item = find(&flash, b"third") - 2 - ITEM_HEADER;
    flash.flip_bit(item + 4, 0);
    assert_eq!(fetch(&mut flash, KEY).unwrap().unwrap(), b"second");
}

#[test]
fn damaged_only_value_reads_as_none() {
    let mut flash = holding(&[b"only"]);
    let address = find(&flash, b"only");
    flash.flip_bit(address, 0);
    assert_eq!(fetch(&mut flash, KEY).unwrap(), None);
}

#[test]
fn lost_start_marker_makes_a_read_erase_the_page() {
    let mut flash = holding(&[b"wanted"]);
    let mut other = 0_u32;
    while flash.bytes()[SECTOR_SIZE - 4..SECTOR_SIZE] == [0xFF; 4] {
        store(&mut flash, KEY + 1, &[other.to_le_bytes(); 25].concat()).unwrap();
        other += 1;
    }
    assert_eq!(fetch(&mut flash, KEY).unwrap().unwrap(), b"wanted");

    flash.blank(0..4);
    flash.reset_stats();
    assert_eq!(fetch(&mut flash, KEY).unwrap(), None);
    assert_eq!(flash.erase_counts(), [1, 0, 0, 0]);
    assert!(flash.bytes()[..SECTOR_SIZE].iter().all(|b| *b == 0xFF));
}

#[test]
fn read_error_is_reported() {
    let mut flash = holding(&[b"first"]);
    flash.inject(Fault {
        operation: Operation::Read,
        range: RANGE,
        times: Some(1),
    });
    let error = Error::Storage {
        value: MockError::Injected(Operation::Read),
    };
    assert_eq!(fetch(&mut flash, KEY), Err(error));
    assert_eq!(fetch(&mut flash, KEY).unwrap().unwrap(), b"first");
}

const RARE: u16 = 1;

fn numbered(n: u32) -> Vec<u8> {
    [n.to_le_bytes(); 25].concat()
}

/// Saves until every page has been reused, and cuts the power at every write, or at every
/// erase, of the first few saves and of each one that erases a page. `check` gets the flash
/// with its power back, and the number of the interrupted save.
fn cut_everywhere(wanted: Operation, seeds: u64, mut check: impl FnMut(MockFlash, u32)) {
    let mut flash = MockFlash::new(SIZE, 1);
    store(&mut flash, RARE, b"rare").unwrap();
    store(&mut flash, KEY, &numbered(0)).unwrap();
    let mut n = 0;
    while flash.erase_counts().contains(&0) {
        n += 1;
        let before = flash.clone();
        store(&mut flash, KEY, &numbered(n)).unwrap();
        let steps = flash.stats().steps - before.stats().steps;
        if flash.stats().erases == before.stats().erases && n > 3 {
            continue;
        }
        for step in 0..steps {
            for seed in 0..seeds {
                let mut cut = before.clone();
                cut.reseed(seed);
                cut.cut_power_at(Cut::Step(step));
                store(&mut cut, KEY, &numbered(n)).unwrap_err();
                let (operation, _) = cut.interrupted().unwrap();
                if operation != wanted {
                    break;
                }
                cut.power_on();
                check(cut, n);
            }
        }
    }
}

#[test]
fn cut_during_a_write_leaves_old_or_new_value() {
    let mut cuts = 0;
    cut_everywhere(Operation::Write, 4, |mut flash, n| {
        cuts += 1;
        let value = fetch(&mut flash, KEY).unwrap().unwrap();
        assert!(value == numbered(n) || value == numbered(n - 1));
        assert_eq!(fetch(&mut flash, RARE).unwrap().unwrap(), b"rare");

        store(&mut flash, KEY, &numbered(n + 1)).unwrap();
        assert_eq!(fetch(&mut flash, KEY).unwrap().unwrap(), numbered(n + 1));
    });
    assert!(cuts > 400);
}

/// If the erase had cleared the end marker of a page but not its start marker, the library
/// takes the oldest page for the newest. It then returns something older than the last save, or
/// nothing, and refuses every later save. Two copies with revision numbers are the remedy.
#[test]
fn cut_during_an_erase_can_lose_both_values() {
    let (mut fine, mut older, mut none, mut stuck) = (0, 0, 0, 0);
    cut_everywhere(Operation::Erase, 200, |mut flash, n| {
        match fetch(&mut flash, KEY).unwrap() {
            None => none += 1,
            Some(value) if value == numbered(n) || value == numbered(n - 1) => fine += 1,
            Some(_) => older += 1,
        }
        match store(&mut flash, KEY, &numbered(n + 1)) {
            Ok(()) => assert_eq!(fetch(&mut flash, KEY).unwrap().unwrap(), numbered(n + 1)),
            Err(error) => {
                assert_eq!(error, Error::Corrupted {});
                for _ in 0..5 {
                    let again = store(&mut flash, KEY, &numbered(n + 1));
                    assert_eq!(again, Err(Error::Corrupted {}));
                }
                stuck += 1;
            }
        }
    });
    assert!(fine > 0 && older > 0 && none > 0 && stuck > 0);
}
