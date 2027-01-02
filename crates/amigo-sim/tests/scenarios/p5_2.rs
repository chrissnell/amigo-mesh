//! Messages held for nodes that sleep most of the time.

use std::collections::BTreeMap;

use amigo_core::event::{Body, Destination, RouteChoice, SendOptions, SendRequest};
use amigo_core::settings::AutoAdd;
use amigo_core::types::{ContactEntry, EpochSecs, IdentityKeys, IdentitySlot, Port, SendToken};
use amigo_core::{Event, Trust};
use amigo_proto::{NodeType, PublicKey};
use amigo_radio::{Duration, Instant};
use amigo_sim::app::{console_expect, key_of};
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
            node,
            key,
            cycles: 0,
            awake: vec![],
        }
    }

    /// One window, and then sleep.
    fn cycle(&mut self, w: &mut World) {
        let start = w.now();
        w.fault(self.node, Fault::Wake);
        self.cycles += 1;
        advertise(w, self.node, 1000 + self.cycles);
        let mut quiet_since = w.now();
        while w.now().since(quiet_since) < WINDOW {
            w.run_for(secs(1));
            let last = w.sent().iter().rfind(|sent| sent.node == self.node);
            quiet_since = last.map_or(quiet_since, |sent| sent.at.max(quiet_since));
        }
        w.fault(self.node, Fault::Sleep);
        self.awake.push((start, w.now()));
        w.run_for((start + CYCLE).since(w.now()));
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

/// On links that lose packets, a message waits for the next window. Commands are still carried
/// out once at most.
#[test]
fn held_messages_over_bad_links() {
    let (mut delivered, mut windows) = (0, 0);
    for seed in 1..=5 {
        let w = &mut World::new(seed);
        let mut sleeper = Sleeper::new(w, 100_000);
        let (base, key) = (sleeper.base, sleeper.key);
        let mut carried_out = BTreeMap::new();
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
                if let Said::Delivered {
                    text,
                    trust: Trust::Signed,
                    ..
                } = said
                {
                    *carried_out.entry(text).or_insert(0) += 1;
                }
            }
            for (token, outcome) in outcomes(w, base) {
                assert_eq!(ended.insert(token, outcome), None, "two outcomes");
            }
        }
        assert!(
            carried_out.values().all(|times| *times == 1),
            "{carried_out:?}"
        );
        // A text may always be tried again. A command that got no answer may not.
        for (token, outcome) in &ended {
            let expected: &[_] = match token % 2 {
                1 => &["Delivered"],
                _ => &["Delivered", "Failed(NoReply)"],
            };
            assert!(expected.contains(&outcome.as_str()), "{ended:?}");
        }
        delivered += ended.values().filter(|end| *end == "Delivered").count();
        windows += sleeper.cycles;
        w.finish();
    }
    let result = format!("{delivered} of 40 delivered in {windows} windows");
    assert!(delivered >= 30, "{result}");
    // Or none had to wait for another one, and this tests nothing.
    assert!(windows > 5, "{result}");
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
