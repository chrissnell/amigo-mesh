//! Two identities in one node.

use amigo_core::config::{EndpointKind, Profile};
use amigo_core::event::{Body, Destination, Edit, RouteChoice, SendOptions, SendRequest};
use amigo_core::settings::{AutoAdd, RelayMode};
use amigo_core::types::{EditToken, IdentitySlot, SendToken, ShortStr};
use amigo_core::{Event as CoreEvent, Setting, SettingsChange};
use amigo_proto::{DiscoverRequest, DiscoverResponse, NodeType, Packet, PayloadType, PublicKey};
use amigo_radio::{Dbm, Duration};
use amigo_sim::app::{Event, key_of};
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::{App, NodeId, Stock, World, millis, secs};
use amigo_stock::Version;

const V: Version = Version::Current;
/// As MeshCore's programs have it here. With more, ours would win each collision.
const STOCK_POWER: Dbm = Dbm::from_whole(10);

fn combined(endpoint: EndpointKind) -> CoreNode {
    CoreNode::new(Profile::Combined(endpoint)).settings(|s| {
        s.relay = RelayMode::On;
        s.tx_power = STOCK_POWER;
    })
}

fn our_key(w: &mut World, node: NodeId, slot: IdentitySlot) -> PublicKey {
    w.node::<CoreNode>(node).public_key(slot)
}

fn send(w: &mut World, node: NodeId, token: u32, to: PublicKey, body: Body<'_>) {
    let request = SendRequest {
        token: SendToken(token),
        from: IdentitySlot::Endpoint,
        to: Destination::Contact(to),
        body,
        options: SendOptions::default(),
    };
    CoreNode::give(w, node, CoreEvent::Send(request));
}

/// A flooded advert of our endpoint.
fn advertise(w: &mut World, node: NodeId) {
    let request = SendRequest {
        token: SendToken(1000),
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

fn outcomes(w: &mut World, node: NodeId) -> Vec<(u32, String)> {
    let said = CoreNode::said(w, node).into_iter();
    said.filter_map(|(_, said)| match said {
        Said::Ended { token, outcome } => Some((token.0, outcome)),
        _ => None,
    })
    .collect()
}

/// What the application of our node can do over USB too.
fn set_relay(w: &mut World, node: NodeId, mode: RelayMode) {
    let change = [Setting::Relay(mode)];
    let edit = Edit::Settings(SettingsChange(&change));
    let token = EditToken(1);
    CoreNode::said(w, node);
    CoreNode::give(w, node, CoreEvent::Edit { token, edit });
    w.run_for(secs(1));
    let said = CoreNode::said(w, node).into_iter();
    let results = said.filter_map(|(_, said)| match said {
        Said::Edited { result, .. } => Some(result.is_ok()),
        _ => None,
    });
    assert_eq!(results.collect::<Vec<_>>(), [true]);
    assert_eq!(w.node::<CoreNode>(node).core().status().relay, mode);
}

/// The texts from others, without copies.
fn texts(w: &mut World, app: App) -> Vec<String> {
    let mut texts = Vec::new();
    for (_, event) in app.events(w) {
        let (Event::Text { text, .. } | Event::ChannelText { text, .. }) = event else {
            continue;
        };
        let text = String::from_utf8(text).unwrap();
        if !texts.contains(&text) {
            texts.push(text);
        }
    }
    texts
}

/// Whether a text arrives, and is confirmed. The phone sends it three times at most, as frames can
/// collide.
fn arrives(w: &mut World, from: App, to: App, text: &str) -> bool {
    let key = key_of(w, to.node());
    for app in [from, to] {
        app.events(w);
    }
    let (mut arrived, mut confirmed) = (false, false);
    for _ in 0..3 {
        from.text(w, &key, text);
        w.run_for(secs(30));
        let is_confirmed = |(_, event): &(_, Event)| matches!(event, Event::Confirmed(_));
        confirmed |= from.events(w).iter().any(is_confirmed);
        arrived |= texts(w, to) == [text];
        assert!(arrived || !confirmed);
        if confirmed {
            return true;
        }
    }
    false
}

/// The types and names of a companion's contacts.
fn contacts(w: &mut World, app: App) -> Vec<(u8, String)> {
    app.events(w);
    app.send(w, &[4]);
    w.run_for(secs(2));
    let events = app.events(w).into_iter();
    let contacts = events.filter_map(|(_, event)| match event {
        Event::Other(frame) if frame[0] == 3 => {
            let name = frame[100..132].split(|byte| *byte == 0).next().unwrap();
            Some((frame[33], String::from_utf8(name.to_vec()).unwrap()))
        }
        _ => None,
    });
    let mut contacts: Vec<_> = contacts.collect();
    contacts.sort_unstable();
    contacts
}

// ---- Scenarios ----

/// What the two people at the ends got, and the airtime of what is between them.
fn between_two_people(seed: u64, ours: bool) -> (impl PartialEq + std::fmt::Debug, Duration) {
    let w = &mut World::new(seed);
    let people = ["Alice", "Bob"].map(|name| w.add(name, (0, 0), Stock::companion(V)));
    let between = if ours {
        // MeshCore's sensor keeps no new contacts. To the two people this makes no difference.
        let both = combined(EndpointKind::Sensor).settings(|s| {
            s.auto_add = AutoAdd::ALL;
            for (identity, name) in s.identities.iter_mut().zip(["Sensor", "Repeater"]) {
                identity.name = ShortStr::new(name).unwrap();
            }
        });
        vec![w.add("Both", (0, 0), both)]
    } else {
        let relay = w.add("Repeater", (0, 0), Stock::repeater(V));
        let sensor = w.add_later(secs(3), "Sensor", (0, 0), Stock::sensor(V));
        vec![relay, sensor]
    };
    w.cut(people[0], people[1]);
    w.run_for(secs(3));
    let apps = people.map(|node| App::open(w, node));
    for app in apps {
        app.set_channel(w, 1, "test", &[7; 16]);
    }
    w.run_for(secs(40));
    for app in apps {
        app.advert(w, true);
        w.run_for(secs(20));
    }

    let mut delivered = Vec::new();
    for n in 0..4 {
        let (from, to) = (apps[n % 2], apps[1 - n % 2]);
        delivered.push(arrives(w, from, to, &format!("text {n}")));
        from.channel_text(w, 1, &format!("to all {n}"));
        w.run_for(secs(20));
        delivered.push(texts(w, to).len() == 1);
    }
    let request = DiscoverRequest {
        short_key: false,
        types: 0xFF,
        tag: 9,
        since: Some(0),
    };
    apps[0].events(w);
    apps[0].control_data(w, request.to_payload().unwrap().as_slice());
    w.run_for(secs(20));
    let answers = apps[0].events(w).into_iter();
    let answers = answers.filter_map(|(_, event)| match event {
        Event::Other(frame) if frame[0] == 0x8E => DiscoverResponse::parse(&frame[4..]).ok(),
        _ => None,
    });
    let mut found: Vec<u8> = answers.map(|answer| answer.node_type.bits()).collect();
    found.sort_unstable();
    let known = apps.map(|app| contacts(w, app));
    let airtime = between.iter().fold(Duration::ZERO, |sum, node| {
        sum + w.stats().nodes[node.index()].airtime
    });
    w.finish();
    ((delivered, found, known), airtime)
}

/// The others get the same from our node as from a repeater and a sensor of MeshCore next to each
/// other, for no more airtime.
#[test]
fn combined_equals_pair() {
    for seed in 1..=3 {
        let (pair, airtime_of_pair) = between_two_people(seed, false);
        let (ours, airtime) = between_two_people(seed, true);
        assert_eq!(format!("{ours:?}"), format!("{pair:?}"), "seed {seed}");
        let both = [NodeType::REPEATER, NodeType::SENSOR].map(|kind| kind.bits().to_string());
        let found = format!("{ours:?}");
        assert!(found.contains(&format!("[{}]", both.join(", "))), "{found}");
        assert!(!found.contains("false"), "{found}");
        assert!(
            airtime <= airtime_of_pair,
            "{airtime:?} {airtime_of_pair:?}"
        );
    }
}

/// Alice and Bob write through our node. When it stops relaying they find another way, and when it
/// comes back it is the same as before.
#[test]
fn disabled_then_enabled() {
    let w = &mut World::new(2);
    let people = ["Alice", "Bob"].map(|name| w.add(name, (0, 0), Stock::companion(V)));
    let [alice, bob] = people;
    let ours = w.add("Ours", (0, 0), combined(EndpointKind::Chat));
    let hill = w.add_later(secs(5), "Hill", (0, 0), Stock::repeater(V));
    let ways = [
        (alice, ours),
        (ours, bob),
        (alice, hill),
        (hill, bob),
        (ours, hill),
    ];
    w.only_links(&ways);
    w.run_for(secs(3));
    let apps = people.map(|node| App::open(w, node));
    w.run_for(secs(40));
    // Else the hill and Bob, who do not hear each other, would answer at the same time.
    w.cut(ours, hill).cut(alice, hill).cut(hill, bob);
    for app in apps {
        app.advert(w, true);
        w.run_for(secs(20));
    }
    assert!(arrives(w, apps[0], apps[1], "one"));
    let key = our_key(w, ours, IdentitySlot::Relay);

    w.restore(alice, hill).restore(hill, bob);
    set_relay(w, ours, RelayMode::Disabled);
    let quiet = w.stats().nodes[ours.index()].frames;
    assert!(
        !arrives(w, apps[0], apps[1], "two"),
        "its path is through us"
    );
    let to_bob = key_of(w, bob);
    apps[0].reset_path(w, &to_bob);
    assert!(arrives(w, apps[0], apps[1], "three"));
    assert!(arrives(w, apps[1], apps[0], "four"));
    assert_eq!(w.stats().nodes[ours.index()].frames, quiet);

    w.take_sent();
    set_relay(w, ours, RelayMode::On);
    assert_eq!(our_key(w, ours, IdentitySlot::Relay), key);
    w.run_for(secs(20));
    let sent = w.sent().iter().filter(|sent| sent.node == ours);
    let adverts = sent.filter(|sent| {
        let packet = Packet::parse(&sent.frame).unwrap();
        assert!(!packet.route.is_flood());
        packet.payload_type == PayloadType::Advert && packet.payload.starts_with(&key.0)
    });
    assert_eq!(adverts.count(), 1);

    w.cut(alice, hill).cut(hill, bob);
    assert!(
        !arrives(w, apps[0], apps[1], "five"),
        "its path is over the hill"
    );
    apps[0].reset_path(w, &to_bob);
    assert!(arrives(w, apps[0], apps[1], "six"));
    w.finish();
}

/// Our relay carries the texts of two people to whom our endpoint writes too.
#[test]
fn path_through_combined() {
    let w = &mut World::new(3);
    let people = ["Alice", "Bob"].map(|name| w.add(name, (0, 0), Stock::companion(V)));
    let ours = w.add("Ours", (0, 0), combined(EndpointKind::Chat));
    w.only_links(&people.map(|node| (node, ours)));
    w.run_for(secs(3));
    let apps = people.map(|node| App::open(w, node));
    w.run_for(secs(30));
    for app in apps {
        app.advert(w, true);
        w.run_for(secs(20));
    }
    advertise(w, ours);
    w.run_for(secs(20));
    let keys = people.map(|node| key_of(w, node));
    assert!(arrives(w, apps[0], apps[1], "first"));
    assert!(arrives(w, apps[1], apps[0], "second"));

    outcomes(w, ours);
    for n in 0..4 {
        let (from, to) = (n % 2, 1 - n % 2);
        for app in apps {
            app.events(w);
        }
        for (i, key) in keys.iter().enumerate() {
            let token = (2 * n + i) as u32;
            let text = format!("from the middle {token}");
            send(w, ours, token, *key, Body::Text(text.as_bytes()));
            // While ours waits for the answer.
            if i == from {
                w.run_for(millis(100));
                apps[from].text(w, &keys[to], &format!("passing {n}"));
            }
            w.run_for(secs(30));
        }
        let mut got = texts(w, apps[to]);
        got.sort();
        let ours = format!("from the middle {}", 2 * n + to);
        assert_eq!(got, [ours, format!("passing {n}")]);
        assert_eq!(
            texts(w, apps[from]),
            [format!("from the middle {}", 2 * n + from)]
        );
    }
    let mut ended = outcomes(w, ours);
    ended.sort();
    let all: Vec<_> = (0..8).map(|n| (n, "Delivered".to_owned())).collect();
    assert_eq!(ended, all);
    w.finish();
}

/// What our two identities send each other is in no frame.
#[test]
fn internal_packets_are_not_on_air() {
    let w = &mut World::new(4);
    let ours = w.add("Ours", (0, 0), combined(EndpointKind::Chat));
    w.add("Hill", (0, 0), Stock::repeater(V));
    w.run_for(secs(60));
    let keys = [IdentitySlot::Endpoint, IdentitySlot::Relay].map(|slot| our_key(w, ours, slot));
    let before = w.stats().nodes[ours.index()].frames;
    for token in 0..3 {
        send(w, ours, token, keys[1], Body::Text(b"ver"));
        w.run_for(secs(60));
    }
    assert_eq!(outcomes(w, ours).len(), 3);
    assert_eq!(w.stats().nodes[ours.index()].frames, before);
    w.finish();
}
