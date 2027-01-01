//! The store of values by key, without power cuts.

mod storage_common;

use std::cell::{Cell, RefCell};
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use amigo_flash_mock::{Fault, MockError, MockFlash, Operation, SECTOR_SIZE};
use amigo_mesh::storage::driver::{FlashDriver, Simulated};
use amigo_mesh::storage::flash::{FlashArbiter, FlashError};
use amigo_mesh::storage::gate::{FlashOp, QuietGate, ReadOnly, Refused};
use amigo_mesh::storage::store::{Loaded, MapStore, Saved, StoreError, VALUE_OFFSET, value_size};
use amigo_pages::ITEM_OVERHEAD;
use embassy_futures::block_on;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use storage_common::*;

/// Bytes for items in a page, after the two copies of its head.
const ROOM: usize = SECTOR_SIZE - 64;

fn opened(store: &mut Store<'_>) -> amigo_mesh::storage::store::Summary {
    block_on(store.open(&mut [0; BUFFER], |_, _| {})).unwrap()
}

#[test]
fn agrees_with_a_simple_map() {
    for pages in 2..=PAGES {
        for seed in 0..seeds(4) {
            let mut random = Random(seed);
            let mut flash = blank(pages);
            let mut model = Model::new();
            for _ in 0..4 {
                let mut store = store(&mut flash);
                for _ in 0..100 {
                    let (key, value) = random.change(150);
                    save(&mut store, key, &value).unwrap();
                    assert_eq!(load(&mut store, key).unwrap(), Some(value.clone()));
                    model.insert(key, value);
                }
                assert_eq!(contents(&mut store), model);
            }
            assert_eq!(contents(&mut store(&mut flash)), model);
            assert_eq!(flash.stats().impossible_words, 0);
            assert!(flash.erase_counts().iter().all(|count| *count > 0));
        }
    }
}

#[test]
fn a_new_store_holds_nothing() {
    let mut flash = blank(2);
    let mut store = store(&mut flash);
    assert_eq!(opened(&mut store), Default::default());
    let mut buffer = [0; BUFFER];
    for key in all_keys() {
        let loaded = block_on(store.load(key, &mut buffer));
        assert_eq!(loaded, Ok(Loaded::NeverWritten));
    }
    assert_eq!((flash.stats().writes, flash.stats().erases), (0, 0));
}

#[test]
fn opening_and_loading_need_no_permit() {
    let mut flash = blank(3);
    for n in 0..100_u8 {
        save(&mut store(&mut flash), 1, &[n; 100]).unwrap();
    }
    let arbiter = FlashArbiter::<NoopRawMutex, _, _>::new(Simulated(&mut flash), ReadOnly);
    let part = arbiter.partition(0..3 * SECTOR_SIZE as u32).unwrap();
    let mut store = MapStore::<_, 3, KEY_COUNT>::new(part, &KEYS);
    let mut buffer = [0; BUFFER];
    let loaded = block_on(store.load(1, &mut buffer));
    assert_eq!(loaded, Ok(Loaded::Found(&[99; 100])));
    let refused = Err(StoreError::Flash(FlashError::Refused));
    assert_eq!(block_on(store.save(1, b"no", &mut buffer)), refused);
    let loaded = block_on(store.load(1, &mut buffer));
    assert_eq!(loaded, Ok(Loaded::Found(&[99; 100])));
}

// ---- Full ----

#[test]
fn a_full_store_refuses_before_it_changes_anything() {
    let mut random = Random(5);
    let mut refused = 0;
    for pages in 2..=4 {
        for _ in 0..seeds(6) {
            let mut flash = blank(pages);
            let mut model = Model::new();
            for _ in 0..200 {
                let (key, value) = random.change(1100);
                let before = flash.clone();
                let mut store = store(&mut flash);
                match save(&mut store, key, &value) {
                    Ok(()) => {
                        model.insert(key, value);
                    }
                    Err(error) => {
                        assert_eq!(error, StoreError::Full);
                        assert_eq!(contents(&mut store), model);
                        assert_eq!(flash.bytes(), before.bytes());
                        refused += 1;
                        // It is only refused if every page but one is that full.
                        let others = model.iter().filter(|(other, _)| **other != key);
                        let used: usize = others.map(|(_, value)| value_size(value.len())).sum();
                        let size = value_size(value.len());
                        assert!(used + (pages - 1) * size > (pages - 1) * ROOM);
                    }
                }
            }
            assert_eq!(contents(&mut store(&mut flash)), model);
            assert_eq!(flash.stats().impossible_words, 0);
        }
    }
    println!("refused {refused} times");
    assert!(refused > 0);
}

#[test]
fn a_full_store_can_shrink_a_value() {
    let mut flash = blank(2);
    let mut store = store(&mut flash);
    let keys: Vec<u16> = all_keys().take(4).collect();
    let largest = ROOM / 4 - value_size(0);
    for key in &keys {
        save(&mut store, *key, &vec![7; largest]).unwrap();
    }
    assert_eq!(save(&mut store, 0x1000, b""), Err(StoreError::Full));
    // The same size again, then less.
    for n in 0..10 {
        save(&mut store, keys[n % 4], &vec![n as u8; largest]).unwrap();
    }
    save(&mut store, keys[0], b"").unwrap();
    save(&mut store, 0x1000, b"fits now").unwrap();
    assert_eq!(contents(&mut store).len(), 5);
}

// ---- What cannot be stored or read ----

#[test]
fn wrong_uses_are_refused() {
    let mut flash = blank(2);
    let mut store = store(&mut flash);
    for key in [0, 3, 0xFF, 0x108, u16::MAX] {
        assert_eq!(save(&mut store, key, b"x"), Err(StoreError::UnknownKey));
        assert_eq!(load(&mut store, key), Err(StoreError::UnknownKey));
    }
    let max = BUFFER - VALUE_OFFSET;
    save(&mut store, 1, &vec![1; max]).unwrap();
    let too_long = Err(StoreError::TooLong { max });
    assert_eq!(save(&mut store, 1, &vec![1; max + 1]), too_long);
    assert_eq!(load(&mut store, 1).unwrap().unwrap().len(), max);
    let mut buffer = [0; 100];
    let short = block_on(store.load(1, &mut buffer));
    assert_eq!(short, Err(StoreError::BufferTooSmall { needed: BUFFER }));

    let mut large = [0; 2 * SECTOR_SIZE];
    let mut whole_page = MapStore::<_, 2, KEY_COUNT>::new(blank(2), &KEYS);
    let max = ROOM - 8 - VALUE_OFFSET;
    let too_long = block_on(whole_page.save(1, &vec![3; max + 1], &mut large));
    assert_eq!(too_long, Err(StoreError::TooLong { max }));
    for n in 0..5 {
        assert_eq!(
            block_on(whole_page.save(1, &vec![n; max], &mut large)),
            Ok(Saved::default())
        );
    }
}

#[test]
fn bad_layouts_are_refused() {
    let mut buffer = [0; BUFFER];
    let mut one_page = MapStore::<_, 4, KEY_COUNT>::new(blank(1), &KEYS);
    let mut too_many_pages = MapStore::<_, 4, KEY_COUNT>::new(blank(5), &KEYS);
    let mut too_many_keys = MapStore::<_, 4, 15>::new(blank(4), &KEYS);
    let bad = Err(StoreError::BadLayout);
    assert_eq!(block_on(one_page.open(&mut buffer, |_, _| {})), bad);
    assert_eq!(block_on(too_many_pages.open(&mut buffer, |_, _| {})), bad);
    assert_eq!(block_on(too_many_keys.open(&mut buffer, |_, _| {})), bad);
}

#[test]
fn a_longer_item_of_newer_firmware_protects_the_store() {
    let mut flash = blank(3);
    let mut newer = MapStore::<_, 3, KEY_COUNT>::new(&mut flash, &KEYS);
    let mut large = [0; 2000];
    assert_eq!(
        block_on(newer.save(1, b"short", &mut large)),
        Ok(Saved::default())
    );
    assert_eq!(
        block_on(newer.save(1, &[4; 1500], &mut large)),
        Ok(Saved::default())
    );
    assert_eq!(
        block_on(newer.save(2, b"other", &mut large)),
        Ok(Saved::default())
    );

    let before = flash.clone();
    let mut older = store(&mut flash);
    let error = StoreError::Newer { needed: 2000 };
    // Not the older value "short".
    assert_eq!(load(&mut older, 1), Err(error));
    assert_eq!(load(&mut older, 2), Err(error));
    assert_eq!(save(&mut older, 2, b"new"), Err(error));
    assert_eq!(flash.bytes(), before.bytes());

    let mut newer = MapStore::<_, 3, KEY_COUNT>::new(&mut flash, &KEYS);
    let loaded = block_on(newer.load(1, &mut large));
    assert_eq!(loaded, Ok(Loaded::Found(&[4; 1500])));
}

#[test]
fn keys_of_another_program_are_counted() {
    let mut flash = blank(2);
    save(&mut store(&mut flash), 1, b"known").unwrap();
    save(&mut store(&mut flash), 0x1005, b"row 5").unwrap();
    static FEWER: [std::ops::Range<u16>; 2] = [1..3, 0x1000..0x1002];
    let mut fewer = MapStore::<_, 2, 4>::new(&mut flash, &FEWER);
    let mut seen = vec![];
    let see = |key, value: &[u8]| seen.push((key, value.to_vec()));
    let summary = block_on(fewer.open(&mut [0; BUFFER], see)).unwrap();
    assert_eq!((summary.keys, summary.unknown), (1, 1));
    assert_eq!(seen, [(1, b"known".to_vec())]);
}

#[test]
fn a_read_error_is_not_an_empty_store() {
    let mut flash = blank(3);
    save(&mut store(&mut flash), 1, b"value").unwrap();
    let error = Err(StoreError::Flash(MockError::Injected(Operation::Read)));
    let fault = |times| Fault {
        operation: Operation::Read,
        range: 0..32,
        times,
    };

    flash.inject(fault(Some(1)));
    let mut once = store(&mut flash);
    assert_eq!(load(&mut once, 1), error);
    assert_eq!(load(&mut once, 1), Ok(Some(b"value".to_vec())));

    for (times, works) in [(Some(2), true), (Some(3), false)] {
        flash.inject(fault(times));
        let mut store = store(&mut flash);
        let mut pauses = 0;
        let mut buffer = [0; BUFFER];
        let open = store.open_with_retries(&mut buffer, |_, _| {}, async || pauses += 1);
        assert_eq!(block_on(open).is_ok(), works);
        assert_eq!(pauses, 2);
    }
}

#[test]
fn a_failed_save_leaves_the_old_or_the_new_value() {
    let mut random = Random(9);
    let mut flash = blank(2);
    let mut model = Model::new();
    let mut failed = 0;
    for n in 0..600 {
        let (key, value) = random.change(300);
        let (operation, start) = match n % 3 {
            0 => (Operation::Write, random.below(8192) as u32 & !3),
            1 => (Operation::Erase, random.below(8192) as u32),
            _ => (Operation::Read, random.below(8192) as u32 & !3),
        };
        flash.inject(Fault {
            operation,
            range: start..start + 200,
            times: Some(1),
        });
        let mut store = store(&mut flash);
        let result = save(&mut store, key, &value);
        // Goes on with the same store, as a node does. Each fault can stop one more operation.
        let found = (0..2).find_map(|_| load(&mut store, key).ok()).unwrap();
        if result.is_ok() || found.as_ref() == Some(&value) {
            assert_eq!(found, Some(value.clone()));
            model.insert(key, value);
        } else {
            assert_eq!(found.as_ref(), model.get(&key));
        }
        failed += u32::from(result.is_err());
        flash.clear_faults();
        assert_eq!(contents(&mut storage_common::store(&mut flash)), model);
    }
    assert!(failed > 50);
}

/// The value was written, but reading it back failed. What the store says must agree with what a
/// restart would find.
#[test]
fn a_save_that_failed_at_the_end_is_not_forgotten() {
    let flash = RefCell::new(blank(2));
    let ignored = Cell::new(None);
    let mut store = MapStore::<_, 2, KEY_COUNT>::new(Shared(&flash, &ignored), &KEYS);
    let mut buffer = [0; BUFFER];
    let saved = block_on(store.save(1, &[1; 100], &mut buffer));
    assert_eq!(saved, Ok(Saved::default()));
    let data = (64 + value_size(100) + ITEM_OVERHEAD + VALUE_OFFSET) as u32;
    flash.borrow_mut().inject(Fault {
        operation: Operation::Read,
        range: data..data + 4,
        times: Some(1),
    });
    let error = StoreError::Flash(MockError::Injected(Operation::Read));
    let failed = block_on(store.save(1, &[2; 100], &mut buffer));
    assert_eq!(failed, Err(error));
    let loaded = block_on(store.load(1, &mut buffer));
    assert_eq!(loaded, Ok(Loaded::Found(&[2; 100])));
}

// ---- Damage ----

#[test]
fn a_lost_value_is_told_from_one_never_written() {
    let mut flash = blank(3);
    let mut first = store(&mut flash);
    save(&mut first, 1, b"will be lost").unwrap();
    save(&mut first, 2, b"stays").unwrap();
    assert_eq!(opened(&mut first).lost, 0);

    let text = b"will be lost";
    let at = flash.bytes().windows(12).position(|w| w == text).unwrap();
    flash.flip_bit(at as u32, 3);
    let mut buffer = [0; BUFFER];
    let mut damaged = store(&mut flash);
    let summary = opened(&mut damaged);
    assert_eq!((summary.keys, summary.lost), (1, 1));
    assert_eq!(block_on(damaged.load(1, &mut buffer)), Ok(Loaded::Lost));

    // It is still known after every page was built again.
    for n in 0..200_u8 {
        save(&mut damaged, 2, &[n; 100]).unwrap();
    }
    let mut store = store(&mut flash);
    assert_eq!(block_on(store.load(1, &mut buffer)), Ok(Loaded::Lost));
    save(&mut store, 1, b"repaired").unwrap();
    assert_eq!(opened(&mut store).lost, 0);
    let other = block_on(store.load(0x100, &mut buffer));
    assert_eq!(other, Ok(Loaded::NeverWritten));
}

/// How many keys there were is also in what was copied, not only in the last value saved.
#[test]
fn copied_values_know_what_was_lost() {
    let mut flash = blank(2);
    for key in [1, 0x100, 2] {
        save(&mut store(&mut flash), key, &[7; 100]).unwrap();
    }
    while flash.erase_counts()[1] == 0 {
        save(&mut store(&mut flash), 2, &[8; 100]).unwrap();
    }
    // Only the second page, without the value that was saved last.
    flash.blank(0..SECTOR_SIZE as u32);
    let last = flash.bytes().windows(9).rposition(|w| w == [8; 9]);
    flash.flip_bit(last.unwrap() as u32, 0);
    let summary = opened(&mut store(&mut flash));
    assert_eq!((summary.keys, summary.lost), (2, 1));
}

#[test]
fn damage_while_running_is_noticed() {
    let mut flash = blank(2);
    save(&mut store(&mut flash), 1, b"earlier").unwrap();
    save(&mut store(&mut flash), 1, b"the latest").unwrap();
    let text = b"the latest";
    let at = flash.bytes().windows(10).position(|w| w == text).unwrap();
    let flash = RefCell::new(flash);
    let ignored = Cell::new(None);
    let mut store = MapStore::<_, 2, KEY_COUNT>::new(Shared(&flash, &ignored), &KEYS);
    let mut buffer = [0; BUFFER];
    let loaded = block_on(store.load(1, &mut buffer));
    assert_eq!(loaded, Ok(Loaded::Found(text)));
    flash.borrow_mut().flip_bit(at as u32, 0);
    let loaded = block_on(store.load(1, &mut buffer));
    assert_eq!(loaded, Ok(Loaded::Found(b"earlier")));
}

/// Every bit of the flash in turn, or a sample of them. The store must go on working even if
/// what is left would not fit.
#[test]
fn one_damaged_bit_costs_at_most_one_value() {
    let mut random = Random(3);
    let mut flash = blank(3);
    let mut model = Model::new();
    let mut history: Vec<(u16, Vec<u8>)> = vec![];
    for _ in 0..150 {
        let (key, value) = random.change(150);
        save(&mut store(&mut flash), key, &value).unwrap();
        model.insert(key, value.clone());
        history.push((key, value));
    }
    let mut changed = 0;
    for _ in 0..seeds(1500) {
        let mut damaged = flash.clone();
        let address = random.below(3 * SECTOR_SIZE as u64) as u32;
        damaged.flip_bit(address, random.below(8) as u8);
        let mut store = store(&mut damaged);
        let mut found = contents(&mut store);
        let different: Vec<u16> = all_keys()
            .filter(|key| found.get(key) != model.get(key))
            .collect();
        assert!(different.len() <= 1, "{address:#x}: {different:x?}");
        for key in different {
            changed += 1;
            if let Some(value) = found.get(&key) {
                assert!(history.contains(&(key, value.clone())));
            } else {
                assert_eq!(opened(&mut store).lost, 1);
            }
        }
        let mut given_up = 0;
        for _ in 0..60 {
            let (key, value) = random.change(150);
            let saved = block_on(store.save(key, &value, &mut [0; BUFFER])).unwrap();
            given_up += saved.given_up as usize;
            found.insert(key, value);
        }
        let mut end = contents(&mut store);
        end.retain(|key, value| found.get(key) == Some(value));
        assert!(end.len() + given_up >= found.len());
    }
    assert!(changed > 0);
}

/// The newest copy of a value is damaged, and the oldest page, which should hold nothing that
/// counts, has an older one that fits nowhere else.
#[test]
fn an_old_value_that_fits_nowhere_does_not_block_the_store() {
    let mut flash = blank(2);
    let mut store = store(&mut flash);
    save(&mut store, 1, &[1; 1000]).unwrap();
    save(&mut store, 2, &[2; 1000]).unwrap();
    save(&mut store, 0x100, &[3; 1000]).unwrap();
    // The second page is built: 2 and 0x100 are copied, then 1 is new.
    save(&mut store, 1, &[4; 1000]).unwrap();
    assert_eq!(store.close().stats().erases, 2);
    save(&mut storage_common::store(&mut flash), 0x101, &[7; 800]).unwrap();
    let at = flash.bytes().windows(9).position(|w| w == [4; 9]).unwrap();
    flash.flip_bit(at as u32, 0);

    let mut store = storage_common::store(&mut flash);
    assert_eq!(load(&mut store, 1).unwrap(), Some(vec![1; 1000]));
    let mut buffer = [0; BUFFER];
    // Refused before the old value is given up, so that is still there.
    let too_large = block_on(store.save(0x1000, &[5; 1190], &mut buffer));
    assert_eq!(too_large, Err(StoreError::Full));
    assert_eq!(load(&mut store, 1).unwrap(), Some(vec![1; 1000]));

    let saved = block_on(store.save(0x1000, &[5; 1000], &mut buffer));
    assert_eq!(saved, Ok(Saved { given_up: 1 }));
    assert_eq!(block_on(store.load(1, &mut buffer)), Ok(Loaded::Lost));
    for key in [2, 0x1000, 1, 2] {
        save(&mut store, key, &[6; 500]).unwrap();
    }
    assert_eq!(contents(&mut store).len(), 5);
}

/// Values of a worn page must not disappear with it.
#[test]
fn a_page_that_cannot_be_written_loses_nothing() {
    let mut flash = blank(2);
    let mut model = Model::new();
    let mut random = Random(4);
    while flash.stats().erases < 4 {
        let (key, value) = random.change(150);
        save(&mut store(&mut flash), key, &value).unwrap();
        model.insert(key, value);
    }
    for operation in [Operation::Erase, Operation::Write] {
        for sector in 0..2_u32 {
            let start = sector * SECTOR_SIZE as u32;
            flash.inject(Fault {
                operation,
                range: start..start + SECTOR_SIZE as u32,
                times: None,
            });
            let mut stuck = 0;
            for _ in 0..100 {
                let mut store = store(&mut flash);
                let (key, value) = random.change(150);
                match save(&mut store, key, &value) {
                    Ok(()) => {
                        model.insert(key, value);
                    }
                    Err(_) => stuck += 1,
                }
                assert_eq!(contents(&mut store), model);
            }
            assert!(stuck > 0);
            flash.clear_faults();
        }
    }
}

/// The flash takes the second copy of a head but does not keep it. The page is complete, and its
/// first copy counts. The page after it must be newer.
#[test]
fn a_page_with_half_a_head_is_followed_by_a_newer_one() {
    for pages in [2, 3] {
        let flash = RefCell::new(blank(pages));
        let ignored = Cell::new(None);
        let part = Shared(&flash, &ignored);
        let mut store = MapStore::<_, PAGES, KEY_COUNT>::new(part, &KEYS);
        let mut buffer = [0; BUFFER];
        let mut failed = 0;
        for n in 0..4000_u32 {
            // Another page each time, and often none.
            let page = n % 5 * SECTOR_SIZE as u32;
            ignored.set(Some((page + 32, page + 64)));
            let value = n.to_le_bytes().repeat(25);
            match block_on(store.save(1, &value, &mut buffer)) {
                Ok(saved) => assert_eq!(saved, Saved::default()),
                Err(error) => {
                    assert_eq!(error, StoreError::NotWritten);
                    failed += 1;
                }
            }
            ignored.set(None);
            let mut again = flash.borrow().clone();
            assert_eq!(
                load(&mut storage_common::store(&mut again), 1),
                Ok(Some(value.clone()))
            );
            let loaded = block_on(store.load(1, &mut buffer));
            assert_eq!(loaded, Ok(Loaded::Found(&value)));
        }
        assert!(failed > 3, "{failed}");
    }
}

/// Part of the page does not keep what is written. A page must not count if something that was to
/// be copied is missing.
#[test]
fn an_item_that_was_not_kept_is_never_taken_for_stored() {
    let mut random = Random(12);
    let flash = RefCell::new(blank(2));
    let ignored = Cell::new(None);
    let mut store = MapStore::<_, 2, KEY_COUNT>::new(Shared(&flash, &ignored), &KEYS);
    let mut buffer = [0; BUFFER];
    let mut model = Model::new();
    let mut failed = 0;
    for _ in 0..5000 {
        let start = random.below(2 * SECTOR_SIZE as u64) as u32 & !3;
        ignored.set(Some((start, start + random.below(4096) as u32)));
        let (key, value) = random.change(150);
        let result = block_on(store.save(key, &value, &mut buffer));
        ignored.set(None);
        let mut again = flash.borrow().clone();
        let found = contents(&mut storage_common::store(&mut again));
        if result.is_ok() || found.get(&key) == Some(&value) {
            model.insert(key, value);
        }
        failed += u32::from(result.is_err());
        assert_eq!(found, model);
    }
    assert!(failed > 10, "{failed}");
}

/// A new page keeps nothing from some place on, or has one bad spot. In the first case it must not
/// count, because something is missing in it. In the second there is room to try once more.
#[test]
fn a_new_page_must_have_everything() {
    let mut random = Random(13);
    let mut full = blank(2);
    let mut model = Model::new();
    for key in all_keys() {
        let value = random.bytes(80);
        save(&mut store(&mut full), key, &value).unwrap();
        model.insert(key, value);
    }
    // Up to the save that builds the second page.
    let value = vec![9; 80];
    let mut before = full.clone();
    while full.erase_counts()[1] == 0 {
        before = full.clone();
        save(&mut store(&mut full), 1, &value).unwrap();
    }
    model.insert(1, value);

    let page = SECTOR_SIZE as u32;
    for offset in (0..KEY_COUNT as u32 * 92).step_by(20) {
        for only_a_spot in [false, true] {
            let flash = RefCell::new(before.clone());
            let start = page + 64 + offset;
            let end = if only_a_spot { start + 4 } else { 2 * page };
            let ignored = Cell::new(Some((start, end)));
            let mut store = MapStore::<_, PAGES, KEY_COUNT>::new(Shared(&flash, &ignored), &KEYS);
            let mut buffer = [0; BUFFER];
            let value = vec![10; 80];
            let result = block_on(store.save(1, &value, &mut buffer));
            let mut model = model.clone();
            if only_a_spot {
                assert_eq!(result, Ok(Saved::default()), "{offset}");
                model.insert(1, value);
            } else {
                assert_eq!(result, Err(StoreError::NotWritten), "{offset}");
            }
            ignored.set(None);
            let mut again = flash.borrow().clone();
            assert_eq!(contents(&mut storage_common::store(&mut again)), model);
            for n in 0..100 {
                let saved = block_on(store.save(2, &[n; 80], &mut buffer));
                assert_eq!(saved, Ok(Saved::default()));
            }
            model.insert(2, vec![99; 80]);
            let mut again = flash.borrow().clone();
            assert_eq!(contents(&mut storage_common::store(&mut again)), model);
        }
    }
}

// ---- Futures that are dropped ----

/// Lets a number of operations pass, and then none.
struct Stops(Cell<u32>);

impl QuietGate for Stops {
    type Permit<'a> = ();

    async fn permit(&self, _: FlashOp) -> core::result::Result<(), Refused> {
        poll_fn(|_| match self.0.get() {
            0 => Poll::Pending,
            left => {
                self.0.set(left - 1);
                Poll::Ready(())
            }
        })
        .await;
        Ok(())
    }
}

#[test]
fn a_dropped_save_leaves_the_old_or_the_new_value() {
    let mut random = Random(8);
    let mut flash = blank(2);
    let mut model = Model::new();
    let gate = Stops(Cell::new(0));
    let size = 2 * SECTOR_SIZE as u32;
    let arbiter = FlashArbiter::<NoopRawMutex, _, _>::new(Simulated(&mut flash), &gate);
    let part = arbiter.partition(0..size).unwrap();
    let mut store = MapStore::<_, 2, KEY_COUNT>::new(part, &KEYS);
    let mut buffer = [0; BUFFER];
    let mut dropped = 0;
    for _ in 0..500 {
        let (key, value) = random.change(150);
        gate.0.set(random.below(12) as u32);
        let done = {
            let save = pin!(store.save(key, &value, &mut buffer));
            save.poll(&mut Context::from_waker(Waker::noop()))
                .is_ready()
        };
        dropped += u32::from(!done);
        let found = match block_on(store.load(key, &mut buffer)).unwrap() {
            Loaded::Found(found) => Some(found.to_vec()),
            _ => None,
        };
        if done || found.as_ref() == Some(&value) {
            assert_eq!(found.as_ref(), Some(&value));
            model.insert(key, value);
        }
        // It must agree with what a restart would find.
        let part = arbiter.partition(0..size).unwrap();
        let mut again = MapStore::<_, 2, KEY_COUNT>::new(part, &KEYS);
        let mut buffer_again = [0; BUFFER];
        for key in all_keys() {
            let found = block_on(store.load(key, &mut buffer)).unwrap();
            let expected = model
                .get(&key)
                .map_or(Loaded::NeverWritten, |v| Loaded::Found(v));
            assert_eq!(found, expected);
            assert_eq!(block_on(again.load(key, &mut buffer_again)), Ok(expected));
        }
    }
    assert!(dropped > 50);
}

// ---- One short operation for each permit ----

/// Notes each operation of the chip, and each permit.
struct Noted<'a, D>(D, &'a RefCell<Vec<Note>>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Note {
    Permit(FlashOp),
    Write { address: u32, bytes: u32 },
    Erase,
    Returned,
}

impl<D: FlashDriver> FlashDriver for Noted<'_, D> {
    type Error = D::Error;

    fn capacity(&self) -> u32 {
        self.0.capacity()
    }

    fn read(&mut self, address: u32, words: &mut [u32]) -> Done<D::Error> {
        self.0.read(address, words)
    }

    fn write(&mut self, address: u32, words: &[u32]) -> Done<D::Error> {
        let bytes = 4 * words.len() as u32;
        self.1.borrow_mut().push(Note::Write { address, bytes });
        self.0.write(address, words)
    }

    fn erase_sector(&mut self, address: u32) -> Done<D::Error> {
        self.1.borrow_mut().push(Note::Erase);
        self.0.erase_sector(address)
    }
}

type Done<E> = core::result::Result<(), E>;

struct NotedPermit<'a>(&'a RefCell<Vec<Note>>);

impl Drop for NotedPermit<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().push(Note::Returned);
    }
}

struct NotingGate<'a>(&'a RefCell<Vec<Note>>);

impl QuietGate for NotingGate<'_> {
    type Permit<'a>
        = NotedPermit<'a>
    where
        Self: 'a;

    async fn permit(&self, op: FlashOp) -> core::result::Result<NotedPermit<'_>, Refused> {
        self.0.borrow_mut().push(Note::Permit(op));
        Ok(NotedPermit(self.0))
    }
}

/// The chip stops while it writes or erases. So each permit is for one sector, or for at most 256
/// bytes that do not cross a page of the chip, however long the value is.
#[test]
fn each_permit_is_for_one_short_operation() {
    let mut flash = blank(3);
    let notes = RefCell::new(vec![]);
    let driver = Noted(Simulated(&mut flash), &notes);
    let arbiter = FlashArbiter::<NoopRawMutex, _, _>::new(driver, NotingGate(&notes));
    let part = arbiter.partition(0..3 * SECTOR_SIZE as u32).unwrap();
    let mut store = MapStore::<_, 3, KEY_COUNT>::new(part, &KEYS);
    let mut buffer = [0; 3072 + VALUE_OFFSET];
    for n in 0..20 {
        for (key, len) in [(1, 3072), (2, 700), (0x100, 0), (0x101, 32)] {
            let saved = block_on(store.save(key, &vec![n; len], &mut buffer));
            assert_eq!(saved, Ok(Saved::default()));
        }
    }
    let notes = notes.into_inner();
    let (chunks, rest) = notes.as_chunks::<3>();
    assert!(rest.is_empty());
    let (mut heads, mut largest, mut erases) = (0, 0, 0);
    for chunk in chunks {
        match *chunk {
            [
                Note::Permit(FlashOp::Write),
                Note::Write { address, bytes },
                Note::Returned,
            ] => {
                assert!(bytes <= 256 && address % 256 + bytes <= 256);
                heads += u32::from(address % SECTOR_SIZE as u32 == 0 && bytes == 32);
                largest = largest.max(bytes);
            }
            [Note::Permit(FlashOp::Erase), Note::Erase, Note::Returned] => erases += 1,
            _ => panic!("{chunk:?}"),
        }
    }
    assert_eq!(heads, erases);
    assert!(erases > 10);
    assert_eq!(largest, 256);
}

// ---- Size, wear and reads ----

#[test]
fn a_store_is_small_in_ram() {
    type Large = MapStore<(), 32, 400>;
    let fixed = size_of::<MapStore<(), 0, 0>>();
    assert!(size_of::<Large>() <= fixed + 32 * 8 + 400 * 3);
    assert!(fixed <= 32, "{fixed}");
}

/// Runs saves in a store of the size of the real one, and prints what they cost.
fn measure<const PAGES: usize, const KEYS: usize>(
    name: &str,
    keys: &'static [std::ops::Range<u16>],
    len: impl Fn(u16) -> usize,
    saves: impl Iterator<Item = u16>,
) -> MockFlash {
    let mut buffer = [0; 3076];
    let flash = RefCell::new(blank(PAGES));
    let ignored = Cell::new(None);
    let mut store = MapStore::<_, PAGES, KEYS>::new(Shared(&flash, &ignored), keys);
    for key in keys.iter().cloned().flatten() {
        assert_eq!(
            block_on(store.save(key, &vec![1; len(key)], &mut buffer)),
            Ok(Saved::default())
        );
    }
    flash.borrow_mut().reset_stats();
    let mut worst = [0; 4];
    let mut count = 0_u32;
    for key in saves {
        count += 1;
        let value = vec![count as u8; len(key)];
        let before = flash.borrow().stats();
        assert_eq!(
            block_on(store.save(key, &value, &mut buffer)),
            Ok(Saved::default())
        );
        let after = flash.borrow().stats();
        let cost = [
            after.reads - before.reads,
            after.bytes_read - before.bytes_read,
            after.writes - before.writes,
            after.erases - before.erases,
        ];
        for (worst, cost) in worst.iter_mut().zip(cost) {
            *worst = cost.max(*worst);
        }
    }
    let mut flash = flash.into_inner();
    let total = flash.stats();
    let wear = flash.erase_counts().to_vec();
    let mean = (
        total.reads / u64::from(count),
        total.bytes_read / u64::from(count),
    );
    flash.reset_stats();
    let mut store = MapStore::<_, PAGES, KEYS>::new(flash, keys);
    block_on(store.open(&mut buffer, |_, _| {})).unwrap();
    let flash = store.close();
    let (low, high) = (wear.iter().min().unwrap(), wear.iter().max().unwrap());
    println!(
        "{name}: {count} saves, erases of a page {low} to {high}; mean save (reads, bytes) \
         {mean:?}; worst [reads, bytes read, writes, erases] {worst:?}; open {} reads, {} bytes",
        flash.stats().reads,
        flash.stats().bytes_read,
    );
    assert!(high - low <= 1);
    assert_eq!(worst[3], 1);
    // A new page is read twice: once to see that it is blank, once for what is stored in it.
    assert!(worst[1] < 6 * SECTOR_SIZE as u64);
    assert_eq!(
        (flash.stats().writes, flash.stats().impossible_words),
        (0, 0)
    );
    flash
}

#[test]
fn contacts_10000_replacements() {
    static CONTACTS: [std::ops::Range<u16>; 2] = [0x1000..0x10C8, 0x2000..0x20C8];
    let len = |key| if key < 0x2000 { 150 } else { 60 };
    let key = |n: u32| {
        let row = (n.wrapping_mul(2_654_435_761) >> 7) as u16 % 400;
        if row < 200 {
            0x1000 + row
        } else {
            0x2000 + row - 200
        }
    };
    measure::<32, 400>("contacts", &CONTACTS, len, (0..10_000).map(key));
}

#[test]
fn a_year_of_clock_marks() {
    static CORE: [std::ops::Range<u16>; 2] = [0..1, 1..41];
    let len = |key| if key == 0 { 32 } else { 190 };
    measure::<16, 41>("core", &CORE, len, (0..144 * 365).map(|_| 0));
}
