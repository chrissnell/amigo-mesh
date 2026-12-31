//! The power fails at every word written and every page erased. `AMIGO_OUTBOX_SEEDS=10` tries
//! ten times as many patterns.

mod common;

use amigo_flash_mock::{Cut, Fault, Operation, SECTOR_SIZE};
use amigo_outbox::{DropOldest, FullPolicy, RecordInfo, RefuseNew, ThinOlder};
use common::*;

const RECORD: usize = 300;

/// After a cut the outbox must go on as if nothing had happened.
fn goes_on<P: FullPolicy + Clone>(pair: &mut Pair<P>, pushes: usize) {
    if let Some(oldest) = pair.stats().oldest {
        pair.apply(&Op::Confirm(oldest.0)).unwrap();
    }
    for _ in 0..pushes {
        pair.apply(&Op::Push(RECORD)).unwrap();
    }
    pair.run(&Op::Reopen);
}

/// Fills the outbox, then cuts each of the next pushes that erases a page. Returns how many
/// writes and erases were interrupted.
fn cut_pushes_when_full<P: FullPolicy + Clone>(pages: usize, policy: P) -> (u32, u32) {
    let mut pair = Pair::new(pages, policy);
    let op = Op::Push(RECORD);
    while pair.stats().removed == 0 {
        pair.apply(&op).unwrap();
    }
    pair.compare(None);

    let (mut writes, mut erases) = (0, 0);
    let mut cuts = 0;
    while cuts < seeds(1).min(20) {
        if pair.would_erase(&op, 0..pages) {
            cuts += 1;
            cut_everywhere(&pair, &op, 1, seeds(20), |cut, operation| {
                match operation {
                    Operation::Erase => erases += 1,
                    _ => writes += 1,
                }
                goes_on(cut, 2);
            });
        }
        pair.run(&op);
    }
    (writes, erases)
}

#[test]
fn cut_push_that_opens_a_page() {
    // Never full, because everything is confirmed after a while.
    let mut pair = Pair::new(PAGES, RefuseNew);
    let mut erases = 0;
    for round in 0..60_u32 {
        let op = Op::Push(RECORD);
        if round % 10 == 0 || pair.would_erase(&op, 0..PAGES) {
            cut_everywhere(&pair, &op, 1, seeds(20), |cut, operation| {
                erases += u32::from(operation == Operation::Erase);
                goes_on(cut, 1);
            });
        }
        pair.run(&op);
        if round % 10 == 9 {
            let through = pair.highest - 2;
            pair.run(&Op::ConfirmThrough(through));
        }
    }
    assert!(erases >= 40);
}

#[test]
fn cut_push_that_thins() {
    for pages in [4, PAGES] {
        let (writes, erases) = cut_pushes_when_full(pages, ThinOlder::new());
        assert!(writes > 20 && erases >= 20, "{writes} {erases}");
    }
}

#[test]
fn cut_push_that_drops_the_oldest_page() {
    let (writes, erases) = cut_pushes_when_full(4, DropOldest);
    assert!(writes > 20 && erases >= 20, "{writes} {erases}");
}

#[test]
fn cut_confirm() {
    let mut pair = Pair::new(PAGES, ThinOlder::new());
    for _ in 0..70 {
        pair.apply(&Op::Push(RECORD)).unwrap();
    }
    pair.compare(None);
    let mut random = Random(5);
    for _ in 0..seeds(3).min(30) {
        let numbers: Vec<u32> = pair.list.keys().copied().collect();
        let seq = numbers[random.below(numbers.len() as u64) as usize];
        let op = Op::Confirm(seq);
        cut_everywhere(&pair, &op, seeds(3), 1, |cut, _| goes_on(cut, 1));
        pair.run(&op);
    }
    let middle = *pair.list.keys().nth(pair.list.len() / 2).unwrap();
    let op = Op::ConfirmThrough(middle);
    cut_everywhere(&pair, &op, 1, 1, |cut, _| goes_on(cut, 1));
    pair.run(&op);
}

/// Every start reserves new numbers, so this fills and erases the pages for numbers.
#[test]
fn cut_number_reservation() {
    let mut pair = Pair::new(4, ThinOlder::new());
    let mut erases = 0;
    for _ in 0..500 {
        if pair.would_erase(&Op::Push(8), 0..2) {
            // Confirmed first, so that only the reservation knows the highest number.
            pair.compare(None);
            let highest = pair.highest;
            pair.run(&Op::ConfirmThrough(highest));
            cut_everywhere(
                &pair,
                &Op::Push(8),
                seeds(3),
                seeds(60),
                |cut, operation| {
                    erases += u32::from(operation == Operation::Erase);
                    for _ in 0..3 {
                        cut.run(&Op::Push(8));
                        cut.run(&Op::Reopen);
                    }
                },
            );
        }
        pair.apply(&Op::Push(8)).unwrap();
        pair.apply(&Op::Reopen).unwrap();
    }
    pair.compare(None);
    assert!(erases >= 120, "{erases}");
}

#[test]
fn numbers_never_reused_after_empty_and_cut() {
    for seed in 0..seeds(50) {
        let mut random = Random(seed);
        let mut pair = Pair::new(4, ThinOlder::new());
        for _ in 0..20 {
            for _ in 0..random.below(4) {
                pair.apply(&Op::Push(RECORD)).unwrap();
            }
            pair.compare(None);
            let highest = pair.highest;
            pair.run(&Op::ConfirmThrough(highest));
            assert_eq!(pair.stats().waiting, 0);

            let step = random.below(60);
            pair.cut_next(&Op::Push(RECORD), Cut::Step(step), &mut random);
        }
    }
}

/// One of the two pages for numbers can no longer be erased, so the other has to be erased while
/// it holds the highest reservation.
#[test]
fn numbers_with_one_bad_page() {
    for bad in 0..2 {
        let mut pair = Pair::new(4, ThinOlder::new());
        let start = bad * SECTOR_SIZE as u32;
        pair.flash.change().inject(Fault {
            operation: Operation::Erase,
            range: start..start + SECTOR_SIZE as u32,
            times: None,
        });
        for _ in 0..700 {
            let op = Op::Push(8);
            if pair.would_erase(&op, 0..2) {
                pair.compare(None);
                let highest = pair.highest;
                pair.run(&Op::ConfirmThrough(highest));
                cut_everywhere(&pair, &op, 1, seeds(10), |cut, _| {
                    cut.run(&Op::Push(8));
                });
            }
            pair.apply(&op).unwrap();
            pair.apply(&Op::Reopen).unwrap();
        }
        pair.compare(None);
        assert!(pair.flash.get().erase_counts()[1 - bad as usize] > 2);
    }
}

/// Keeps every other record by its number, so a restart does not change what is kept.
#[derive(Debug, Clone)]
struct KeepEven;

impl FullPolicy for KeepEven {
    fn keep(&mut self, info: &RecordInfo) -> bool {
        info.seq.0.is_multiple_of(2)
    }
}

/// An outbox whose next push thins.
fn before_thinning<P: FullPolicy + Clone>(policy: P, pages: usize, op: &Op) -> Pair<P> {
    let mut pair = Pair::new(pages, policy);
    loop {
        let mut next = pair.fork();
        next.apply(op).unwrap();
        if next.stats().removed > 0 {
            pair.compare(None);
            return pair;
        }
        pair.apply(op).unwrap();
    }
}

/// The power fails again and again while records are copied out of the oldest page. Returns how
/// many records were removed in the end.
fn cut_while_copying<P: FullPolicy + Clone>(
    start: &Pair<P>,
    len: usize,
    cuts: u32,
    seed: u64,
) -> u32 {
    let mut random = Random(seed);
    let op = Op::Push(len);
    let mut pair = start.fork();
    for _ in 0..cuts {
        let steps = {
            let mut next = pair.fork();
            let before = next.flash.get().stats().steps;
            next.apply(&op).unwrap();
            next.flash.get().stats().steps - before
        };
        // The first record copied is interrupted, or what is written before it.
        let cut = random.below(steps.min(len as u64 / 4 + 20));
        pair.flash.change().reseed(random.below(u64::MAX));
        pair.flash.change().cut_power_at(Cut::Step(cut));
        pair.apply(&op).unwrap_err();
        pair.flash.change().power_on();
        pair.restart().unwrap();
        // Every record is waiting, or counted as removed.
        pair.compare(Some(&op));
    }
    pair.run(&op);
    let removed = pair.stats().removed;

    // It is not blocked, and each page can be used again.
    let pushes = pair.flash.get().bytes().len() / len;
    for _ in 0..pushes {
        pair.apply(&op).unwrap();
    }
    pair.run(&Op::Reopen);
    assert_eq!(pair.flash.get().stats().impossible_words, 0);
    removed
}

/// Repeated cuts neither block the outbox nor lose a record without counting it. But more records
/// are removed than without cuts: `ThinOlder` chooses anew from those not copied yet, and each
/// interrupted copy uses up room. This prints how many.
#[test]
fn many_cuts_while_copying_do_not_block() {
    fn run<P: FullPolicy + Clone>(policy: P, name: &str) {
        for (pages, len) in [(4, 40), (4, 300), (6, 300)] {
            let start = before_thinning(policy.clone(), pages, &Op::Push(len));
            for cuts in [0, 1, 5, 40] {
                let runs = if cuts == 0 { 1 } else { seeds(1) };
                let removed: u32 = (0..runs)
                    .map(|seed| cut_while_copying(&start, len, cuts, seed))
                    .sum();
                let mean = f64::from(removed) / runs as f64;
                println!("{name}, {pages} pages, {len} bytes, {cuts} cuts: {mean:.1} removed");
            }
        }
    }
    run(ThinOlder::new(), "ThinOlder");
    run(KeepEven, "KeepEven");
}

/// Random operations, with cuts at random moments, also while recovering from a cut.
#[test]
fn repeated_cuts_lose_nothing() {
    fn run<P: FullPolicy + Clone>(policy: P, seed: u64) -> u32 {
        let mut random = Random(seed);
        let mut pair = Pair::new(4 + random.below(3) as usize, policy);
        for _ in 0..120 {
            let op = match random.below(10) {
                0..7 => Op::Push(4 + random.below(500) as usize),
                7 => Op::Reopen,
                8 => Op::Confirm(pair.any_number(&mut random)),
                _ => Op::ConfirmThrough(pair.stats().oldest.map_or(0, |seq| seq.0 + 3)),
            };
            if random.below(3) == 0 {
                let step = random.below(200);
                pair.cut_next(&op, Cut::Step(step), &mut random);
            } else {
                pair.run_or_full(&op);
            }
        }
        pair.stats().removed
    }
    let mut removed = 0;
    for seed in 0..seeds(10) {
        removed += run(ThinOlder::new(), seed);
        removed += run(DropOldest, seed);
        assert_eq!(run(RefuseNew, seed), 0);
    }
    assert!(removed > 0);
}
