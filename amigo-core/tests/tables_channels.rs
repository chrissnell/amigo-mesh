//! Channels: several with one hash, and rows that keep their number.

use amigo_core::tables::{Channels, RestoreError};
use amigo_core::{ChannelId, ChannelKeyLen, ChannelRow, ShortStr};
use amigo_proto::{ChannelHash, SharedSecret};
use proptest::prelude::*;

fn channel(name: &str, hash: u8) -> ChannelRow {
    ChannelRow {
        secret: SharedSecret([hash; 32]),
        key_len: ChannelKeyLen::Bytes32,
        hash: ChannelHash([hash]),
        name: ShortStr::new(name).unwrap(),
    }
}

fn names(channels: &Channels<'_>, hash: u8) -> Vec<(u8, String)> {
    channels
        .candidates(ChannelHash([hash]))
        .map(|(id, row)| (id.0, row.name.to_string()))
        .collect()
}

/// More than the 4 that MeshCore tries.
#[test]
fn hash_collision_tries_all() {
    let mut rows = [const { None }; 8];
    let mut channels = Channels::new(&mut rows);
    for id in 0..8 {
        let hash = if id == 3 { 9 } else { 7 };
        assert!(channels.set(ChannelId(id), Some(channel(&format!("c{id}"), hash))));
    }
    let expected = [0, 1, 2, 4, 5, 6, 7].map(|id| (id, format!("c{id}")));
    assert_eq!(names(&channels, 7), expected);
    assert_eq!(names(&channels, 9), [(3, "c3".into())]);
    assert_eq!(names(&channels, 0), []);
}

/// The hash of an empty row would be 0, and its key all zeros, which others can have by mistake.
#[test]
fn empty_channel_never_matches() {
    let mut rows = [const { None }; 3];
    let mut channels = Channels::new(&mut rows);
    assert_eq!(names(&channels, 0), []);
    channels.set(ChannelId(1), Some(channel("", 0)));
    assert_eq!(names(&channels, 0), [], "no name");
    channels.set(ChannelId(2), Some(channel("x", 0)));
    assert_eq!(names(&channels, 0), [(2, "x".into())]);
}

#[test]
fn slot_stable_after_removals() {
    let mut rows = [const { None }; 3];
    let mut channels = Channels::new(&mut rows);
    for id in 0..3 {
        assert_eq!(channels.free(), Some(ChannelId(id)));
        channels.set(ChannelId(id), Some(channel("x", id)));
    }
    assert_eq!(channels.free(), None, "full, and nothing is evicted");
    channels.set(ChannelId(1), None);
    assert_eq!(channels.get(ChannelId(0)), Some(&channel("x", 0)));
    assert_eq!(channels.get(ChannelId(1)), None);
    assert_eq!(channels.get(ChannelId(2)), Some(&channel("x", 2)));
    assert_eq!(channels.free(), Some(ChannelId(1)));
    assert!(!channels.set(ChannelId(3), None));
    assert_eq!(channels.get(ChannelId(3)), None);
}

#[test]
fn restored_in_its_row() {
    let mut rows = [const { None }; 3];
    let mut channels = Channels::new(&mut rows);
    let saved = channel("saved", 4);
    assert_eq!(channels.restore(ChannelId(2), &saved), Ok(()));
    assert_eq!(channels.values(), [None, None, Some(saved.clone())]);
    assert_eq!(
        channels.restore(ChannelId(3), &saved),
        Err(RestoreError::NoSuchRow)
    );
}

proptest! {
    #[test]
    fn table_never_exceeds_bound(
        ops in prop::collection::vec((0..6u8, prop::option::of(0..3u8)), 1..60)
    ) {
        let mut rows = [const { None }; 4];
        let mut channels = Channels::new(&mut rows);
        let mut model = [None; 4];
        for (id, hash) in ops {
            let found = channels.set(ChannelId(id), hash.map(|hash| channel("x", hash)));
            prop_assert_eq!(found, id < 4);
            if let Some(row) = model.get_mut(usize::from(id)) {
                *row = hash;
            }
            let free = (0..4).find(|&id| model[usize::from(id)].is_none());
            prop_assert_eq!(channels.free(), free.map(ChannelId));
            for hash in 0..3 {
                let expected: Vec<_> = (0..4)
                    .filter(|&id| model[usize::from(id)] == Some(hash))
                    .map(|id| (id, "x".into()))
                    .collect();
                prop_assert_eq!(names(&channels, hash), expected);
            }
        }
    }
}
