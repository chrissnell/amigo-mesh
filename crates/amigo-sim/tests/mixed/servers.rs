//! What a person with MeshCore's companion can ask a repeater and a sensor, as admin and with less rights.

use amigo_core::Event as CoreEvent;
use amigo_core::event::{BoardState, Category, Reading, TelemetryUpdate};
use amigo_proto::{NodeType, PublicKey};
use amigo_sim::app::{Event, key_of};
use amigo_sim::core_node::CoreNode;
use amigo_sim::{App, Stock, World, secs};
use amigo_stock::Version;

use crate::mesh::{Mix, Relay, mixes, mixes_of_versions, run_all, swaps};
use crate::people::{add_contact, ask, reply};

const ADMIN: &str = "top secret";
const GUEST: &str = "visitor";
const READER: &str = "readonly";

const STATUS: &[u8] = &[1];
const TELEMETRY: &[u8] = &[3, 0];
const ACCESS: &[u8] = &[5, 0, 0];
/// All, the newest first, with 4 bytes of each key, and 4 random bytes.
const NEIGHBOURS: &[u8] = &[6, 0, 20, 0, 0, 0, 4, 1, 2, 3, 4];
const OWNER: &[u8] = &[7];

/// Alice - R0 - server.
struct Line {
    alice: App,
    relay: Relay,
    server: Relay,
    key: PublicKey,
}

impl Line {
    fn new(w: &mut World, mix: &Mix, kind: NodeType) -> Line {
        let relay = mix.repeater(w, 0);
        let server = if kind == NodeType::SENSOR {
            mix.sensor(w, 1, "Server")
        } else {
            mix.repeater(w, 1)
        };
        let alice = mix.companion(w, "Alice");
        w.only_links(&[(alice, relay.node), (relay.node, server.node)]);
        w.run_for(secs(40));
        relay.quiet(w);
        for (line, answer) in [
            (&format!("password {ADMIN}")[..], "password now"),
            (&format!("set guest.password {GUEST}"), "OK"),
            ("set name Peak", "OK"),
            ("set advert.interval 0", "OK"),
        ] {
            server.expect(w, line, answer);
        }
        if server.ours.is_some() {
            let board = BoardState {
                battery_millivolts: Some(3987),
                ..BoardState::default()
            };
            CoreNode::give(w, server.node, CoreEvent::Board(board));
            let update = TelemetryUpdate::Set {
                channel: 2,
                reading: Reading::Temperature(21.5),
                category: Category::Environment,
                max_age: None,
            };
            CoreNode::give(w, server.node, CoreEvent::Telemetry(update));
        } else {
            let node = w.node::<Stock>(server.node).inner();
            node.set_battery(3987);
            assert!(node.set_sensor(2, 103, [21.5, 0.0, 0.0]));
        }
        let key = server.key(w);
        let alice = App::open(w, alice);
        add_contact(w, alice, &key, kind);
        Line {
            alice,
            relay,
            server,
            key,
        }
    }

    fn logs_in(&self, w: &mut World, password: &str) -> bool {
        let act = |w: &mut World| self.alice.log_in(w, &self.key, password);
        let accepted =
            |event| matches!(event, Event::LoggedIn(key) if self.key.0.starts_with(&key));
        ask(w, self.alice, act, |event| accepted(event).then_some(())).is_some()
    }

    fn request(&self, w: &mut World, request: &[u8]) -> Option<Vec<u8>> {
        let frame = [&[50], &self.key.0[..], request].concat();
        let answer = |event| match event {
            // Without the tag.
            Event::Other(frame) if frame[0] == 0x8C => Some(frame[6..].to_vec()),
            _ => None,
        };
        ask(w, self.alice, |w| self.alice.send(w, &frame), answer)
    }
}

/// What the answers say, without what differs from one minute to the next.
#[derive(Debug, PartialEq)]
struct Answers {
    telemetry: Option<Vec<u8>>,
    access: Option<Vec<u8>>,
    /// The length, and the battery.
    status: Option<(usize, [u8; 2])>,
    /// The counts, and the signal. The key is that of the relay.
    neighbours: Option<(Vec<u8>, u8)>,
    owner: Option<String>,
}

fn all_answers(w: &mut World, line: &Line) -> Answers {
    let status = line.request(w, STATUS);
    let near = line.relay.key(w);
    let neighbours = line.request(w, NEIGHBOURS).map(|list| {
        assert_eq!(list[4..8], near.0[..4]);
        (list[..4].to_vec(), list[12])
    });
    let owner = line.request(w, OWNER).map(|owner| {
        let owner = String::from_utf8(owner).unwrap();
        // The first line is the version of the program.
        // After it come zeros, up to a whole block of the encryption.
        let rest = owner.split_once('\n').unwrap().1;
        rest.trim_end_matches('\0').to_owned()
    });
    Answers {
        telemetry: line.request(w, TELEMETRY),
        access: line.request(w, ACCESS),
        status: status.map(|status| (status.len(), [status[0], status[1]])),
        neighbours,
        owner,
    }
}

fn as_admin(w: &mut World, mix: &Mix, kind: NodeType) -> Answers {
    let line = Line::new(w, mix, kind);
    line.relay.tell(w, "advert.zerohop");
    w.run_for(secs(10));
    assert!(!line.logs_in(w, "a guess"));
    assert_eq!(line.request(w, TELEMETRY), None, "she is a stranger");
    assert!(line.logs_in(w, ADMIN));
    let answers = all_answers(w, &line);
    let alice = key_of(w, line.alice.node());
    assert!(answers.access.as_ref().unwrap().starts_with(&alice.0[..6]));
    let telemetry = answers.telemetry.as_ref().unwrap();
    assert!(telemetry.starts_with(&[1, 116, 1, 142, 2, 103, 0, 215]));
    // MeshCore's sensor does not know the others.
    assert_eq!(answers.status.is_some(), kind == NodeType::REPEATER);
    assert_eq!(answers.neighbours.is_some(), kind == NodeType::REPEATER);
    w.finish();
    answers
}

#[test]
fn an_admin_asks_a_repeater() {
    run_all(
        mixes_of_versions(&swaps(2)),
        |w, mix| as_admin(w, mix, NodeType::REPEATER),
        |stock, other| assert_eq!(stock, other),
    );
}

#[test]
fn an_admin_asks_a_sensor() {
    run_all(
        mixes_of_versions(&swaps(2)),
        |w, mix| as_admin(w, mix, NodeType::SENSOR),
        |stock, other| assert_eq!(stock, other),
    );
}

/// Somebody who may only read, and then a guest. MeshCore's previous version has no password for the first. Each has an identity of its own, as the rights of a known
/// client do not become less.
fn with_less_rights(w: &mut World, mix: &Mix, kind: NodeType) -> Vec<(bool, Answers, bool)> {
    let line = Line::new(w, mix, kind);
    let others = ["Reader", "Guest"].map(|name| mix.companion(w, name));
    let mut all = Vec::new();
    for (node, password) in others.into_iter().zip([READER, GUEST]) {
        if password == READER {
            if mix.rest == Version::Previous {
                continue;
            }
            let set_reader = format!("set ro.password {READER}");
            line.server.expect(w, &set_reader, "OK");
        }
        for other in others {
            w.cut(other, line.relay.node);
        }
        w.restore(node, line.relay.node);
        w.run_for(secs(3));
        let app = App::open(w, node);
        add_contact(w, app, &line.key, kind);
        let line = Line { alice: app, ..line };
        let accepted = line.logs_in(w, password);
        let answers = all_answers(w, &line);
        let commands = reply(w, app, &line.key, "get name").is_some();
        all.push((accepted, answers, commands));
    }
    w.finish();
    all
}

#[test]
fn others_get_less() {
    for kind in [NodeType::REPEATER, NodeType::SENSOR] {
        let mut groups = mixes(&swaps(2));
        if kind == NodeType::SENSOR {
            // The previous version's sensor lets nobody in except an admin.
            groups.retain(|mixes| mixes[0].rest == Version::Current);
        }
        run_all(
            groups,
            |w, mix| with_less_rights(w, mix, kind),
            |stock, other| {
                for (accepted, answers, commands) in stock {
                    let less = *accepted && answers.access.is_none() && !commands;
                    assert!(less, "{stock:?}");
                }

                assert_eq!(stock, other);
            },
        );
    }
}

/// Each command, and the reply.
fn commands(w: &mut World, mix: &Mix) -> Vec<(&'static str, Option<String>)> {
    let line = Line::new(w, mix, NodeType::REPEATER);
    assert!(line.logs_in(w, ADMIN));
    let lines = [
        "get name",
        "ab|get name",
        "set name Top",
        "get name",
        "get role",
        "get repeat",
        "get radio",
        "get freq",
        "get af",
        "set af 2",
        "get af",
        "get rxdelay",
        "set rxdelay 1.5",
        "get rxdelay",
        "get txdelay",
        "set txdelay 0.7",
        "get txdelay",
        "get direct.txdelay",
        "get flood.max",
        "set flood.max 32",
        "get flood.max",
        "set flood.max 65",
        "get loop.detect",
        "set loop.detect strict",
        "get loop.detect",
        "get path.hash.mode",
        "set path.hash.mode 1",
        "get path.hash.mode",
        "get advert.interval",
        "set advert.interval 60",
        "set advert.interval 0",
        "get flood.advert.interval",
        "get guest.password",
        "set guest.password other",
        "get guest.password",
        "set lat 47.5",
        "get lat",
        "set lon 8.25",
        "get lon",
        "get owner.info",
        "set owner.info Somebody|Peak",
        "get owner.info",
        "get int.thresh",
        "get agc.reset.interval",
        "get multi.acks",
        "region",
        "neighbors",
        "log",
        "get nothing",
        "set nothing 1",
        "magic",
        "password next",
    ];
    let near: String = line.relay.key(w).0[..4]
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
    let replies = lines.map(|command| {
        let mut answer = reply(w, line.alice, &line.key, command);
        if command == "neighbors" {
            // The key and the seconds are others in each arrangement.
            let list = answer.expect("a list");
            let parts: Vec<_> = list.split(':').collect();
            assert_eq!((parts.len(), parts[0]), (3, &near[..]));
            answer = Some(parts[2].to_owned());
        }
        (command, answer)
    });
    assert_eq!(line.server.tell(w, "get name"), "> Top");
    w.finish();
    replies.to_vec()
}

#[test]
fn commands_over_the_air() {
    run_all(mixes(&swaps(2)), commands, |stock, other| {
        let pairs = stock.iter().zip(other).filter(|(a, b)| a != b);
        let different: Vec<_> = pairs.map(|((line, a), (_, b))| (*line, a, b)).collect();
        // Our firmware keeps no log of packets.
        let [old, new] =
            ["Unknown command", "Error: unsupported"].map(|text| Some(text.to_owned()));
        assert!(
            different.is_empty() || different == [("log", &old, &new)],
            "{different:#?}"
        );
    });
}
