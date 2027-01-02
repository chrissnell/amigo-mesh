//! Adverts, neighbours and traces: MeshCore's nodes with ours in every place.

use std::collections::BTreeSet;

use amigo_core::config::Profile;
use amigo_core::event::{Body, Destination, SendOptions, SendRequest};
use amigo_core::settings::{AutoAdd, RelayMode};
use amigo_core::types::{
    ContactEntry, ContactFlags, ContactRow, EpochSecs, IdentityKeys, IdentitySlot, SendToken,
};
use amigo_proto::{
    Advert, AdvertData, DiscoverRequest, DiscoverResponse, DiscoveredKey, NodeType, Packet,
    PathHashSize, PathRef, PayloadType, PublicKey, Route, Signature, TraceHashSize, hash_input,
};
use amigo_radio::{Access, Db, Dbm, Duration, Hertz, Instant, LoraParams, RadioConfig};
use amigo_sim::app::{Event, console, key_of};
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::node::{AirEvent, Boot, Link, NodeOut, SimNode, TxResult, TxTag};
use amigo_sim::{App, Channel, Check, NodeId, Stock, World, millis, secs};
use amigo_stock::Version;
use rand_chacha::ChaCha20Rng;

const MIXES: [&str; 3] = ["stock", "every second one ours", "ours"];

/// Whether the relay with this number is ours.
fn is_ours(mix: &str, i: usize) -> bool {
    mix == MIXES[2] || mix == MIXES[1] && i.is_multiple_of(2)
}

/// Repeaters that start some seconds apart, because each sends an advert soon after its start.
fn add_relays(w: &mut World, mix: &str, count: usize) -> Vec<NodeId> {
    (0..count)
        .map(|i| {
            let (start, name) = (secs(5 * i as u64), format!("R{i}"));
            match is_ours(mix, i) {
                true => w.add_later(start, &name, (0, 0), CoreNode::repeater()),
                false => w.add_later(start, &name, (0, 0), Stock::repeater(Version::Current)),
            }
        })
        .collect()
}

fn relay_key(w: &mut World, mix: &str, i: usize, node: NodeId) -> PublicKey {
    match is_ours(mix, i) {
        true => our_key(w, node, IdentitySlot::Relay),
        false => key_of(w, node),
    }
}

fn our_key(w: &mut World, node: NodeId, slot: IdentitySlot) -> PublicKey {
    w.node::<CoreNode>(node).public_key(slot)
}

fn our_contacts(w: &mut World, node: NodeId) -> Vec<ContactEntry> {
    let core = w.node::<CoreNode>(node).core();
    let rows = (0..=u8::MAX).filter_map(|row| core.contact(ContactRow(row)));
    rows.map(|(_, contact)| contact.clone()).collect()
}

/// The key, type and name of each contact of a MeshCore companion.
fn stock_contacts(w: &mut World, app: App) -> Vec<(PublicKey, u8, String)> {
    app.events(w);
    app.send(w, &[4]);
    w.run_for(secs(2));
    let events = app.events(w).into_iter();
    let contacts = events.filter_map(|(_, event)| match event {
        Event::Other(frame) if frame[0] == 3 => {
            let name = frame[100..132].split(|byte| *byte == 0).next().unwrap();
            Some((
                PublicKey(frame[1..33].try_into().unwrap()),
                frame[33],
                String::from_utf8(name.to_vec()).unwrap(),
            ))
        }
        _ => None,
    });
    contacts.collect()
}

/// The start of a key, as a repeater lists its neighbours.
fn short(key: &PublicKey) -> String {
    key.0[..4]
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect()
}

fn adverts_sent(w: &World, key: &PublicKey) -> Vec<NodeId> {
    let is_it = |frame: &[u8]| {
        let packet = Packet::parse(frame).unwrap();
        packet.payload_type == PayloadType::Advert && packet.payload.starts_with(&key.0)
    };
    let sent = w.sent().iter().filter(|sent| is_it(&sent.frame));
    sent.map(|sent| sent.node).collect()
}

#[test]
fn adverts_both_ways() {
    let w = &mut World::new(1);
    let person = w.add("Alice", (0, 0), Stock::companion(Version::Current));
    let hill = w.add_later(secs(5), "Hill", (0, 0), Stock::repeater(Version::Current));
    let sensor = w.add_later(secs(10), "Shed", (0, 0), Stock::sensor(Version::Current));
    // Its chat identity sends an advert by itself only with a timer.
    let both = CoreNode::combined().settings(|s| {
        s.relay = RelayMode::On;
        s.identities[0].advert_interval = 1;
    });
    let both = w.add_later(secs(15), "Both", (0, 0), both);
    // A sensor keeps no new contacts, unless it is told to.
    let ours = CoreNode::new(Profile::Sensor).settings(|s| s.auto_add = AutoAdd::ALL);
    let ours = w.add_later(secs(20), "Ours", (0, 0), ours);
    let app = App::open(w, person);
    w.run_for(secs(50));
    app.advert(w, false);
    w.run_for(secs(60));

    let stock = [
        (person, NodeType::CHAT),
        (hill, NodeType::REPEATER),
        (sensor, NodeType::SENSOR),
    ];
    let stock = stock.map(|(node, kind)| (key_of(w, node), kind));
    let ours = [
        (both, IdentitySlot::Endpoint, NodeType::CHAT),
        (both, IdentitySlot::Relay, NodeType::REPEATER),
        (ours, IdentitySlot::Endpoint, NodeType::SENSOR),
    ];
    let ours = ours.map(|(node, slot, kind)| (our_key(w, node, slot), kind));

    let known = our_contacts(w, both);
    for (key, kind) in stock.iter().chain(&ours[2..]) {
        let contact = known.iter().find(|contact| contact.key == *key);
        assert_eq!(contact.expect("it was heard").node_type, *kind);
    }
    assert_eq!(known.len(), 4, "none of our own");

    let known = stock_contacts(w, app);
    for (key, kind) in stock[1..].iter().chain(&ours) {
        let contact = known.iter().find(|(known, ..)| known == key);
        let (_, node_type, name) = contact.expect("it was heard");
        assert_eq!(*node_type, kind.bits());
        if ours.contains(&(*key, *kind)) {
            assert_eq!(*name, short(key));
        }
    }
    assert_eq!(known.len(), 5);
    let neighbours = console(w, hill, "neighbors");
    assert!(neighbours.contains(&short(&ours[1].0)), "{neighbours}");
    w.finish();
}

/// A flooded advert in a line of ten repeaters ends after the same one, whoever they are.
#[test]
fn advert_hop_limit() {
    for mix in MIXES {
        let w = &mut World::new(3);
        let line = add_relays(w, mix, 10);
        let alice = w.add("Alice", (0, 0), Stock::companion(Version::Current));
        let mut links: Vec<_> = line.windows(2).map(|pair| (pair[0], pair[1])).collect();
        links.push((alice, line[0]));
        w.only_links(&links);
        let app = App::open(w, alice);
        w.run_for(secs(80));
        app.advert(w, true);
        w.run_for(secs(60));
        let key = key_of(w, alice);
        let expected: Vec<_> = [alice].iter().chain(&line[..8]).copied().collect();
        assert_eq!(adverts_sent(w, &key), expected, "{mix}");
        w.finish();
    }
}

/// The repeaters that answer a search of a companion.
fn search(w: &mut World, app: App, request: DiscoverRequest) -> Vec<DiscoverResponse> {
    app.events(w);
    app.control_data(w, request.to_payload().unwrap().as_slice());
    w.run_for(secs(20));
    let events = app.events(w).into_iter();
    let answers = events.filter_map(|(_, event)| match event {
        Event::Other(frame) if frame[0] == 0x8E => DiscoverResponse::parse(&frame[4..]).ok(),
        _ => None,
    });
    answers.collect()
}

#[test]
fn discover_mixed() {
    for mix in MIXES {
        let w = &mut World::new(4);
        let relays = add_relays(w, mix, 5);
        let alice = w.add("Alice", (0, 0), Stock::companion(Version::Current));
        let app = App::open(w, alice);
        w.run_for(secs(60));
        let keys: Vec<_> = (0..5).map(|i| relay_key(w, mix, i, relays[i])).collect();

        let mut answers = 0;
        for tag in 1..=8 {
            let request = DiscoverRequest {
                short_key: false,
                types: 1 << NodeType::REPEATER.bits(),
                tag,
                since: Some(0),
            };
            for answer in search(w, app, request) {
                assert_eq!((answer.node_type, answer.tag), (NodeType::REPEATER, tag));
                let DiscoveredKey::Full(key) = answer.key else {
                    panic!("{answer:?}");
                };
                assert!(keys.contains(&key));
                answers += 1;
            }
            // Each answers 4 times in 2 minutes.
            w.run_for(secs(20));
        }
        // Some collide.
        assert!((28..=40).contains(&answers), "{mix}: {answers} of 40");

        // The last one is never ours, except where all are.
        if let Some(searcher) = (0..5).rev().find(|i| !is_ours(mix, *i)) {
            w.run_for(secs(120));
            console(w, relays[searcher], "neighbor.remove ");
            assert!(!console(w, relays[searcher], "neighbors").contains(':'));
            for _ in 0..3 {
                console(w, relays[searcher], "discover.neighbors");
                w.run_for(secs(20));
            }
            let found = console(w, relays[searcher], "neighbors");
            for (i, key) in keys.iter().enumerate().filter(|(i, _)| *i != searcher) {
                assert!(found.contains(&short(key)), "{mix} {i}: {found}");
            }
        }
        w.finish();
    }
}

fn is_trace(frame: &[u8]) -> bool {
    Packet::parse(frame).unwrap().payload_type == PayloadType::Trace
}

/// Two relays in a line, with a different signal at each hop there and back.
struct TraceLine {
    relays: Vec<NodeId>,
    hops: [(NodeId, NodeId, i16); 4],
}

impl TraceLine {
    fn new(w: &mut World, mix: &str, end: NodeId) -> TraceLine {
        let relays = add_relays(w, mix, 2);
        w.only_links(&[(end, relays[0]), (relays[0], relays[1])]);
        // Different also if the nodes do not send with the same power.
        let hops = [
            (end, relays[0], 133),
            (relays[0], relays[1], 135),
            (relays[1], relays[0], 137),
            (relays[0], end, 139),
        ];
        for (from, to, loss) in hops {
            w.loss_one_way(from, to, Db::from_whole(loss));
        }
        TraceLine { relays, hops }
    }

    /// Over the first relay to the second one and back over the first.
    fn route(&self, w: &mut World, mix: &str) -> [u8; 3] {
        [0, 1, 0].map(|i| relay_key(w, mix, i, self.relays[i]).0[0])
    }

    /// Checks who has sent the trace, and returns the signal at each hop and that of the last one.
    fn signals(&self, w: &World) -> Vec<u8> {
        let sent: Vec<_> = w
            .sent()
            .iter()
            .filter(|sent| is_trace(&sent.frame))
            .collect();
        assert!(
            sent.iter()
                .map(|sent| sent.node)
                .eq(self.hops.map(|hop| hop.0))
        );
        let snrs = self.hops.iter().zip(sent).map(|((.., loss), sent)| {
            let config = sent.config.unwrap();
            let noise = Channel::default().noise_floor(config.lora.bandwidth);
            (config.power - Db::from_whole(*loss) - noise).0 as u8
        });
        let snrs: Vec<u8> = snrs.collect();
        let different: BTreeSet<_> = snrs.iter().collect();
        assert_eq!(different.len(), 4, "{snrs:?}");
        snrs
    }
}

/// A companion traces over two relays and back over the first.
#[test]
fn trace_there_and_back() {
    for mix in MIXES {
        let w = &mut World::new(5);
        let alice = w.add("Alice", (0, 0), Stock::companion(Version::Current));
        let line = TraceLine::new(w, mix, alice);
        let app = App::open(w, alice);
        w.run_for(secs(40));
        let route = line.route(w, mix);
        app.events(w);
        w.take_sent();
        app.trace(w, 7, &route);
        w.run_for(secs(20));
        let events = app.events(w).into_iter();
        let traces: Vec<_> = events
            .filter_map(|(_, event)| match event {
                Event::Trace(trace) => Some(trace),
                _ => None,
            })
            .collect();
        let [trace] = &traces[..] else {
            panic!("{mix}: {traces:?}");
        };
        assert_eq!(trace[1..11], [3, 0, 7, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(trace[11..14], route);
        assert_eq!(trace[14..], line.signals(w), "{mix}");
        w.finish();
    }
}

// ---- Ours ask ----

fn ask(w: &mut World, node: NodeId, token: u32, from: IdentitySlot, body: Body<'_>) {
    let request = SendRequest {
        token: SendToken(token),
        from,
        to: Destination::Neighbours,
        body,
        options: SendOptions::default(),
    };
    CoreNode::give(w, node, amigo_core::Event::Send(request));
}

/// What one of ours got for an application: who got it, and the outcomes.
fn results(w: &mut World, node: NodeId) -> (Vec<Said>, Vec<(u32, String)>) {
    let (mut delivered, mut ended) = (Vec::new(), Vec::new());
    for (_, said) in CoreNode::said(w, node) {
        match said {
            Said::Delivered { .. } => delivered.push(said),
            Said::Ended { token, outcome } => ended.push((token.0, outcome)),
            _ => {}
        }
    }
    (delivered, ended)
}

/// The keys in the answers to searches that were on air, and who sent them.
fn answers_sent(w: &World) -> Vec<(NodeId, DiscoveredKey)> {
    let answer = |frame: &[u8]| {
        let packet = Packet::parse(frame).unwrap();
        let is_control = packet.payload_type == PayloadType::Control;
        let answer = is_control.then(|| DiscoverResponse::parse(packet.payload));
        answer?.ok().map(|answer| answer.key)
    };
    let sent = w.sent().iter();
    sent.filter_map(|sent| Some((sent.node, answer(&sent.frame)?)))
        .collect()
}

/// Both identities of ours search for repeaters. Only the repeater answers, not the sensor.
#[test]
fn our_search() {
    for mix in [MIXES[0], MIXES[2]] {
        for from in [IdentitySlot::Endpoint, IdentitySlot::Relay] {
            let w = &mut World::new(7);
            let hill = add_relays(w, mix, 1)[0];
            let sensor = match is_ours(mix, 0) {
                true => w.add("Shed", (0, 0), CoreNode::new(Profile::Sensor)),
                false => w.add("Shed", (0, 0), Stock::sensor(Version::Current)),
            };
            let ours = CoreNode::combined().settings(|s| {
                s.relay = RelayMode::On;
                s.auto_add = AutoAdd::ALL;
            });
            let ours = w.add("Ours", (0, 0), ours);
            w.only_links(&[(ours, hill), (ours, sensor)]);
            w.run_for(secs(40));
            results(w, ours);
            w.take_sent();

            let types = 1 << NodeType::REPEATER.bits();
            ask(w, ours, 1, from, Body::Discover { types });
            w.run_for(secs(20));
            let key = relay_key(w, mix, 0, hill);
            assert_eq!(answers_sent(w), [(hill, DiscoveredKey::Full(key))]);
            let (delivered, ended) = results(w, ours);
            assert_eq!(delivered.len(), 1, "{mix} {from:?}");
            assert_eq!(ended, [(1, "Sent".to_owned())]);
            w.finish();
        }
    }
}

/// Our trace comes back over two relays. One to a relay that is not there ends without an answer.
#[test]
fn our_trace() {
    for mix in MIXES {
        let w = &mut World::new(8);
        let ours = w.add("Ours", (0, 0), CoreNode::companion());
        let line = TraceLine::new(w, mix, ours);
        w.run_for(secs(40));
        let route = line.route(w, mix);
        results(w, ours);
        w.take_sent();
        let hash_size = TraceHashSize::One;
        let trace = |route| Body::Trace { route, hash_size };
        ask(w, ours, 1, IdentitySlot::Endpoint, trace(&route));
        w.run_for(secs(20));

        let signals = line.signals(w);
        let last = w.sent().iter().rfind(|sent| is_trace(&sent.frame)).unwrap();
        let on_air = Packet::parse(&last.frame).unwrap();
        assert_eq!(on_air.trace_snrs(), Some(&signals[..3]), "{mix}");
        let (delivered, ended) = results(w, ours);
        assert_eq!(delivered.len(), 1, "{mix}");
        assert_eq!(ended, [(1, "Replied".to_owned())]);

        let nobody = (1..=u8::MAX).find(|hash| !route.contains(hash)).unwrap();
        ask(w, ours, 2, IdentitySlot::Endpoint, trace(&[nobody]));
        w.run_for(secs(20));
        let nothing = (vec![], vec![(2, "Failed(NoReply)".to_owned())]);
        assert_eq!(results(w, ours), nothing, "{mix}");
        w.finish();
    }
}

// ---- Invented nodes ----

/// Sends adverts of nodes that do not exist, each with a good signature.
struct Inventor {
    every: Duration,
    left: u32,
    next: Option<Instant>,
    clock: u32,
    keys: Option<ChaCha20Rng>,
}

impl Inventor {
    fn new(count: u32, every: Duration) -> Self {
        Self {
            every,
            left: count,
            next: None,
            clock: 0,
            keys: None,
        }
    }

    fn invent(&mut self) -> Vec<u8> {
        let keys = self.keys.as_mut().expect("it has started");
        let keys = std::iter::repeat_with(|| IdentityKeys::try_create(keys, None));
        let keys = keys.flatten().next().expect("it tries until it has one");
        let kind = match self.left % 2 {
            0 => NodeType::CHAT,
            _ => NodeType::REPEATER,
        };
        let data = AdvertData {
            node_type: kind,
            position: None,
            feature_1: None,
            feature_2: None,
            name: b"nobody",
        };
        let data = data.encode().unwrap();
        let message = hash_input::advert_message(keys.public(), self.clock, data.as_slice());
        let signature: Signature = keys.sign(&[message.unwrap().as_slice()]);
        let advert = Advert::new(*keys.public(), self.clock, signature, data.as_slice());
        let payload = advert.unwrap().to_payload().unwrap();
        let path = PathRef::empty(PathHashSize::One);
        let packet = Packet::new(Route::Direct, PayloadType::Advert, path, payload.as_slice());
        let mut frame = [0; 255];
        let len = packet.unwrap().write(&mut frame).unwrap();
        frame[..len].to_vec()
    }
}

impl SimNode for Inventor {
    fn boot(&mut self, now: Instant, boot: &Boot<'_>, out: &mut NodeOut) {
        self.clock = boot.unix_time;
        self.keys = Some(boot.seed.chacha("invented"));
        self.next = Some(now + self.every);
        out.configure(RadioConfig {
            frequency: Hertz(869_618_000),
            lora: LoraParams {
                bandwidth: Hertz(62_500),
                sf: 8,
                cr: 5,
            },
            power: Dbm::from_whole(10),
            cad: true,
            int_thresh: 0,
            rx_boosted: true,
            fem_rx_gain: true,
            recalibrate_every: None,
        });
    }

    fn on_radio(&mut self, _now: Instant, _link: Link, event: AirEvent<'_>, out: &mut NodeOut) {
        let (tag, result) = match event {
            AirEvent::TxDone(tag) => (tag, TxResult::Sent),
            AirEvent::TxFailed(tag) => (tag, TxResult::Failed),
            AirEvent::ChannelBusy(tag) => (tag, TxResult::Busy),
            _ => return,
        };
        out.tx_result(tag, result);
    }

    fn run(&mut self, now: Instant, out: &mut NodeOut) {
        if self.next.is_none_or(|next| next > now) {
            return;
        }
        let frame = self.invent();
        let tag = TxTag(self.left.into());
        out.transmit(Link::Radio, tag, frame, Access::Force);
        self.left -= 1;
        self.next = (self.left > 0).then_some(now + self.every);
    }

    fn next_wake(&self) -> Option<Instant> {
        self.next
    }

    /// It has no tables, and no program like that of a real node.
    fn cannot_report(&self) -> &'static [Check] {
        &[Check::K4, Check::K8]
    }
}

#[test]
fn invented_nodes() {
    let w = &mut World::new(6);
    let friends: Vec<ContactEntry> = (1..=20)
        .map(|byte| {
            let key = PublicKey([byte; 32]);
            let mut friend = ContactEntry::new(key, NodeType::CHAT, EpochSecs(byte.into()));
            friend.flags = match byte % 2 {
                0 => ContactFlags::IN_USE,
                _ => ContactFlags::FAVOURITE,
            };
            friend
        })
        .collect();
    let ours = CoreNode::combined().settings(|s| s.relay = RelayMode::On);
    let ours = friends.iter().cloned().fold(ours, CoreNode::contact);
    let ours = w.add("Ours", (0, 0), ours);
    let inventor = w.add("Inventor", (0, 0), Inventor::new(1000, millis(2500)));
    w.switch_off(
        Check::K7,
        "the one who invents nodes does not care about airtime",
    );
    w.run_for(secs(2600));
    assert_eq!(
        w.take_sent()
            .iter()
            .filter(|sent| sent.node == inventor)
            .count(),
        1000
    );

    let known = our_contacts(w, ours);
    for friend in &friends {
        let found = known.iter().find(|contact| contact.key == friend.key);
        assert_eq!(found, Some(friend));
    }
    assert_eq!(known.len(), 200, "the table is full");
    // Still at work: a real node is heard.
    let hill = w.add("Hill", (0, 0), Stock::repeater(Version::Current));
    w.run_for(secs(60));
    let key = key_of(w, hill);
    assert!(
        our_contacts(w, ours)
            .iter()
            .any(|contact| contact.key == key)
    );
    w.finish();
}

// ---- With the contents of deliveries ----

/// Five answers to one search are five deliveries, and so are those to the next one.
#[test]
fn our_search_with_many_answers() {
    for mix in MIXES {
        let w = &mut World::new(10);
        add_relays(w, mix, 5);
        let ours = w.add("Ours", (0, 0), CoreNode::companion());
        w.run_for(secs(60));
        results(w, ours);
        let mut all = 0;
        // Before the repeaters send their next adverts.
        for token in 1..=3 {
            w.take_sent();
            let types = 1 << NodeType::REPEATER.bits();
            ask(
                w,
                ours,
                token,
                IdentitySlot::Endpoint,
                Body::Discover { types },
            );
            w.run_for(secs(18));
            assert_eq!(answers_sent(w).len(), 5, "{mix}");
            let (delivered, ended) = results(w, ours);
            assert_eq!(ended, [(token, "Sent".to_owned())]);
            all += delivered.len();
        }
        // Some collide.
        assert!((10..=15).contains(&all), "{mix}: {all} of 15");
        w.finish();
    }
}

/// The signal at each hop is delivered, for each of two traces.
#[test]
fn our_trace_delivers_the_signals() {
    for mix in MIXES {
        let w = &mut World::new(11);
        let ours = w.add("Ours", (0, 0), CoreNode::companion());
        let line = TraceLine::new(w, mix, ours);
        w.run_for(secs(40));
        let route = line.route(w, mix);
        results(w, ours);
        for token in 1..=2 {
            w.take_sent();
            let hash_size = TraceHashSize::One;
            let trace = Body::Trace {
                route: &route,
                hash_size,
            };
            ask(w, ours, token, IdentitySlot::Endpoint, trace);
            w.run_for(secs(20));
            let signals = line.signals(w);
            let (delivered, ended) = results(w, ours);
            let [Said::Delivered { text, .. }] = &delivered[..] else {
                panic!("{delivered:?}");
            };
            assert_eq!(*text, signals, "{mix}");
            assert_eq!(ended, [(token, "Replied".to_owned())]);
        }
        w.finish();
    }
}

/// A sensor keeps no new contacts by default, and tells its application of each advert.
#[test]
fn adverts_reach_the_application() {
    for mix in [MIXES[0], MIXES[2]] {
        let w = &mut World::new(12);
        add_relays(w, mix, 3);
        // Its own first advert must not hide one of theirs.
        let ours = w.add_later(secs(2), "Ours", (0, 0), CoreNode::new(Profile::Sensor));
        w.run_for(secs(60));
        assert!(our_contacts(w, ours).is_empty());
        assert_eq!(results(w, ours).0.len(), 3, "{mix}");
        w.finish();
    }
}
