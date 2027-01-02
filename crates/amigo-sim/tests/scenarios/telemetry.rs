//! Who sees which measured values. MeshCore's sensor and repeater and ours have the same ones, and
//! a companion asks each of them the same questions. The answers must have the same bytes.

use amigo_core::config::{EndpointKind, Profile};
use amigo_core::event::{
    BoardState, Category, Event as CoreEvent, Location, Reading, TelemetryUpdate,
};
use amigo_core::settings::{AutoAdd, Passwords, RelayMode};
use amigo_core::types::{IdentitySlot, LocalOrigin, StoredPassword};
use amigo_proto::{NodeType, Position, PublicKey};
use amigo_sim::app::{Event, console_expect, key_of};
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::{App, NodeId, Stock, World, secs};
use amigo_stock::Version;

const ADMIN: &str = "top secret";
const GUEST: &str = "visitor";
const READER: &str = "readonly";

const TELEMETRY: u8 = 3;
/// What is not wanted: each of the three categories, and bits that mean nothing.
const UNWANTED: [u8; 11] = [0, 1, 2, 3, 4, 5, 6, 7, 0x80, 0xF8, 0xFF];

const BATTERY: [u8; 4] = [1, 116, 1, 142];
/// 47.1234, 8.7654, 431.25 m.
const PLACE: [u8; 11] = [1, 136, 0x07, 0x30, 0xC2, 0x01, 0x56, 0x66, 0x00, 0xA8, 0x75];
/// 21.5 °C, 55.5 %, -0.5 A.
const SENSORS: [u8; 11] = [2, 103, 0, 215, 3, 104, 111, 4, 117, 0xFE, 0x0C];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Program {
    Repeater,
    Sensor,
}

impl Program {
    fn slot(self) -> IdentitySlot {
        match self {
            Self::Repeater => IdentitySlot::Relay,
            Self::Sensor => IdentitySlot::Endpoint,
        }
    }

    fn node_type(self) -> NodeType {
        match self {
            Self::Repeater => NodeType::REPEATER,
            Self::Sensor => NodeType::SENSOR,
        }
    }
}

/// How the companion got its rights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Who {
    Guest,
    /// With the password that many have.
    SharedReader,
    /// An admin gave these to its key.
    OwnReader,
    OwnWriter,
    /// The shared password takes nothing away from it.
    OwnReaderWithPassword,
    Admin,
}

/// In this order, each can become the next.
const EVERYBODY: [Who; 6] = [
    Who::Guest,
    Who::SharedReader,
    Who::OwnReader,
    Who::OwnWriter,
    Who::OwnReaderWithPassword,
    Who::Admin,
];

struct Bench {
    alice: App,
    alice_key: PublicKey,
    server: NodeId,
    key: PublicKey,
    is_ours: bool,
}

/// `profile` is that of ours, and `None` stands for MeshCore's program.
fn bench(w: &mut World, program: Program, profile: Option<Profile>) -> Bench {
    let v = Version::Current;
    let alice = w.add("Alice", (0, 0), Stock::companion(v));
    let server = match (profile, program) {
        (Some(profile), _) => w.add("Server", (0, 0), ours(program, profile)),
        (None, Program::Repeater) => w.add("Server", (0, 0), Stock::repeater(v)),
        (None, Program::Sensor) => w.add("Server", (0, 0), Stock::sensor(v)),
    };
    w.run_for(secs(60));
    let key = match profile {
        Some(_) => w.node::<CoreNode>(server).public_key(program.slot()),
        None => key_of(w, server),
    };
    if profile.is_some() {
        supply_ours(w, server);
    } else {
        supply_stock(w, server);
    }
    let alice_key = key_of(w, alice);
    let alice = App::open(w, alice);
    let bench = Bench {
        alice,
        alice_key,
        server,
        key,
        is_ours: profile.is_some(),
    };
    bench.add_contact(w, program.node_type());
    bench
}

fn ours(program: Program, profile: Profile) -> CoreNode {
    CoreNode::new(profile).settings(|s| {
        if profile.has_relay() {
            s.relay = RelayMode::On;
        }
        // Otherwise a sensor reports each advert that it hears.
        s.auto_add = AutoAdd::ALL;
        for identity in &mut s.identities {
            identity.advert_interval = 0;
        }
        s.access.passwords[program.slot() as usize] = Passwords {
            admin: StoredPassword::new(ADMIN),
            guest: StoredPassword::new(GUEST),
            read_only: StoredPassword::new(READER),
        };
    })
}

fn supply_ours(w: &mut World, server: NodeId) {
    let board = BoardState {
        battery_millivolts: Some(3987),
        ..BoardState::default()
    };
    CoreNode::give(w, server, CoreEvent::Board(board));
    let location = Location {
        position: Position {
            latitude: 47_123_456,
            longitude: 8_765_432,
        },
        altitude: 431.25,
    };
    let location = TelemetryUpdate::Location(Some(location));
    CoreNode::give(w, server, CoreEvent::Telemetry(location));
    for (channel, reading) in [
        (2, Reading::Temperature(21.5)),
        (3, Reading::Humidity(55.5)),
        (4, Reading::Current(-0.5)),
    ] {
        let update = TelemetryUpdate::Set {
            channel,
            reading,
            category: Category::Environment,
            max_age: None,
        };
        CoreNode::give(w, server, CoreEvent::Telemetry(update));
    }
}

fn supply_stock(w: &mut World, server: NodeId) {
    for (line, expected) in [
        (format!("password {ADMIN}"), "password now"),
        (format!("set guest.password {GUEST}"), "OK"),
        (format!("set ro.password {READER}"), "OK"),
        ("set advert.interval 0".to_owned(), "OK"),
    ] {
        console_expect(w, server, &line, expected);
    }
    let node = w.node::<Stock>(server).inner();
    node.set_battery(3987);
    for (channel, kind, value) in [
        (1, 136, [47.123_456, 8.765_432, 431.25]),
        (2, 103, [21.5, 0.0, 0.0]),
        (3, 104, [55.5, 0.0, 0.0]),
        (4, 117, [-0.5, 0.0, 0.0]),
    ] {
        assert!(node.set_sensor(channel, kind, value));
    }
}

impl Bench {
    /// As an app does after it has scanned a code.
    fn add_contact(&self, w: &mut World, kind: NodeType) {
        let mut frame = vec![9];
        frame.extend(self.key.0);
        // No path.
        frame.extend([kind.bits(), 0, 0xFF]);
        frame.extend([0; 64]);
        let mut name = [0; 32];
        name[..4].copy_from_slice(b"Peak");
        frame.extend(name);
        frame.extend([0; 4]);
        self.alice.send(w, &frame);
        w.run_for(secs(1));
    }

    fn log_in(&self, w: &mut World, password: &str) {
        self.alice.events(w);
        self.alice.log_in(w, &self.key, password);
        w.run_for(secs(5));
        let start = self.key.0[..6].try_into().unwrap();
        let events = self.alice.events(w);
        let is_in = |(_, event): &(_, Event)| *event == Event::LoggedIn(start);
        assert!(events.iter().any(is_in), "{password}: {events:?}");
    }

    fn set_rights(&self, w: &mut World, rights: u8) {
        let key: String = self
            .alice_key
            .0
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect();
        let line = format!("setperm {key} {rights}");
        if !self.is_ours {
            return console_expect(w, self.server, &line, "OK");
        }
        CoreNode::said(w, self.server);
        let from = LocalOrigin::Usb;
        let line = &line;
        CoreNode::give(w, self.server, CoreEvent::Command { from, line });
        w.run_for(secs(1));
        let said = CoreNode::said(w, self.server);
        let is_ok = |(_, said): &(_, Said)| *said == Said::Reply("OK".to_owned());
        assert!(said.iter().any(is_ok), "{said:?}");
    }

    fn become_(&self, w: &mut World, who: Who) {
        match who {
            Who::Guest => self.log_in(w, GUEST),
            Who::SharedReader => self.log_in(w, READER),
            Who::OwnReader => self.set_rights(w, 1),
            Who::OwnWriter => self.set_rights(w, 2),
            Who::OwnReaderWithPassword => {
                self.set_rights(w, 1);
                self.log_in(w, READER);
            }
            Who::Admin => self.log_in(w, ADMIN),
        }
    }

    /// The answer as it was sent, with its padding, but without the tag.
    fn ask(&self, w: &mut World, body: &[u8]) -> Option<Vec<u8>> {
        self.alice.events(w);
        let frame = [&[50], &self.key.0[..], &[TELEMETRY], body].concat();
        self.alice.send(w, &frame);
        w.run_for(secs(5));
        let mut answers = self.alice.events(w).into_iter().filter_map(|event| {
            let (_, Event::Other(frame)) = event else {
                return None;
            };
            (frame[0] == 0x8C).then(|| frame[6..].to_vec())
        });
        let answer = answers.next();
        assert_eq!(answers.next(), None, "two answers");
        answer
    }
}

type Answers = Vec<(Who, Option<u8>, Vec<u8>)>;

/// The last question of each has no byte that says what is not wanted.
fn all_answers(program: Program, profile: Option<Profile>) -> Answers {
    let w = &mut World::new(1);
    let bench = bench(w, program, profile);
    let mut answers = Answers::new();
    for who in EVERYBODY {
        bench.become_(w, who);
        for unwanted in UNWANTED.map(Some).into_iter().chain([None]) {
            let body: Vec<u8> = unwanted.into_iter().collect();
            let answer = bench.ask(w, &body);
            let answer = answer.unwrap_or_else(|| panic!("{program:?} {who:?} {unwanted:?}"));
            answers.push((who, unwanted, answer));
        }
    }
    w.finish();
    answers
}

/// Without this, two nodes that both say nothing would be equal too.
fn check_stock(program: Program, answers: &Answers) {
    for (who, unwanted, answer) in answers {
        let unwanted = unwanted.unwrap_or(0);
        let is_hidden = *who == Who::SharedReader && program == Program::Sensor;
        let mut expected = BATTERY.to_vec();
        if *who != Who::Guest {
            if unwanted & 2 == 0 && !is_hidden {
                expected.extend(PLACE);
            }
            if unwanted & 4 == 0 {
                expected.extend(SENSORS);
            }
        }
        let (values, padding) = answer.split_at(expected.len());
        assert_eq!(values, expected, "{program:?} {who:?} {unwanted:#x}");
        assert!(padding.iter().all(|byte| *byte == 0));
    }
}

#[test]
fn telemetry_of_each_role_and_mask_equals_stock() {
    let repeaters = [Profile::Repeater, Profile::Combined(EndpointKind::Chat)];
    let sensors = [Profile::Sensor, Profile::Combined(EndpointKind::Sensor)];
    for (program, profiles) in [(Program::Repeater, repeaters), (Program::Sensor, sensors)] {
        let stock = all_answers(program, None);
        check_stock(program, &stock);
        for profile in profiles {
            let ours = all_answers(program, Some(profile));
            assert_eq!(ours.len(), stock.len());
            for (ours, stock) in ours.iter().zip(&stock) {
                assert_eq!(ours, stock, "{profile:?}");
            }
        }
    }
}
