//! The store of values by key, with the power cut at every step of a save.

mod storage_common;

use amigo_flash_mock::{Cut, MockError, MockFlash, Operation, SECTOR_SIZE};
use amigo_mesh::storage::store::StoreError;
use amigo_pages::{HEADS_SIZE, Page, Step};
use embassy_futures::block_on;
use storage_common::*;

const CUT: Result<()> = Err(StoreError::Flash(MockError::PowerLost));

/// Everything must still work, for long enough to use each page again, and after a restart.
fn use_further(flash: &mut MockFlash, mut model: Model, random: &mut Random, longest: u64) {
    let pages = flash.erase_counts().len() as u64;
    let end = flash.stats().erases + pages + 1;
    let mut tries = 0;
    while flash.stats().erases < end && tries < 400 {
        tries += 1;
        let (key, value) = random.change(longest);
        match save(&mut store(flash), key, &value) {
            Ok(()) => model.insert(key, value),
            Err(StoreError::Full) => None,
            Err(error) => panic!("{error:?}"),
        };
    }
    assert_eq!(contents(&mut store(flash)), model);
    assert_eq!(flash.stats().impossible_words, 0);
}

/// Cuts every step of saves that build a page, and of some that do not.
fn cut_every_step(pages: usize, longest: u64, builds: u32) {
    let mut random = Random(pages as u64 + longest);
    let mut flash = blank(pages);
    let mut model = Model::new();
    let (mut built, mut saves, mut erases, mut writes) = (0, 0_u32, 0, 0);
    while built < builds {
        let (key, value) = random.change(longest);
        let (before, old) = (flash.clone(), model.clone());
        match save(&mut store(&mut flash), key, &value) {
            Ok(()) => model.insert(key, value.clone()),
            Err(error) => {
                assert_eq!(error, StoreError::Full);
                continue;
            }
        };
        saves += 1;
        let builds = flash.stats().erases > before.stats().erases;
        built += u32::from(builds);
        if !builds && !saves.is_multiple_of(20) {
            continue;
        }
        let steps = flash.stats().steps - before.stats().steps;
        // Long values take hundreds of steps. Each kind of them is there many times.
        for step in (0..steps).filter(|step| steps < 300 || step % 7 == 0 || steps - step < 20) {
            for seed in 0..seeds(4) {
                let mut cut = before.clone();
                cut.reseed(seed ^ step << 32 ^ u64::from(saves) << 48);
                cut.cut_power_at(Cut::Step(step));
                assert_eq!(save(&mut store(&mut cut), key, &value), CUT);
                let is_erase = cut.interrupted().unwrap().0 == Operation::Erase;
                if !is_erase && seed >= seeds(1) {
                    break;
                }
                cut.power_on();
                erases += u32::from(is_erase);
                writes += u32::from(!is_erase);
                // A restart changes nothing, but the first saves after it may be cut too.
                let mut possible = vec![old.clone(), model.clone()];
                for _ in 0..random.below(4) {
                    let (key, value) = random.change(longest);
                    cut.cut_power_at(Cut::Step(random.below(40)));
                    let result = save(&mut store(&mut cut), key, &value);
                    let full = result == Err(StoreError::Full);
                    cut.power_on();
                    let mut changed = possible.clone();
                    changed.iter_mut().for_each(|model| {
                        model.insert(key, value.clone());
                    });
                    match result {
                        Ok(()) => possible = changed,
                        _ if full => {}
                        _ => possible.extend(changed),
                    }
                }
                let changes = cut.stats().steps;
                let found = contents(&mut store(&mut cut));
                assert_eq!(cut.stats().steps, changes, "reading changed the flash");
                assert!(possible.contains(&found), "step {step}, seed {seed}");
                use_further(&mut cut, found, &mut random, longest);
            }
        }
    }
    println!("{pages} pages, values up to {longest}: {erases} erases, {writes} writes cut");
    assert!(erases > 0 && writes > 0);
}

#[test]
fn cut_every_step_with_2_pages() {
    cut_every_step(2, 150, 3);
}

#[test]
fn cut_every_step_with_3_pages() {
    cut_every_step(3, 150, 4);
}

#[test]
fn cut_every_step_with_5_pages() {
    cut_every_step(5, 300, 3);
}

/// Saves that need several new pages, and stores that are often full.
#[test]
fn cut_every_step_of_a_nearly_full_store() {
    cut_every_step(3, 1100, 3);
    cut_every_step(2, 700, 2);
}

/// However often the power fails while a page is built, there must be room to build it.
#[test]
fn a_page_can_be_built_after_any_number_of_cuts() {
    let mut flash = blank(2);
    let mut model = Model::new();
    for (n, key) in all_keys().take(12).enumerate() {
        let value = vec![n as u8; 320];
        save(&mut store(&mut flash), key, &value).unwrap();
        model.insert(key, value);
    }
    let mut random = Random(6);
    let next = |n: u32| (1, vec![n as u8; 320]);
    save(&mut store(&mut flash), 1, &next(1).1).unwrap_or_default();
    model = contents(&mut store(&mut flash));
    for n in 0..200 {
        let (key, value) = next(n);
        flash.cut_power_at(Cut::Step(random.below(900)));
        let result = save(&mut store(&mut flash), key, &value);
        flash.power_on();
        assert!(result.is_ok() || result == CUT);
        let found = contents(&mut store(&mut flash));
        let mut new = model.clone();
        new.insert(key, value);
        assert!(found == new || result.is_err() && found == model);
        model = found;
    }
}

/// An interrupted erase can leave the head of a page and its first items. If one of them is a
/// value that was removed later, only the note about that, in a newer page, keeps it away.
#[test]
fn a_removed_value_never_comes_back() {
    const ADMIN: u16 = 0x100;
    for pages in [2, 3] {
        let mut flash = blank(pages);
        let mut n = 0_u8;
        let mut other = |flash: &mut MockFlash| {
            n = n.wrapping_add(1);
            save(&mut store(flash), 1, &[n; 100]).unwrap();
        };
        save(&mut store(&mut flash), ADMIN, b"admin").unwrap();
        for _ in 0..30 {
            other(&mut flash);
        }
        save(&mut store(&mut flash), ADMIN, b"").unwrap();
        assert_eq!(flash.stats().erases, 1, "both must be in one page");

        // Up to the save that erases that page.
        let mut before = flash.clone();
        while flash.erase_counts()[0] == 1 {
            before = flash.clone();
            other(&mut flash);
        }
        let (mut left, mut back, mut forgotten) = (0, 0, 0);
        for seed in 0..seeds(100) {
            let mut cut = before.clone();
            cut.reseed(seed);
            cut.cut_power_at(Cut::Step(0));
            assert_eq!(save(&mut store(&mut cut), 1, &[0; 100]), CUT);
            assert_eq!(cut.interrupted(), Some((Operation::Erase, 0)));
            cut.power_on();
            left += u32::from(first_page_has_only(&mut cut, b"admin"));

            for _ in 0..2 {
                let found = load(&mut store(&mut cut), ADMIN).unwrap();
                back += u32::from(found.as_deref() == Some(b"admin"));
                forgotten += u32::from(found.is_none());
                if found != Some(vec![]) {
                    break;
                }
                for n in 0..100 {
                    save(&mut store(&mut cut), 1, &[n; 100]).unwrap();
                }
            }
        }
        assert_eq!((back, forgotten), (0, 0), "(back, forgotten)");
        println!("{pages} pages: the erased page still had the old value {left} times");
        assert!(left > 0);
    }
}

/// Whether the first page has a head and the value, but not that it was removed.
fn first_page_has_only(flash: &mut MockFlash, value: &[u8]) -> bool {
    let head = Page::<HEADS_SIZE>::read_head(flash, 0, 0, 2);
    if block_on(head).unwrap().is_none() {
        return false;
    }
    let mut page = block_on(Page::<HEADS_SIZE>::load(flash, 0, BUFFER as u16)).unwrap();
    let (mut has_value, mut has_note) = (false, false);
    let see = |item: &[u8]| {
        let is_admin = item[..2] == 0x100_u16.to_le_bytes();
        has_value |= is_admin && item[4..] == *value;
        has_note |= is_admin && item.len() == 4;
        Step::Next
    };
    block_on(page.visit(flash, &mut [0; SECTOR_SIZE], see)).unwrap();
    has_value && !has_note
}
