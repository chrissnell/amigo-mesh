//! Flash contents that change by themselves.

mod common;

use amigo_flash_mock::{MockFlash, SECTOR_SIZE};
use amigo_outbox::{RefuseNew, Seq, ThinOlder};
use common::*;
use embassy_futures::block_on;
use sequential_storage::cache::Cache;
use sequential_storage::queue::{QueueConfig, QueueStorage};

/// Pages for numbers come first.
const FIRST_RECORDS: usize = 2 * SECTOR_SIZE;

fn filled(records: usize, len: usize) -> Pair<RefuseNew> {
    let mut pair = Pair::new(PAGES, RefuseNew);
    for _ in 0..records {
        pair.apply(&Op::Push(len)).unwrap();
    }
    pair.compare(None);
    pair
}

fn find(pair: &Pair<RefuseNew>, id: u32) -> u32 {
    let wanted = &content(id, 60)[..8];
    let flash = pair.flash.get();
    let position = flash.bytes().windows(8).position(|w| w == wanted);
    position.unwrap() as u32
}

#[test]
fn damaged_record_is_counted() {
    let mut pair = filled(100, 60);
    let address = find(&pair, 41);
    pair.flash.change().flip_bit(address + 5, 2);
    pair.restart().unwrap();
    let found = waiting(pair.outbox.as_mut().unwrap());
    assert_eq!(pair.stats().damaged, 1);
    assert_eq!(pair.stats().waiting, 99);
    assert!(!found.contains_key(&42));

    // It stays counted after its page has been used again.
    for _ in 0..10 {
        let outbox = pair.outbox.as_mut().unwrap();
        block_on(outbox.confirm_through(Seq(u32::MAX))).unwrap();
        for id in 0..40 {
            block_on(outbox.push(None, &content(id, 60))).unwrap();
        }
        pair.restart().unwrap();
        assert_eq!(pair.stats().damaged, 1);
    }
}

/// Flips one bit, and requires that at most the record it is in is lost, and counted, that the
/// outbox goes on working, and that no number is used twice. Returns whether one was lost.
fn flip(pair: &Pair<RefuseNew>, bit: u64) -> bool {
    let mut damaged = pair.fork();
    damaged
        .flash
        .change()
        .flip_bit((bit / 8) as u32, (bit % 8) as u8);
    damaged.restart().unwrap();
    let outbox = damaged.outbox.as_mut().unwrap();
    let found = waiting(outbox);
    for (seq, bytes) in &found {
        assert_eq!(pair.list.get(seq), Some(bytes));
    }
    let missing = (pair.list.len() - found.len()) as u32;
    assert!(missing <= 1, "bit {bit:#x}: {missing} lost");
    assert_eq!(outbox.stats().damaged, missing, "bit {bit:#x}");

    for id in 0..3 {
        let bytes = content(id, 60);
        let seq = block_on(outbox.push(None, &bytes)).unwrap();
        assert!(seq.0 > pair.highest, "bit {bit:#x}");
        assert_eq!(waiting(outbox).get(&seq.0), Some(&bytes));
    }
    assert_eq!(waiting(outbox).len(), found.len() + 3);
    assert_eq!(damaged.flash.get().stats().impossible_words, 0);
    missing > 0
}

#[test]
fn one_flipped_bit_loses_at_most_one_record() {
    // One page more stays free, because the bit can make the rest of a page unusable.
    let mut pair = filled(85, 60);
    for seq in [3, 20, 21, 22, 70] {
        pair.run(&Op::Confirm(seq));
    }
    let mut random = Random(9);
    let bits = pair.flash.get().bytes().len() as u64 * 8;
    let mut lost = 0;
    for _ in 0..seeds(40) {
        lost += u32::from(flip(&pair, random.below(bits)));
    }
    assert!(lost > 0);
}

/// The places where one bit could do the most harm.
#[test]
fn one_flipped_bit_in_heads_and_lengths() {
    let mut pair = filled(9, 700);
    for seq in [2, 6] {
        pair.run(&Op::Confirm(seq));
    }
    // Heads, notes and states.
    for page in 0..2 {
        let start = (FIRST_RECORDS + page * SECTOR_SIZE) as u64 * 8;
        for bit in (0..256 * 8).step_by(5) {
            assert!(!flip(&pair, start + bit));
        }
    }
    // The checksum and length before a record. Record 3 has blank bytes for content.
    for id in [2, 3] {
        let start = u64::from(find(&pair, id) - 12 - 8) * 8;
        for bit in start..start + 8 * 8 {
            assert!(flip(&pair, bit));
        }
    }
    // A page whose records are all confirmed: nothing may be counted as lost.
    pair.run(&Op::ConfirmThrough(5));
    for bit in (0..256 * 8).step_by(5) {
        assert!(!flip(&pair, FIRST_RECORDS as u64 * 8 + bit));
    }
}

/// The newest reservation, with nothing else to show which numbers were used.
#[test]
fn damaged_newest_reservation_never_repeats_a_number() {
    let mut pair = Pair::new(PAGES, RefuseNew);
    for _ in 0..5 {
        pair.run(&Op::Push(8));
        pair.run(&Op::Reopen);
    }
    pair.run(&Op::ConfirmThrough(u32::MAX - 1));
    let used = {
        let flash = pair.flash.get();
        let page = &flash.bytes()[..SECTOR_SIZE];
        page.iter().rposition(|byte| *byte != 0xFF).unwrap() as u64 + 1
    };
    for bit in (used - 40) * 8..used * 8 {
        flip(&pair, bit);
    }
}

/// Bits that are already 0 where the next record goes, as in a worn or badly erased sector.
#[test]
fn spot_that_is_not_blank_is_skipped() {
    for offset in [0, 4, 8, 30, 100, 400] {
        let mut pair = filled(3, 60);
        let end = {
            let flash = pair.flash.get();
            let page = &flash.bytes()[FIRST_RECORDS..FIRST_RECORDS + SECTOR_SIZE];
            FIRST_RECORDS + page.iter().rposition(|byte| *byte != 0xFF).unwrap() + 1
        };
        let start = end.next_multiple_of(4) + offset;
        pair.flash.change().overwrite(start as u32, &[0x0F; 6]);
        for _ in 0..10 {
            pair.run(&Op::Push(61));
        }
        pair.run(&Op::Reopen);
        assert_eq!(pair.list.len(), 13);
    }
}

#[test]
fn lost_page_is_counted() {
    let mut pair = filled(130, 60);
    let page = |index: usize| {
        let start = (FIRST_RECORDS + index * SECTOR_SIZE) as u32;
        start..start + SECTOR_SIZE as u32
    };
    pair.flash.change().blank(page(1));
    pair.restart().unwrap();
    let found = waiting(pair.outbox.as_mut().unwrap());
    let lost = 130 - found.len() as u32;
    assert!(lost > 30);
    assert_eq!(pair.stats().damaged, lost);
    for id in 0..30 {
        block_on(pair.outbox.as_mut().unwrap().push(None, &content(id, 60))).unwrap();
        pair.restart().unwrap();
        assert_eq!(pair.stats().damaged, lost);
    }
}

#[test]
fn records_survive_the_loss_of_their_page_heads() {
    let mut pair = filled(130, 60);
    for index in 0..PAGES - 2 {
        let start = (FIRST_RECORDS + index * SECTOR_SIZE) as u32;
        pair.flash.change().blank(start..start + 128);
    }
    pair.restart().unwrap();
    pair.compare(None);
    let outbox = pair.outbox.as_mut().unwrap();
    let last = waiting(outbox).into_keys().last().unwrap();
    block_on(outbox.confirm_through(Seq(100))).unwrap();
    for id in 0..50 {
        let seq = block_on(outbox.push(None, &content(id, 60))).unwrap();
        assert!(seq.0 > last);
    }
    assert_eq!(waiting(outbox).len(), 80);
}

#[test]
fn damaged_reservation_never_repeats_a_number() {
    for starts in [1, 5, 159, 161, 200] {
        let mut pair = Pair::new(4, ThinOlder::new());
        for _ in 0..starts {
            pair.apply(&Op::Push(8)).unwrap();
            pair.apply(&Op::Reopen).unwrap();
        }
        pair.compare(None);
        let highest = pair.highest;
        pair.run(&Op::ConfirmThrough(highest));

        // Any one bit.
        let mut random = Random(starts);
        for _ in 0..seeds(30) {
            let mut damaged = pair.fork();
            let bit = random.below(FIRST_RECORDS as u64 * 8);
            damaged
                .flash
                .change()
                .flip_bit((bit / 8) as u32, (bit % 8) as u8);
            damaged.restart().unwrap();
            damaged.run(&Op::Push(8));
        }
        // All of them.
        pair.flash.change().blank(0..FIRST_RECORDS as u32);
        pair.restart().unwrap();
        pair.run(&Op::Push(8));
    }
}

/// Whatever is there, opening must end, and must not invent records.
#[test]
fn random_contents_do_no_harm() {
    for seed in 0..seeds(5) {
        let mut random = Random(seed);
        let flash = Shared::erased(PAGES);
        let bytes: Vec<u8> = (0..PAGES * SECTOR_SIZE)
            .map(|_| random.below(256) as u8)
            .collect();
        flash.change().overwrite(0, &bytes);
        let mut outbox = open(&flash, ThinOlder::new());
        assert_eq!(waiting(&mut outbox).len(), 0);
        for id in 0..100 {
            block_on(outbox.push(None, &content(id, 200))).unwrap();
        }
        assert!(waiting(&mut outbox).len() > 20);
    }
}

/// An interrupted erase can leave what looks like the length of a very long record. No such
/// place may keep the outbox from opening.
#[test]
fn leftover_that_looks_like_a_long_record_is_skipped() {
    // Written by `sequential-storage` for an item of 2,000 bytes.
    let header = {
        let mut flash = MockFlash::new(SECTOR_SIZE, 1);
        let config = QueueConfig::new(0..SECTOR_SIZE as u32);
        let mut queue = QueueStorage::new(&mut flash, config, Cache::new_uncached());
        block_on(queue.push(&[7; 2000], false)).unwrap();
        flash.bytes()[4..12].to_vec()
    };
    let pair = filled(9, 700);
    for sector in 0..PAGES {
        for offset in [256, 300, 2000, 3000, 4000] {
            // In the unused part of a page, or in the content of a record.
            let mut damaged = pair.fork();
            let address = (sector * SECTOR_SIZE + offset) as u32;
            damaged.flash.change().overwrite(address, &header);
            damaged.restart().unwrap();
            let outbox = damaged.outbox.as_mut().unwrap();
            assert!(waiting(outbox).len() >= 8);
            for id in 0..3 {
                assert!(block_on(outbox.push(None, &content(id, 60))).unwrap().0 > 9);
            }
            assert!(waiting(outbox).len() >= 11);
        }
    }
}
