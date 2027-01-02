extern crate std;

use std::vec::Vec;

use amigo_proto::{PathHashSize, PathRef};

use super::*;
use crate::core::tests::{Node, add_contact, keys, relaying, take_calls};
use crate::event::{Action, Event};
use crate::pipeline::tests::{
    TEXT, anonymous, direct_frame, endpoint, flood_frame, hear, sealed, signed_advert,
};
use crate::reply::{Sending, Way};
use crate::types::{SendToken, TxExpects};

const SENDING: Sending<'static> = Sending {
    owner: TxOwner::Reply,
    way: Way::Direct(PathRef::empty(PathHashSize::One)),
    delay: Duration::ZERO,
    expects: TxExpects::Nothing,
    sign: false,
};

/// One piece of work, with the functions that it has called.
fn work(node: &mut Node) -> Option<(Vec<&'static str>, Vec<Action>)> {
    take_calls();
    let before = node.core.key_operations();
    let worked = node.core.work(node.now, &mut node.out);
    assert!(node.core.key_operations() - before <= 1);
    let actions = node.out.iter().collect();
    node.out.clear();
    worked.then(|| (take_calls(), actions))
}

/// Keys that are there, and whose first byte is allowed.
fn many_keys() -> impl Iterator<Item = IdentityKeys> {
    (30..=u8::MAX).filter_map(|n| {
        let mut private = [0x40; 64];
        private[2] = n;
        IdentityKeys::from_private(&private).ok()
    })
}

// ---- Limits ----

/// The work that strangers can cause in an hour is less than a tenth of it.
#[test]
fn work_for_strangers_is_limited() {
    for (kind, (burst, every)) in [
        (PayloadType::Advert, ADVERTS),
        (PayloadType::AnonReq, ANONYMOUS),
    ] {
        let mut node = Node::without_adverts(relaying());
        let to = endpoint(&node);
        let mut packets = many_keys().map(|keys| {
            let payload = match kind {
                PayloadType::Advert => signed_advert(&keys, 5),
                _ => anonymous(&keys, &to, &[1; 9]),
            };
            direct_frame(kind, &[], &payload)
        });
        let mut next = |node: &mut Node| hear(node, &packets.next().unwrap());
        for _ in 0..burst + 3 {
            next(&mut node);
        }
        assert_eq!(node.core.key_operations(), burst, "{kind:?}");
        assert_eq!(node.dropped(DropReason::OverLimit), 3);
        node.pass(every);
        for _ in 0..3 {
            next(&mut node);
        }
        assert_eq!(node.core.key_operations(), burst + 1, "{kind:?}");
        // After a long silence, no more than at the start.
        node.pass(Duration::from_secs(3600));
        for _ in 0..burst + 3 {
            next(&mut node);
        }
        assert_eq!(node.core.key_operations(), 2 * burst + 1, "{kind:?}");
    }
}

// ---- The order ----

#[test]
fn jobs_are_done_by_their_urgency() {
    let mut node = Node::new(relaying());
    let (contact, theirs) = add_contact(&mut node, 3);
    let to = endpoint(&node);
    // The least urgent first.
    node.hear(&flood_frame(
        PayloadType::Advert,
        &[],
        &signed_advert(&keys(8), 5),
    ));
    node.hear(&flood_frame(
        PayloadType::AnonReq,
        &[],
        &anonymous(&keys(9), &to, TEXT),
    ));
    let text = flood_frame(PayloadType::TxtMsg, &[], &sealed(&theirs, &to, TEXT));
    node.with(|ctx| {
        request(ctx, Job::NewKey(IdentitySlot::Relay)).unwrap();
        let rx = Rx {
            from: RxOrigin::Air(Link::LORA),
            to: Some(IdentitySlot::Endpoint),
            hash: PacketHash([1; 8]),
            flood: true,
            path: PathRef::empty(PathHashSize::One),
            region: None,
            share: false,
            snr: Db(0),
            rssi: Dbm(0),
            frame: &text,
        };
        verify(ctx, &rx, Check::Answer(contact)).unwrap();
    });
    let order = [
        "signer::to_verify",
        "roles::on_key",
        "server::on_anonymous",
        "advert::on_advert",
    ];
    for expected in order {
        let (calls, _) = work(&mut node).unwrap();
        for name in order {
            assert_eq!(calls.contains(&name), name == expected, "{name}: {calls:?}");
        }
    }
    assert!(work(&mut node).is_none());
}

// ---- Secrets ----

#[test]
fn one_secret_is_calculated_once_for_all_that_wait() {
    let mut node = Node::new(relaying());
    let (contact, theirs) = add_contact(&mut node, 3);
    let peer = PeerId::Contact(contact);
    let text = sealed(&theirs, &endpoint(&node), TEXT);
    let (slots, _) = node.with(|ctx| {
        ctx.contacts.get_mut(contact).unwrap().secret = None;
        [1, 2].map(|n| reply::datagram(ctx, peer, PayloadType::TxtMsg, &[n; 9], &SENDING).unwrap())
    });
    node.hear(&flood_frame(PayloadType::TxtMsg, &[], &text));
    for slot in slots {
        assert!(matches!(
            node.row(slot).unwrap().state,
            TxState::Preparing { .. }
        ));
    }
    let mut calls = Vec::new();
    while let Some((more, _)) = work(&mut node) {
        calls.extend(more);
    }
    assert!(calls.contains(&"app::on_text"));
    assert_eq!(node.core.key_operations(), 1);
    assert_eq!(node.core.status().queue, 2);
    for slot in slots {
        assert!(!matches!(
            node.row(slot).unwrap().state,
            TxState::Preparing { .. }
        ));
    }
}

/// Packets to a node whose key gives no secret end, and it is not tried again.
#[test]
fn bad_key_is_remembered() {
    let mut node = Node::new(relaying());
    let (contact, _) = add_contact(&mut node, 3);
    let peer = PeerId::Contact(contact);
    // The neutral point.
    let mut bad = PublicKey([0; 32]);
    bad.0[0] = 1;
    for round in 0..3 {
        let (queued, _) = node.with(|ctx| {
            let row = ctx.contacts.get_mut(contact).unwrap();
            (row.key, row.secret) = (bad, None);
            reply::datagram(ctx, peer, PayloadType::TxtMsg, TEXT, &SENDING).unwrap()
        });
        while work(&mut node).is_some() {}
        assert!(node.row(queued).is_none(), "{round}");
        assert_eq!(node.core.key_operations(), 1);
    }
    let mut payload = anonymous(&keys(9), &endpoint(&node), TEXT);
    payload[1..33].copy_from_slice(&bad.0);
    let result = hear(
        &mut node,
        &direct_frame(PayloadType::AnonReq, &[], &payload),
    );
    assert!(!result.called("server::on_anonymous"));
    assert_eq!(node.core.key_operations(), 1);
}

/// The contact is gone before its secret is calculated.
#[test]
fn secret_of_a_contact_that_is_gone_ends_its_packets() {
    let mut node = Node::new(relaying());
    let (contact, _) = add_contact(&mut node, 3);
    let (slot, _) = node.with(|ctx| {
        ctx.contacts.get_mut(contact).unwrap().secret = None;
        let peer = PeerId::Contact(contact);
        let slot = reply::datagram(ctx, peer, PayloadType::TxtMsg, TEXT, &SENDING).unwrap();
        ctx.contacts.remove(contact);
        slot
    });
    while work(&mut node).is_some() {}
    assert!(node.row(slot).is_none());
    assert_eq!(node.core.key_operations(), 0);
}

// ---- Our own signatures and keys ----

/// Nobody knows what to sign for this packet, so it ends.
#[test]
fn packet_without_anything_to_sign_ends() {
    let mut node = Node::new(relaying());
    let token = SendToken(4);
    let (slot, _) = node.with(|ctx| {
        let sending = Sending {
            owner: TxOwner::Send(token),
            sign: true,
            ..SENDING
        };
        reply::plain(ctx, PayloadType::RawCustom, TEXT, &sending).unwrap()
    });
    let (calls, actions) = work(&mut node).unwrap();
    assert!(calls.contains(&"signer::to_sign"));
    let outcome = Outcome::Failed(FailReason::NoKey);
    assert_eq!(actions, [Action::Outcome { token, outcome }]);
    assert!(node.row(slot).is_none());
    assert_eq!(node.core.key_operations(), 0);
}

/// Each try for a new key is a job of its own. After 64 in vain, one request is refused.
#[test]
fn new_key_is_given_up_after_64_tries() {
    let mut node = Node::new(relaying());
    let job = || Job::NewKey(IdentitySlot::Relay);
    let ask = |node: &mut Node| node.with(|ctx| request(ctx, job())).0;
    ask(&mut node).unwrap();
    let (calls, _) = work(&mut node).unwrap();
    assert!(calls.contains(&"roles::on_key"));
    assert_eq!(node.core.key_operations(), 1);
    node.with(|ctx| ctx.jobs.useless = TRIES - 1);
    assert_eq!(ask(&mut node), Ok(()));
    node.with(|ctx| ctx.jobs.own.take());
    node.with(|ctx| ctx.jobs.useless = TRIES);
    assert_eq!(ask(&mut node), Err(Full));
    assert_eq!(ask(&mut node), Ok(()));
}

#[test]
fn imported_key_goes_to_its_module() {
    let mut node = Node::new(relaying());
    let job = Job::ImportKey(IdentitySlot::Relay, TypedKey([0x40; 64]));
    node.with(|ctx| request(ctx, job)).0.unwrap();
    assert!(work(&mut node).unwrap().0.contains(&"roles::on_key"));
    assert_eq!(node.core.key_operations(), 1);
}

#[test]
fn full_queue_of_jobs_refuses() {
    let mut node = Node::new(relaying());
    node.with(|ctx| {
        let sign = |n| Job::Sign(Slot::new(n, 0));
        for n in 0..4 {
            request(ctx, sign(n)).unwrap();
        }
        // The same again needs no room.
        assert_eq!(request(ctx, sign(2)), Ok(()));
        assert_eq!(request(ctx, sign(4)), Err(Full));
    });
    node.handle(Event::Tick);
}
