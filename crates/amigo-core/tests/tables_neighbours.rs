//! Repeaters in direct reach.

use amigo_core::tables::Neighbours;
use amigo_core::{EpochSecs, NeighbourRow, NeighbourSource};
use amigo_proto::{Advert, NodeType, PublicKey, Signature};
use amigo_radio::{Db, Instant};
use proptest::prelude::*;

const SNR: Db = Db(-13);

fn key(n: u8) -> PublicKey {
    PublicKey([n; 32])
}

fn at(seconds: u64) -> Instant {
    Instant::from_micros(seconds * 1_000_000)
}

fn advert(n: u8, timestamp: u32, data: &[u8]) -> Advert<'_> {
    Advert::new(key(n), timestamp, Signature([0; 64]), data).unwrap()
}

const REPEATER: &[u8] = &[2];

fn hear(neighbours: &mut Neighbours<'_>, n: u8, seconds: u64) -> bool {
    neighbours.heard_advert(&advert(n, 7, REPEATER), 0, false, SNR, at(seconds))
}

fn keys(neighbours: &Neighbours<'_>) -> Vec<u8> {
    neighbours.iter().map(|row| row.key.0[0]).collect()
}

#[test]
fn neighbour_has_what_was_heard() {
    let mut rows = [None; 2];
    let mut neighbours = Neighbours::new(&mut rows);
    // A name is not needed.
    assert!(neighbours.heard_advert(&advert(1, 500, REPEATER), 0, false, SNR, at(3)));
    let first = NeighbourRow {
        key: key(1),
        last_advert: EpochSecs(500),
        heard_at: 3,
        heard_in: NeighbourSource::Advert,
        snr: SNR,
    };
    assert!(neighbours.iter().eq([&first]));

    // An answer to a search has no time in it.
    assert!(neighbours.heard_discovery(&key(1), NodeType::REPEATER, Db(4), at(9)));
    assert!(neighbours.heard_discovery(&key(2), NodeType::REPEATER, Db(4), at(9)));
    let found = NeighbourRow {
        heard_at: 9,
        heard_in: NeighbourSource::Discovery,
        snr: Db(4),
        ..first
    };
    let second = NeighbourRow {
        key: key(2),
        last_advert: EpochSecs(0),
        ..found
    };
    assert!(neighbours.iter().eq([&found, &second]));

    // Its clock was reset.
    assert!(neighbours.heard_advert(&advert(1, 20, REPEATER), 0, false, SNR, at(10)));
    let first = neighbours.iter().next().unwrap();
    assert_eq!((first.last_advert, first.heard_at), (EpochSecs(20), 10));
    assert_eq!(first.heard_in, NeighbourSource::Advert);
}

#[test]
fn neighbour_share_ignored() {
    let mut rows = [None; 2];
    let mut neighbours = Neighbours::new(&mut rows);
    assert!(!neighbours.heard_advert(&advert(1, 1, REPEATER), 0, true, SNR, at(1)));
    assert!(!neighbours.heard_advert(&advert(1, 1, REPEATER), 1, false, SNR, at(1)));
    assert_eq!(keys(&neighbours), []);

    // Also for one that is known: it keeps its signal strength.
    hear(&mut neighbours, 1, 1);
    assert!(!neighbours.heard_advert(&advert(1, 1, REPEATER), 1, false, Db(40), at(2)));
    assert!(
        neighbours
            .iter()
            .all(|row| row.snr == SNR && row.heard_at == 1)
    );
}

#[test]
fn neighbour_non_repeater_ignored() {
    let mut rows = [None; 2];
    let mut neighbours = Neighbours::new(&mut rows);
    for bits in (0..16).filter(|&bits| bits != 2) {
        assert!(!neighbours.heard_advert(&advert(1, 1, &[bits]), 0, false, SNR, at(1)));
        let node_type = NodeType::from_bits(bits);
        assert!(!neighbours.heard_discovery(&key(1), node_type, SNR, at(1)));
    }
    // No data, and a position that is cut short.
    for data in [&[][..], &[0x12, 0, 0]] {
        assert!(!neighbours.heard_advert(&advert(1, 1, data), 0, false, SNR, at(1)));
    }
    assert_eq!(keys(&neighbours), []);
}

#[test]
fn neighbour_oldest_replaced() {
    let mut rows = [None; 3];
    let mut neighbours = Neighbours::new(&mut rows);
    for (n, seconds) in [(1, 30), (2, 10), (3, 20)] {
        assert!(hear(&mut neighbours, n, seconds));
    }
    hear(&mut neighbours, 2, 40);
    hear(&mut neighbours, 4, 50);
    assert_eq!(keys(&neighbours), [1, 2, 4], "3 was heard longest ago");
    neighbours.heard_discovery(&key(5), NodeType::REPEATER, SNR, at(60));
    assert_eq!(keys(&neighbours), [5, 2, 4]);
}

#[test]
fn slot_stable_after_removals() {
    let mut rows = [None; 4];
    let mut neighbours = Neighbours::new(&mut rows);
    for n in 1..=4 {
        hear(&mut neighbours, n, n.into());
    }
    neighbours.remove(&[2, 2]);
    neighbours.remove(&[9]);
    assert_eq!(keys(&neighbours), [1, 3, 4]);
    hear(&mut neighbours, 5, 5);
    assert_eq!(
        keys(&neighbours),
        [1, 5, 3, 4],
        "an empty row before the oldest"
    );
    neighbours.remove(&[]);
    assert_eq!(keys(&neighbours), []);
}

proptest! {
    #[test]
    fn table_never_exceeds_bound(
        ops in prop::collection::vec((0..9u8, 0..3u64, 0..8u8), 1..100)
    ) {
        const ROWS: usize = 4;
        let mut rows = [None; ROWS];
        let mut neighbours = Neighbours::new(&mut rows);
        // By row, as the time breaks no ties.
        let mut model: [Option<(u64, u8)>; ROWS] = [None; ROWS];
        let mut now = 1;
        for (n, later, what) in ops {
            now += later;
            let known = model.iter().position(|row| row.is_some_and(|row| row.1 == n));
            if what == 0 {
                neighbours.remove(&[n]);
                if let Some(row) = known {
                    model[row] = None;
                }
            } else {
                prop_assert!(hear(&mut neighbours, n, now));
                let row = known.unwrap_or_else(|| {
                    (0..ROWS).min_by_key(|&row| (model[row].map(|row| row.0), row)).unwrap()
                });
                model[row] = Some((now, n));
            }
            let expected: Vec<_> = model.iter().flatten().map(|row| row.1).collect();
            prop_assert_eq!(keys(&neighbours), expected);
        }
    }
}
