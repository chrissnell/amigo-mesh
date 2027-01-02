extern crate std;

use std::vec::Vec;

use amigo_proto::{ParseError, PayloadType};

use super::*;
use crate::event::Action;
use crate::send::tests::{node, node_with_path, path, peer, rows, rx};

fn told(hops: &[u8]) -> PathReturn<'_> {
    PathReturn {
        path: path(hops),
        extra_type: PayloadType::RawCustom,
        extra: &[],
    }
}

fn is_save(action: &Action) -> bool {
    matches!(
        action,
        Action::Persist {
            class: PersistClass::Lazy,
            key: RecordKey::Contact(_),
            ..
        }
    )
}

#[test]
fn longer_path_replaces_shorter() {
    let (mut node, id) = node_with_path();
    let longer = [1, 2, 3, 4, 5];
    let came_by = rx(false, path(&[]));
    let (_, actions) = node.with(|ctx| on_path(ctx, &came_by, &peer(id), &told(&longer)));
    let known = node.with(|ctx| known(ctx, PeerId::Contact(id))).0;
    assert_eq!(known, Some(path(&longer).into()));
    assert!(matches!(actions[..], [ref save, Action::Changed(Area::Contacts)] if is_save(save)));
    // The same again needs no save.
    let (_, actions) = node.with(|ctx| on_path(ctx, &came_by, &peer(id), &told(&longer)));
    assert!(actions.is_empty());
}

#[test]
fn reciprocal_only_for_flood() {
    let (mut node, id) = node();
    for (flood, expected) in [(true, PathReply::Reciprocal), (false, PathReply::None)] {
        let came_by = rx(flood, path(&[3]));
        let reply = node.with(|ctx| on_path(ctx, &came_by, &peer(id), &told(&[1])));
        assert_eq!(reply.0, expected);
    }
    // Clients are not ours to answer.
    let stranger = Peer {
        contact: None,
        ..peer(id)
    };
    let came_by = rx(true, path(&[3]));
    let reply = node.with(|ctx| on_path(ctx, &came_by, &stranger, &told(&[1])));
    assert_eq!(reply, (PathReply::None, Vec::new()));
}

#[test]
fn inner_path_too_long_dropped() {
    // 63 hops of 2 bytes, 33 of 2 bytes, and a size that does not exist.
    for len in [0x40 | 63, 0x40 | 33, 0xC1] {
        let data = [&[len][..], &[7; 150]].concat();
        assert_eq!(PathReturn::parse(&data).err(), Some(ParseError::Malformed));
    }
    let longest = [&[0x40 | 32][..], &[7; 64], &[0x0F]].concat();
    assert_eq!(PathReturn::parse(&longest).unwrap().path.count(), 32);
}

#[test]
fn forgotten_path_is_saved_once() {
    let (mut node, id) = node_with_path();
    assert_eq!(node.with(|ctx| forget(ctx, id)).1.len(), 2);
    assert!(node.with(|ctx| forget(ctx, id)).1.is_empty());
    assert_eq!(node.with(|ctx| known(ctx, PeerId::Contact(id))).0, None);
}

#[test]
fn nothing_to_repeat_without_path() {
    let (mut node, id) = node();
    let to = PeerId::Contact(id);
    node.with(|ctx| repeat_reciprocal(ctx, to, path(&[3])));
    assert!(rows(&mut node).is_empty());
}
