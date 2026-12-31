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
/// Records waiting at any time. They fill about two pages.
const WAITING: u32 = 70;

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
    pop(flash).map(|popped| assert_eq!(popped, Some(n - WAITING)))
}

fn push_one(flash: &mut MockFlash, n: u32) -> Result<(), Error<MockError>> {
    push(flash, n)
}

#[derive(Debug, Default)]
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

#[test]
fn cut_erase_can_lose_records_and_block_the_queue() {
    let mut flash = MockFlash::new(PAGES * SECTOR_SIZE, 1);
    let mut outcomes = Outcomes::default();
    let seeds =
        std::env::var("AMIGO_OUTBOX_SEEDS").map_or(200, |n| 200 * n.parse::<u64>().unwrap());
    for n in 0..WAITING {
        push(&mut flash, n).unwrap();
    }
    for n in WAITING..WAITING + 300 {
        // A page is erased by a push that needs it, or by a read that passes its last record.
        for erases_in in [pop_one, push_one] {
            let before = flash.clone();
            erases_in(&mut flash, n).unwrap();
            let steps = flash.stats().steps - before.stats().steps;
            if flash.stats().erases == before.stats().erases {
                continue;
            }
            for (step, seed) in (0..steps).flat_map(|step| (0..seeds).map(move |seed| (step, seed)))
            {
                let mut cut = before.clone();
                cut.reseed(seed);
                cut.cut_power_at(Cut::Step(step));
                erases_in(&mut cut, n).unwrap_err();
                if cut.interrupted().unwrap().0 != Operation::Erase {
                    break;
                }
                cut.power_on();
                check(cut, n, &mut outcomes);
            }
        }
    }
    println!("{outcomes:?}");
    assert!(outcomes.new_record_lost > 0);
    assert!(outcomes.refuses_every_push > 0);
    assert!(outcomes.impossible_writes > 0);
}

fn check(mut flash: MockFlash, n: u32, outcomes: &mut Outcomes) {
    outcomes.cuts += 1;
    let waiting: Vec<u32> = (n + 1 - WAITING..n).collect();
    let Ok(found) = all(&mut flash) else {
        // What the erase left looks like a record that is longer than the buffer.
        outcomes.refuses_to_read += 1;
        return;
    };
    if waiting.iter().any(|n| !found.contains(n)) {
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
        // Taking everything out makes it work again.
        while pop(&mut flash).unwrap().is_some() {}
        push(&mut flash, 0).unwrap();
        return;
    }
    let found = all(&mut flash).unwrap();
    if waiting.iter().any(|n| !found.contains(n)) {
        outcomes.waiting_record_lost_later += 1;
    }
    if accepted.iter().any(|n| !found.contains(n)) {
        outcomes.new_record_lost += 1;
    }
    if flash.stats().impossible_words > 0 {
        outcomes.impossible_writes += 1;
    }
}
