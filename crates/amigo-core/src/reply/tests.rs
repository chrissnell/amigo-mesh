extern crate std;

use super::*;
use crate::core::tests::{Node, add_contact, relaying, take_calls};
use crate::crypto::{Opened, open};
use crate::event::{Action, Event, RegionEdit};
use crate::region;
use crate::types::{RegionId, SendToken};

const SENDING: Sending<'static> = Sending {
    owner: TxOwner::Reply,
    way: Way::ZeroHop,
    delay: Duration::ZERO,
    expects: TxExpects::Nothing,
    sign: false,
};

/// Another attempt comes as the plain contents with empty codes. Only the contents, the codes and the
/// state are changed.
#[test]
fn finish_completes_a_retry_and_keeps_the_row() {
    let mut node = Node::new(relaying());
    let (contact, theirs) = add_contact(&mut node, 3);
    let peer = PeerId::Contact(contact);
    let acks = [1, 2, 3, 4].map(|n| AckCode([n; 4]));
    let ((slot, region), _) = node.with(|ctx| {
        let edit = RegionEdit::Put {
            name: "home",
            parent: RegionId::WILDCARD,
        };
        crate::change::region(ctx, edit).unwrap();
        let region = RegionChoice::Named(ctx.cfg.regions().find("home").unwrap());
        let sending = Sending {
            owner: TxOwner::Send(SendToken(1)),
            way: Way::Direct(PathRef::empty(PathHashSize::One)),
            expects: TxExpects::Ack,
            ..SENDING
        };
        let slot = datagram(ctx, peer, PayloadType::TxtMsg, b"first", &sending).unwrap();
        let codes = Route::TransportFlood([TransportCode([0; 2]); 2]);
        let path = PathRef::empty(PathHashSize::Two);
        let retry = Packet::new(codes, PayloadType::TxtMsg, path, b"second").unwrap();
        let not_before = ctx.now + Duration::from_secs(5);
        let row = ctx.tx.rows.get_mut(slot).unwrap();
        row.bytes = sched::write(&retry).unwrap();
        row.state = TxState::Preparing { not_before };
        (row.priority, row.attempt, row.acks, row.region) = (7, 2, acks, region);
        (slot, region)
    });
    let before = node.with(|ctx| ctx.tx.rows.get(slot).unwrap().clone()).0;
    let (row, _) = node.with(|ctx| {
        finish(ctx, slot).unwrap();
        ctx.tx.rows.get(slot).unwrap().clone()
    });

    let TxState::Preparing { not_before } = before.state else {
        panic!("{before:?}");
    };
    let expected = TxRow {
        state: TxState::Waiting {
            not_before,
            blocked_since: None,
        },
        bytes: row.bytes.clone(),
        ..before
    };
    assert_eq!(row, expected);
    assert_eq!((row.priority, row.attempt), (7, 2));
    assert_eq!((row.acks, row.region), (acks, region));

    let packet = Packet::parse(row.bytes.as_slice()).unwrap();
    let code = region::code(&region::key("home"), packet.payload_type, packet.payload);
    let codes = [code, TransportCode([0; 2])];
    assert_eq!(packet.route, Route::TransportFlood(codes));
    assert_eq!(packet.path, PathRef::empty(PathHashSize::Two));
    let ours = *node.core.public_key(IdentitySlot::Endpoint).unwrap();
    let secret = theirs.exchange(&ours).unwrap();
    let view = Addressed::parse(packet.payload).unwrap();
    let mut plain = PlainBuf::new();
    assert!(matches!(
        open(&secret, &view.sealed, &mut plain),
        Opened::Plain(b"second\0\0\0\0\0\0\0\0\0\0")
    ));
}

/// An acknowledgement to our own other identity: it comes in as a path, and is never on air.
#[test]
fn path_return_to_our_own_identity_stays_inside() {
    let mut node = Node::new(relaying());
    for (to, peer) in [
        (IdentitySlot::Endpoint, IdentitySlot::Relay),
        (IdentitySlot::Relay, IdentitySlot::Endpoint),
    ] {
        let (slot, mut actions) = node.with(|ctx| {
            let path = PathRef::empty(PathHashSize::One);
            let ack = PathExtra::Ack(&[1, 2, 3, 4]);
            path_return(ctx, PeerId::Own(to), path, ack, &SENDING).unwrap()
        });
        take_calls();
        // The secret of the two, if it is not known yet, then the way in.
        for _ in 0..4 {
            while node.core.work(node.now, &mut node.out) {
                actions.extend(node.out.iter());
                node.out.clear();
            }
            actions.extend(node.handle(Event::Tick));
        }
        let calls = take_calls();
        assert!(calls.contains(&"path::on_path"), "from {peer:?}: {calls:?}");
        assert!(calls.contains(&"ack::on_ack"), "from {peer:?}: {calls:?}");
        let on_air = |action: &Action| matches!(action, Action::Transmit { .. });
        assert!(!actions.iter().any(on_air), "{actions:?}");
        assert!(node.row(slot).is_none());
        assert_eq!(node.core.status().queue, 0);
    }
}
