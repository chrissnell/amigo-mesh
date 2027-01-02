//! Relays: each mesh with MeshCore's repeaters, with one of ours in each place, and with ours only.

use amigo_core::types::IdentityKeys;
use amigo_proto::{Packet, PathRef, PayloadType, PublicKey, Route};
use amigo_radio::{Access, Duration, Hertz, Instant, LoraParams, RadioConfig};
use amigo_sim::app::{Event, key_of};
use amigo_sim::compare::{Comparison, Outcome};
use amigo_sim::node::{AirEvent, Boot, Link, NodeOut, SimNode, TxTag};
use amigo_sim::{App, Check, Fault, NodeId, Region, Regions, World, secs, seeds};

use crate::mesh::{
    Mix, POWER, Relay, count, is_of, line, meet, mixes, mixes_of_versions, open_with_channel, run,
    run_all, swaps,
};
use crate::people::text;

/// The first text frame that a node has sent: whether it is a flood.
fn first_text(w: &World, by: NodeId) -> bool {
    let mut texts = w.sent().iter().filter(|sent| sent.node == by);
    let first = texts.find(|sent| is_of(PayloadType::TxtMsg, sent)).unwrap();
    Packet::parse(&first.frame).unwrap().route.is_flood()
}

/// Alice - R0 - R1 - Bob, with paths of this many bytes for each hop. The first text is a flood, and the
/// next ones take the path that it has found.
fn two_texts(w: &mut World, mix: &Mix, hash_size: u8) {
    let relays: [Relay; 2] = mix.repeaters(w);
    let people = ["Alice", "Bob"].map(|name| mix.companion(w, name));
    let [alice, bob] = people;
    line(w, &[alice, relays[0].node, relays[1].node, bob]);
    w.run_for(secs(3));
    let apps = people.map(|node| {
        let app = App::open(w, node);
        app.set_path_hash_size(w, hash_size);
        app
    });
    w.run_for(secs(30));
    for relay in relays {
        relay.quiet(w);
    }
    meet(w, apps);
    let keys = people.map(|node| key_of(w, node));

    w.take_sent();
    text(w, apps[0], apps[1], &keys[1], "one");
    assert!(first_text(w, alice));
    w.run_for(secs(10));
    for (from, to) in [(0, 1), (1, 0)] {
        text(w, apps[from], apps[to], &keys[to], "two");
    }
    w.run_for(secs(10));
    let one = w.take_sent();
    let hashes = [relays[0].key(w), relays[1].key(w)].map(|key| key.0[..hash_size.into()].to_vec());
    for sent in &one {
        let packet = Packet::parse(&sent.frame).unwrap();
        assert_eq!(packet.path.hash_size().len(), usize::from(hash_size));
        for hash in packet.path.as_bytes().chunks(hash_size.into()) {
            assert!(hashes.iter().any(|known| known == hash), "{packet:?}");
        }
    }

    // And now all is known, so nothing is a flood.
    for (from, to) in [(0, 1), (1, 0)] {
        text(w, apps[from], apps[to], &keys[to], "three");
        assert!(!first_text(w, people[from]));
    }
    w.finish();
}

#[test]
fn first_text_floods_and_second_goes_direct() {
    run_all(
        mixes_of_versions(&swaps(2)),
        |w, mix| two_texts(w, mix, 1),
        |_, _| {},
    );
}

#[test]
fn longer_path_hashes() {
    for size in [2, 3] {
        run_all(
            mixes(&swaps(2)),
            |w, mix| two_texts(w, mix, size),
            |_, _| {},
        );
    }
}

/// Alice - R0 - Bob. The relay does not know the channel, and passes on what it cannot read.
fn unknown_channel(w: &mut World, mix: &Mix) {
    let [relay] = mix.repeaters(w);
    let people = ["Alice", "Bob"].map(|name| mix.companion(w, name));
    line(w, &[people[0], relay.node, people[1]]);
    w.run_for(secs(3));
    let apps = people.map(|node| open_with_channel(w, node));
    w.run_for(secs(30));
    relay.quiet(w);
    for (kind, data) in [(PayloadType::GrpTxt, false), (PayloadType::GrpData, true)] {
        w.take_sent();
        apps[1].events(w);
        if data {
            apps[0].channel_data(w, 1, 0xFF00, b"12345");
        } else {
            apps[0].channel_text(w, 1, "hello");
        }
        w.run_for(secs(15));
        let sent: Vec<_> = w.sent().iter().filter(|sent| is_of(kind, sent)).collect();
        let [first, second] = sent[..] else {
            panic!("{} frames", sent.len());
        };
        assert_eq!((first.node, second.node), (people[0], relay.node));
        let [one, two] = [first, second].map(|sent| Packet::parse(&sent.frame).unwrap());
        assert_eq!(one.payload, two.payload);
        let heard = apps[1].events(w);
        let is_it = |event: &Event| match event {
            Event::ChannelText { text, .. } => !data && text == b"Alice: hello",
            Event::Other(frame) => data && frame.ends_with(b"12345"),
            _ => false,
        };
        assert!(heard.iter().any(|(_, event)| is_it(event)), "{heard:?}");
    }
    w.finish();
}

#[test]
fn channel_that_the_relay_does_not_know() {
    run_all(mixes(&swaps(1)), unknown_channel, |_, _| {});
}

/// Ten relays and two people who all hear each other. Returns what the channel texts took.
fn dense(w: &mut World, mix: &Mix) -> Outcome {
    const TEXTS: usize = 10;
    let relays: [Relay; 10] = mix.repeaters(w);
    let people = ["Alice", "Bob"].map(|name| mix.companion(w, name));
    w.run_for(secs(1));
    let apps = people.map(|node| open_with_channel(w, node));
    w.run_for(secs(80));
    for relay in relays {
        relay.quiet(w);
    }
    let (mut delays, mut airtime, mut frames) = (Vec::new(), Duration::ZERO, 0);
    for n in 0..TEXTS {
        w.run_for(secs(40));
        w.take_sent();
        apps[(n + 1) % 2].events(w);
        let start = w.now();
        apps[n % 2].channel_text(w, 1, &format!("text {n}"));
        w.run_for(secs(40));
        let heard = apps[(n + 1) % 2].events(w).into_iter();
        let heard = heard.filter(|(_, event)| matches!(event, Event::ChannelText { .. }));
        delays.extend(heard.map(|(at, _)| at.since(start)));
        let counts = count(w, PayloadType::GrpTxt, &relays);
        // All hear the first one, before anybody else can send.
        assert_eq!(counts, [1; 10], "text {n}");
        for sent in w.sent() {
            airtime += sent.airtime;
            frames += 1;
        }
    }
    w.finish();
    Outcome {
        expected: TEXTS as u32,
        delays,
        airtime,
        frames,
    }
}

#[test]
fn ten_relays_in_reach_of_each_other() {
    let half = (0..10).map(|i| i % 2 == 0).collect();
    for group in mixes(&[vec![false; 10], half, vec![true; 10]]) {
        let mut comparison = Comparison::default();
        for (name, mix) in ["stock", "half ours", "ours"].into_iter().zip(&group) {
            comparison.add(name, &seeds(), |seed| run(seed, mix, dense));
        }
        comparison.check();
    }
}

/// Alice - R0 - R1 - R2, with a table of regions in each. Returns who relays a flood in the region "north",
/// one in a region that nobody knows, and one without a region.
fn regions(w: &mut World, mix: &Mix) -> Vec<Vec<usize>> {
    let relays: [Relay; 3] = mix.repeaters(w);
    let alice = mix.companion(w, "Alice");
    line(w, &[alice, relays[0].node, relays[1].node, relays[2].node]);
    w.run_for(secs(1));
    let app = open_with_channel(w, alice);
    w.run_for(secs(60));
    for relay in relays {
        relay.quiet(w);
    }
    let north = |floods| Region {
        name: "north".to_owned(),
        floods,
    };
    let table = |table, wildcard| Regions {
        table,
        wildcard,
        default: None,
    };
    let mut all = Vec::new();
    for tables in [
        [
            (vec![north(true)], true),
            (vec![north(true)], false),
            (vec![north(false)], true),
        ],
        [
            (vec![north(true)], true),
            (vec![north(false)], true),
            (vec![north(true)], false),
        ],
        [
            (vec![north(true)], false),
            (vec![north(true)], true),
            (vec![north(true)], true),
        ],
    ] {
        for (relay, (regions, wildcard)) in relays.iter().zip(tables) {
            relay.set_regions(w, &table(regions, wildcard));
        }
        for region in [Some("north"), Some("south"), None] {
            w.take_sent();
            app.set_region(w, region);
            app.channel_text(w, 1, "hello");
            w.run_for(secs(30));
            all.push(count(w, PayloadType::GrpTxt, &relays));
        }
    }
    w.finish();
    assert_eq!(
        all,
        [
            [1, 1, 0],
            [0, 0, 0],
            [1, 0, 0],
            [1, 0, 0],
            [0, 0, 0],
            [1, 1, 0],
            [1, 1, 1],
            [0, 0, 0],
            [0, 0, 0],
        ]
    );
    all
}

#[test]
fn floods_end_at_the_borders_of_their_region() {
    run_all(mixes_of_versions(&swaps(3)), regions, |stock, other| {
        assert_eq!(stock, other)
    });
}

/// Two private keys whose public ones have the same first byte, and not the same second one.
fn twin_keys() -> [([u8; 64], PublicKey); 2] {
    let pair = |n: u16| {
        let mut private = [0x40; 64];
        private[2..4].copy_from_slice(&n.to_le_bytes());
        (
            private,
            *IdentityKeys::from_private(&private).unwrap().public(),
        )
    };
    let first = pair(1);
    let second = (2..).map(pair);
    let mut second = second.filter(|(_, key)| key.0[0] == first.1.0[0] && key.0[1] != first.1.0[1]);
    [first, second.next().unwrap()]
}

/// Alice and Bob, who do not hear each other, and two relays between them. Their keys begin with the same byte. Returns how many relays send each text on, if the path is known.
fn twins(w: &mut World, mix: &Mix, hash_size: u8) -> Vec<usize> {
    let relays: [Relay; 2] = mix.repeaters(w);
    let people = ["Alice", "Bob"].map(|name| mix.companion(w, name));
    let mut links = vec![(relays[0].node, relays[1].node)];
    for relay in relays {
        links.extend(people.map(|node| (node, relay.node)));
    }
    w.only_links(&links);
    w.run_for(secs(25));
    for (relay, (private, key)) in relays.into_iter().zip(twin_keys()) {
        let private: String = private.iter().map(|byte| format!("{byte:02x}")).collect();
        relay.expect(w, &format!("set prv.key {private}"), "OK");
        relay.quiet(w);
        w.fault(relay.node, Fault::Reboot);
        w.run_for(secs(5));
        assert_eq!(relay.key(w), key);
        if relay.ours.is_none() {
            w.rules(relay.node).identities[0].key = key;
        }
    }
    let apps = people.map(|node| {
        let app = App::open(w, node);
        app.set_path_hash_size(w, hash_size);
        app
    });
    w.run_for(secs(30));
    meet(w, apps);
    let keys = people.map(|node| key_of(w, node));
    for (from, to) in [(0, 1), (1, 0), (0, 1), (1, 0)] {
        text(w, apps[from], apps[to], &keys[to], "first");
        w.run_for(secs(10));
    }
    w.take_sent();
    let mut senders = Vec::new();
    for n in 0..6 {
        w.run_for(secs(10));
        w.take_sent();
        let (from, to) = (n % 2, (n + 1) % 2);
        apps[from].text(w, &keys[to], &format!("text {n}"));
        w.run_for(secs(15));
        assert!(!first_text(w, people[from]));
        senders.push(count(w, PayloadType::TxtMsg, &relays).iter().sum());
    }
    w.finish();
    senders
}

#[test]
fn relays_whose_keys_begin_alike() {
    for (size, relays) in [(1, 2), (2, 1), (3, 1)] {
        run_all(
            mixes(&swaps(2)),
            |w, mix| twins(w, mix, size),
            |stock, other| {
                assert_eq!(stock[..], [relays; 6]);
                assert_eq!(stock, other);
            },
        );
    }
}

/// Sends frames that no node of the mesh has made, one after the other.
struct Script {
    frames: Vec<Vec<u8>>,
    from: Duration,
    every: Duration,
    sent: usize,
}

impl SimNode for Script {
    fn boot(&mut self, _: Instant, _: &Boot<'_>, out: &mut NodeOut) {
        out.configure(RadioConfig {
            frequency: Hertz(869_618_000),
            lora: LoraParams {
                bandwidth: Hertz(62_500),
                sf: 8,
                cr: 5,
            },
            power: POWER,
            cad: false,
            int_thresh: 0,
            rx_boosted: false,
            fem_rx_gain: false,
            recalibrate_every: None,
        });
    }

    fn on_radio(&mut self, _: Instant, _: Link, _: AirEvent<'_>, _: &mut NodeOut) {}

    fn run(&mut self, _: Instant, out: &mut NodeOut) {
        let frame = self.frames[self.sent].clone();
        self.sent += 1;
        out.transmit(Link::Radio, TxTag(self.sent as u64), frame, Access::IfClear);
    }

    fn next_wake(&self) -> Option<Instant> {
        let due = self.every * self.sent as u32;
        (self.sent < self.frames.len()).then(|| Instant::from_micros(0) + self.from + due)
    }

    fn cannot_report(&self) -> &'static [Check] {
        &[Check::K1, Check::K4, Check::K8, Check::K10]
    }
}

/// Four relays in a ring. Alice's text goes round once at every setting. Then come floods whose path already
/// has one of the relays in it, up to five times. Returns which of them that relay sends on.
///
/// Only this relay counts: the keys of the others may begin with the same byte by chance.
fn ring(w: &mut World, mix: &Mix, setting: &str) -> Vec<(usize, u8, usize, bool)> {
    let relays: [Relay; 4] = mix.repeaters(w);
    let alice = mix.companion(w, "Alice");
    w.run_for(secs(25));
    let (mut frames, mut cases) = (Vec::new(), Vec::new());
    for (victim, relay) in relays.into_iter().enumerate() {
        let key = relay.key(w);
        for size in 1..=3_u8 {
            for times in 1..=5 {
                let path = key.0[..size.into()].repeat(times);
                let count = (size - 1) << 6 | times as u8;
                let path = PathRef::parse(count, &path).unwrap();
                let mut payload = [victim as u8, size, times as u8].repeat(7);
                payload.truncate(19);
                let packet = Packet::new(Route::Flood, PayloadType::GrpTxt, path, &payload);
                let mut frame = [0; 255];
                let len = packet.unwrap().write(&mut frame).unwrap();
                frames.push(frame[..len].to_vec());
                cases.push((victim, size, times));
            }
        }
    }
    let script = Script {
        frames,
        from: secs(200),
        every: secs(8),
        sent: 0,
    };
    let script = w.add("Script", (0, 0), script);
    let [r0, r1, r2, r3] = relays.map(|relay| relay.node);
    // All hear the script itself, so that no collision between two of them decides.
    w.only_links(&[
        (alice, r0),
        (r0, r1),
        (r1, r2),
        (r2, r3),
        (r3, r0),
        (script, r0),
        (script, r1),
        (script, r2),
        (script, r3),
    ]);
    let app = open_with_channel(w, alice);
    for relay in relays {
        relay.quiet(w);
        relay.expect(w, &format!("set loop.detect {setting}"), "OK");
    }
    w.run_until(Instant::from_micros(0) + secs(150));
    w.take_sent();
    app.channel_text(w, 1, "round");
    w.run_until(Instant::from_micros(0) + secs(199));
    let round = count(w, PayloadType::GrpTxt, &relays);
    // Both ways round meet at R2, where they may collide.
    assert!(matches!(round[..], [1, 1, 0 | 1, 1]), "{round:?}");
    let mut all = Vec::new();
    for (victim, size, times) in cases {
        w.take_sent();
        w.run_for(secs(8));
        let sent = count(w, PayloadType::GrpTxt, &relays)[victim];
        assert!(sent <= 1);
        all.push((victim, size, times, sent == 1));
    }
    w.finish();
    all
}

/// Compares MeshCore's repeaters with ours. `go_on` of the 15 floods for each relay are to be sent on.
fn loops_end_as_in_meshcore(setting: &str, go_on: usize) {
    let groups = mixes(&[
        vec![false; 4],
        vec![true, false, true, false],
        vec![true, true, false, false],
        vec![true; 4],
    ]);
    run_all(
        groups,
        |w, mix| {
            let all = ring(w, mix, setting);
            let sent = all.iter().filter(|(.., sent)| *sent).count();
            assert_eq!(sent, 4 * go_on, "{all:?}");
            all
        },
        |stock, other| assert_eq!(stock, other),
    );
}

#[test]
fn loops_with_detection_off() {
    loops_end_as_in_meshcore("off", 15);
}

#[test]
fn loops_with_minimal_detection() {
    loops_end_as_in_meshcore("minimal", 4);
}

#[test]
fn loops_with_moderate_detection() {
    loops_end_as_in_meshcore("moderate", 1);
}

#[test]
fn loops_with_strict_detection() {
    loops_end_as_in_meshcore("strict", 0);
}

/// Alice - R0 - R1 - R2 - Bob, and extra copies of acknowledgements. Returns how many acknowledgements, and
/// copies, each relay sends for two texts along the path.
fn copies(w: &mut World, mix: &Mix, extra: u8) -> Vec<[usize; 2]> {
    let relays: [Relay; 3] = mix.repeaters(w);
    let people = ["Alice", "Bob"].map(|name| mix.companion(w, name));
    let [alice, bob] = people;
    let [r0, r1, r2] = relays.map(|relay| relay.node);
    line(w, &[alice, r0, r1, r2, bob]);
    w.run_for(secs(1));
    let apps = people.map(|node| App::open(w, node));
    w.run_for(secs(40));
    for relay in relays {
        relay.quiet(w);
        relay.set_multi_acks(w, extra);
    }
    meet(w, apps);
    let keys = people.map(|node| key_of(w, node));
    for (from, to) in [(0, 1), (1, 0)] {
        text(w, apps[from], apps[to], &keys[to], "first");
        w.run_for(secs(20));
    }
    let mut all = Vec::new();
    for (from, to) in [(0, 1), (1, 0)] {
        w.take_sent();
        text(w, apps[from], apps[to], &keys[to], "second");
        w.run_for(secs(20));
        let [acks, more] = [PayloadType::Ack, PayloadType::Multipart].map(|k| count(w, k, &relays));
        all.extend(acks.into_iter().zip(more).map(|(acks, more)| [acks, more]));
    }
    w.finish();
    all
}

#[test]
fn copies_of_acknowledgements() {
    for extra in [0, 1] {
        run_all(
            mixes(&swaps(3)),
            |w, mix| copies(w, mix, extra),
            |stock, other| assert_eq!(stock, other, "{extra}"),
        );
    }
}
