extern crate std;

use std::vec::Vec;

use amigo_proto::Route;
use amigo_radio::Db;

use super::*;
use crate::advert::tests::{delivered, received, relay_and_chat};
use crate::core::tests::Node;
use crate::core::{HOOK_ACTIONS, hook};
use crate::event::{Action, Destination, SendOptions};
use crate::trace;
use crate::types::{SendToken, TxToken};

const SIZES: [TraceHashSize; 4] = [
    TraceHashSize::One,
    TraceHashSize::Two,
    TraceHashSize::Four,
    TraceHashSize::Eight,
];

fn ask(node: &mut Node, token: u32, route: &[u8], hash_size: TraceHashSize) -> Vec<Action> {
    let request = SendRequest {
        token: SendToken(token),
        from: IdentitySlot::Endpoint,
        to: Destination::Neighbours,
        body: Body::Trace { route, hash_size },
        options: SendOptions::default(),
    };
    node.with(|ctx| hook!(ctx, HOOK_ACTIONS, trace::on_send(&request)))
        .1
}

/// The payload of the trace with this token.
fn payload(node: &mut Node, token: u32) -> Vec<u8> {
    let find = |ctx: &mut Ctx<'_, '_>| {
        let mut rows = ctx.tx.rows.iter();
        let owner = TxOwner::Send(SendToken(token));
        let (_, row) = rows.find(|(_, row)| row.owner == owner).unwrap();
        let packet = Packet::parse(row.bytes.as_slice()).unwrap();
        assert_eq!(packet.payload_type, PayloadType::Trace);
        assert_eq!(
            (packet.route, packet.path.path_len().to_byte()),
            (Route::Direct, 0)
        );
        packet.payload.to_vec()
    };
    node.with(find).0
}

/// All packets are on air.
fn transmit(node: &mut Node) {
    node.with(|ctx| {
        let slots: Vec<_> = ctx.tx.rows.iter().map(|(slot, _)| slot).collect();
        for slot in slots {
            ctx.tx.rows.get_mut(slot).unwrap().state = TxState::Transmitting {
                token: TxToken(1),
                give_up: ctx.now,
            };
        }
    });
}

/// The radio has sent them, so the rows of those that have ended are free.
fn finish_sent(node: &mut Node) {
    node.with(|ctx| {
        let ended = ctx
            .tx
            .rows
            .iter()
            .filter_map(|(slot, row)| (row.owner == TxOwner::Reply).then_some(slot));
        let ended: Vec<_> = ended.collect();
        for slot in ended {
            ctx.tx.rows.take(slot);
        }
    });
}

/// A trace at the end of its route, with these signal strengths.
fn come_back(node: &mut Node, payload: &[u8], snrs: &[u8]) -> (Vec<Action>, Vec<InboxRow>) {
    let frame = [&[0x26, snrs.len() as u8], snrs, payload].concat();
    let (packet, rx) = received(&frame);
    let Ok(trace) = Trace::parse(packet.payload) else {
        return (Vec::new(), Vec::new());
    };
    let (rows, actions) = node.with(|ctx| {
        hook!(ctx, HOOK_ACTIONS, trace::on_end(&rx, &trace));
        let rows = ctx.out.iter().filter_map(|action| match action {
            Action::Outcome {
                outcome: Outcome::Replied(slot),
                ..
            } => ctx.inbox.get(slot).cloned(),
            _ => None,
        });
        rows.chain(delivered(ctx)).collect()
    });
    (actions, rows)
}

fn is_reply(actions: &[Action], expected: u32) -> bool {
    matches!(actions, [Action::Outcome { token, outcome: Outcome::Replied(_) }]
        if *token == SendToken(expected))
}

fn failed(token: u32, why: FailReason) -> Action {
    Action::Outcome {
        token: SendToken(token),
        outcome: Outcome::Failed(why),
    }
}

/// There and back with every size, and with the most entries that fit in an inbox row.
#[test]
fn trace_sizes_1_2_4_8() {
    for (size, most) in SIZES.into_iter().zip([63, 63, 43, 21]) {
        for hops in [1, 3, most] {
            let mut node = relay_and_chat(|_| {});
            let route: Vec<u8> = (0..hops * size.len()).map(|at| at as u8).collect();
            assert_eq!(ask(&mut node, 9, &route, size), []);
            let payload = payload(&mut node, 9);
            assert_eq!(payload[8], size.flags());
            assert_eq!(payload[9..], route);
            transmit(&mut node);
            let snrs: Vec<u8> = (0..hops).map(|hop| 0xF0 + (hop % 16) as u8).collect();
            let (actions, rows) = come_back(&mut node, &payload, &snrs);
            assert!(is_reply(&actions, 9), "{actions:?}");
            let [row] = &rows[..] else {
                panic!("{rows:?}");
            };
            assert_eq!(row.kind, InboxKind::Trace { hash_size: size });
            assert_eq!(row.data.as_slice(), [&route[..], &snrs, &[22]].concat());
            assert_eq!(row.tag.to_le_bytes(), payload[..4]);
            assert_eq!(row.snr, Db(22));
            // Only once.
            assert_eq!(come_back(&mut node, &payload, &snrs).0, []);
        }
        let mut node = relay_and_chat(|_| {});
        let route = std::vec![1; (most + 1) * size.len()];
        let refused = [failed(1, FailReason::TooLarge)];
        assert_eq!(ask(&mut node, 1, &route, size), refused);
    }
}

#[test]
fn trace_63_hops() {
    let mut node = relay_and_chat(|_| {});
    let one = TraceHashSize::One;
    let refused = ask(&mut node, 1, &[5; 64], one);
    assert_eq!(refused, [failed(1, FailReason::TooLarge)]);
    assert_eq!(ask(&mut node, 2, &[5; 63], one), []);
    let expects = |ctx: &mut Ctx<'_, '_>| ctx.tx.rows.iter().map(|(_, row)| row.expects).collect();
    let expects: Vec<_> = node.with(expects).0;
    assert_eq!(expects, [TxExpects::Reply]);
    let refused = ask(&mut node, 3, &[], one);
    assert_eq!(refused, [failed(3, FailReason::NotAllowed)]);
    let refused = ask(&mut node, 4, &[1, 2, 3], TraceHashSize::Two);
    assert_eq!(refused, [failed(4, FailReason::NotAllowed)]);
}

#[test]
fn trace_foreign_tag_ignored() {
    let mut node = relay_and_chat(|_| {});
    ask(&mut node, 1, &[1, 2], TraceHashSize::One);
    let ours = payload(&mut node, 1);
    // Nobody can have it before it was sent.
    assert_eq!(come_back(&mut node, &ours, &[1, 1]).0, []);
    transmit(&mut node);
    // Another tag, another code, other flags and another route.
    for at in [0, 4, 8, 10] {
        let mut other = ours.clone();
        other[at] ^= 4;
        assert_eq!(come_back(&mut node, &other, &[1, 1]).0, [], "{at}");
    }
    assert!(is_reply(&come_back(&mut node, &ours, &[1, 1]).0, 1));
}

#[test]
fn trace_cut_hash_dropped() {
    let mut node = relay_and_chat(|_| {});
    ask(&mut node, 1, &[1, 2, 3, 4], TraceHashSize::Two);
    let ours = payload(&mut node, 1);
    transmit(&mut node);
    for len in [0, 8, 9, 10, 12] {
        assert_eq!(come_back(&mut node, &ours[..len], &[1, 1]).0, [], "{len}");
    }
    // More or fewer signal strengths than hops.
    for snrs in [&[1][..], &[1; 3]] {
        assert_eq!(come_back(&mut node, &ours, snrs).0, []);
    }
    assert!(is_reply(&come_back(&mut node, &ours, &[1, 1]).0, 1));
}

/// A trace that has ended makes room for the next one.
#[test]
fn four_traces_at_once() {
    let mut node = relay_and_chat(|_| {});
    let one = TraceHashSize::One;
    for token in 1..=4 {
        assert_eq!(ask(&mut node, token, &[1], one), []);
        // Of the 4 rows here, only 2 may wait for an answer.
        node.with(|ctx| {
            for index in 0..4 {
                if let Some(slot) = ctx.tx.rows.slot(index) {
                    ctx.tx.rows.get_mut(slot).unwrap().expects = TxExpects::Nothing;
                }
            }
        });
    }
    let refused = ask(&mut node, 5, &[1], one);
    assert_eq!(refused, [failed(5, FailReason::QueueFull)]);
    transmit(&mut node);
    let second = payload(&mut node, 2);
    let third = payload(&mut node, 3);
    assert!(is_reply(&come_back(&mut node, &third, &[1]).0, 3));
    assert!(is_reply(&come_back(&mut node, &second, &[1]).0, 2));
    finish_sent(&mut node);
    assert_eq!(ask(&mut node, 6, &[1], one), []);
    // `send` ends one because the time is over.
    let end = |ctx: &mut Ctx<'_, '_>| {
        let owner = TxOwner::Send(SendToken(1));
        let mut rows = ctx.tx.rows.iter();
        let (slot, _) = rows.find(|(_, row)| row.owner == owner).unwrap();
        drop(rows);
        ctx.tx.rows.take(slot);
    };
    let late = payload(&mut node, 1);
    node.with(end);
    assert_eq!(come_back(&mut node, &late, &[1]).0, []);
    assert_eq!(ask(&mut node, 7, &[1], one), []);
}

/// So there is always room to relay. A refused trace leaves nothing behind.
#[test]
fn traces_take_half_of_the_table() {
    let mut node = relay_and_chat(|_| {});
    let one = TraceHashSize::One;
    let has_room = |node: &mut Node| node.with(|ctx| send::has_room(ctx)).0;
    for token in [1, 2] {
        assert!(has_room(&mut node));
        assert_eq!(ask(&mut node, token, &[1], one), []);
    }
    assert!(!has_room(&mut node));
    for token in 3..=8 {
        let refused = ask(&mut node, token, &[1], one);
        assert_eq!(refused, [failed(token, FailReason::QueueFull)]);
    }
    let count = |ctx: &mut Ctx<'_, '_>| {
        let pending = ctx.m.trace.pending.iter().flatten().count();
        (pending, ctx.tx.rows.iter().count())
    };
    assert_eq!(node.with(count).0, (2, 2));
    node.with(|ctx| send::on_cancel(ctx, SendToken(1)));
    assert!(has_room(&mut node));
    assert_eq!(ask(&mut node, 3, &[1], one), []);
}

#[test]
fn full_inbox_leaves_the_trace_waiting() {
    let mut node = relay_and_chat(|_| {});
    ask(&mut node, 1, &[1], TraceHashSize::One);
    let ours = payload(&mut node, 1);
    transmit(&mut node);
    let frame = [&[0x26, 1, 5], &ours[..]].concat();
    let (packet, rx) = received(&frame);
    let trace = Trace::parse(packet.payload).unwrap();
    let (_, actions) = node.with(|ctx| {
        let kind = InboxKind::Raw;
        while let Some(row) = neighbour::unproven(&rx, IdentitySlot::Endpoint, kind, &[]) {
            if neighbour::keep(ctx, row).is_none() {
                break;
            }
        }
        on_end(ctx, &rx, &trace);
    });
    assert_eq!(actions, []);
    assert!(is_reply(&come_back(&mut node, &ours, &[5]).0, 1));
}

#[test]
fn state_is_small() {
    assert!(size_of::<State>() <= 64, "{}", size_of::<State>());
}
