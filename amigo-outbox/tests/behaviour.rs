//! What an application sees, without power cuts or damage.

mod common;

use amigo_flash_mock::{Fault, MockError, MockFlash, Operation, SECTOR_SIZE};
use amigo_outbox::{
    DropOldest, Error, FullPolicy, Outbox, RECORD_OVERHEAD, RecordInfo, RefuseNew, Seq, ThinOlder,
};
use common::*;
use embassy_futures::block_on;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

#[test]
fn keeps_time_bytes_and_order_across_a_restart() {
    let flash = Shared::erased(4);
    let mut outbox = open(&flash, ThinOlder::new());
    let first = block_on(outbox.push(None, b"")).unwrap();
    let second = block_on(outbox.push(Some(0), b"one")).unwrap();
    let mut outbox = open(&flash, ThinOlder::new());
    let third = block_on(outbox.push(Some(u32::MAX), &[0xFF; 9])).unwrap();
    assert!(first < second && second < third);

    let mut buffer = [0; 16];
    let mut last = Seq::START;
    let expected: [(Seq, Option<u32>, &[u8]); 3] = [
        (first, None, b""),
        (second, Some(0), b"one"),
        (third, Some(u32::MAX), &[0xFF; 9]),
    ];
    for (seq, time, bytes) in expected {
        let record = block_on(outbox.next_after(last, &mut buffer))
            .unwrap()
            .unwrap();
        assert_eq!((record.seq, record.time, record.bytes), (seq, time, bytes));
        assert_eq!(record.level, 0);
        last = seq;
    }
    assert_eq!(block_on(outbox.next_after(last, &mut buffer)), Ok(None));
}

#[test]
fn model_matches_simple_list() {
    fn run<P: FullPolicy + Clone>(policy: P, seed: u64) -> u32 {
        let mut random = Random(seed);
        let mut pair = Pair::new(4 + random.below(5) as usize, policy);
        let longest = [8, 60, 1000][random.below(3) as usize];
        for _ in 0..400 {
            let op = match random.below(20) {
                0..12 => Op::Push(random.below(longest) as usize),
                12..14 => Op::Reopen,
                14..19 => Op::Confirm(pair.any_number(&mut random)),
                _ => Op::ConfirmThrough(pair.any_number(&mut random)),
            };
            pair.run_or_full(&op);
        }
        assert_eq!(pair.flash.get().stats().impossible_words, 0);
        pair.stats().removed
    }
    let mut removed = 0;
    for seed in 0..seeds(4) {
        removed += run(ThinOlder::new(), seed);
        removed += run(DropOldest, seed);
        assert_eq!(run(RefuseNew, seed), 0);
    }
    assert!(removed > 0);
}

#[test]
fn thinning_keeps_fewer_of_the_older_records() {
    let mut pair = Pair::new(10, ThinOlder::new());
    let count = 3000;
    for _ in 0..count {
        pair.apply(&Op::Push(100)).unwrap();
    }
    pair.compare(None);
    let numbers: Vec<u32> = pair.list.keys().copied().collect();
    let since = |age: u32| numbers.iter().filter(|n| **n > pair.highest - age).count();
    let (newest, middle, all) = (since(60), since(300), numbers.len());
    assert!(newest >= 55, "the newest are all there: {newest}");
    assert!((60..250).contains(&(middle - newest)), "{middle} {newest}");
    assert!(all > middle, "some old ones remain");
    assert!(numbers[0] < pair.highest - 500);
    assert_eq!(pair.stats().removed as usize, count - all);
}

#[test]
fn dropping_the_oldest_leaves_the_newest() {
    let mut pair = Pair::new(6, DropOldest);
    for _ in 0..500 {
        pair.apply(&Op::Push(100)).unwrap();
    }
    pair.compare(None);
    let waiting = pair.list.len() as u32;
    assert!(waiting > 60);
    assert_eq!(pair.stats().oldest, Some(Seq(pair.highest - waiting + 1)));
}

/// Keeps everything, although it is asked to choose.
#[derive(Clone)]
struct KeepAll;

impl FullPolicy for KeepAll {
    fn keep(&mut self, _: &RecordInfo) -> bool {
        true
    }
}

#[test]
fn policy_that_keeps_everything_loses_the_oldest() {
    let mut pair = Pair::new(6, KeepAll);
    for len in (4..900).cycle().step_by(97).take(200) {
        pair.run(&Op::Push(len));
    }
    let stats = pair.stats();
    assert!(stats.removed > 100);
    assert_eq!(stats.newest, Some(Seq(pair.highest)));
}

#[test]
fn refusing_policy_keeps_all_until_confirmed() {
    let mut pair = Pair::new(5, RefuseNew);
    while pair.apply(&Op::Push(300)).is_ok() {}
    assert_eq!(pair.apply(&Op::Push(300)), Err(Error::Full));
    pair.compare(None);
    assert_eq!(pair.stats().removed, 0);

    // Everything on the first page.
    pair.run(&Op::ConfirmThrough(12));
    pair.run(&Op::Push(300));
}

#[test]
fn confirming_unknown_numbers_changes_nothing() {
    let mut pair = Pair::new(4, RefuseNew);
    pair.run(&Op::Push(10));
    let seq = pair.highest;
    for wrong in [0, seq - 1, seq + 1, u32::MAX] {
        pair.run(&Op::Confirm(wrong));
    }
    pair.run(&Op::Confirm(seq));
    pair.run(&Op::Confirm(seq));
    assert_eq!(pair.confirmed, 1);
}

#[test]
fn sizes_and_layouts_are_checked() {
    type Small = Outbox<Shared, ThinOlder, 4, 64>;
    let flash = Shared::erased(8);
    let page = SECTOR_SIZE as u32;
    for (start, end) in [
        (0, 3 * page),
        (0, 7 * page),
        (0, 5 * page - 4),
        (4, 4 * page),
        (4 * page, 9 * page),
        (4 * page, 0),
    ] {
        let result = block_on(Small::open(flash.handle(), start..end, ThinOlder::new()));
        assert_eq!(result.err(), Some(Error::BadLayout), "{start:#x}..{end:#x}");
    }

    let range = page..5 * page;
    let mut outbox =
        block_on(Small::open(flash.handle(), range.clone(), ThinOlder::new())).unwrap();
    assert_eq!(Small::MAX_RECORD, 52);
    let too_long = Error::TooLong { max: 52 };
    assert_eq!(block_on(outbox.push(None, &[1; 53])), Err(too_long));
    block_on(outbox.push(None, &[1; 52])).unwrap();
    let needed = Error::BufferTooSmall { needed: 52 };
    assert_eq!(
        block_on(outbox.next_after(Seq::START, &mut [0; 51])),
        Err(needed)
    );

    type Smaller = Outbox<Shared, ThinOlder, 4, 32>;
    let result = block_on(Smaller::open(flash.handle(), range, ThinOlder::new()));
    assert_eq!(result.err(), Some(Error::BufferTooSmall { needed: 64 }));
    let flash = flash.get();
    let untouched = |range: std::ops::Range<usize>| flash.bytes()[range].iter().all(|b| *b == 0xFF);
    assert!(untouched(0..SECTOR_SIZE) && untouched(5 * SECTOR_SIZE..8 * SECTOR_SIZE));
}

#[test]
fn largest_records_fill_a_page_each() {
    type Large = Outbox<Shared, RefuseNew, 4, 4096>;
    let flash = Shared::erased(6);
    let end = flash.get().bytes().len() as u32;
    let mut outbox = block_on(Large::open(flash.handle(), 0..end, RefuseNew)).unwrap();
    assert_eq!(Large::MAX_RECORD, SECTOR_SIZE - 256 - RECORD_OVERHEAD);
    let bytes = [0xA5; Large::MAX_RECORD];
    for _ in 0..3 {
        block_on(outbox.push(None, &bytes)).unwrap();
    }
    assert_eq!(block_on(outbox.push(None, b"")), Err(Error::Full));
    let mut buffer = [0; 4096];
    let mut outbox = block_on(Large::open(flash.handle(), 0..end, RefuseNew)).unwrap();
    let record = block_on(outbox.next_after(Seq(2), &mut buffer)).unwrap();
    assert_eq!(record.unwrap().bytes, bytes);
}

#[test]
fn reading_and_confirming_never_erase() {
    let mut pair = Pair::new(6, ThinOlder::new());
    for _ in 0..200 {
        pair.apply(&Op::Push(100)).unwrap();
    }
    pair.flash.change().reset_stats();
    pair.compare(None);
    let middle = *pair.list.keys().nth(40).unwrap();
    pair.run(&Op::ConfirmThrough(middle));
    pair.run(&Op::ConfirmThrough(u32::MAX - 1));
    pair.run(&Op::Reopen);
    assert_eq!(pair.flash.get().stats().erases, 0);
}

fn fault(operation: Operation, times: Option<u32>) -> Fault {
    Fault {
        operation,
        range: 0..u32::MAX,
        times,
    }
}

#[test]
fn dead_flash_can_still_be_read() {
    let mut pair = Pair::new(5, ThinOlder::new());
    for _ in 0..100 {
        pair.apply(&Op::Push(100)).unwrap();
    }
    pair.compare(None);
    for operation in [Operation::Write, Operation::Erase] {
        pair.flash.change().inject(fault(operation, None));
    }
    for _ in 0..5 {
        let error = Error::Flash(MockError::Injected(Operation::Write));
        assert_eq!(pair.apply(&Op::Push(100)), Err(error));
        pair.restart().unwrap();
        pair.compare(None);
    }
    pair.flash.change().clear_faults();
    pair.run(&Op::Push(100));
}

/// An error in the middle of an operation, without a restart.
#[test]
fn passing_errors_lose_nothing() {
    for seed in 0..seeds(5) {
        let mut random = Random(seed);
        let mut pair = Pair::new(5, ThinOlder::new());
        for _ in 0..150 {
            let op = match random.below(8) {
                0 => Op::Confirm(pair.any_number(&mut random)),
                _ => Op::Push(random.below(300) as usize),
            };
            let operation = match random.below(12) {
                0 => Operation::Read,
                1 => Operation::Write,
                2 => Operation::Erase,
                _ => {
                    pair.run(&op);
                    continue;
                }
            };
            let range = random.below(5) as u32 * SECTOR_SIZE as u32;
            pair.flash.change().inject(Fault {
                range: range..range + SECTOR_SIZE as u32,
                ..fault(operation, Some(1))
            });
            let result = pair.apply(&op);
            pair.flash.change().clear_faults();
            pair.compare(result.is_err().then_some(&op));
        }
    }
}

/// One sector that can no longer be erased.
#[test]
fn bad_sector_is_avoided() {
    for bad in 2..6_u32 {
        let mut pair = Pair::new(6, ThinOlder::new());
        let start = bad * SECTOR_SIZE as u32;
        pair.flash.change().inject(Fault {
            range: start..start + SECTOR_SIZE as u32,
            ..fault(Operation::Erase, None)
        });
        for _ in 0..20 {
            for _ in 0..10 {
                pair.run(&Op::Push(200));
            }
            let through = pair.highest - 2;
            pair.run(&Op::ConfirmThrough(through));
            pair.run(&Op::Reopen);
        }
        assert_eq!(pair.accepted, 200);
    }
}

#[test]
fn bad_sector_does_not_block_a_full_outbox() {
    for bad in 2..7_u32 {
        for healthy_pushes in [0, 80, 95] {
            let mut pair = Pair::new(7, ThinOlder::new());
            for _ in 0..healthy_pushes {
                pair.apply(&Op::Push(200)).unwrap();
            }
            pair.compare(None);
            let start = bad * SECTOR_SIZE as u32;
            pair.flash.change().inject(Fault {
                range: start..start + SECTOR_SIZE as u32,
                ..fault(Operation::Erase, None)
            });
            for round in 0..100 {
                pair.apply(&Op::Push(200)).unwrap();
                if round % 25 == 0 {
                    pair.run(&Op::Reopen);
                }
            }
            pair.compare(None);
            assert!(pair.list.len() > 25, "{}", pair.list.len());
        }
    }
}

/// Only one page of records is left to use.
#[test]
fn smallest_outbox_with_a_bad_sector_uses_the_rest() {
    let mut pair = Pair::new(4, ThinOlder::new());
    pair.run(&Op::Push(200));
    pair.flash.change().inject(Fault {
        range: 3 * SECTOR_SIZE as u32..4 * SECTOR_SIZE as u32,
        ..fault(Operation::Erase, None)
    });
    let mut stored = 1;
    while pair.apply(&Op::Push(200)).is_ok() {
        stored += 1;
    }
    let outbox = pair.outbox.as_mut().unwrap();
    assert!(stored > 10);
    assert_eq!(waiting(outbox).len(), stored);
}

/// Removing records gains nothing if no page can be erased.
#[test]
fn flash_that_cannot_erase_keeps_its_records() {
    let mut pair = Pair::new(5, ThinOlder::new());
    for _ in 0..100 {
        pair.apply(&Op::Push(200)).unwrap();
    }
    pair.compare(None);
    pair.flash.change().inject(fault(Operation::Erase, None));
    while pair.apply(&Op::Push(200)).is_ok() {}
    pair.compare(Some(&Op::Push(200)));
    let stats = pair.stats();
    for _ in 0..5 {
        assert!(pair.apply(&Op::Push(200)).is_err());
        pair.run(&Op::Reopen);
        assert_eq!(pair.stats(), stats);
    }
}

#[test]
fn dropped_future_loses_nothing() {
    for seed in 0..seeds(8) {
        let mut random = Random(seed);
        let mut pair = Pair::new(4, ThinOlder::new());
        for _ in 0..60 {
            pair.run(&Op::Push(200));
            let polls = random.below(300);
            let outbox = pair.outbox.as_mut().unwrap();
            let bytes = content(u32::MAX, 200);
            let mut context = Context::from_waker(Waker::noop());
            let done = {
                let mut future = pin!(outbox.push(None, &bytes));
                (0..polls).any(|_| matches!(future.as_mut().poll(&mut context), Poll::Ready(_)))
            };
            pair.adopt(&bytes, done);
        }
    }
}

/// Hourly records for a year on a device that restarts for each, sent once a day.
#[test]
fn a_year_of_hourly_records_wears_pages_evenly() {
    const PAGES: usize = 16;
    let flash = Shared::new(MockFlash::new(PAGES * SECTOR_SIZE, 1));
    let mut last = Seq::START;
    let mut buffer = [0; BUFFER];
    for hour in 0..365 * 24_u32 {
        let mut outbox = open(&flash, ThinOlder::new());
        let seq = block_on(outbox.push(Some(hour * 3600), &content(hour, 48))).unwrap();
        assert!(seq > last);
        last = seq;
        if hour % 24 == 23 {
            let mut sent = Seq::START;
            let mut count = 0;
            while let Some(record) = block_on(outbox.next_after(sent, &mut buffer)).unwrap() {
                sent = record.seq;
                count += 1;
            }
            assert_eq!(count, 24);
            assert_eq!(block_on(outbox.confirm_through(sent)), Ok(24));
        }
    }
    let flash = flash.get();
    let (numbers, records) = flash.erase_counts().split_at(2);
    println!("erases in a year: {numbers:?} for numbers, {records:?} for records");
    for pages in [numbers, records] {
        let (low, high) = (pages.iter().min().unwrap(), pages.iter().max().unwrap());
        assert!(high - low <= 1);
        assert!(*high < 40);
    }
    assert_eq!(flash.stats().impossible_words, 0);
}
