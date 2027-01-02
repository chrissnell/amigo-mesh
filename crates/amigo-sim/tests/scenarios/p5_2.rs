//! Messages held for nodes that sleep most of the time.

use std::collections::BTreeMap;

use amigo_core::event::{Body, Destination, RouteChoice, SendOptions, SendRequest};
use amigo_core::settings::AutoAdd;
use amigo_core::types::{ContactEntry, EpochSecs, IdentityKeys, IdentitySlot, Port, SendToken};
use amigo_core::{Event, Trust};
use amigo_proto::{NodeType, PublicKey};
use amigo_radio::{Duration, Instant};
use amigo_sim::app::{App, Event as AppEvent, console_expect, key_of};
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::{Fault, NodeId, Stock, World, secs};
use amigo_stock::Version;

const V: Version = Version::Current;
const PORT: Port = Port(20);
const CYCLE: Duration = secs(120);
/// How long a node listens after its last transmission before it sleeps again.
const WINDOW: Duration = secs(10);
const LIMIT: Duration = secs(3600);

fn our_keys(i: u8) -> IdentityKeys {
    let mut private = [0x40; 64];
    private[2] = i;
    IdentityKeys::from_private(&private).unwrap()
}

/// A companion that sends no advert by itself, and has this contact.
fn companion(i: u8, contact: PublicKey, kind: NodeType) -> CoreNode {
    CoreNode::companion()
        .settings(|s| {
            s.auto_add = AutoAdd::NONE;
            for identity in &mut s.identities {
                (identity.advert_interval, identity.flood_advert_interval) = (0, 0);
            }
        })
        .key(IdentitySlot::Endpoint, our_keys(i))
        .contact(ContactEntry::new(contact, kind, EpochSecs(0)))
}

fn hold(w: &mut World, from: NodeId, to: PublicKey, token: u32, body: Body<'_>) {
    let options = SendOptions {
        hold: true,
        deadline: Some(LIMIT),
        ..SendOptions::default()
    };
    send(w, from, to, token, body, options);
}

fn send(
    w: &mut World,
    from: NodeId,
    to: PublicKey,
    token: u32,
    body: Body<'_>,
    options: SendOptions<'_>,
) {
    let request = SendRequest {
        token: SendToken(token),
        from: IdentitySlot::Endpoint,
        to: Destination::Contact(to),
        body,
        options,
    };
    CoreNode::give(w, from, Event::Send(request));
}

fn advertise(w: &mut World, node: NodeId, token: u32) {
    let request = SendRequest {
        token: SendToken(token),
        from: IdentitySlot::Endpoint,
        to: Destination::Neighbours,
        body: Body::Advert,
        options: SendOptions {
            route: RouteChoice::Flood,
            ..SendOptions::default()
        },
    };
    CoreNode::give(w, node, Event::Send(request));
}

/// How each send ended.
fn outcomes(w: &mut World, node: NodeId) -> Vec<(u32, String)> {
    let said = CoreNode::said(w, node).into_iter();
    said.filter_map(|(_, said)| match said {
        Said::Ended { token, outcome } => Some((token.0, outcome)),
        _ => None,
    })
    .collect()
}

/// A base, one of MeshCore's repeaters, and a node that wakes once in each cycle, says so, listens
/// for a short time, and sleeps again.
struct Sleeper {
    base: NodeId,
    relay: NodeId,
    node: NodeId,
    key: PublicKey,
    cycles: u32,
    /// When it was awake.
    awake: Vec<(Instant, Instant)>,
}

impl Sleeper {
    fn new(w: &mut World, losses: u32) -> Self {
        let [base_key, key] = [1, 2].map(|i| *our_keys(i).public());
        let base = w.add("Base", (0, 0), companion(1, key, NodeType::CHAT));
        let relay = w.add("Relay", (0, 0), Stock::repeater(V));
        let node = companion(2, base_key, NodeType::CHAT).signer(base_key);
        let node = w.add("Sleeper", (0, 0), node);
        w.only_links(&[(base, relay), (relay, node)]);
        w.losses(base, relay, losses);
        w.losses(relay, node, losses);
        w.run_for(secs(60));
        // Its adverts come every 2 minutes, just when the node wakes.
        console_expect(w, relay, "set advert.interval 0", "OK");
        let room = Event::PortRoom {
            port: PORT,
            room: Some(8),
            signed_only: false,
        };
        CoreNode::give(w, node, room);
        w.fault(node, Fault::Sleep);
        outcomes(w, base);
        outcomes(w, node);
        w.take_sent();
        Self {
            base,
            relay,
            node,
            key,
            cycles: 0,
            awake: vec![],
        }
    }

    /// One window, and then sleep.
    fn cycle(&mut self, w: &mut World) {
        self.cycle_with(w, Lost::Nothing);
    }

    fn cycle_with(&mut self, w: &mut World, lost: Lost) {
        let start = w.now();
        if lost == Lost::Messages {
            w.cut_one_way(self.base, self.relay);
        }
        w.fault(self.node, Fault::Wake);
        self.cycles += 1;
        advertise(w, self.node, 1000 + self.cycles);
        let mut quiet_since = w.now();
        let mut is_cut = false;
        while w.now().since(quiet_since) < WINDOW {
            w.run_for(Duration::from_millis(100));
            let mut by_base = w.sent().iter().rev().filter(|sent| sent.node == self.base);
            if lost == Lost::Answers && !is_cut && by_base.any(|sent| sent.at >= start) {
                w.cut_one_way(self.relay, self.base);
                is_cut = true;
            }
            let last = w.sent().iter().rfind(|sent| sent.node == self.node);
            quiet_since = last.map_or(quiet_since, |sent| sent.at.max(quiet_since));
        }
        w.fault(self.node, Fault::Sleep);
        self.awake.push((start, w.now()));
        w.run_for((start + CYCLE).since(w.now()));
        w.restore(self.base, self.relay);
    }

    /// What it was given since the last call.
    fn got(&self, w: &mut World) -> Vec<Vec<u8>> {
        let said = CoreNode::said(w, self.node).into_iter();
        said.filter_map(|(_, said)| match said {
            Said::Delivered { text, .. } => Some(text),
            _ => None,
        })
        .collect()
    }
}

/// What does not arrive in a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lost {
    Nothing,
    Messages,
    /// After the base has heard the node.
    Answers,
}

const fn signed(bytes: &[u8]) -> Body<'_> {
    Body::Signed {
        port: PORT,
        bytes,
        want_reply: false,
    }
}

const fn data(bytes: &[u8]) -> Body<'_> {
    Body::Port {
        port: PORT,
        bytes,
        want_reply: false,
    }
}

/// Every message arrives in the window after it was written, and nothing is sent to a node that
/// sleeps.
#[test]
fn held_reaches_node_awake_once_per_cycle() {
    for seed in 1..=5 {
        let w = &mut World::new(seed);
        let mut sleeper = Sleeper::new(w, 0);
        let (base, key) = (sleeper.base, sleeper.key);
        for i in 0..6_u8 {
            let token = u32::from(i) * 2;
            let bytes = [b'0' + i];
            let command = Body::Signed {
                port: PORT,
                bytes: &bytes,
                want_reply: false,
            };
            hold(w, base, key, token, command);
            hold(w, base, key, token + 1, Body::Text(&bytes));
            w.run_for(secs(30));
            assert_eq!(outcomes(w, base), []);

            sleeper.cycle(w);
            let delivered = [token, token + 1].map(|token| (token, "Delivered".to_owned()));
            assert_eq!(outcomes(w, base), delivered, "seed {seed}, cycle {i}");
            let said = CoreNode::said(w, sleeper.node).into_iter();
            let got: Vec<_> = said
                .filter_map(|(_, said)| match said {
                    Said::Delivered { text, trust, .. } => Some((text, trust)),
                    _ => None,
                })
                .collect();
            let bytes = bytes.to_vec();
            assert_eq!(
                got,
                [(bytes.clone(), Trust::Signed), (bytes, Trust::Contact)]
            );
        }
        let from_base = w.sent().iter().filter(|sent| sent.node == base);
        for sent in from_base {
            let in_window = |(start, end): &(Instant, Instant)| (*start..*end).contains(&sent.at);
            assert!(sleeper.awake.iter().any(in_window), "at {:?}", sent.at);
        }
        w.finish();
    }
}

/// On links that lose packets, a message waits for the next window. All arrive in the end, and
/// each of them once.
#[test]
fn held_messages_over_bad_links() {
    let (mut delivered, mut windows) = (0, 0);
    for seed in 1..=5 {
        let w = &mut World::new(seed);
        let mut sleeper = Sleeper::new(w, 100_000);
        let (base, key) = (sleeper.base, sleeper.key);
        let mut arrived = BTreeMap::new();
        let mut ended = BTreeMap::new();
        for i in 0..4_u8 {
            let token = u32::from(i) * 2;
            let bytes = [b'0' + i];
            let command = Body::Signed {
                port: PORT,
                bytes: &bytes,
                want_reply: false,
            };
            hold(w, base, key, token, command);
            hold(w, base, key, token + 1, Body::Text(&bytes));
        }
        while ended.len() < 8 {
            sleeper.cycle(w);
            for (_, said) in CoreNode::said(w, sleeper.node) {
                if let Said::Delivered { text, trust, .. } = said {
                    *arrived.entry((text, trust == Trust::Signed)).or_insert(0) += 1;
                }
            }
            for (token, outcome) in outcomes(w, base) {
                assert_eq!(ended.insert(token, outcome), None, "two outcomes");
            }
        }
        assert_eq!(arrived.len(), 8, "{arrived:?}");
        assert!(arrived.values().all(|times| *times == 1), "{arrived:?}");
        assert!(ended.values().all(|end| end == "Delivered"), "{ended:?}");
        delivered += ended.len();
        windows += sleeper.cycles;
        w.finish();
    }
    let result = format!("{delivered} of 40 delivered in {windows} windows");
    assert_eq!(delivered, 40, "{result}");
    println!("{result}");
    // Or none had to wait for another one, and this tests nothing.
    assert!(windows > 5, "{result}");
}

/// All answers of one window are lost. In the next one the node knows the message again.
#[test]
fn held_message_arrives_once_if_its_answers_are_lost() {
    for body in [signed(b"open"), data(b"open"), Body::Text(b"open")] {
        let w = &mut World::new(1);
        let mut sleeper = Sleeper::new(w, 0);
        hold(w, sleeper.base, sleeper.key, 1, body);
        sleeper.cycle_with(w, Lost::Answers);
        assert_eq!(sleeper.got(w), [b"open"], "{body:?}");
        assert_eq!(outcomes(w, sleeper.base), [], "{body:?}");
        sleeper.cycle(w);
        assert_eq!(sleeper.got(w), [] as [Vec<u8>; 0], "{body:?}");
        let delivered = [(1, "Delivered".to_owned())];
        assert_eq!(outcomes(w, sleeper.base), delivered, "{body:?}");
        w.finish();
    }
}

/// A command that is not held goes between two windows of a held one, and has a higher number. The
/// held one then ends, and never gets a new number. The reason is the same whether it was carried
/// out in the first window or never arrived, because nobody can tell.
#[test]
fn held_command_after_a_later_one() {
    for (lost, times) in [(Lost::Answers, 1), (Lost::Messages, 0)] {
        let w = &mut World::new(1);
        let mut sleeper = Sleeper::new(w, 0);
        let (base, key) = (sleeper.base, sleeper.key);
        hold(w, base, key, 1, signed(b"first"));
        sleeper.cycle_with(w, lost);
        assert_eq!(sleeper.got(w), vec![b"first".to_vec(); times], "{lost:?}");
        assert_eq!(outcomes(w, base), []);

        w.fault(sleeper.node, Fault::Wake);
        send(w, base, key, 2, signed(b"second"), SendOptions::default());
        w.run_for(secs(60));
        assert_eq!(sleeper.got(w), [b"second"], "{lost:?}");
        let ended = outcomes(w, base);
        assert_eq!(ended[0], (2, "Delivered".to_owned()), "{lost:?}");
        assert_eq!((ended.len(), ended[1].0), (2, 1), "{lost:?}");
        assert!(ended[1].1.starts_with("Failed(Stale"), "{ended:?}");

        sleeper.cycle(w);
        assert_eq!(sleeper.got(w), [] as [Vec<u8>; 0], "{lost:?}");
        w.finish();
    }
}

/// The same with data. It has no number and no signature, so the node says nothing to data that is
/// older than the last, and the held one ends when its time is up.
#[test]
fn held_data_after_later_data() {
    let w = &mut World::new(1);
    let mut sleeper = Sleeper::new(w, 0);
    let (base, key) = (sleeper.base, sleeper.key);
    hold(w, base, key, 1, data(b"first"));
    sleeper.cycle_with(w, Lost::Messages);
    w.fault(sleeper.node, Fault::Wake);
    send(w, base, key, 2, data(b"second"), SendOptions::default());
    w.run_for(secs(60));
    assert_eq!(sleeper.got(w), [b"second"]);
    assert_eq!(outcomes(w, base), [(2, "Delivered".to_owned())]);
    sleeper.cycle(w);
    w.run_for(LIMIT);
    assert_eq!(sleeper.got(w), [] as [Vec<u8>; 0]);
    assert_eq!(outcomes(w, base), [(1, "Failed(Expired)".to_owned())]);
    w.finish();
}

/// MeshCore's companion never looks whether it has a text already
/// (`BaseChatMesh.cpp:251`, `companion_radio/MyMesh.cpp:527-531`). It gives every attempt to its
/// app, and only the time shows that they are one text. The attempt byte is no trouble, also after
/// the longest text.
#[test]
fn held_text_to_sleeping_stock_companion() {
    let w = &mut World::new(1);
    let bob = w.add("Bob", (0, 0), Stock::companion(V));
    let relay = w.add("Relay", (0, 0), Stock::repeater(V));
    let key = key_of(w, bob);
    let base = w.add("Base", (0, 0), companion(1, key, NodeType::CHAT));
    w.only_links(&[(base, relay), (relay, bob)]);
    w.run_for(secs(60));
    console_expect(w, relay, "set advert.interval 0", "OK");
    let app = App::open(w, bob);
    advertise(w, base, 100);
    w.run_for(secs(30));
    outcomes(w, base);
    app.events(w);
    let times = |w: &mut World| -> Vec<u32> {
        let events = app.events(w).into_iter();
        events
            .filter_map(|(_, event)| match event {
                AppEvent::Text { time, text, .. } => {
                    assert_eq!(text, [b'x'; 160]);
                    Some(time)
                }
                _ => None,
            })
            .collect()
    };

    hold(w, base, key, 1, Body::Text(&[b'x'; 160]));
    w.take_sent();
    app.advert(w, true);
    while w.sent().iter().all(|sent| sent.node != base) {
        w.run_for(Duration::from_millis(100));
    }
    w.cut_one_way(relay, base);
    w.run_for(secs(100));
    let first = times(w);
    assert!(!first.is_empty());
    assert_eq!(outcomes(w, base), []);

    w.restore(relay, base);
    w.fault(bob, Fault::Sleep);
    w.run_for(secs(300));
    w.fault(bob, Fault::Wake);
    app.advert(w, true);
    w.run_for(secs(60));
    let second = times(w);
    assert!(!second.is_empty());
    assert!(first.iter().chain(&second).all(|time| *time == first[0]));
    assert_eq!(outcomes(w, base), [(1, "Delivered".to_owned())]);
    w.finish();
}

/// MeshCore's server refuses a request that is not newer than the last one. The held request is
/// written first and goes second, and is answered, because it gets its time when it goes.
#[test]
fn held_request_to_sleeping_stock_server() {
    const STATUS: Body<'_> = Body::Request {
        kind: 1,
        bytes: &[],
    };
    let once = |hold| SendOptions {
        hold,
        attempts: 1,
        deadline: Some(LIMIT),
        ..SendOptions::default()
    };
    let replied = |token: u32| (token, "Replied".to_owned());
    let w = &mut World::new(1);
    let server = w.add("Server", (0, 0), Stock::repeater(V));
    let key = key_of(w, server);
    let base = w.add("Base", (0, 0), companion(1, key, NodeType::REPEATER));
    w.only_links(&[(server, base)]);
    w.run_for(secs(20));
    console_expect(w, server, "set advert.interval 0", "OK");
    let login = Body::Login {
        password: b"password",
    };
    send(w, base, key, 1, login, once(false));
    w.run_for(secs(20));
    assert_eq!(outcomes(w, base), [replied(1)]);

    send(w, base, key, 2, STATUS, once(true));
    w.run_for(secs(30));
    assert_eq!(outcomes(w, base), []);
    // The answer to this one shows that the server is awake.
    send(w, base, key, 3, STATUS, once(false));
    w.run_for(secs(20));
    assert_eq!(outcomes(w, base), [replied(3), replied(2)]);

    // So does its advert.
    w.fault(server, Fault::Sleep);
    send(w, base, key, 4, STATUS, once(true));
    w.run_for(secs(300));
    w.fault(server, Fault::Wake);
    w.run_for(secs(10));
    assert_eq!(outcomes(w, base), []);
    console_expect(w, server, "advert", "OK");
    w.run_for(secs(20));
    assert_eq!(outcomes(w, base), [replied(4)]);
    w.finish();
}
