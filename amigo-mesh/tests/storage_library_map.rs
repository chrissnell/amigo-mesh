//! What the map of `sequential-storage` does by itself when the power fails during an erase.
//! It is measured here because our stores must not rely on more than this. If an update of the
//! library changes one of these results, nothing breaks, but the stores may become simpler.
//!
//! The counts are shares of the patterns that the simulated flash makes up, not probabilities
//! on a real chip. `AMIGO_STORAGE_SEEDS=n` tries n patterns for each erase, and prints them:
//! `AMIGO_STORAGE_SEEDS=80000 cargo test --release -p amigo-mesh --test storage_library_map -- --nocapture`

use core::ops::Range;

use amigo_flash_mock::{Cut, MockError, MockFlash, Operation, SECTOR_SIZE};
use embassy_futures::block_on;
use sequential_storage::Error;
use sequential_storage::cache::Cache;
use sequential_storage::cache::key_pointers::ArrayKeyPointers;
use sequential_storage::cache::page_pointers::ArrayPagePointers;
use sequential_storage::cache::page_states::ArrayPageStates;
use sequential_storage::map::{MapConfig, MapStorage};

const PAGES: usize = 4;
const RANGE: Range<u32> = 0..(PAGES * SECTOR_SIZE) as u32;
/// Length of the value of each key. Key 0 is saved once.
const LENGTHS: [usize; 8] = [80, 100, 48, 400, 180, 64, 240, 32];
const KEYS: usize = LENGTHS.len();
/// Saves tried after each cut. They go once around all pages.
const LATER_SAVES: u32 = 60;

type Map = MapStorage<
    u16,
    MockFlash,
    Cache<ArrayPageStates<PAGES>, ArrayPagePointers<PAGES>, ArrayKeyPointers<u16, KEYS>, u16>,
>;

/// As at a start: nothing is known about the flash yet.
fn open(flash: MockFlash) -> Map {
    let cache = Cache::new(
        ArrayPageStates::new(),
        ArrayPagePointers::new(),
        ArrayKeyPointers::new(),
    );
    MapStorage::new(flash, MapConfig::new(RANGE), cache)
}

/// Which key a save is for. Every second one is for key 1.
fn key_of(n: u32) -> usize {
    match n {
        0..8 => n as usize,
        _ if n.is_multiple_of(2) => 1,
        _ => 1 + (n as usize / 2) % (KEYS - 1),
    }
}

fn save(map: &mut Map, buffer: &mut [u8], key: usize, n: u32) -> Result<(), Error<MockError>> {
    let value: Vec<u8> = n.to_le_bytes().repeat(LENGTHS[key] / 4);
    block_on(map.store_item(buffer, &(key as u16), &&value[..]))
}

/// The number of the save that is found.
fn load(map: &mut Map, buffer: &mut [u8], key: usize) -> Result<Option<u32>, Error<MockError>> {
    let value = block_on(map.fetch_item::<&[u8]>(buffer, &(key as u16)))?;
    Ok(value.map(|bytes| u32::from_le_bytes(bytes[..4].try_into().unwrap())))
}

/// Each is the number of cuts after which it was seen at least once.
#[derive(Debug, Default)]
struct Outcomes {
    cuts: u32,
    older_value: u32,
    no_value: u32,
    load_buffer_too_small: u32,
    load_corrupted: u32,
    /// A later save returned `Ok`, and after a restart the value was not there.
    accepted_and_lost: u32,
    save_buffer_too_small: u32,
    every_save_refused: u32,
    /// A value that was still there after the cut disappeared through later saves.
    other_value_lost_later: u32,
    /// Something was lost, and no call ever returned an error.
    silent: u32,
    impossible_writes: u32,
}

fn check(flash: MockFlash, buffer: &mut [u8], mut allowed: [Vec<u32>; KEYS], out: &mut Outcomes) {
    let mut map = open(flash);
    map.flash().reset_stats();
    let (mut older, mut none, mut small, mut corrupted) = (false, false, false, false);
    let mut fine = [false; KEYS];
    for (key, allowed) in allowed.iter().enumerate() {
        match load(&mut map, buffer, key) {
            Ok(Some(n)) if allowed.contains(&n) => fine[key] = true,
            Ok(Some(_)) => older = true,
            Ok(None) => none = true,
            Err(Error::BufferTooSmall(_)) => small = true,
            Err(Error::Corrupted {}) => corrupted = true,
            Err(error) => panic!("{error:?}"),
        }
    }

    let (mut accepted, mut save_small, mut lost) = (0, false, false);
    let mut saved = [false; KEYS];
    for n in 0..LATER_SAVES {
        // Not key 0 and not the last one, to see whether they stay.
        let key = 1 + n as usize % (KEYS - 2);
        let number = 1_000_000 + n;
        match save(&mut map, buffer, key, number) {
            Ok(()) => {
                accepted += 1;
                saved[key] = true;
                allowed[key] = vec![number];
                if n < 8 || n.is_multiple_of(10) {
                    let mut restarted = open(map.flash().clone());
                    lost |= load(&mut restarted, buffer, key) != Ok(Some(number));
                }
            }
            Err(error) => {
                save_small |= matches!(error, Error::BufferTooSmall(_));
                allowed[key].push(number);
            }
        }
    }

    let impossible = map.flash().stats().impossible_words > 0;
    let mut map = open(map.destroy().0);
    let mut lost_later = false;
    for (key, allowed) in allowed.iter().enumerate() {
        let there = matches!(load(&mut map, buffer, key), Ok(Some(n)) if allowed.contains(&n));
        lost |= !there && saved[key];
        lost_later |= !there && !saved[key] && fine[key];
    }

    let error = small || corrupted || accepted < LATER_SAVES;
    let counters = [
        (&mut out.cuts, true),
        (&mut out.older_value, older),
        (&mut out.no_value, none),
        (&mut out.load_buffer_too_small, small),
        (&mut out.load_corrupted, corrupted),
        (&mut out.accepted_and_lost, lost),
        (&mut out.save_buffer_too_small, save_small),
        (&mut out.every_save_refused, accepted == 0),
        (&mut out.other_value_lost_later, lost_later),
        (
            &mut out.silent,
            !error && (older || none || lost || lost_later),
        ),
        (&mut out.impossible_writes, impossible),
    ];
    for (counter, seen) in counters {
        *counter += u32::from(seen);
    }
}

/// Cuts the power in the erase of each of the first saves that need one.
fn cut_erases(buffer: &mut [u8], erases: u32, seeds: u64) -> Outcomes {
    let mut outcomes = Outcomes::default();
    let mut map = open(MockFlash::new(PAGES * SECTOR_SIZE, 1));
    let mut latest = [0; KEYS];
    let (mut n, mut seen) = (0, 0);
    while seen < erases {
        let before = map.flash().clone();
        let key = key_of(n);
        save(&mut map, buffer, key, n).unwrap();
        if map.flash().stats().erases > before.stats().erases {
            seen += 1;
            let steps = map.flash().stats().steps - before.stats().steps;
            for step in 0..steps {
                for seed in 0..seeds {
                    let mut cut = before.clone();
                    cut.reseed(seed.wrapping_mul(0x1234_5677) + u64::from(n));
                    cut.cut_power_at(Cut::Step(step));
                    let mut cut = open(cut);
                    save(&mut cut, buffer, key, n).unwrap_err();
                    let mut flash = cut.destroy().0;
                    if flash.interrupted().unwrap().0 != Operation::Erase {
                        break;
                    }
                    flash.power_on();
                    let mut allowed = latest.map(|n| vec![n]);
                    allowed[key].push(n);
                    check(flash, buffer, allowed, &mut outcomes);
                }
            }
        }
        latest[key] = n;
        n += 1;
    }
    println!("buffer of {} bytes: {outcomes:?}", buffer.len());
    outcomes
}

fn seeds() -> u64 {
    std::env::var("AMIGO_STORAGE_SEEDS").map_or(30, |n| n.parse().unwrap())
}

#[test]
fn cut_erase_can_lose_values_and_block_the_map() {
    let outcomes = cut_erases(&mut [0; 512], 8, seeds());
    assert!(outcomes.older_value > 0);
    assert!(outcomes.no_value > 0);
    assert!(outcomes.accepted_and_lost > 0);
    assert!(outcomes.every_save_refused > 0);
    assert!(outcomes.other_value_lost_later > 0);
    assert!(outcomes.silent > 0);
    assert!(outcomes.impossible_writes > 0);
}

/// An item cannot be longer than this, so a longer one is reported as damage instead.
#[test]
fn a_buffer_of_a_whole_page_is_never_too_small() {
    let outcomes = cut_erases(&mut [0; SECTOR_SIZE - 16], 4, seeds());
    assert!(outcomes.cuts > 0);
    assert_eq!(outcomes.load_buffer_too_small, 0);
    assert_eq!(outcomes.save_buffer_too_small, 0);
}
