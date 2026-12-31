//! Outboxes stored by an earlier version of this crate. They must open with everything in them,
//! or a device would lose its records in an update. The same operations must also still write the
//! same bytes. If that is ever changed on purpose, keep these images and add new ones.
//!
//! `AMIGO_OUTBOX_WRITE_IMAGES=1` writes the files.

mod common;

use amigo_flash_mock::{Cut, Operation};
use amigo_outbox::ThinOlder;
use common::*;

const SECTORS: usize = 5;

/// Pages that were used several times, thinned records, confirmed ones, and several starts.
fn in_use() -> Pair<ThinOlder> {
    let mut random = Random(77);
    let mut pair = Pair::new(SECTORS, ThinOlder::new());
    for round in 0..260 {
        pair.apply(&Op::Push(random.below(260) as usize)).unwrap();
        if round % 9 == 0 {
            pair.compare(None);
            let seq = pair.any_number(&mut random);
            pair.apply(&Op::Confirm(seq)).unwrap();
        }
        if round % 31 == 0 {
            pair.apply(&Op::Reopen).unwrap();
        }
    }
    pair.compare(None);
    let stats = pair.stats();
    assert!(stats.waiting > 30 && stats.removed > 50 && pair.confirmed > 10);
    pair
}

/// The next push that thins, interrupted when its copies are half made.
fn interrupted() -> (Pair<ThinOlder>, Op) {
    let mut pair = in_use();
    let op = Op::Push(200);
    while !pair.would_erase(&op, 0..SECTORS) {
        pair.run(&op);
    }
    let steps = {
        let mut done = pair.fork();
        let before = done.flash.get().stats().steps;
        done.apply(&op).unwrap();
        done.flash.get().stats().steps - before
    };
    pair.flash.change().reseed(5);
    pair.flash.change().cut_power_at(Cut::Step(steps / 2));
    pair.apply(&op).unwrap_err();
    assert_eq!(pair.flash.get().interrupted().unwrap().0, Operation::Write);
    pair.flash.change().power_on();
    (pair, op)
}

fn check(name: &str, mut pair: Pair<ThinOlder>, interrupted: Option<&Op>) {
    let path = format!("{}/tests/images/{name}", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("AMIGO_OUTBOX_WRITE_IMAGES").is_some() {
        std::fs::write(&path, pair.flash.get().bytes()).unwrap();
    }
    let image = std::fs::read(&path).unwrap();
    assert!(
        image == pair.flash.get().bytes(),
        "the same operations must write the same bytes"
    );

    pair.flash.change().overwrite(0, &image);
    pair.restart().unwrap();
    pair.compare(interrupted);
    for _ in 0..60 {
        pair.run(&Op::Push(150));
    }
    pair.run(&Op::Reopen);
}

#[test]
fn image_in_use_opens() {
    check("in-use.bin", in_use(), None);
}

#[test]
fn image_of_an_interrupted_push_opens() {
    let (pair, op) = interrupted();
    check("interrupted.bin", pair, Some(&op));
}
