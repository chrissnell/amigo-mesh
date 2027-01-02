extern crate std;

use amigo_proto::Ack;

use super::*;
use crate::core::tests::{Node, add_contact, boot, keys, relaying, take_calls};
use crate::crypto::{Opened, open};
use crate::event::{Action, Event, RegionEdit};
use crate::region;
use crate::types::{ContactId, IdentityKeys, RegionId, SendToken};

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

// ---- The way of a reply ----

/// A request from `peer` to our relay identity or endpoint, as the modules get it.
fn asked<'a>(to: IdentitySlot, flood: bool, path: PathRef<'a>) -> Rx<'a> {
    Rx {
        from: RxOrigin::Air(Link::LORA),
        to: Some(to),
        hash: amigo_proto::PacketHash([0; 8]),
        flood,
        path,
        region: flood.then_some(RegionId::WILDCARD),
        share: false,
        snr: amigo_radio::Db(0),
        rssi: amigo_radio::Dbm(0),
        frame: &[],
    }
}

fn contact_peer(id: ContactId, theirs: &IdentityKeys) -> Peer {
    Peer {
        key: *theirs.public(),
        contact: Some(id),
        client: None,
        own: None,
    }
}

const PATH: &[u8] = &[1, 2, 3];
const STORED: &[u8] = &[8, 9];
const DATA: &[u8] = b"answer 1";

fn path(bytes: &[u8]) -> PathRef<'_> {
    PathRef::parse(u8::try_from(bytes.len()).unwrap(), bytes).unwrap()
}

/// Opens what we sent with the keys of the other node.
fn opened(
    node: &Node,
    slot: TxSlot,
    theirs: &IdentityKeys,
) -> (Route, PayloadType, std::vec::Vec<u8>, std::vec::Vec<u8>) {
    let packet = Packet::parse(node.core.frame(slot)).unwrap();
    let ours = *node.core.public_key(IdentitySlot::Endpoint).unwrap();
    let secret = theirs.exchange(&ours).unwrap();
    let view = Addressed::parse(packet.payload).unwrap();
    assert_eq!(view.to, theirs.public().node_hash());
    let mut plain = PlainBuf::new();
    let Opened::Plain(data) = open(&secret, &view.sealed, &mut plain) else {
        panic!("it does not open");
    };
    (
        packet.route,
        packet.payload_type,
        packet.path.as_bytes().to_vec(),
        data.to_vec(),
    )
}

/// Flooded requests get a path back, and the others take the best path that is known. A text is
/// never put in a path.
#[test]
fn reply_takes_the_way_of_stock() {
    for (flood, stored, kind, goes_as, by) in [
        (true, false, PayloadType::Response, PayloadType::Path, None),
        (true, true, PayloadType::Response, PayloadType::Path, None),
        (
            false,
            true,
            PayloadType::Response,
            PayloadType::Response,
            Some(STORED),
        ),
        (
            false,
            false,
            PayloadType::Response,
            PayloadType::Response,
            None,
        ),
        (
            true,
            true,
            PayloadType::TxtMsg,
            PayloadType::TxtMsg,
            Some(STORED),
        ),
        (true, false, PayloadType::TxtMsg, PayloadType::TxtMsg, None),
        (false, false, PayloadType::TxtMsg, PayloadType::TxtMsg, None),
    ] {
        let case = (flood, stored, kind);
        let mut node = Node::new(relaying());
        let (id, theirs) = add_contact(&mut node, 3);
        if stored {
            node.with(|ctx| ctx.contacts.get_mut(id).unwrap().path = Some(path(STORED).into()));
        }
        let (slot, _) = node.with(|ctx| {
            let rx = asked(
                IdentitySlot::Endpoint,
                flood,
                if flood { path(PATH) } else { path(&[]) },
            );
            let context = context(ctx, &rx, &contact_peer(id, &theirs)).unwrap();
            send(ctx, &context, kind, DATA, Duration::ZERO, false).unwrap()
        });
        let (route, found, taken, data) = opened(&node, slot, &theirs);
        assert_eq!(found, goes_as, "{case:?}");
        assert_eq!(route.is_flood(), by.is_none(), "{case:?}");
        assert_eq!(taken, by.unwrap_or_default(), "{case:?}");
        if goes_as == PayloadType::Path {
            let returned = amigo_proto::PathReturn::parse(&data).unwrap();
            assert_eq!(returned.path.as_bytes(), PATH);
            assert!(returned.response().unwrap().starts_with(DATA));
        } else {
            assert!(data.starts_with(DATA), "{case:?}");
        }
    }
}

/// An acknowledgement goes back in the path of a flood, and in clear along a known path.
#[test]
fn reply_with_an_acknowledgement() {
    let mut node = Node::new(relaying());
    let (id, theirs) = add_contact(&mut node, 3);
    let peer = contact_peer(id, &theirs);
    let ack = [1, 2, 3, 4, 5, 6];
    let mut reply = |flood, path| {
        node.with(|ctx| {
            let context = context(ctx, &asked(IdentitySlot::Endpoint, flood, path), &peer).unwrap();
            assert_eq!(
                send(
                    ctx,
                    &context,
                    PayloadType::Ack,
                    &[0; 7],
                    Duration::ZERO,
                    false
                ),
                Err(FailReason::TooLarge)
            );
            send(ctx, &context, PayloadType::Ack, &ack, Duration::ZERO, false).unwrap()
        })
        .0
    };
    let (flooded, direct) = (reply(true, path(PATH)), reply(false, path(&[])));
    let (.., data) = opened(&node, flooded, &theirs);
    let returned = amigo_proto::PathReturn::parse(&data).unwrap();
    assert_eq!(returned.ack(), Some(AckCode([1, 2, 3, 4])));
    let packet = Packet::parse(node.core.frame(direct)).unwrap();
    assert_eq!(packet.payload_type, PayloadType::Ack);
    assert_eq!(Ack::parse(packet.payload).unwrap().extra, [5, 6]);
}

/// Nobody keeps the secret of a stranger, so the reply is encrypted at once. He can say which
/// path it is to take.
#[test]
fn reply_to_a_stranger() {
    let mut node = Node::new(relaying());
    let theirs = keys(9);
    let ours = *node.core.public_key(IdentitySlot::Endpoint).unwrap();
    let secret = theirs.exchange(&ours).unwrap();
    for along in [None, Some(path(STORED))] {
        let (slot, _) = node.with(|ctx| {
            let rx = asked(IdentitySlot::Endpoint, false, path(&[]));
            let context = context_for_stranger(ctx, &rx, theirs.public(), &secret, along).unwrap();
            let signed = send(
                ctx,
                &context,
                PayloadType::Response,
                DATA,
                Duration::ZERO,
                true,
            );
            assert_eq!(signed, Err(FailReason::NotAllowed));
            send(
                ctx,
                &context,
                PayloadType::Response,
                DATA,
                Duration::ZERO,
                false,
            )
            .unwrap()
        });
        let (route, kind, taken, data) = opened(&node, slot, &theirs);
        assert_eq!(kind, PayloadType::Response);
        assert_eq!(route.is_flood(), along.is_none());
        assert_eq!(taken, along.map_or(&[][..], PathRef::as_bytes));
        assert!(data.starts_with(DATA));
    }
    assert_eq!(node.core.key_operations(), 0);
}

/// A repeater answers in the region and with the hash size of the request, a chat node with its
/// own.
#[test]
fn reply_context_depends_on_who_was_asked() {
    let mut state = relaying();
    state.settings.path_hash_mode = 2;
    let mut node = Node::new(state);
    let (id, theirs) = add_contact(&mut node, 3);
    let peer = contact_peer(id, &theirs);
    let two = PathRef::empty(PathHashSize::Two);
    node.with(|ctx| {
        let of = |to| context(ctx, &asked(to, true, two), &peer).unwrap();
        let chat = of(IdentitySlot::Endpoint);
        assert_eq!(chat.hash_size(), PathHashSize::Three);
        assert_eq!(chat.region(), RegionChoice::Default);
        let relay = of(IdentitySlot::Relay);
        assert_eq!(relay.hash_size(), PathHashSize::Two);
        assert_eq!(relay.region(), reply_region(Some(RegionId::WILDCARD)));
        let nobody = Rx {
            to: None,
            ..asked(IdentitySlot::Relay, true, two)
        };
        assert_eq!(context(ctx, &nobody, &peer), None);
    });
}

#[test]
fn reply_goes_out_where_the_request_came_in() {
    let mut node = Node::new(relaying());
    let (id, theirs) = add_contact(&mut node, 3);
    let peer = contact_peer(id, &theirs);
    for from in [RxOrigin::Air(Link(1)), RxOrigin::Internal] {
        let (slot, _) = node.with(|ctx| {
            let rx = Rx {
                from,
                ..asked(IdentitySlot::Endpoint, true, path(PATH))
            };
            let context = context(ctx, &rx, &peer).unwrap();
            send(
                ctx,
                &context,
                PayloadType::Response,
                DATA,
                Duration::ZERO,
                false,
            )
            .unwrap()
        });
        let row = node.row(slot).unwrap();
        let packet = Packet::parse(row.bytes.as_slice()).unwrap();
        if from == RxOrigin::Internal {
            // Nothing to tell a path to, and nobody to flood to.
            assert_eq!(
                (packet.route, packet.payload_type),
                (Route::Direct, PayloadType::Response)
            );
        } else {
            assert_eq!(row.link, Link(1));
            assert_eq!(packet.payload_type, PayloadType::Path);
        }
    }
}

// ---- Other packets ----

#[test]
fn anonymous_request_has_our_whole_key() {
    let mut node = Node::new(relaying());
    let (id, theirs) = add_contact(&mut node, 3);
    let peer = PeerId::Contact(id);
    let (slot, _) = node.with(|ctx| {
        let sign = Sending {
            sign: true,
            ..SENDING
        };
        assert_eq!(
            anonymous(ctx, peer, DATA, &sign),
            Err(FailReason::NotAllowed)
        );
        assert_eq!(
            anonymous(ctx, peer, &[0; MAX_ANON + 1], &SENDING),
            Err(FailReason::TooLarge)
        );
        anonymous(ctx, peer, DATA, &SENDING).unwrap()
    });
    let packet = Packet::parse(node.core.frame(slot)).unwrap();
    let view = Anon::parse(packet.payload).unwrap();
    let ours = *node.core.public_key(IdentitySlot::Endpoint).unwrap();
    assert_eq!((view.to, view.from), (theirs.public().node_hash(), ours));
    let secret = theirs.exchange(&ours).unwrap();
    let mut plain = PlainBuf::new();
    assert!(
        matches!(open(&secret, &view.sealed, &mut plain), Opened::Plain(data) if data.starts_with(DATA))
    );
}

#[test]
fn nothing_is_queued_that_cannot_be_sent() {
    let mut node = Node::new(relaying());
    let (id, _) = add_contact(&mut node, 3);
    let peer = PeerId::Contact(id);
    let text = PayloadType::TxtMsg;
    node.with(|ctx| {
        let long = [0; MAX_DATAGRAM + 1];
        assert_eq!(
            datagram(ctx, peer, text, &long, &SENDING),
            Err(FailReason::TooLarge)
        );
        let channel = group(ctx, ChannelId(0), PayloadType::GrpTxt, DATA, &SENDING);
        assert_eq!(channel, Err(FailReason::UnknownChannel));
        ctx.contacts.remove(id);
        assert_eq!(
            datagram(ctx, peer, text, DATA, &SENDING),
            Err(FailReason::UnknownContact)
        );
    });
    assert_eq!(node.core.status().queue, 0);
    // Without a key of our own.
    let mut node = Node::new(boot());
    node.with(|ctx| {
        let own = PeerId::Own(IdentitySlot::Relay);
        assert_eq!(
            datagram(ctx, own, text, DATA, &SENDING),
            Err(FailReason::UnknownContact)
        );
    });
}
