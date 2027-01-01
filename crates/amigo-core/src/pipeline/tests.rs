extern crate std;

use std::vec::Vec;

use amigo_proto::{PathRef, Route};

use super::*;
use crate::core::tests::{Node, add_contact, relaying, take_calls};
use crate::crypto::seal;
use crate::types::IdentityKeys;

fn frame(route: Route, kind: PayloadType, path: PathRef<'_>, payload: &[u8]) -> Vec<u8> {
    let packet = Packet::new(route, kind, path, payload).unwrap();
    let mut out = [0; amigo_proto::MAX_FRAME];
    let len = packet.write(&mut out).unwrap();
    out[..len].to_vec()
}

fn empty() -> PathRef<'static> {
    PathRef::empty(PathHashSize::One)
}

/// Encrypted from one node to one of ours.
fn sealed(from: &IdentityKeys, to: &PublicKey, data: &[u8]) -> Vec<u8> {
    let secret = from.exchange(to).unwrap();
    let mut buffer = PlainBuf::new();
    let packet = Addressed {
        to: to.node_hash(),
        from: from.public().node_hash(),
        sealed: seal(&secret, data, &mut buffer).unwrap(),
    };
    packet.to_payload().unwrap().as_slice().to_vec()
}

/// It is not delivered, answered or relayed. MeshCore relays one whose length byte is invalid.
#[test]
fn t6_inner_path_longer_than_its_data() {
    let mut node = Node::new(relaying());
    let (_, theirs) = add_contact(&mut node, 3);
    let ours = *node.core.public_key(IdentitySlot::Endpoint).unwrap();
    // 40 hops of 1 byte, 10 of 3 bytes, and an invalid length. 15 bytes follow each.
    for (len, mark) in [(40, 1), (0x80 | 10, 2), (0xC1, 3)] {
        let payload = sealed(&theirs, &ours, &[&[len], &[mark; 15][..]].concat());
        let flood = frame(Route::Flood, PayloadType::Path, empty(), &payload);
        take_calls();
        let before = node.dropped(DropReason::Malformed);
        let actions = node.hear(&flood);
        assert_eq!(node.transmitted(&actions), None);
        assert_eq!(node.dropped(DropReason::Malformed), before + 1);
        let calls = take_calls();
        for hook in ["path::on_path", "ack::on_ack", "send::on_response"] {
            assert!(!calls.contains(&hook), "{hook}");
        }
        assert_eq!(node.core.status().queue, 0);
        // A copy does not get any further.
        node.hear(&flood);
        assert_eq!(node.dropped(DropReason::DuplicateFlood), u32::from(mark));
    }
    // The same with a path that fits is taken.
    let payload = sealed(&theirs, &ours, &[&[2], &[9; 15][..]].concat());
    node.hear(&frame(Route::Flood, PayloadType::Path, empty(), &payload));
    assert!(take_calls().contains(&"path::on_path"));
}
