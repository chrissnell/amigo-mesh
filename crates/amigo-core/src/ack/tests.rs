extern crate std;

use std::string::String;
use std::vec::Vec;

use amigo_proto::{Packet, PathHashSize, PathRef, PathReturn, PlainBuf, PublicKey, build};
use amigo_stock::{Functions, Version};

use super::*;
use crate::IdentityKeys;
use crate::core::tests::{Node, boot};
use crate::event::{Body, Destination, SendOptions, SendRequest};
use crate::send::tests::{add, node, node_with_path, path, peer, plain, rows, rx};
use crate::types::{ContactEntry, ContactId, EpochSecs, IdentitySlot, SendToken, TxState};

fn text(time: u32, attempt: u8, text: &[u8]) -> PlainBuf {
    build::text(time, attempt, text).unwrap()
}

/// As [`app`](crate::app) and the pipeline do.
fn receive(node: &mut Node, id: ContactId, data: &PlainBuf) -> Repeat {
    let text = Text::parse(data.as_slice()).unwrap();
    let rx = rx(false, path(&[]));
    node.with(|ctx| {
        let repeat = on_text(ctx, &rx, &peer(id), &text);
        confirm(ctx, &rx, &peer(id), &text);
        repeat
    })
    .0
}

fn payloads(node: &mut Node) -> Vec<(PayloadType, Vec<u8>)> {
    let rows = rows(node);
    let payload = |row: &crate::TxRow| {
        let packet = Packet::parse(row.bytes.as_slice()).unwrap();
        (packet.payload_type, packet.payload.to_vec())
    };
    rows.iter().map(|(_, row)| payload(row)).collect()
}

#[test]
fn ack_hash_matches_stock() {
    let stock = Functions::open(Version::Current).unwrap();
    let (ours, theirs) = (stock.key_pair(&[1; 32]), stock.key_pair(&[2; 32]));
    let mut boot = boot();
    boot.keys[0] = Some(IdentityKeys::from_private(&ours.private).unwrap());
    let mut node = Node::new(boot);
    let mut contact = ContactEntry::new(
        PublicKey(theirs.public),
        amigo_proto::NodeType::CHAT,
        EpochSecs(0),
    );
    contact.secret = Some(crate::send::tests::SECRET);
    contact.path = Some(path(&[]).into());
    let id = add(&mut node, contact);
    let peer = Peer {
        key: PublicKey(theirs.public),
        contact: Some(id),
        client: None,
        own: None,
    };

    for body in [String::new(), "hello".into(), "x".repeat(160)] {
        // What we wait for, for every attempt.
        let request = SendRequest {
            token: SendToken(1),
            from: IdentitySlot::Endpoint,
            to: Destination::Contact(peer.key),
            body: Body::Text(body.as_bytes()),
            options: SendOptions {
                attempts: 4,
                ..SendOptions::default()
            },
        };
        let actions = node.with(|ctx| send::on_send(ctx, &request)).1;
        assert!(actions.is_empty(), "{actions:?}");
        for attempt in 0..4_u8 {
            let (slot, row) = rows(&mut node).remove(0);
            let data = plain(&row);
            let time = Text::parse(data.as_slice()).unwrap().timestamp;
            let expected = stock.expected_ack(&ours.private, &theirs.public, time, attempt, &body);
            assert_eq!(Some(row.acks[usize::from(attempt)].0), expected);
            node.with(|ctx| send::on_tx_result(ctx, slot, crate::sched::TxResult::Done));
            node.now += Duration::from_secs(3600);
            node.with(send::on_timer);
        }
        assert!(rows(&mut node).is_empty());

        // What we send. Stock counts on after 3, and says so behind the text.
        for attempt in 0..6_u8 {
            let mut data = text(1_800_000_000, attempt & 3, body.as_bytes());
            if attempt > 3 && body.len() < 160 {
                data.extend(&[0, attempt]).unwrap();
            }
            check_confirmed(&mut node, &stock, &ours.private, &peer, &data);
        }
        let signed = build::signed_text(1_800_000_000, 0, [1, 2, 3, 4], body.as_bytes());
        if let Ok(data) = signed {
            check_confirmed(&mut node, &stock, &ours.private, &peer, &data);
        } else {
            assert_eq!(body.len(), 160);
        }
    }
}

fn check_confirmed(
    node: &mut Node,
    stock: &Functions,
    ours: &[u8; 64],
    peer: &Peer,
    data: &PlainBuf,
) {
    let expected = stock.text_ack(ours, &peer.key.0, data.as_slice());
    let text = Text::parse(data.as_slice()).unwrap();
    let rx = rx(false, path(&[]));
    node.with(|ctx| confirm(ctx, &rx, peer, &text));
    let (slot, _) = rows(node).remove(0);
    let sent = payloads(node).remove(0);
    node.with(|ctx| ctx.tx.rows.take(slot));
    assert_eq!((sent.0, sent.1.len()), (PayloadType::Ack, expected.len()));
    // The last of six bytes is random.
    let same = expected.len().min(5);
    assert_eq!(sent.1[..same], expected[..same]);
}

#[test]
fn retry_text_delivered_once_acked_twice() {
    let (mut node, id) = node_with_path();
    assert_eq!(receive(&mut node, id, &text(5, 0, b"a")), Repeat::First);
    assert_eq!(receive(&mut node, id, &text(5, 1, b"a")), Repeat::Again);
    let sent = payloads(&mut node);
    assert_eq!(sent.len(), 2);
    assert!(sent[0].1[..4] != sent[1].1[..4]);
}

#[test]
fn same_text_new_timestamp_delivered() {
    let (mut node, id) = node_with_path();
    for time in [5, 6] {
        assert_eq!(receive(&mut node, id, &text(time, 0, b"a")), Repeat::First);
    }
}

#[test]
fn refused_text_is_offered_again() {
    let (mut node, id) = node();
    let data = text(5, 0, b"a");
    let text = Text::parse(data.as_slice()).unwrap();
    let rx = rx(false, path(&[]));
    for _ in 0..2 {
        let repeat = node.with(|ctx| on_text(ctx, &rx, &peer(id), &text)).0;
        assert_eq!(repeat, Repeat::First);
    }
    assert!(rows(&mut node).is_empty());
}

#[test]
fn oldest_text_is_forgotten() {
    let (mut node, id) = node();
    let mut receive = |time| {
        let repeat = receive(&mut node, id, &text(time, 0, b"a"));
        node.with(|ctx| {
            let slots: Vec<_> = ctx.tx.rows.iter().map(|(slot, _)| slot).collect();
            for slot in slots {
                ctx.tx.rows.take(slot);
            }
        });
        repeat
    };
    for time in 0..33 {
        assert_eq!(receive(time), Repeat::First);
    }
    assert_eq!(receive(1), Repeat::Again);
    assert_eq!(receive(0), Repeat::First);
}

#[test]
fn flooded_text_is_confirmed_with_path() {
    let (mut node, id) = node();
    let data = text(5, 0, b"a");
    let text = Text::parse(data.as_slice()).unwrap();
    let came_by = path(&[8, 9]);
    node.with(|ctx| confirm(ctx, &rx(true, came_by), &peer(id), &text));
    let (_, row) = rows(&mut node).remove(0);
    let packet = Packet::parse(row.bytes.as_slice()).unwrap();
    assert!(packet.route.is_flood());
    assert_eq!(packet.path, PathRef::empty(PathHashSize::One));
    let TxState::Waiting { not_before, .. } = row.state else {
        panic!("{row:?}");
    };
    assert_eq!(not_before, node.now + DELAY);
    let data = plain(&row);
    let told = PathReturn::parse(data.as_slice()).unwrap();
    assert_eq!((told.path, told.extra_type), (came_by, PayloadType::Ack));
    let code = ack_code(text.acknowledged(), &peer(id).key);
    assert_eq!(told.extra[..4], code.0);
}

#[test]
fn direct_text_without_path_back_is_confirmed_by_flood() {
    let (mut node, id) = node();
    receive(&mut node, id, &text(5, 0, b"a"));
    let (_, row) = rows(&mut node).remove(0);
    let packet = Packet::parse(row.bytes.as_slice()).unwrap();
    assert_eq!(packet.payload_type, PayloadType::Ack);
    assert!(packet.route.is_flood());
}

#[test]
fn copies_of_ack() {
    let mut boot = boot();
    boot.settings.multi_acks = 1;
    let mut node = Node::new(boot);
    let mut contact = ContactEntry::new(
        crate::send::tests::CONTACT,
        amigo_proto::NodeType::CHAT,
        EpochSecs(0),
    );
    contact.path = Some(path(&[4]).into());
    let id = add(&mut node, contact);
    receive(&mut node, id, &text(5, 0, b"a"));
    let sent = payloads(&mut node);
    let kinds: Vec<_> = sent.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(kinds, [PayloadType::Multipart, PayloadType::Ack]);
    let copy = Multipart::parse(&sent[0].1).unwrap();
    assert_eq!((copy.remaining, copy.inner), (1, &sent[1].1[..]));
}

#[test]
fn commands_have_no_ack() {
    let (mut node, id) = node_with_path();
    let data = build::cli_command(5, 0, b"ver").unwrap();
    assert_eq!(receive(&mut node, id, &data), Repeat::First);
    assert_eq!(receive(&mut node, id, &data), Repeat::Again);
    assert!(rows(&mut node).is_empty());
}
