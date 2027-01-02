//! Serving clients: MeshCore's companion as admin, reader and guest of our nodes, with MeshCore's
//! nodes in the same place for comparison.

use amigo_core::config::{EndpointKind, Profile};
use amigo_core::event::{
    BoardState, Body, Category, Destination, Event as CoreEvent, Reading, SendOptions, SendRequest,
    TelemetryUpdate,
};
use amigo_core::settings::{AutoAdd, Passwords, RelayMode};
use amigo_core::types::{
    ContactEntry, EpochSecs, IdentitySlot, SendToken, ShortStr, StoredPassword,
};
use amigo_proto::{NodeType, PublicKey};
use amigo_radio::{Access, Dbm, Duration, Hertz, Instant, LoraParams, RadioConfig};
use amigo_sim::app::{Event, console_expect, key_of};
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::node::{AirEvent, Boot, Link, NodeOut, SimNode, TxTag};
use amigo_sim::{AirtimeRule, App, Check, Fault, NodeId, Rules, Stock, World, millis, secs};
use amigo_stock::{Functions, PacketSpec, Version};

const ADMIN: &str = "top secret";
const GUEST: &str = "visitor";
const READER: &str = "readonly";

const STATUS: u8 = 1;
const TELEMETRY: u8 = 3;
const ACCESS: [u8; 3] = [5, 0, 0];
/// All, the newest first, with 4 bytes of each key, and 4 random bytes.
const NEIGHBOURS: [u8; 11] = [6, 0, 20, 0, 0, 0, 4, 1, 2, 3, 4];
const OWNER: u8 = 7;

/// What stands at the end of the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Server {
    Repeater,
    Sensor,
}

impl Server {
    /// Ours, as a program of its own and as one of two identities.
    const PROFILES: [(Self, Profile); 4] = [
        (Self::Repeater, Profile::Repeater),
        (Self::Repeater, Profile::Combined(EndpointKind::Chat)),
        (Self::Sensor, Profile::Sensor),
        (Self::Sensor, Profile::Combined(EndpointKind::Sensor)),
    ];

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

    fn ours(self, profile: Profile) -> CoreNode {
        CoreNode::new(profile).settings(|s| {
            if profile.has_relay() {
                s.relay = RelayMode::On;
            }
            // Otherwise a sensor reports each advert that it hears.
            s.auto_add = AutoAdd::ALL;
            for identity in &mut s.identities {
                identity.name = ShortStr::new("Peak").unwrap();
                identity.owner_info = ShortStr::new("Somebody").unwrap();
                identity.advert_interval = 0;
            }
            s.access.passwords[self.slot() as usize] = Passwords {
                admin: StoredPassword::new(ADMIN),
                guest: StoredPassword::new(GUEST),
                read_only: StoredPassword::new(READER),
            };
        })
    }
}

/// A companion, two repeaters of MeshCore, and the server.
struct Line {
    alice: App,
    relays: [NodeId; 2],
    server: NodeId,
    key: PublicKey,
}

/// `profile` is that of ours, and `None` stands for MeshCore's program.
fn line(w: &mut World, kind: Server, profile: Option<Profile>) -> Line {
    let v = Version::Current;
    let alice = w.add("Alice", (0, 0), Stock::companion(v));
    let r1 = w.add("R1", (0, 0), Stock::repeater(v));
    let r2 = w.add_later(secs(5), "R2", (0, 0), Stock::repeater(v));
    let at = secs(10);
    let server = match (profile, kind) {
        (Some(profile), _) => w.add_later(at, "Server", (0, 0), kind.ours(profile)),
        (None, Server::Repeater) => w.add_later(at, "Server", (0, 0), Stock::repeater(v)),
        (None, Server::Sensor) => w.add_later(at, "Server", (0, 0), Stock::sensor(v)),
    };
    w.only_links(&[(alice, r1), (r1, r2), (r2, server)]);
    w.run_for(secs(60));
    // Nothing else is on air while somebody waits for an answer.
    for relay in [r1, r2] {
        console_expect(w, relay, "set advert.interval 0", "OK");
    }
    let key = match profile {
        Some(_) => w.node::<CoreNode>(server).public_key(kind.slot()),
        None => key_of(w, server),
    };
    if profile.is_some() {
        let board = BoardState {
            battery_millivolts: Some(3987),
            ..BoardState::default()
        };
        CoreNode::give(w, server, CoreEvent::Board(board));
        let update = TelemetryUpdate::Set {
            channel: 2,
            reading: Reading::Temperature(21.5),
            category: Category::Environment,
            max_age: None,
        };
        CoreNode::give(w, server, CoreEvent::Telemetry(update));
    } else {
        for line in [
            format!("password {ADMIN}"),
            format!("set guest.password {GUEST}"),
            format!("set ro.password {READER}"),
            "set name Peak".to_owned(),
            "set advert.interval 0".to_owned(),
        ] {
            let expected = if line.starts_with("password") {
                "password now"
            } else {
                "OK"
            };
            console_expect(w, server, &line, expected);
        }
        let node = w.node::<Stock>(server).inner();
        node.set_battery(3987);
        assert!(node.set_sensor(2, 103, [21.5, 0.0, 0.0]));
    }
    let alice = App::open(w, alice);
    add_contact(w, alice, &key, kind.node_type());
    alice.events(w);
    Line {
        alice,
        relays: [r1, r2],
        server,
        key,
    }
}

/// As an app does after it has scanned a code.
fn add_contact(w: &mut World, app: App, key: &PublicKey, kind: NodeType) {
    let mut frame = vec![9];
    frame.extend(key.0);
    // No path.
    frame.extend([kind.bits(), 0, 0xFF]);
    frame.extend([0; 64]);
    let mut name = [0; 32];
    name[..4].copy_from_slice(b"Peak");
    frame.extend(name);
    frame.extend([0; 4]);
    app.send(w, &frame);
    w.run_for(secs(1));
}

impl Line {
    fn log_in(&self, w: &mut World, password: &str) -> bool {
        self.alice.events(w);
        self.alice.log_in(w, &self.key, password);
        w.run_for(secs(15));
        let events = self.alice.events(w);
        let start = self.key.0[..6].try_into().unwrap();
        events
            .iter()
            .any(|(_, event)| *event == Event::LoggedIn(start))
    }

    /// Returns whether it was flooded, and the answer.
    fn ask(&self, w: &mut World, request: &[u8]) -> (bool, Option<Vec<u8>>) {
        self.alice.events(w);
        let frame = [&[50], &self.key.0[..], request].concat();
        self.alice.send(w, &frame);
        w.run_for(secs(15));
        let (mut flooded, mut answer) = (None, None);
        for (_, event) in self.alice.events(w) {
            match event {
                Event::Sent { flood, .. } => assert_eq!(flooded.replace(flood), None),
                Event::Other(frame) if frame[0] == 0x8C => {
                    // Without the tag.
                    assert_eq!(answer.replace(frame[6..].to_vec()), None, "two answers");
                }
                _ => {}
            }
        }
        (flooded.expect("it was sent"), answer)
    }

    fn forget_path(&self, w: &mut World) {
        self.alice.reset_path(w, &self.key);
        w.run_for(secs(1));
    }
}

/// Without the padding of the encryption.
fn starts(answer: &Option<Vec<u8>>, expected: &[u8]) -> bool {
    let answer = answer.as_ref().expect("an answer");
    answer.starts_with(expected) && answer[expected.len()..].iter().all(|byte| *byte == 0)
}

/// Everything that an admin can ask, flooded and then along the path. MeshCore's own nodes give the
/// same answers in the same place.
#[test]
fn stock_companion_as_admin() {
    let stock = [(Server::Repeater, None), (Server::Sensor, None)];
    let ours = Server::PROFILES.map(|(kind, profile)| (kind, Some(profile)));
    for (kind, profile) in stock.into_iter().chain(ours) {
        let w = &mut World::new(1);
        let line = line(w, kind, profile);
        let context = format!("{kind:?} {profile:?}");
        let alice = key_of(w, line.alice.node());
        let near = key_of(w, line.relays[1]);
        console_expect(w, line.relays[1], "advert.zerohop", "OK");
        w.run_for(secs(5));
        for flooded in [true, false] {
            if flooded {
                line.forget_path(w);
            }
            assert!(line.log_in(w, ADMIN), "{context}");
            let mut ask = |request: &[u8]| {
                if flooded {
                    line.forget_path(w);
                }
                let (flood, answer) = line.ask(w, request);
                assert_eq!(flood, flooded, "{context}: {request:?}");
                answer
            };
            let battery_and_sensor = [1, 116, 1, 142, 2, 103, 0, 215];
            assert!(
                starts(&ask(&[TELEMETRY, 0]), &battery_and_sensor),
                "{context}"
            );
            let battery = ask(&[TELEMETRY, 0xFF]);
            assert!(starts(&battery, &battery_and_sensor[..4]), "{context}");
            let permissions = if kind == Server::Repeater { 3 } else { 0xC3 };
            let mut row = alice.0[..6].to_vec();
            row.push(permissions);
            assert!(starts(&ask(&ACCESS), &row), "{context}");

            let status = ask(&[STATUS]);
            let neighbours = ask(&NEIGHBOURS);
            let owner = ask(&[OWNER]);
            if kind == Server::Sensor {
                assert_eq!((status, neighbours, owner), (None, None, None), "{context}");
                continue;
            }
            let status = status.expect("an answer");
            assert_eq!(status[..2], 3987_u16.to_le_bytes(), "{context}");
            let neighbours = neighbours.expect("an answer");
            assert_eq!(neighbours[..4], [1, 0, 1, 0], "{context}");
            assert_eq!(neighbours[4..8], near.0[..4], "{context}");
            let owner = String::from_utf8(owner.expect("an answer")).unwrap();
            assert!(owner.contains("\nPeak\n"), "{context}: {owner}");
        }
        w.finish();
    }
}

/// A reader and a guest get less, and somebody with a wrong password nothing.
#[test]
fn others_get_less() {
    let stock = [(Server::Repeater, None), (Server::Sensor, None)];
    let ours = Server::PROFILES.map(|(kind, profile)| (kind, Some(profile)));
    for (kind, profile) in stock.into_iter().chain(ours) {
        let w = &mut World::new(2);
        let line = line(w, kind, profile);
        let context = format!("{kind:?} {profile:?}");
        assert!(!line.log_in(w, "a guess"), "{context}");
        assert_eq!(line.ask(w, &[TELEMETRY, 0]).1, None, "{context}");

        for (password, sensor) in [(READER, true), (GUEST, false)] {
            line.forget_path(w);
            assert!(line.log_in(w, password), "{context} {password}");
            let telemetry = line.ask(w, &[TELEMETRY, 0]).1;
            let all = [1, 116, 1, 142, 2, 103, 0, 215];
            let visible = if sensor { &all[..] } else { &all[..4] };
            assert!(starts(&telemetry, visible), "{context} {password}");
            assert_eq!(line.ask(w, &ACCESS).1, None, "{context} {password}");
            let status = line.ask(w, &[STATUS]).1;
            assert_eq!(status.is_some(), kind == Server::Repeater, "{context}");
        }
        w.finish();
    }
}

/// An admin stays one after a restart. A guest has to log in again.
#[test]
fn admin_is_known_after_a_restart() {
    for (kind, profile) in Server::PROFILES {
        for (password, known) in [(ADMIN, true), (GUEST, false)] {
            let w = &mut World::new(3);
            let line = line(w, kind, Some(profile));
            line.forget_path(w);
            assert!(line.log_in(w, password));
            assert!(line.ask(w, &[TELEMETRY, 0]).1.is_some());
            w.run_for(secs(10));
            w.fault(line.server, Fault::Reboot);
            w.run_for(secs(30));
            let answer = line.ask(w, &[TELEMETRY, 0]).1;
            assert_eq!(answer.is_some(), known, "{kind:?} {profile:?} {password}");
            line.forget_path(w);
            assert_eq!(line.log_in(w, ""), known);
            assert!(line.log_in(w, password));
            w.finish();
        }
    }
}

/// Without room for more, nobody is removed for a stranger, and known clients do not notice.
#[test]
fn guesses_of_others_do_not_disturb_an_admin() {
    let w = &mut World::new(4);
    let line = line(w, Server::Repeater, Some(Profile::Repeater));
    assert!(line.log_in(w, ADMIN));
    let mallory = w.add("Mallory", (0, 0), Stock::companion(Version::Current));
    w.restore(mallory, line.server);
    let mallory = App::open(w, mallory);
    add_contact(w, mallory, &line.key, NodeType::REPEATER);
    for n in 0..12 {
        mallory.log_in(w, &line.key, &format!("guess {n}"));
        w.run_for(secs(5));
    }
    // Not even with the right one.
    mallory.events(w);
    mallory.log_in(w, &line.key, ADMIN);
    w.run_for(secs(15));
    let events = mallory.events(w);
    assert!(
        !events
            .iter()
            .any(|(_, event)| matches!(event, Event::LoggedIn(_)))
    );
    line.forget_path(w);
    assert!(line.log_in(w, ADMIN));
    assert!(line.ask(w, &[STATUS]).1.is_some());
    w.finish();
}

/// Sends invented adverts at a steady rate, except when it hears somebody else.
struct Storm {
    frames: Vec<Vec<u8>>,
    sent: usize,
}

const STORM_LORA: LoraParams = LoraParams {
    bandwidth: Hertz(250_000),
    sf: 5,
    cr: 5,
};
const STORM_START: Duration = secs(120);
const STORM_EVERY: Duration = millis(300);

impl Storm {
    /// Of nodes that nobody has heard of. Every second one has a wrong signature.
    fn new(count: u32) -> Self {
        let functions = Functions::open(Version::Current).unwrap();
        let advert = |n: u32| {
            let mut seed = [0; 32];
            seed[..4].copy_from_slice(&n.to_le_bytes());
            let sender = functions.key_pair(&seed).private;
            let spec = PacketSpec {
                kind: 4,
                route: 1,
                hash_size: 1,
                sender: Some(&sender),
                plain: b"\x81Nobody",
                time: 1_800_000_000,
                ..PacketSpec::default()
            };
            let mut frame = functions.packet(&spec).unwrap();
            *frame.last_mut().unwrap() ^= (n % 2) as u8;
            frame
        };
        Self {
            frames: (0..count).map(advert).collect(),
            sent: 0,
        }
    }
}

impl SimNode for Storm {
    fn boot(&mut self, _: Instant, _: &Boot<'_>, out: &mut NodeOut) {
        out.configure(RadioConfig {
            frequency: Hertz(869_618_000),
            lora: STORM_LORA,
            power: Dbm::from_whole(10),
            cad: false,
            int_thresh: 0,
            rx_boosted: false,
            fem_rx_gain: false,
            recalibrate_every: None,
        });
        out.rules(Rules {
            airtime: AirtimeRule {
                factor: None,
                hourly: None,
            },
            ..Rules::default()
        });
    }

    fn on_radio(&mut self, _: Instant, _: Link, _: AirEvent<'_>, _: &mut NodeOut) {}

    fn run(&mut self, _: Instant, out: &mut NodeOut) {
        let frame = self.frames[self.sent].clone();
        self.sent += 1;
        out.transmit(Link::Radio, TxTag(self.sent as u64), frame, Access::IfClear);
    }

    fn next_wake(&self) -> Option<Instant> {
        let due = STORM_START + STORM_EVERY * self.sent as u32;
        (self.sent < self.frames.len()).then(|| Instant::from_micros(0) + due)
    }

    fn cannot_report(&self) -> &'static [Check] {
        &[Check::K1, Check::K4, Check::K8, Check::K10]
    }
}

/// Our server and the relays before it hear 200 invented adverts a minute. An admin still gets in, the
/// first time and later, and gets answers.
#[test]
fn login_in_an_advert_storm() {
    for (kind, profile) in Server::PROFILES {
        let w = &mut World::new(7);
        let fast = |node: CoreNode| node.settings(|s| s.radio.lora = STORM_LORA);
        let alice = w.add("Alice", (0, 0), Stock::companion(Version::Current));
        let r1 = w.add("R1", (0, 0), fast(CoreNode::repeater()));
        let r2 = w.add_later(secs(5), "R2", (0, 0), fast(CoreNode::repeater()));
        let server = w.add_later(secs(10), "Server", (0, 0), fast(kind.ours(profile)));
        let storm = w.add("Storm", (0, 0), Storm::new(1200));
        w.only_links(&[
            (alice, r1),
            (r1, r2),
            (r2, server),
            (storm, r1),
            (storm, r2),
            (storm, server),
        ]);
        w.run_for(secs(20));
        let key = w.node::<CoreNode>(server).public_key(kind.slot());
        let alice = App::open(w, alice);
        let frequency = 869_618_u32.to_le_bytes();
        let bandwidth = 250_000_u32.to_le_bytes();
        alice.send(w, &[&[11], &frequency[..], &bandwidth, &[5, 5]].concat());
        add_contact(w, alice, &key, kind.node_type());
        w.run_until(Instant::from_micros(0) + secs(130));
        let (heard, start) = (w.stats().nodes[server.index()].received, w.now());

        // Packets get lost in such traffic, so an app tries again.
        let tries = |w: &mut World, ask: &dyn Fn(&mut World), is_it: fn(&Event) -> bool| {
            (1..=5).find(|_| {
                alice.events(w);
                ask(w);
                w.run_for(secs(10));
                alice.events(w).iter().any(|(_, event)| is_it(event))
            })
        };
        for round in 0..3 {
            let context = format!("{profile:?} {round}");
            alice.reset_path(w, &key);
            let login = |w: &mut World| alice.log_in(w, &key, ADMIN);
            let logins = tries(w, &login, |event| matches!(event, Event::LoggedIn(_)));
            let ask = |w: &mut World| alice.ask_telemetry(w, &key);
            let answers = tries(w, &ask, |event| matches!(event, Event::Telemetry(_)));
            w.say(format!(
                "{context}: {logins:?} logins, {answers:?} questions"
            ));
            assert!(logins.is_some() && answers.is_some(), "{context}");
        }
        let minutes = w.now().since(start).as_micros() / 60_000_000;
        let heard = w.stats().nodes[server.index()].received - heard;
        assert!(heard > minutes * 150, "{heard}");
        w.run_for(secs(60));
        w.finish();
    }
}

/// Everybody who can stand at the end of the line.
fn all_servers() -> impl Iterator<Item = (Server, Option<Profile>)> {
    let stock = [(Server::Repeater, None), (Server::Sensor, None)];
    let ours = Server::PROFILES.map(|(kind, profile)| (kind, Some(profile)));
    stock.into_iter().chain(ours)
}

/// The replies to a command, flooded and then along the path. Our nodes say the same as MeshCore's.
#[test]
fn commands_of_a_stock_companion() {
    for (kind, profile) in all_servers() {
        let w = &mut World::new(5);
        let line = line(w, kind, profile);
        let context = format!("{kind:?} {profile:?}");
        assert!(line.log_in(w, ADMIN), "{context}");
        for (command, expected) in [
            ("get name", "> Peak"),
            ("ab|get name", "ab|> Peak"),
            ("set name Top", "OK"),
            ("get name", "> Top"),
        ] {
            for flooded in [true, false] {
                if flooded {
                    line.forget_path(w);
                }
                line.alice.events(w);
                line.alice.command(w, &line.key, command);
                w.run_for(secs(15));
                let replies: Vec<String> = line
                    .alice
                    .events(w)
                    .into_iter()
                    .filter_map(|(_, event)| match event {
                        Event::Text { kind: 1, text, .. } => String::from_utf8(text).ok(),
                        _ => None,
                    })
                    .collect();
                assert_eq!(replies, [expected], "{context}: {command}");
                // The flooded reply tells no path, so a request has to.
                line.ask(w, &[TELEMETRY, 0]).1.expect("an answer");
            }
        }
        w.finish();
    }
}

/// Our companion as admin of MeshCore's nodes, and of ours.
#[test]
fn our_companion_as_admin() {
    for (kind, profile) in all_servers() {
        let w = &mut World::new(6);
        let line = line(w, kind, profile);
        let context = format!("{kind:?} {profile:?}");
        let contact = ContactEntry::new(line.key, kind.node_type(), EpochSecs(0));
        let bob = w.add("Bob", (0, 0), CoreNode::companion().contact(contact));
        w.restore(bob, line.relays[0]);
        console_expect(w, line.relays[1], "advert.zerohop", "OK");
        w.run_for(secs(30));
        let own = w.node::<CoreNode>(bob).public_key(IdentitySlot::Endpoint);
        let near = key_of(w, line.relays[1]);

        let mut token = 0;
        let mut ask = |w: &mut World, body: Body<'_>| {
            token += 1;
            CoreNode::said(w, bob);
            let request = SendRequest {
                token: SendToken(token),
                from: IdentitySlot::Endpoint,
                to: Destination::Contact(line.key),
                body,
                options: SendOptions::default(),
            };
            CoreNode::give(w, bob, CoreEvent::Send(request));
            w.run_for(secs(40));
            let said = CoreNode::said(w, bob).into_iter().map(|(_, said)| said);
            said.collect::<Vec<_>>()
        };
        let text = |said: &[Said]| {
            said.iter().find_map(|said| match said {
                Said::Delivered { text, .. } => Some(text.clone()),
                _ => None,
            })
        };
        for round in 0..2 {
            let said = ask(
                w,
                Body::Login {
                    password: ADMIN.as_bytes(),
                },
            );
            assert!(text(&said).is_some(), "{context} {round}: {said:?}");
            let mut request = |kind, bytes: &[u8]| {
                let said = ask(w, Body::Request { kind, bytes });
                text(&said)
            };
            let all = [1, 116, 1, 142, 2, 103, 0, 215];
            assert!(starts(&request(TELEMETRY, &[0]), &all), "{context}");
            let mut row = own.0[..6].to_vec();
            row.push(if kind == Server::Repeater { 3 } else { 0xC3 });
            assert!(starts(&request(5, &[0, 0]), &row), "{context}");
            if kind == Server::Repeater {
                let status = request(STATUS, &[]).expect("an answer");
                assert_eq!(status[..2], 3987_u16.to_le_bytes(), "{context}");
                let neighbours = request(6, &NEIGHBOURS[1..]).expect("an answer");
                assert_eq!(neighbours[..4], [1, 0, 1, 0], "{context}");
                assert_eq!(neighbours[4..8], near.0[..4], "{context}");
            }
            let said = ask(w, Body::Command(b"get name"));
            assert!(starts(&text(&said), b"> Peak"), "{context}: {said:?}");
        }
        w.finish();
    }
}
