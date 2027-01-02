//! One node of ours in the place of a repeater and a sensor.

use amigo_core::types::IdentitySlot;
use amigo_proto::{DiscoverRequest, DiscoverResponse, NodeType};
use amigo_radio::Duration;
use amigo_sim::app::{Event, key_of};
use amigo_sim::compare::{Comparison, Outcome};
use amigo_sim::{App, NodeId, Stock, World, secs};

use crate::mesh::{Mix, Relay, meet, mixes, open_with_channel, run, run_all, swaps};
use crate::people::{contacts, log_in, text};
use crate::seeds;

/// What Alice has found around her: the types and names of her contacts, and the types that answer a search.
type Seen = (Vec<(u8, String)>, Vec<u8>);

/// Alice - pair - R0 - Bob. Everything goes through the pair.
fn in_one_place(w: &mut World, mix: &Mix) -> (Outcome, Seen) {
    const TEXTS: usize = 10;
    let relay = mix.repeater(w, 0);
    let pair = mix.pair(w, 1);
    let people = ["Alice", "Bob"].map(|name| mix.companion(w, name));
    let mut links = vec![(relay.node, people[1])];
    for node in of(&pair) {
        links.extend([(people[0], node), (node, relay.node)]);
    }
    if let [a, b] = of(&pair)[..] {
        links.push((a, b));
    }
    w.only_links(&links);
    w.run_for(secs(1));
    let apps = people.map(|node| open_with_channel(w, node));
    w.run_for(secs(50));
    relay.quiet(w);
    for (node, name) in pair.into_iter().zip(["Repeater", "Sensor"]) {
        if node.ours.is_none() {
            node.expect(w, &format!("set name {name}"), "OK");
        }
        // Both are the same node of ours, and it has to know whose setting it is.
        match node.ours {
            Some(IdentitySlot::Relay) => node.expect(w, "use relay", "OK"),
            Some(IdentitySlot::Endpoint) => node.expect(w, "use endpoint", "OK"),
            None => {}
        }
        node.quiet(w);
        node.expect(w, "password top secret", "password now");
        node.expect(w, "advert", "OK");
        w.run_for(secs(15));
        node.expect(w, "advert", "OK");
        w.run_for(secs(15));
    }
    relay.expect(w, "set name Hill", "OK");
    for _ in 0..2 {
        relay.expect(w, "advert", "OK");
        w.run_for(secs(15));
    }
    meet(w, apps);

    let start = w.stats();
    let (airtime, frames) = (start.airtime, start.frames);
    let mut delays = Vec::new();
    for n in 0..TEXTS {
        let (from, to) = (apps[n % 2], apps[(n + 1) % 2]);
        to.events(w);
        let at = w.now();
        from.channel_text(w, 1, &format!("text {n}"));
        w.run_for(secs(20));
        let heard = to.events(w).into_iter();
        let heard = heard.filter(|(_, event)| matches!(event, Event::ChannelText { .. }));
        delays.extend(heard.map(|(heard, _)| heard.since(at)));
    }
    let keys = people.map(|node| key_of(w, node));
    for n in 0..4 {
        let (from, to) = (n % 2, (n + 1) % 2);
        text(w, apps[from], apps[to], &keys[to], &format!("direct {n}"));
        w.run_for(secs(10));
    }
    for node in pair {
        let key = node.key(w);
        log_in(w, apps[0], &key, "top secret");
    }
    let stats = w.stats();
    let outcome = Outcome {
        expected: TEXTS as u32,
        delays,
        airtime: Duration::from_micros(stats.airtime.as_micros() - airtime.as_micros()),
        frames: stats.frames - frames,
    };

    let mut found = Vec::new();
    for tag in 1..=3 {
        let request = DiscoverRequest {
            short_key: false,
            types: 0xFF,
            tag,
            since: Some(0),
        };
        apps[0].events(w);
        apps[0].control_data(w, request.to_payload().unwrap().as_slice());
        w.run_for(secs(20));
        for (_, event) in apps[0].events(w) {
            if let Event::Other(frame) = event
                && frame[0] == 0x8E
            {
                let answer = DiscoverResponse::parse(&frame[4..]).unwrap();
                found.push(answer.node_type.bits());
            }
        }
    }
    found.sort_unstable();
    found.dedup();
    let seen = (contacts(w, apps[0]), found);
    w.finish();
    (outcome, seen)
}

/// The nodes of a pair: one of ours, or two of MeshCore.
fn of(pair: &[Relay; 2]) -> Vec<NodeId> {
    let mut nodes = vec![pair[0].node, pair[1].node];
    nodes.dedup();
    nodes
}

#[test]
fn one_node_in_place_of_two() {
    for group in mixes(&swaps(2)) {
        let mut comparison = Comparison::default();
        let names = ["stock", "our relay", "ours for both", "ours"];
        let mut all_seen = Vec::new();
        for (name, mix) in names.into_iter().zip(&group) {
            let runs: Vec<_> = seeds()
                .into_iter()
                .map(|s| run(s, mix, in_one_place))
                .collect();
            let seeds: Vec<u64> = (0..runs.len() as u64).collect();
            comparison.add(name, &seeds, |i| runs[i as usize].0.clone());
            all_seen.push(runs.into_iter().map(|(_, seen)| seen).collect::<Vec<_>>());
        }
        comparison.check();
        let names = [(1, "Bob"), (2, "Hill"), (2, "Repeater"), (4, "Sensor")];
        let names = names.map(|(kind, name)| (kind, name.to_owned())).to_vec();
        let kinds = [NodeType::REPEATER, NodeType::SENSOR].map(|kind| kind.bits());
        for seen in all_seen.iter().flatten() {
            assert_eq!(*seen, (names.clone(), kinds.to_vec()));
        }
    }
}

/// Whether a text arrives, without a second try over another path.
fn arrives(w: &mut World, from: App, to: App, text: &str) -> bool {
    let key = key_of(w, to.node());
    from.events(w);
    for _ in 0..3 {
        from.text(w, &key, text);
        w.run_for(secs(15));
    }
    let events = from.events(w);
    events
        .iter()
        .any(|(_, event)| matches!(event, Event::Confirmed(_)))
}

/// Alice and Bob, with the pair and the hill between them. The pair stops to relay in both ways that ours
/// knows, and begins again. MeshCore's repeater has only one.
///
/// The pair does not hear the hill, which would relay a text while Bob answers it.
fn off_and_on(w: &mut World, mix: &Mix) {
    let pair = mix.pair(w, 0);
    let hill = w.add_later(secs(10), "Hill", (0, 0), Stock::repeater(mix.rest));
    let hill = Relay {
        node: hill,
        ours: None,
    };
    let people = ["Alice", "Bob"].map(|name| mix.companion(w, name));
    let [alice, bob] = people;
    let mut links = vec![(alice, hill.node), (hill.node, bob)];
    for node in of(&pair) {
        links.extend([(alice, node), (node, bob)]);
    }
    if let [a, b] = of(&pair)[..] {
        links.push((a, b));
    }
    w.only_links(&links);
    w.run_for(secs(1));
    let apps = people.map(|node| App::open(w, node));
    w.run_for(secs(50));
    for node in [pair[0], pair[1], hill] {
        node.quiet(w);
    }
    let without_hill = |w: &mut World| {
        w.cut(alice, hill.node).cut(hill.node, bob);
    };
    let with_hill = |w: &mut World| {
        w.restore(alice, hill.node).restore(hill.node, bob);
    };
    without_hill(w);
    meet(w, apps);
    let keys = people.map(|node| key_of(w, node));
    let (relay, key) = (pair[0], pair[0].key(w));
    let forget = |w: &mut World| {
        apps[0].reset_path(w, &keys[1]);
        apps[1].reset_path(w, &keys[0]);
    };
    for (off, on) in [
        ("set repeat off", "set repeat on"),
        ("relay disable", "relay enable"),
    ] {
        let [off, on] = match relay.ours {
            Some(_) => [off, on],
            None => ["set repeat off", "set repeat on"],
        };
        for (from, to) in [(0, 1), (1, 0)] {
            text(w, apps[from], apps[to], &keys[to], &format!("before {off}"));
            w.run_for(secs(10));
        }
        with_hill(w);
        relay.expect(w, off, "OK");
        assert!(!arrives(w, apps[0], apps[1], "over the old path"), "{off}");
        forget(w);
        for (from, to) in [(0, 1), (1, 0)] {
            text(w, apps[from], apps[to], &keys[to], &format!("after {off}"));
            w.run_for(secs(10));
        }
        relay.expect(w, on, "OK");
        w.run_for(secs(30));
        assert_eq!(relay.key(w), key);
        without_hill(w);
        assert!(!arrives(w, apps[0], apps[1], "over the hill"), "{on}");
        forget(w);
        for (from, to) in [(0, 1), (1, 0)] {
            text(w, apps[from], apps[to], &keys[to], &format!("after {on}"));
            w.run_for(secs(10));
        }
    }
    w.finish();
}

#[test]
fn paths_recover_when_the_relay_stops_and_returns() {
    run_all(mixes(&swaps(1)), off_and_on, |_, _| {});
}
