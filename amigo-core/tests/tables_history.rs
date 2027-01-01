//! Packets seen before, and our own packets sent back to us.

use std::collections::VecDeque;

use amigo_core::tables::{Seen, Sent};
use amigo_core::{DropReason, SeenBefore, SeenState, SentRow, SleepSnapshot};
use amigo_proto::{Addressed, NodeHash, PacketHash, Sealed};
use amigo_radio::Instant;
use proptest::prelude::*;

const SECOND: Instant = Instant::from_micros(1_000_000);

fn hash(n: u16) -> PacketHash {
    let [a, b] = n.to_le_bytes();
    PacketHash([0, 0, 0, 0, 0, 0, a, b])
}

#[test]
fn seen_says_what_became_of_it() {
    let mut rows = [None; 8];
    let mut seen = Seen::new(&mut rows, &[]);
    assert_eq!(
        seen.get(&hash(0)),
        None,
        "an empty row is no packet of zeros"
    );
    let states = [
        SeenState::Own,
        SeenState::Relayed,
        SeenState::Handled,
        SeenState::NotRelayed(DropReason::HopLimit),
        SeenState::NotRelayed(DropReason::Region),
    ];
    for (n, &state) in (0..).zip(&states) {
        seen.mark(&hash(n), state, SECOND);
    }
    for (n, &state) in (0..).zip(&states) {
        assert_eq!(seen.get(&hash(n)), Some(state));
    }
    // A later copy was relayed after all.
    seen.mark(&hash(3), SeenState::Relayed, SECOND);
    assert_eq!(seen.get(&hash(3)), Some(SeenState::Relayed));
    assert_eq!(rows.iter().flatten().count(), 5, "no second row");
}

#[test]
fn seen_ring_oldest_first() {
    let mut rows = [None; 4];
    let mut seen = Seen::new(&mut rows, &[]);
    // All at the same time, so only the order counts.
    for n in 0..11 {
        seen.mark(&hash(n), SeenState::Handled, SECOND);
        for old in 0..=n {
            assert_eq!(seen.get(&hash(old)).is_some(), old + 4 > n, "{old} of {n}");
        }
    }
}

#[test]
fn seen_not_refreshed() {
    let mut rows = [None; 3];
    let mut seen = Seen::new(&mut rows, &[]);
    for n in 0..3 {
        seen.mark(&hash(n), SeenState::Handled, SECOND);
    }
    seen.mark(
        &hash(0),
        SeenState::Relayed,
        Instant::from_micros(9_000_000),
    );
    seen.mark(&hash(3), SeenState::Handled, SECOND);
    assert_eq!(seen.get(&hash(0)), None, "still the oldest");
    assert!(seen.get(&hash(1)).is_some());

    seen.mark(
        &hash(1),
        SeenState::Relayed,
        Instant::from_micros(9_000_000),
    );
    let times: Vec<_> = rows.iter().flatten().map(|row| row.at).collect();
    assert_eq!(times, [1, 1, 1]);
}

/// What was seen before a sleep is the first to go after it, oldest first.
#[test]
fn seen_before_sleep_goes_first() {
    let mut rows = [None; 100];
    let mut seen = Seen::new(&mut rows, &[]);
    for n in 0..230 {
        let state = if n % 2 == 0 {
            SeenState::Own
        } else {
            SeenState::Relayed
        };
        seen.mark(&hash(n), state, SECOND);
    }
    let mut saved = [None; SleepSnapshot::SEEN];
    seen.save(&mut saved);
    let expected = (230 - 64..230).map(|n| {
        let state = if n % 2 == 0 {
            SeenState::Own
        } else {
            SeenState::Relayed
        };
        Some(SeenBefore {
            hash: hash(n),
            state,
        })
    });
    assert!(saved.iter().copied().eq(expected));

    // The old contents are not used: after deep sleep they are gone anyway.
    let mut seen = Seen::new(&mut rows, &saved);
    assert_eq!(seen.get(&hash(230 - 65)), None);
    assert_eq!(seen.get(&hash(229)), Some(SeenState::Relayed));
    for n in 0..36 {
        seen.mark(&hash(1000 + n), SeenState::Handled, SECOND);
    }
    for n in 0..64 {
        assert!(seen.get(&hash(230 - 64 + n)).is_some());
        seen.mark(&hash(2000 + n), SeenState::Handled, SECOND);
        assert_eq!(seen.get(&hash(230 - 64 + n)), None);
    }
    assert!(seen.get(&hash(1000)).is_some());

    let seen = Seen::new(&mut rows, &saved);
    assert_eq!(seen.get(&hash(229)), Some(SeenState::Relayed));
    assert!(rows.iter().flatten().all(|row| row.at == 0));
}

/// Fewer than fit are saved in order, with nothing in front.
#[test]
fn short_history_is_saved() {
    let mut rows = [None; 4];
    let mut seen = Seen::new(&mut rows, &[]);
    for n in 0..2 {
        seen.mark(&hash(n), SeenState::Handled, SECOND);
    }
    let mut saved = [Some(SeenBefore {
        hash: hash(9),
        state: SeenState::Own,
    }); 3];
    seen.save(&mut saved);
    assert_eq!(
        saved.map(|row| row.map(|row| row.hash)),
        [Some(hash(0)), Some(hash(1)), None]
    );
}

fn sealed(mac: [u8; 2], ciphertext: &[u8]) -> Sealed<'_> {
    Sealed { mac, ciphertext }
}

/// The same bytes with the two addresses exchanged, as an attacker would send them.
#[test]
fn reflected_message_refused() {
    let mut rows = [SentRow::EMPTY; 64];
    let mut sent = Sent::new(&mut rows);
    let ours = Addressed {
        to: NodeHash([0xAA]),
        from: NodeHash([0xBB]),
        sealed: sealed([1, 2], &[7; 32]),
    };
    assert!(!sent.contains(&ours.sealed));
    sent.add(&ours.sealed);

    let air = ours.to_payload().unwrap();
    let mut air = air.as_slice().to_vec();
    air.swap(0, 1);
    let back = Addressed::parse(&air).unwrap();
    assert_eq!(back.to, ours.from);
    assert!(sent.contains(&back.sealed));

    // Any other byte makes it another packet, as does another length.
    for i in 2..air.len() {
        let mut other = air.clone();
        other[i] ^= 1;
        assert!(
            !sent.contains(&Addressed::parse(&other).unwrap().sealed),
            "{i}"
        );
    }
    assert!(!sent.contains(&sealed([1, 2], &[7; 16])));
    // The check bytes count, in front of the ciphertext.
    assert!(!sent.contains(&sealed([1, 7], &[7; 32])));
}

/// First 8 bytes of SHA-256 over `01 02 03`, from `printf '\1\2\3' | shasum -a 256`.
#[test]
fn sent_hash_covers_check_and_ciphertext() {
    let mut rows = [SentRow::EMPTY; 1];
    Sent::new(&mut rows).add(&sealed([1, 2], &[3]));
    assert_eq!(rows[0].0, [0x03, 0x90, 0x58, 0xc6, 0xf2, 0xc0, 0xcb, 0x49]);
}

#[test]
fn sent_ring_oldest_first() {
    let mut rows = [SentRow([9; 8]); 64];
    let mut sent = Sent::new(&mut rows);
    for n in 0..200u8 {
        sent.add(&sealed([0, 0], &[n; 16]));
        for old in 0..=n {
            let known = sent.contains(&sealed([0, 0], &[old; 16]));
            assert_eq!(known, u16::from(old) + 64 > u16::from(n), "{old} of {n}");
        }
    }
    let sent = Sent::new(&mut rows);
    assert!(!sent.contains(&sealed([0, 0], &[199; 16])), "starts empty");
}

/// A node may be built without these tables.
#[test]
fn no_rows_at_all() {
    let mut seen = Seen::new(
        &mut [],
        &[Some(SeenBefore {
            hash: hash(1),
            state: SeenState::Own,
        })],
    );
    seen.mark(&hash(1), SeenState::Own, SECOND);
    assert_eq!(seen.get(&hash(1)), None);
    let mut sent = Sent::new(&mut []);
    sent.add(&sealed([0, 0], &[0; 16]));
    assert!(!sent.contains(&sealed([0, 0], &[0; 16])));
}

proptest! {
    /// Against a queue.
    #[test]
    fn table_never_exceeds_bound(
        ops in prop::collection::vec((0..14u16, any::<bool>()), 1..150),
        keep in 0..8usize,
    ) {
        const ROWS: usize = 6;
        let mut rows = [None; ROWS];
        let mut seen = Seen::new(&mut rows, &[]);
        let mut model: VecDeque<(u16, SeenState)> = VecDeque::new();
        for (n, relayed) in ops {
            let state = if relayed { SeenState::Relayed } else { SeenState::Handled };
            seen.mark(&hash(n), state, SECOND);
            if let Some(row) = model.iter_mut().find(|row| row.0 == n) {
                row.1 = state;
            } else {
                model.push_back((n, state));
                if model.len() > ROWS {
                    model.pop_front();
                }
            }
            for n in 0..14 {
                let expected = model.iter().find(|row| row.0 == n).map(|row| row.1);
                prop_assert_eq!(seen.get(&hash(n)), expected);
            }
            let mut saved = vec![None; keep];
            seen.save(&mut saved);
            let newest = model.iter().skip(model.len().saturating_sub(keep));
            let expected: Vec<_> = newest
                .map(|&(n, state)| SeenBefore { hash: hash(n), state })
                .collect();
            prop_assert_eq!(saved.iter().flatten().copied().collect::<Vec<_>>(), expected);
        }
    }
}
