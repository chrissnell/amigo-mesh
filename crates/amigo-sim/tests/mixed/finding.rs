//! Traces, searches and adverts.

use amigo_core::Event as CoreEvent;
use amigo_core::event::{Body, Destination, RouteChoice, SendOptions, SendRequest};
use amigo_core::types::{ContactRow, IdentitySlot, SendToken, ShortStr};
use amigo_proto::{DiscoverRequest, DiscoverResponse, NodeType, Packet, PayloadType, PublicKey};
use amigo_sim::app::{Event, console_expect, key_of};
use amigo_sim::core_node::CoreNode;
use amigo_sim::{App, Instant, NodeId, Stock, World, secs};
use amigo_stock::{Functions, PacketSpec, Version};

use crate::mesh::{Mix, POWER, Relay, Script, Who, line, mixes, mixes_of_versions, run_all, swaps};
use crate::people::{ask, contacts};

/// Alice - R0 - R1 - R2, and a trace to the end and back, twice over the first two. Returns the signals.
fn trace(w: &mut World, mix: &Mix) -> Vec<u8> {
    let relays: [Relay; 3] = mix.repeaters(w);
    let alice = mix.companion(w, "Alice");
    let [r0, r1, r2] = relays.map(|relay| relay.node);
    line(w, &[alice, r0, r1, r2]);
    w.run_for(secs(1));
    let app = App::open(w, alice);
    w.run_for(secs(40));
    for relay in relays {
        relay.quiet(w);
    }
    let route = [0, 1, 2, 1, 0].map(|i: usize| relays[i].key(w).0[0]);
    let found = ask(
        w,
        app,
        |w| app.trace(w, 7, &route),
        |event| match event {
            Event::Trace(trace) => Some(trace),
            _ => None,
        },
    );
    let found = found.expect("no trace came back");
    assert_eq!(found[1..11], [5, 0, 7, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(found[11..16], route);
    w.finish();
    found[16..].to_vec()
}

#[test]
fn trace_to_the_end_and_back() {
    run_all(mixes_of_versions(&swaps(3)), trace, |stock, other| {
        assert_eq!(stock.len(), 6);
        assert_eq!(stock, other);
    });
}

/// Whether a repeater finds the other one: in its table, which was empty.
fn finds(w: &mut World, searcher: Relay, other: Relay) -> bool {
    let key: String = other.key(w).0[..4]
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
    searcher.tell(w, &format!("neighbor.remove {key}"));
    assert!(!searcher.tell(w, "neighbors").contains(&key));
    (0..3).any(|_| {
        searcher.tell(w, "discover.neighbors");
        w.run_for(secs(20));
        searcher.tell(w, "neighbors").contains(&key)
    })
}

/// Two repeaters and Alice, all in reach. Each searches, and then once more while the second is paused.
/// Returns whether R0 finds R1, R1 finds R0, and which of them Alice finds.
fn search(w: &mut World, mix: &Mix) -> Vec<(bool, bool, [bool; 2])> {
    let relays: [Relay; 2] = mix.repeaters(w);
    let alice = mix.companion(w, "Alice");
    w.run_for(secs(1));
    let app = App::open(w, alice);
    w.run_for(secs(40));
    for relay in relays {
        relay.quiet(w);
    }
    let keys = relays.map(|relay| relay.key(w));
    let mut all = Vec::new();
    for state in ["on", "off", "on"] {
        relays[1].expect(w, &format!("set repeat {state}"), "OK");
        // Each answers only four times in two minutes.
        w.run_for(secs(150));
        let first = finds(w, relays[0], relays[1]);
        let second = finds(w, relays[1], relays[0]);
        let mut found = [false; 2];
        w.run_for(secs(150));
        for tag in 1..=4 {
            let request = DiscoverRequest {
                short_key: false,
                types: 1 << NodeType::REPEATER.bits(),
                tag,
                since: Some(0),
            };
            app.events(w);
            app.control_data(w, request.to_payload().unwrap().as_slice());
            w.run_for(secs(20));
            for (_, event) in app.events(w) {
                let Event::Other(frame) = event else { continue };
                if frame[0] != 0x8E {
                    continue;
                }
                let answer = DiscoverResponse::parse(&frame[4..]).unwrap();
                assert_eq!((answer.node_type, answer.tag), (NodeType::REPEATER, tag));
                let who = keys.iter().position(|key| frame.ends_with(&key.0));
                found[who.expect("one of the two")] = true;
            }
        }
        all.push((first, second, found));
    }
    w.finish();
    all
}

#[test]
fn a_paused_repeater_is_not_found() {
    run_all(mixes(&swaps(2)), search, |stock, other| {
        let on = (true, true, [true, true]);
        assert_eq!(stock[..], [on, (false, true, [true, false]), on]);
        assert_eq!(stock, other);
    });
}

/// Flooded adverts of nodes that do not exist, one of each type, and a copy of each with a wrong signature.
fn invented() -> Vec<Vec<u8>> {
    let functions = Functions::open(Version::Current).unwrap();
    let mut frames = Vec::new();
    for kind in 1..=4 {
        for forged in [false, true] {
            let sender = functions
                .key_pair(&[kind * 2 + u8::from(forged); 32])
                .private;
            let name = if forged { 'F' } else { 'I' };
            let plain = format!("?{name}{kind}").into_bytes();
            let spec = PacketSpec {
                kind: PayloadType::Advert.bits(),
                route: 1,
                hash_size: 1,
                sender: Some(&sender),
                plain: &[&[0x80 | kind], &plain[1..]].concat(),
                time: 1_800_000_000,
                ..PacketSpec::default()
            };
            let mut frame = functions.packet(&spec).unwrap();
            if forged {
                // In the name.
                *frame.last_mut().unwrap() ^= 1;
            }
            frames.push(frame);
        }
    }
    frames
}

/// What everybody knows at the end.
#[derive(Debug, PartialEq)]
struct Known {
    alice: Vec<(u8, String)>,
    bob: Vec<(u8, String)>,
    /// By the relay, without the seconds.
    neighbours: Vec<String>,
}

/// R0 in the middle of Alice, Bob, a sensor, a room and the sender of the invented ones, who do not hear each
/// other. All send an advert.
fn adverts(w: &mut World, mix: &Mix) -> Known {
    let relay = mix.repeater(w, 0);
    let sensor = mix.sensor(w, 1, "Sensor");
    let alice = mix.companion(w, "Alice");
    let bob = match mix.places[2] {
        Who::Stock(version) => w.add("Bob", (0, 0), Stock::companion(version)),
        Who::Ours => {
            let ours = CoreNode::companion().settings(|s| {
                s.tx_power = POWER;
                s.identities[0].name = ShortStr::new("Bob").unwrap();
            });
            w.add("Bob", (0, 0), ours)
        }
    };
    let room = w.add_later(secs(10), "Room", (0, 0), Stock::room(mix.rest));
    let frames = invented();
    let script = w.add(
        "Script",
        (0, 0),
        Script::new(frames.clone(), secs(100), secs(10)),
    );
    let leaves = [alice, bob, sensor.node, room, script];
    w.only_links(&leaves.map(|leaf| (relay.node, leaf)));
    w.run_for(secs(3));
    let alice = App::open(w, alice);
    let bobs_app = (!mix.is_ours(2)).then(|| App::open(w, bob));
    w.run_for(secs(50));
    for (node, name) in [(relay, "Hill"), (sensor, "Shed")] {
        node.quiet(w);
        node.expect(w, &format!("set name {name}"), "OK");
    }
    console_expect(w, room, "set advert.interval 0", "OK");
    console_expect(w, room, "set name Hall", "OK");

    w.run_until(Instant::from_micros(0) + secs(100));
    w.take_sent();
    w.run_for(secs(10) * frames.len() as u32);
    let payload = |frame: &[u8]| Packet::parse(frame).unwrap().payload.to_vec();
    for (i, frame) in frames.iter().enumerate() {
        let sent = w.sent().iter().filter(|sent| sent.node == relay.node);
        let copies = sent.filter(|sent| payload(&sent.frame) == payload(frame));
        assert_eq!(copies.count(), usize::from(i % 2 == 0), "advert {i}");
    }

    // Twice, because nobody confirms one.
    for _ in 0..2 {
        alice.advert(w, true);
        w.run_for(secs(10));
        match bobs_app {
            Some(app) => app.advert(w, true),
            None => advertise(w, bob),
        }
        w.run_for(secs(10));
        for node in [relay, sensor] {
            node.expect(w, "advert", "OK");
            w.run_for(secs(10));
        }
        console_expect(w, room, "advert", "OK");
        w.run_for(secs(10));
    }
    let bob = match bobs_app {
        Some(app) => contacts(w, app),
        None => {
            let mut names = vec![
                (key_of(w, alice.node()), "Alice".to_owned()),
                (key_of(w, room), "Hall".to_owned()),
                (relay.key(w), "Hill".to_owned()),
                (sensor.key(w), "Shed".to_owned()),
            ];
            for (kind, frame) in (1..=4).zip(frames.iter().step_by(2)) {
                let key = payload(frame)[..32].try_into().unwrap();
                names.push((PublicKey(key), format!("I{kind}")));
            }
            our_contacts(w, bob, &names)
        }
    };
    let neighbours = relay.tell(w, "neighbors");
    let neighbours = neighbours.lines().map(|line| {
        let parts: Vec<_> = line.trim().split(':').collect();
        format!("{}:{}", parts[0], parts.last().unwrap())
    });
    let mut neighbours: Vec<_> = neighbours.collect();
    neighbours.sort_unstable();
    let known = Known {
        alice: contacts(w, alice),
        bob,
        neighbours,
    };
    w.finish();
    known
}

fn advertise(w: &mut World, node: NodeId) {
    let request = SendRequest {
        token: SendToken(1),
        from: IdentitySlot::Endpoint,
        to: Destination::Neighbours,
        body: Body::Advert,
        options: SendOptions {
            route: RouteChoice::Flood,
            ..SendOptions::default()
        },
    };
    CoreNode::give(w, node, CoreEvent::Send(request));
}

/// The types and names of our node's contacts. It keeps only their keys, so `names` has to know them.
fn our_contacts(w: &mut World, node: NodeId, names: &[(PublicKey, String)]) -> Vec<(u8, String)> {
    let core = w.node::<CoreNode>(node).core();
    let rows = (0..=u8::MAX).filter_map(|row| core.contact(ContactRow(row)));
    let contact = rows.map(|(_, contact)| {
        let name = names.iter().find(|(key, _)| *key == contact.key);
        let name = name.map_or("unknown", |(_, name)| name);
        (contact.node_type.bits(), name.to_owned())
    });
    let mut contacts: Vec<_> = contact.collect();
    contacts.sort_unstable();
    contacts
}

#[test]
fn adverts_of_every_type() {
    run_all(mixes(&swaps(3)), adverts, |stock, other| {
        let all = |own: &str| {
            let mut all = vec![
                (1, "Alice"),
                (1, "Bob"),
                (1, "I1"),
                (2, "Hill"),
                (2, "I2"),
                (3, "Hall"),
                (3, "I3"),
                (4, "I4"),
                (4, "Shed"),
            ];
            all.retain(|(_, name)| *name != own);
            all.into_iter()
                .map(|(kind, name)| (kind, name.to_owned()))
                .collect::<Vec<_>>()
        };
        assert_eq!(stock.alice, all("Alice"));
        assert_eq!(stock.bob, all("Bob"));
        assert_eq!(stock.neighbours.len(), 1, "the invented repeater");
        assert_eq!(stock, other);
    });
}
