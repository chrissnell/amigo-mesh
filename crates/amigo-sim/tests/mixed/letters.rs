//! Texts between two people, each with MeshCore's companion or ours.

use amigo_core::Event as CoreEvent;
use amigo_core::event::{Body, Destination, SendOptions, SendRequest};
use amigo_core::types::{ContactEntry, EpochSecs, IdentityKeys, IdentitySlot, SendToken};
use amigo_proto::{NodeType, PayloadType, PublicKey};
use amigo_sim::app::{Event, key_of};
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::{App, NodeId, Stock, World, secs};

use crate::mesh::{Mix, POWER, Relay, Who, count, mixes, run_all, swaps};

/// How long a phone waits for an acknowledgement.
const WAIT: u64 = 15;

struct Person {
    node: NodeId,
    key: PublicKey,
    /// Only MeshCore's has one.
    app: Option<App>,
}

/// The people in these two places know each other's keys, but no paths.
fn people(w: &mut World, mix: &Mix, places: [usize; 2]) -> [Person; 2] {
    let keys = [1, 2].map(|n| {
        let mut private = [0x40; 64];
        private[2] = n;
        IdentityKeys::from_private(&private).unwrap()
    });
    let names = ["Alice", "Bob"];
    // MeshCore's first, because ours has to know their keys when it starts.
    let stock = [0, 1].map(|i| match mix.places[places[i]] {
        Who::Stock(version) => {
            let node = w.add(names[i], (0, 0), Stock::companion(version));
            Some((node, key_of(w, node)))
        }
        Who::Ours => None,
    });
    let public = [0, 1].map(|i| stock[i].map_or(*keys[i].public(), |(_, key)| key));
    let mut keys = keys.into_iter();
    [0, 1].map(|i| {
        let own = keys.next().unwrap();
        if let Some((node, key)) = stock[i] {
            let app = Some(App::open(w, node));
            return Person { node, key, app };
        }
        let other = ContactEntry::new(public[1 - i], NodeType::CHAT, EpochSecs(0));
        let ours = CoreNode::companion()
            .settings(|s| s.tx_power = POWER)
            .key(IdentitySlot::Endpoint, own)
            .contact(other);
        Person {
            node: w.add(names[i], (0, 0), ours),
            key: public[i],
            app: None,
        }
    })
}

/// The apps of MeshCore's people get the other one's key. Called when all have started.
fn introduce(w: &mut World, people: &[Person; 2]) {
    for (person, other) in people.iter().zip(people.iter().rev()) {
        let Some(app) = person.app else { continue };
        // `examples/companion_radio/MyMesh.cpp:194-218`, without path, name and position.
        let kind = [NodeType::CHAT.bits(), 0, 0xFF];
        app.send(
            w,
            &[&[9], &other.key.0[..], &kind, &[0; 64 + 32 + 4]].concat(),
        );
    }
}

/// How often the person was shown this text since the last call.
fn shown(w: &mut World, person: &Person, text: &str) -> usize {
    let bytes = text.as_bytes();
    match person.app {
        Some(app) => {
            let events = app.events(w).into_iter();
            let is_it = |event: &Event| matches!(event, Event::Text { text, .. } if text == bytes);
            events.filter(|(_, event)| is_it(event)).count()
        }
        None => {
            let said = CoreNode::said(w, person.node).into_iter();
            let is_it = |said: &Said| matches!(said, Said::Delivered { text, .. } if text == bytes);
            said.filter(|(_, said)| is_it(said)).count()
        }
    }
}

/// One attempt, as the phone asks MeshCore's companion for it. Returns whether an acknowledgement came.
fn attempt(w: &mut World, app: App, to: &PublicKey, time: u32, number: u8, text: &str) -> bool {
    app.events(w);
    let head = [&[2, 0, number], &time.to_le_bytes()[..], &to.0[..6]].concat();
    app.send(w, &[&head, text.as_bytes()].concat());
    w.run_for(secs(WAIT));
    let events = app.events(w);
    let sent = events.iter().find_map(|(_, event)| match event {
        Event::Sent { ack, .. } => Some(*ack),
        _ => None,
    });
    let ack = sent.expect("the companion refused it");
    events
        .iter()
        .any(|(_, event)| *event == Event::Confirmed(ack))
}

/// Sends a text until it is acknowledged: three times along the path, and then as a flood. A phone with
/// MeshCore's companion has to forget the path itself. It must be read, and with ours only once.
fn letter(w: &mut World, from: &Person, to: &Person, text: &str) {
    shown(w, to, text);
    let arrived = match from.app {
        Some(app) => {
            let time = w.unix_time();
            (0..4).any(|number| {
                if number == 3 {
                    app.reset_path(w, &to.key);
                }
                attempt(w, app, &to.key, time, number, text)
            })
        }
        None => {
            CoreNode::said(w, from.node);
            let request = SendRequest {
                token: SendToken(1),
                from: IdentitySlot::Endpoint,
                to: Destination::Contact(to.key),
                body: Body::Text(text.as_bytes()),
                options: SendOptions::default(),
            };
            CoreNode::give(w, from.node, CoreEvent::Send(request));
            w.run_for(secs(4 * WAIT));
            let said = CoreNode::said(w, from.node).into_iter();
            let mut ends = said.filter_map(|(_, said)| match said {
                Said::Ended { outcome, .. } => Some(outcome),
                _ => None,
            });
            ends.next().expect("no outcome") == "Delivered"
        }
    };
    assert!(arrived, "{text:?} was not acknowledged");
    let times = shown(w, to, text);
    assert!(times == 1 || times > 1 && to.app.is_some(), "{times} times");
}

/// Alice and Bob with two relays between them, of which they have only one at first. The path through it
/// breaks, and a flood finds the other one.
fn other_way(w: &mut World, mix: &Mix) {
    let relays: [Relay; 2] = mix.repeaters(w);
    let people = people(w, mix, [2, 3]);
    let [alice, bob] = &people;
    let sides = |relay: Relay| [(alice.node, relay.node), (relay.node, bob.node)];
    w.only_links(&[sides(relays[0]), sides(relays[1])].concat());
    w.run_for(secs(25));
    introduce(w, &people);
    for relay in relays {
        relay.quiet(w);
    }
    w.run_for(secs(20));
    for (a, b) in sides(relays[1]) {
        w.cut(a, b);
    }
    letter(w, alice, bob, "one");
    letter(w, bob, alice, "two");
    for ((a, b), (c, d)) in sides(relays[0]).into_iter().zip(sides(relays[1])) {
        w.cut(a, b).restore(c, d);
    }
    w.run_for(secs(10));
    w.take_sent();
    letter(w, alice, bob, "three");
    // Three attempts go to the relay that is gone, and the flood goes once through the other one.
    let sent = count(w, PayloadType::TxtMsg, &relays);
    assert_eq!(sent, [0, 1]);

    w.run_for(secs(10));
    w.take_sent();
    letter(w, alice, bob, "four");
    letter(w, bob, alice, "five");
    let floods = w.sent().iter().filter(|sent| {
        let packet = amigo_proto::Packet::parse(&sent.frame).unwrap();
        packet.payload_type == PayloadType::TxtMsg && packet.route.is_flood()
    });
    assert_eq!(floods.count(), 0, "both know the new path");
    assert_eq!(count(w, PayloadType::TxtMsg, &relays), [0, 2]);
    w.finish();
}

#[test]
fn flood_finds_another_way() {
    run_all(mixes(&swaps(4)), other_way, |_, _| {});
}

/// Alice - R0 - Bob, both ways. MeshCore's companion can number its attempts beyond the four that fit in
/// the flags, in a byte after the text, and each of them is acknowledged.
fn attempts(w: &mut World, mix: &Mix) {
    let relays: [Relay; 1] = mix.repeaters(w);
    let people = people(w, mix, [1, 2]);
    w.only_links(&[
        (people[0].node, relays[0].node),
        (relays[0].node, people[1].node),
    ]);
    w.run_for(secs(25));
    introduce(w, &people);
    relays[0].quiet(w);
    w.run_for(secs(20));
    let [alice, bob] = &people;
    for (from, to) in [(alice, bob), (bob, alice)] {
        for text in ["one", "two"] {
            letter(w, from, to, text);
            w.run_for(secs(10));
        }
        let Some(app) = from.app else { continue };
        let time = w.unix_time();
        shown(w, to, "again");
        for number in 0..7 {
            let acknowledged = attempt(w, app, &to.key, time, number, "again");
            assert!(acknowledged, "attempt {number}");
        }
        let times = shown(w, to, "again");
        assert_eq!(times, if to.app.is_some() { 7 } else { 1 });
    }
    w.finish();
}

#[test]
fn every_attempt_is_acknowledged() {
    run_all(mixes(&swaps(3)), attempts, |_, _| {});
}
