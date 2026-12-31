//! Which records are saved when, and that every token is answered once.

use std::collections::BTreeMap;

use amigo_core::event::PersistClass::{Critical, Lazy, Prompt};
use amigo_core::event::PersistError;
use amigo_mesh::storage::flash::FlashError;
use amigo_mesh::storage::queue::*;
use amigo_mesh::storage::store::StoreError;
use amigo_radio::{Duration, Instant};

type Queue = SaveQueue<u16, u32, 8, 16>;

const START: Instant = Instant::from_micros(1_000_000);

fn after(seconds: u64) -> Instant {
    START + Duration::from_secs(seconds)
}

/// Writes the next record that is due, and returns the answer.
fn write(queue: &mut Queue, now: Instant, outcome: Outcome) -> (u16, Answer<u32, 16>) {
    let key = queue.start(now).expect("nothing is due");
    (key, queue.finish(now, outcome))
}

/// Lets the only record that is due fail until it counts as failed.
fn fail(queue: &mut Queue, mut now: Instant) -> Answer<u32, 16> {
    for _ in 1..SAVE_TRIES {
        let (_, answer) = write(queue, now, Outcome::Failed);
        assert!(answer.tokens.is_empty());
        now += TRY_PAUSE;
        assert_eq!(queue.next_due(), Some(now));
    }
    write(queue, now, Outcome::Failed).1
}

#[test]
fn each_class_has_its_delay() {
    for (class, delay) in [
        (Critical, Duration::ZERO),
        (Prompt, Duration::from_secs(5)),
        (Lazy, Duration::from_secs(300)),
    ] {
        let mut queue = Queue::new();
        queue.request(START, 1, class, 7).unwrap();
        let due = START + delay;
        assert_eq!(queue.next_due(), Some(due));
        if delay > Duration::ZERO {
            let before = Instant::from_micros(due.as_micros() - 1);
            assert_eq!(queue.start(before), None);
        }
        let (key, answer) = write(&mut queue, due, Outcome::Saved);
        assert_eq!((key, answer.result), (1, Ok(())));
        assert_eq!(answer.tokens, [7]);
        assert_eq!(queue.next_due(), None);
    }
}

#[test]
fn requests_for_one_record_are_saved_once() {
    let mut queue = Queue::new();
    queue.request(START, 1, Lazy, 1).unwrap();
    queue.request(after(10), 1, Prompt, 2).unwrap();
    // More changes do not put it off.
    queue.request(after(14), 1, Prompt, 3).unwrap();
    assert_eq!(queue.next_due(), Some(after(15)));
    let (_, answer) = write(&mut queue, after(15), Outcome::Saved);
    assert_eq!(answer.tokens, [1, 2, 3]);
    assert_eq!(queue.flushed(), Flushed::Complete);
}

#[test]
fn a_critical_save_goes_first() {
    let mut queue = Queue::new();
    queue.request(START, 1, Prompt, 1).unwrap();
    queue.request(after(60), 2, Critical, 2).unwrap();
    assert_eq!(queue.start(after(60)), Some(2));
}

#[test]
fn a_request_during_a_write_needs_another_write() {
    for first in [Outcome::Saved, Outcome::NoRoom] {
        let mut queue = Queue::new();
        queue.request(START, 1, Critical, 1).unwrap();
        assert_eq!(queue.start(START), Some(1));
        queue.request(START, 1, Critical, 2).unwrap();
        assert_eq!(queue.next_due(), None);
        assert_eq!(queue.start(START), None, "one at a time");
        assert_eq!(queue.finish(START, first).tokens, [1]);
        let (key, answer) = write(&mut queue, START, Outcome::Saved);
        assert_eq!((key, answer.tokens.as_slice()), (1, &[2][..]));
    }
}

#[test]
fn a_request_between_two_tries_gets_the_same_answer() {
    let mut queue = Queue::new();
    queue.request(START, 1, Prompt, 1).unwrap();
    assert_eq!(queue.start(after(5)), Some(1));
    queue.request(after(5), 1, Prompt, 2).unwrap();
    assert!(queue.finish(after(5), Outcome::Failed).tokens.is_empty());
    queue.request(after(5), 1, Prompt, 3).unwrap();
    let (_, answer) = write(&mut queue, after(6), Outcome::Saved);
    assert_eq!(answer.tokens, [1, 2, 3]);
}

#[test]
fn more_requests_do_not_put_off_the_answer() {
    let mut queue = Queue::new();
    queue.request(START, 1, Critical, 0).unwrap();
    let mut now = START;
    for token in 1..SAVE_TRIES {
        let (_, answer) = write(&mut queue, now, Outcome::Failed);
        assert!(answer.tokens.is_empty());
        queue.request(now, 1, Critical, token.into()).unwrap();
        now += TRY_PAUSE;
    }
    let (_, answer) = write(&mut queue, now, Outcome::Failed);
    assert_eq!(answer.tokens, [0, 1, 2]);
}

#[test]
fn a_critical_request_makes_a_waiting_save_critical() {
    let mut queue = Queue::new();
    queue.request(START, 1, Prompt, 1).unwrap();
    queue.request(START, 2, Lazy, 2).unwrap();
    queue.request(after(60), 2, Critical, 3).unwrap();
    assert_eq!(queue.start(after(60)), Some(2));
}

#[test]
fn a_request_for_a_failed_record_is_new_work() {
    let mut queue = Queue::new();
    queue.request(START, 1, Critical, 1).unwrap();
    fail(&mut queue, START);
    assert_eq!(queue.flushed(), Flushed::WithFailures);
    queue.request(after(1), 1, Critical, 2).unwrap();
    assert_eq!(queue.flushed(), Flushed::NotYet);
    let (_, answer) = write(&mut queue, after(1), Outcome::Saved);
    assert_eq!(answer.tokens, [2]);
}

#[test]
fn a_failed_save_is_answered_after_three_tries_and_tried_again() {
    for class in [Critical, Prompt] {
        let mut queue = Queue::new();
        queue.request(START, 1, class, 1).unwrap();
        let answer = fail(&mut queue, after(5));
        assert_eq!(answer.result, Err(PersistError::Flash));
        assert_eq!(answer.tokens, [1]);
        assert_eq!(queue.fault(), Some(StorageFault::NoSaves));

        let failed = after(5) + TRY_PAUSE + TRY_PAUSE;
        assert_eq!(queue.next_due(), Some(failed + RETRY_DELAY));
        let (_, answer) = write(&mut queue, failed + RETRY_DELAY, Outcome::Saved);
        assert!(answer.tokens.is_empty(), "answered twice");
        assert_eq!(queue.fault(), None);
        assert_eq!(queue.next_due(), None);
    }
}

#[test]
fn the_first_success_saves_everything_that_failed() {
    let mut queue = Queue::new();
    for key in 1..=3 {
        queue.request(START, key, Critical, key.into()).unwrap();
        fail(&mut queue, START);
    }
    queue.request(after(60), 4, Critical, 4).unwrap();
    let (key, _) = write(&mut queue, after(60), Outcome::Saved);
    assert_eq!(key, 4);
    for _ in 1..=3 {
        write(&mut queue, after(60), Outcome::Saved);
    }
    assert_eq!(queue.flushed(), Flushed::Complete);
}

#[test]
fn one_copy_is_a_success_that_must_be_completed() {
    let mut queue = Queue::new();
    queue.request(START, 1, Critical, 1).unwrap();
    let (_, answer) = write(&mut queue, START, Outcome::OneCopy);
    assert_eq!(
        (answer.result, answer.tokens.as_slice()),
        (Ok(()), &[1][..])
    );
    assert_eq!(queue.fault(), Some(StorageFault::OneCopy));
    assert_eq!(queue.next_due(), Some(START + RETRY_DELAY));
    let (_, answer) = write(&mut queue, START + RETRY_DELAY, Outcome::Saved);
    assert!(answer.tokens.is_empty());
    assert_eq!((queue.fault(), queue.next_due()), (None, None));
}

#[test]
fn a_store_that_never_works_is_not_tried_without_a_pause() {
    let mut queue = Queue::new();
    queue.request(START, 1, Critical, 1).unwrap();
    fail(&mut queue, START);
    for key in 2..=3 {
        queue.request(after(60), key, Critical, key.into()).unwrap();
    }
    let mut writes = 0;
    while queue.start(after(60)).is_some() {
        queue.finish(after(60), Outcome::OneCopy);
        writes += 1;
        assert!(writes < 10);
    }
    assert_eq!(writes, 3);
    assert_eq!(queue.fault(), Some(StorageFault::OneCopy));
}

#[test]
fn no_room_is_final_and_refused_is_not() {
    let mut queue = Queue::new();
    queue.request(START, 1, Critical, 1).unwrap();
    let (_, answer) = write(&mut queue, START, Outcome::NoRoom);
    assert_eq!(answer.result, Err(PersistError::Full));
    assert_eq!(
        (answer.tokens.as_slice(), queue.next_due()),
        (&[1][..], None)
    );

    queue.request(START, 1, Critical, 2).unwrap();
    let (_, answer) = write(&mut queue, START, Outcome::Refused);
    assert_eq!(answer.result, Err(PersistError::Refused));
    assert_eq!(answer.tokens, [2]);
    assert_eq!(queue.next_due(), Some(START + RETRY_DELAY));
    assert_eq!(queue.fault(), None);
}

#[test]
fn the_result_of_a_store_gives_an_outcome() {
    type Error = StoreError<FlashError<()>>;
    let flash = |error| Err::<(), Error>(StoreError::Flash(error));
    for (result, outcome) in [
        (Ok(()), Outcome::Saved),
        (Err(StoreError::Full), Outcome::NoRoom),
        (Err(StoreError::TooLong { max: 9 }), Outcome::NoRoom),
        (Err(StoreError::Newer { needed: 9 }), Outcome::Refused),
        (Err(StoreError::NotWritten), Outcome::Failed),
        (flash(FlashError::Refused), Outcome::Refused),
        (flash(FlashError::Driver(())), Outcome::Failed),
    ] {
        assert_eq!(Outcome::of_one(&result), outcome);
    }
}

#[test]
fn two_stores_give_one_outcome() {
    use Outcome::*;
    for (a, b, both) in [
        (Saved, Saved, Saved),
        (Saved, Failed, OneCopy),
        (Saved, NoRoom, OneCopy),
        (Saved, Refused, OneCopy),
        (Failed, Failed, Failed),
        (Failed, NoRoom, Failed),
        (Failed, Refused, Failed),
        (Refused, NoRoom, Refused),
        (Refused, Refused, Refused),
        (NoRoom, NoRoom, NoRoom),
    ] {
        assert_eq!(Outcome::of_two(a, b), both);
        assert_eq!(Outcome::of_two(b, a), both);
    }
}

#[test]
fn the_last_token_starts_the_write() {
    let mut queue = Queue::new();
    for token in 0..15 {
        queue.request(START, 1, Lazy, token).unwrap();
    }
    assert_eq!(queue.next_due(), Some(START + LAZY_DELAY));
    queue.request(after(1), 1, Lazy, 15).unwrap();
    assert_eq!(queue.next_due(), Some(after(1)));
    let refused = queue.request(after(1), 1, Lazy, 16);
    assert_eq!(refused, Err(PersistError::Full));
    let (_, answer) = write(&mut queue, after(1), Outcome::Saved);
    assert!(answer.tokens.iter().copied().eq(0..16));
}

#[test]
fn the_last_key_starts_the_write() {
    let mut queue = Queue::new();
    for key in 0..8 {
        assert_eq!(queue.start(START), None);
        queue.request(START, key, Lazy, key.into()).unwrap();
    }
    let refused = queue.request(START, 8, Lazy, 8);
    assert_eq!(refused, Err(PersistError::Full));
    queue.request(START, 3, Lazy, 9).unwrap();
    // The record that is being written keeps its place, because it may have to be tried again.
    assert!(queue.start(START).is_some());
    let refused = queue.request(START, 8, Lazy, 8);
    assert_eq!(refused, Err(PersistError::Full));
    queue.finish(START, Outcome::Saved);
    queue.request(START, 8, Lazy, 8).unwrap();
}

// ---- Flush ----

#[test]
fn flush_ends_when_everything_is_saved() {
    let mut queue = Queue::new();
    assert_eq!(queue.flushed(), Flushed::Complete);
    queue.request(START, 1, Lazy, 1).unwrap();
    queue.request(START, 2, Prompt, 2).unwrap();
    queue.flush(after(1));
    write(&mut queue, after(1), Outcome::Saved);
    // Also what is asked for in the meantime.
    queue.request(after(1), 3, Lazy, 3).unwrap();
    assert_eq!(queue.next_due(), Some(after(1)));
    assert_eq!(queue.start(after(1)), Some(2));
    queue.finish(after(1), Outcome::Saved);
    assert_eq!(queue.flushed(), Flushed::NotYet);
    assert_eq!(queue.start(after(1)), Some(3));
    assert_eq!(queue.flushed(), Flushed::NotYet, "it is being written");
    queue.finish(after(1), Outcome::Saved);
    assert_eq!(queue.flushed(), Flushed::Complete);
    queue.request(after(1), 1, Lazy, 4).unwrap();
    assert_eq!(queue.next_due(), Some(after(1) + LAZY_DELAY));
}

#[test]
fn flush_ends_with_flash_that_does_not_work() {
    let mut queue = Queue::new();
    for key in 1..=2 {
        queue.request(START, key, Lazy, key.into()).unwrap();
    }
    queue.flush(START);
    // While one record waits for its next try, the other has its turn.
    let mut now = START;
    let mut order = vec![];
    while queue.flushed() == Flushed::NotYet {
        now = now.max(queue.next_due().unwrap());
        order.push(write(&mut queue, now, Outcome::Failed).0);
    }
    assert_eq!(order, [1, 2, 1, 2, 1, 2]);
    assert_eq!(now, START + TRY_PAUSE + TRY_PAUSE);
    assert_eq!(queue.flushed(), Flushed::WithFailures);
    // A new one tries everything again.
    queue.flush(after(1));
    assert_eq!(queue.flushed(), Flushed::NotYet);
    write(&mut queue, after(1), Outcome::Saved);
    write(&mut queue, after(1), Outcome::OneCopy);
    assert_eq!(queue.flushed(), Flushed::WithFailures);
}

#[test]
fn flush_waits_for_the_retry_after_a_success() {
    let mut queue = Queue::new();
    queue.request(START, 1, Critical, 1).unwrap();
    fail(&mut queue, START);
    queue.request(after(1), 2, Critical, 2).unwrap();
    write(&mut queue, after(1), Outcome::Saved);
    assert_eq!(queue.flushed(), Flushed::NotYet);
    assert_eq!(write(&mut queue, after(1), Outcome::Saved).0, 1);
    assert_eq!(queue.flushed(), Flushed::Complete);
}

// ---- Any order ----

/// Random requests, delays and outcomes, against the rules: every token is answered once, `Ok`
/// means that a value at least as new as the request is saved, and in the end all are.
#[test]
fn every_token_is_answered_once() {
    let mut seed = 1_u64;
    let mut below = move |limit: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) % limit
    };
    for _ in 0..300 {
        let mut queue = SaveQueue::<u16, u32, 4, 6>::new();
        let mut now = START;
        let mut values = [0_u32; 6];
        let mut saved = [0_u32; 6];
        let mut open = BTreeMap::new();
        let mut writing = None;
        for token in 0..400 {
            now += Duration::from_millis([0, 50, 3_000, 400_000][below(4) as usize]);
            if below(2) == 0 {
                let key = below(6) as u16;
                let class = [Critical, Prompt, Lazy][below(3) as usize];
                if queue.request(now, key, class, token).is_ok() {
                    values[usize::from(key)] += 1;
                    open.insert(token, (key, values[usize::from(key)]));
                }
            }
            if below(20) == 0 {
                queue.flush(now);
            }
            if let Some((key, value)) = writing.take() {
                use Outcome::*;
                let outcome =
                    [Saved, Saved, OneCopy, NoRoom, Refused, Failed, Failed][below(7) as usize];
                let key: u16 = key;
                if matches!(outcome, Saved | OneCopy) {
                    saved[usize::from(key)] = value;
                }
                let answer = queue.finish(now, outcome);
                for token in answer.tokens {
                    let (asked, needed) = open.remove(&token).expect("answered twice");
                    assert_eq!(asked, key);
                    assert!(answer.result.is_err() || saved[usize::from(key)] >= needed);
                }
            } else if let Some(key) = queue.start(now) {
                writing = Some((key, values[usize::from(key)]));
            }
        }
        if writing.is_some() {
            for token in queue.finish(now, Outcome::Saved).tokens {
                open.remove(&token).expect("answered twice");
            }
        }
        queue.flush(now);
        while queue.start(now).is_some() {
            for token in queue.finish(now, Outcome::Saved).tokens {
                open.remove(&token).expect("answered twice");
            }
        }
        assert!(open.is_empty(), "never answered: {open:?}");
        assert_eq!((queue.flushed(), queue.fault()), (Flushed::Complete, None));
    }
}
