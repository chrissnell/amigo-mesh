//! The policy chooses once for each page, also if the power fails while the page is emptied.

mod common;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use amigo_flash_mock::Cut;
use amigo_outbox::{DropOldest, FullPolicy, RecordInfo, Seq, ThinOlder};
use common::*;
use embassy_futures::block_on;

const PAGES: usize = 5;
/// Enough for all marks and several copies. After these, the steps repeat.
const STEPS: u64 = 150;

/// Notes which records it was asked about. A restart makes a new `P`.
#[derive(Clone)]
struct Asked<P> {
    policy: P,
    records: Rc<RefCell<Vec<u32>>>,
}

impl<P> Asked<P> {
    fn new(policy: P) -> Self {
        let records = Rc::default();
        Self { policy, records }
    }
}

impl<P: FullPolicy> FullPolicy for Asked<P> {
    fn keep(&mut self, info: &RecordInfo) -> bool {
        self.records.borrow_mut().push(info.seq.0);
        self.policy.keep(info)
    }
}

#[derive(Clone)]
struct KeepAll;

impl FullPolicy for KeepAll {
    fn keep(&mut self, _: &RecordInfo) -> bool {
        true
    }
}

/// The level of each waiting record.
fn levels<P: FullPolicy + Clone>(pair: &mut Pair<P>) -> BTreeMap<u32, u8> {
    let outbox = pair.outbox.as_mut().unwrap();
    let mut levels = BTreeMap::new();
    let (mut buffer, mut last) = ([0; BUFFER], Seq::START);
    while let Some(record) = block_on(outbox.next_after(last, &mut buffer)).unwrap() {
        last = record.seq;
        levels.insert(last.0, record.level);
    }
    levels
}

fn steps<P: FullPolicy + Clone>(start: &Pair<P>, op: &Op) -> u64 {
    let mut done = start.fork();
    let before = done.flash.get().stats().steps;
    done.apply(op).unwrap();
    done.flash.get().stats().steps - before
}

fn cut<P: FullPolicy + Clone>(start: &Pair<P>, op: &Op, step: u64, seed: u64) -> Pair<P> {
    let mut pair = start.fork();
    pair.flash.change().reseed(seed ^ step << 32);
    pair.flash.change().cut_power_at(Cut::Step(step));
    pair.apply(op).unwrap_err();
    pair.flash.change().power_on();
    pair.restart().unwrap();
    pair.compare(Some(op));
    pair
}

/// How often the cut came before, during and after the marks for the records that go.
#[derive(Debug, Default)]
struct Moments {
    before: u32,
    during: u32,
    after: u32,
    /// Fewest and most records removed in the end, if it came during the marks.
    removed: Option<(u32, u32)>,
}

/// Cuts a push that thins at each of its first steps, then lets the same push finish. `exact` is for policies
/// that leave so much room that an interrupted copy does not matter.
fn cut_thinning<P: FullPolicy + Clone>(policy: P, len: usize, exact: bool) -> Moments {
    let policy = Asked::new(policy);
    let asked = policy.records.clone();
    let op = Op::Push(len);
    let start = before_thinning(policy, PAGES, &op);
    let highest = start.highest;

    asked.borrow_mut().clear();
    let mut whole = start.fork();
    whole.run(&op);
    let page: BTreeSet<_> = asked.borrow().iter().copied().collect();
    let expected = levels(&mut whole);
    let removed = whole.stats().removed;
    assert_eq!(asked.borrow().len(), page.len(), "asked once about each");

    let mut moments = Moments::default();
    for step in 0..steps(&start, &op).min(STEPS) {
        for seed in 0..seeds(1) {
            let mut pair = cut(&start, &op, step, seed);
            let marked = pair.stats().removed;
            assert!(marked <= removed);
            asked.borrow_mut().clear();
            pair.run(&op);

            let mut found = levels(&mut pair);
            // The page is free, and nothing was copied twice.
            for (seq, level) in &found {
                assert_eq!(*level, u8::from(page.contains(seq)), "record {seq}");
            }
            let total = pair.stats().removed;
            if marked == 0 {
                moments.before += 1;
            } else {
                assert!(asked.borrow().is_empty(), "the choice was made");
                if marked == removed {
                    moments.after += 1;
                } else {
                    moments.during += 1;
                    let (low, high) = moments.removed.unwrap_or((total, total));
                    moments.removed = Some((low.min(total), high.max(total)));
                }
            }
            if exact && (marked == 0 || marked == removed) {
                let mut expected = expected.clone();
                expected.retain(|seq, _| *seq <= highest);
                found.retain(|seq, _| *seq <= highest);
                assert_eq!(found, expected, "step {step}, seed {seed}");
            }
            if exact {
                assert!(total <= removed);
            }

            // It goes on, and each page is thinned in its turn.
            if seed == 0 && step % 32 == 0 {
                for _ in 0..PAGES * 4096 / len {
                    pair.apply(&op).unwrap();
                }
                pair.run(&Op::Reopen);
            }
            assert_eq!(pair.flash.get().stats().impossible_words, 0);
        }
    }
    println!(
        "{len} bytes, {removed} of {} removed without cuts: {moments:?}",
        page.len()
    );
    moments
}

#[test]
fn the_first_choice_stands() {
    for len in [100, 300] {
        let moments = cut_thinning(ThinOlder::new(), len, true);
        assert!(moments.before > 0 && moments.after > 0);
        assert!(moments.during > 0);
    }
}

/// What was not marked yet is kept, and the limit of room still frees the page.
#[test]
fn an_incomplete_choice_still_frees_the_page() {
    for len in [100, 300] {
        assert!(cut_thinning(DropOldest, len, false).during > 0);
    }
    // Everything is kept, and does not fit beside the new record.
    cut_thinning(KeepAll, 300, false);
}

/// Only what was removed shows that a choice was made. Confirmed records do not.
#[test]
fn confirmed_records_are_not_a_choice() {
    let policy = Asked::new(ThinOlder::new());
    let asked = policy.records.clone();
    let op = Op::Push(300);
    let mut pair = before_thinning(policy, PAGES, &op);
    let mut oldest: Vec<_> = pair.list.keys().copied().take(6).collect();
    for seq in oldest.drain(..3) {
        pair.run(&Op::Confirm(seq));
    }
    asked.borrow_mut().clear();
    pair.run(&op);
    assert_eq!(asked.borrow()[..3], oldest);
    let count = asked.borrow().len() as u32;
    assert_eq!(pair.stats().removed, count.div_ceil(2));
}

/// Nothing shows that a choice was made if nothing was to go. Then it is made again.
#[test]
fn a_choice_to_keep_everything_is_repeated() {
    let policy = Asked::new(KeepAll);
    let asked = policy.records.clone();
    let op = Op::Push(300);
    let mut start = before_thinning(policy, PAGES, &op);
    let oldest: Vec<_> = start.list.keys().copied().take(4).collect();
    for seq in oldest {
        start.run(&Op::Confirm(seq));
    }
    let mut repeated = 0;
    for step in 0..steps(&start, &op).min(STEPS) {
        for seed in 0..seeds(1) {
            let mut pair = cut(&start, &op, step, seed);
            asked.borrow_mut().clear();
            pair.run(&op);
            repeated += u32::from(!asked.borrow().is_empty());
            assert_eq!(pair.stats().removed, 0);
            assert!(levels(&mut pair).values().all(|level| *level <= 1));
        }
    }
    assert!(repeated > 0);
}

/// Another page became free meanwhile, so the interrupted one waits until the flash is full
/// again. The choice stands then too, and is made anew for the pages after it.
#[test]
fn an_old_choice_is_finished_later() {
    let policy = Asked::new(ThinOlder::new());
    let asked = policy.records.clone();
    let op = Op::Push(300);
    let start = before_thinning(policy, PAGES + 2, &op);
    asked.borrow_mut().clear();
    let mut whole = start.fork();
    whole.run(&op);
    let page = asked.borrow().clone();
    let removed = whole.stats().removed;
    let kept: Vec<_> = page
        .iter()
        .copied()
        .filter(|seq| whole.list.contains_key(seq))
        .collect();

    let mut finished = 0;
    for step in (0..steps(&start, &op).min(STEPS)).step_by(10) {
        let mut pair = cut(&start, &op, step, 1);
        if pair.stats().removed != removed {
            continue;
        }
        // Empties the page after it.
        let next: Vec<_> = pair.list.range(page[page.len() - 1] + 1..).collect();
        let next: Vec<_> = next.iter().take(page.len()).map(|(seq, _)| **seq).collect();
        for seq in next {
            pair.run(&Op::Confirm(seq));
        }
        asked.borrow_mut().clear();
        while asked.borrow().is_empty() {
            assert_eq!(pair.stats().removed, removed);
            pair.run(&op);
        }
        // The next page was asked about, never this one again.
        assert!(asked.borrow().iter().all(|seq| !page.contains(seq)));
        let levels = levels(&mut pair);
        assert!(kept.iter().all(|seq| levels.get(seq) == Some(&1)));
        finished += 1;
    }
    assert!(finished > 0);
}
