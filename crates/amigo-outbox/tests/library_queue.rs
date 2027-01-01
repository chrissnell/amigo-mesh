//! What the queue of `sequential-storage` does by itself when the power fails during an erase.
//! This is why the outbox manages its own pages. If an update of the library changes one of
//! these results, nothing here breaks, but the reason may be gone.

use core::ops::Range;

use amigo_flash_mock::{Cut, MockError, MockFlash, Operation, SECTOR_SIZE};
use embassy_futures::block_on;
use sequential_storage::Error;
use sequential_storage::cache::Cache;
use sequential_storage::queue::{QueueConfig, QueueStorage};

const PAGES: usize = 4;
const RANGE: Range<u32> = 0..(PAGES * SECTOR_SIZE) as u32;
/// Records of [`record`] that fit one page.
const PER_PAGE: u32 = 37;

fn record(n: u32) -> Vec<u8> {
    [n.to_le_bytes(); 25].concat()
}

fn push(flash: &mut MockFlash, n: u32) -> Result<(), Error<MockError>> {
    let mut queue = QueueStorage::new(flash, QueueConfig::new(RANGE), Cache::new_uncached());
    block_on(queue.push(&record(n), false))
}

fn pop(flash: &mut MockFlash) -> Result<Option<u32>, Error<MockError>> {
    let mut queue = QueueStorage::new(flash, QueueConfig::new(RANGE), Cache::new_uncached());
    let mut buffer = [0; 128];
    let item = block_on(queue.pop(&mut buffer))?;
    Ok(item.map(|bytes| u32::from_le_bytes(bytes[..4].try_into().unwrap())))
}

fn all(flash: &mut MockFlash) -> Result<Vec<u32>, Error<MockError>> {
    let mut queue = QueueStorage::new(flash, QueueConfig::new(RANGE), Cache::new_uncached());
    let mut buffer = [0; 128];
    let mut iterator = block_on(queue.iter())?;
    let mut found = Vec::new();
    while let Some(entry) = block_on(iterator.next(&mut buffer))? {
        found.push(u32::from_le_bytes(entry[..4].try_into().unwrap()));
    }
    Ok(found)
}

fn pop_one(flash: &mut MockFlash, n: u32) -> Result<(), Error<MockError>> {
    pop(flash).map(|popped| assert_eq!(popped, Some(n)))
}

#[derive(Debug, Default, PartialEq)]
struct Outcomes {
    cuts: u32,
    waiting_record_lost: u32,
    waiting_record_lost_later: u32,
    /// The push succeeded, but the record cannot be read.
    new_record_lost: u32,
    refuses_every_push: u32,
    refuses_to_read: u32,
    impossible_writes: u32,
}

/// With two pages of records waiting, a read passes the last record of a page long before the
/// page is needed, and erases it.
#[test]
fn cut_erase_in_a_read_can_lose_records_and_block_the_queue() {
    let (outcomes, [in_pop, in_push]) = cut_every_erase(70);
    assert!(in_pop > 0 && in_push == 0, "{in_pop} {in_push}");
    assert!(outcomes.new_record_lost > 0);
    assert!(outcomes.refuses_every_push > 0);
    assert!(outcomes.impossible_writes > 0);
}

/// With three pages and one record waiting, a push needs the page whose last record was just
/// taken.
#[test]
fn cut_erase_in_a_push_can_lose_records() {
    let (outcomes, [in_pop, in_push]) = cut_every_erase(3 * PER_PAGE + 1);
    assert!(in_pop == 0 && in_push > 0, "{in_pop} {in_push}");
    assert!(outcomes.new_record_lost > 0);
}

/// Keeps `waiting` records in the queue while it goes around, and interrupts each erase. Also
/// returns how many erases there were in reads and in pushes.
fn cut_every_erase(waiting: u32) -> (Outcomes, [u64; 2]) {
    let mut flash = MockFlash::new(PAGES * SECTOR_SIZE, 1);
    let mut outcomes = Outcomes::default();
    let seeds =
        std::env::var("AMIGO_OUTBOX_SEEDS").map_or(200, |n| 200 * n.parse::<u64>().unwrap());
    for n in 0..waiting {
        push(&mut flash, n).unwrap();
    }
    let mut erases = [0; 2];
    for n in waiting..waiting + 300 {
        // Waiting before and after both operations.
        let (oldest, newest) = (n - waiting + 1, n);
        let pop = (pop_one as fn(&mut _, _) -> _, n - waiting);
        for ((operation, n), erases) in [pop, (push, n)].into_iter().zip(&mut erases) {
            let before = flash.clone();
            operation(&mut flash, n).unwrap();
            let steps = flash.stats().steps - before.stats().steps;
            if flash.stats().erases == before.stats().erases {
                continue;
            }
            *erases += flash.stats().erases - before.stats().erases;
            let mut uncut = Outcomes::default();
            check(flash.clone(), oldest..newest, &mut uncut);
            assert_eq!(
                uncut,
                Outcomes {
                    cuts: 1,
                    ..Outcomes::default()
                }
            );
            for step in 0..steps {
                for seed in 0..seeds {
                    let mut cut = before.clone();
                    cut.reseed(seed);
                    cut.cut_power_at(Cut::Step(step));
                    operation(&mut cut, n).unwrap_err();
                    if cut.interrupted().unwrap().0 != Operation::Erase {
                        // Every seed interrupts the same step, so go on with the next one.
                        break;
                    }
                    cut.power_on();
                    check(cut, oldest..newest, &mut outcomes);
                }
            }
        }
    }
    println!("{outcomes:?}");
    assert_eq!(
        u64::from(outcomes.cuts),
        flash.stats().erases * seeds,
        "every erase"
    );
    (outcomes, erases)
}

/// `None` if what an erase left looks like a record that is longer than the buffer.
fn readable<T>(result: Result<T, Error<MockError>>) -> Option<T> {
    match result {
        Err(Error::BufferTooSmall(_)) => None,
        result => Some(result.unwrap()),
    }
}

fn check(mut flash: MockFlash, waiting: Range<u32>, outcomes: &mut Outcomes) {
    outcomes.cuts += 1;
    let Some(found) = readable(all(&mut flash)) else {
        outcomes.refuses_to_read += 1;
        return;
    };
    if waiting.clone().any(|n| !found.contains(&n)) {
        outcomes.waiting_record_lost += 1;
    }

    let mut accepted = Vec::new();
    for new in 10_000..10_020 {
        if push(&mut flash, new).is_ok() {
            accepted.push(new);
        }
    }
    if accepted.is_empty() {
        outcomes.refuses_every_push += 1;
        // Taking everything out makes it work again, if that is possible.
        loop {
            match readable(pop(&mut flash)) {
                Some(Some(_)) => {}
                Some(None) => break push(&mut flash, 0).unwrap(),
                None => break outcomes.refuses_to_read += 1,
            }
        }
        return;
    }
    let Some(found) = readable(all(&mut flash)) else {
        outcomes.refuses_to_read += 1;
        return;
    };
    if waiting.clone().any(|n| !found.contains(&n)) {
        outcomes.waiting_record_lost_later += 1;
    }
    if accepted.iter().any(|n| !found.contains(n)) {
        outcomes.new_record_lost += 1;
    }
    if flash.stats().impossible_words > 0 {
        outcomes.impossible_writes += 1;
    }
}
