//! What a person does with a node: a phone app at a companion, and commands typed at the USB port of a
//! repeater, sensor or room server.

use amigo_proto::PublicKey;
use amigo_radio::Instant;

use crate::checks::{Region, Regions, Scope};
use crate::millis;
use crate::stock::Stock;
use crate::world::{NodeId, World};

/// The phone app at a companion.
///
/// Each method writes one frame of the companion protocol (`examples/companion_radio/MyMesh.cpp`) and lets
/// 10 ms pass. The answers come from [`App::events`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct App {
    node: NodeId,
}

/// What a companion told its app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Ok,
    Error(u8),
    /// A message or request went out. `ack` is what [`Event::Confirmed`] will carry.
    Sent {
        flood: bool,
        ack: [u8; 4],
    },
    /// `kind` is 0 for a text, 1 for a command or its reply, 2 for a post in a room, which starts with the
    /// first 4 bytes of the author's key.
    Text {
        from: [u8; 6],
        /// 255 if it came along a path.
        path_len: u8,
        kind: u8,
        time: u32,
        text: Vec<u8>,
    },
    ChannelText {
        channel: u8,
        path_len: u8,
        time: u32,
        text: Vec<u8>,
    },
    Confirmed([u8; 4]),
    LoggedIn([u8; 6]),
    LoginRefused,
    Status(Vec<u8>),
    Telemetry(Vec<u8>),
    Trace(Vec<u8>),
    NewContact(Vec<u8>),
    /// Any other frame.
    Other(Vec<u8>),
}

impl Event {
    /// Reads a frame from a companion.
    pub fn parse(frame: &[u8]) -> Event {
        let time = |bytes: &[u8]| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        match *frame {
            [0, ..] => Event::Ok,
            [1, ref code @ ..] => Event::Error(code.first().copied().unwrap_or(0)),
            [6, flood, a, b, c, d, ..] => Event::Sent {
                flood: flood != 0,
                ack: [a, b, c, d],
            },
            [7, a, b, c, d, e, f, path_len, kind, ref rest @ ..] if rest.len() >= 4 => {
                Event::Text {
                    from: [a, b, c, d, e, f],
                    path_len,
                    kind,
                    time: time(rest),
                    text: rest[4..].to_vec(),
                }
            }
            [8, channel, path_len, _, ref rest @ ..] if rest.len() >= 4 => Event::ChannelText {
                channel,
                path_len,
                time: time(rest),
                text: rest[4..].to_vec(),
            },
            [0x82, a, b, c, d, ..] => Event::Confirmed([a, b, c, d]),
            [0x85, _, a, b, c, d, e, f, ..] => Event::LoggedIn([a, b, c, d, e, f]),
            [0x86, ..] => Event::LoginRefused,
            [0x87, ref rest @ ..] => Event::Status(rest.to_vec()),
            [0x89, ref rest @ ..] => Event::Trace(rest.to_vec()),
            [0x8A, ref rest @ ..] => Event::NewContact(rest.to_vec()),
            [0x8B, ref rest @ ..] => Event::Telemetry(rest.to_vec()),
            _ => Event::Other(frame.to_vec()),
        }
    }
}

impl App {
    /// Connects to a companion and names it as the simulation does.
    pub fn open(world: &mut World, node: NodeId) -> App {
        let app = App { node };
        app.send(world, &[&[1, 0, 0, 0, 0, 0, 0, 0], &b"sim"[..]].concat());
        let name = [&[8], world.name(node).as_bytes()].concat();
        app.send(world, &name);
        world.take_app(node);
        app
    }

    pub fn node(self) -> NodeId {
        self.node
    }

    /// Any frame of the protocol.
    pub fn send(self, world: &mut World, frame: &[u8]) {
        world.input(self.node, frame);
        world.run_for(millis(10));
    }

    /// What the companion said since the last call.
    pub fn events(self, world: &mut World) -> Vec<(Instant, Event)> {
        let frames = world.take_app(self.node);
        frames
            .iter()
            .map(|frame| (frame.at, Event::parse(&frame.bytes)))
            .collect()
    }

    pub fn advert(self, world: &mut World, flood: bool) {
        self.send(world, &[7, flood.into()]);
    }

    /// A text to a contact, with the time of day as its time.
    pub fn text(self, world: &mut World, to: &PublicKey, text: &str) {
        self.text_of_kind(world, to, 0, text);
    }

    /// A command for a node that this one has logged in to.
    pub fn command(self, world: &mut World, to: &PublicKey, command: &str) {
        self.text_of_kind(world, to, 1, command);
    }

    fn text_of_kind(self, world: &mut World, to: &PublicKey, kind: u8, text: &str) {
        let time = world.unix_time().to_le_bytes();
        let frame = [&[2, kind, 0], &time[..], &to.0[..6], text.as_bytes()].concat();
        self.send(world, &frame);
    }

    pub fn log_in(self, world: &mut World, to: &PublicKey, password: &str) {
        self.send(world, &[&[26], &to.0[..], password.as_bytes()].concat());
    }

    pub fn ask_status(self, world: &mut World, of: &PublicKey) {
        self.send(world, &[&[27], &of.0[..]].concat());
    }

    pub fn ask_telemetry(self, world: &mut World, of: &PublicKey) {
        self.send(world, &[&[39, 0, 0, 0], &of.0[..]].concat());
    }

    /// Traces a route, given by the first byte of the key of each node on it.
    pub fn trace(self, world: &mut World, tag: u32, route: &[u8]) {
        let tag = tag.to_le_bytes();
        self.send(world, &[&[36], &tag[..], &[0; 5], route].concat());
    }

    /// Forgets the path to a contact, so that the next message is a flood.
    pub fn reset_path(self, world: &mut World, to: &PublicKey) {
        self.send(world, &[&[13], &to.0[..]].concat());
    }

    pub fn set_channel(self, world: &mut World, channel: u8, name: &str, secret: &[u8; 16]) {
        let mut padded = [0; 32];
        padded[..name.len()].copy_from_slice(name.as_bytes());
        self.send(world, &[&[32, channel], &padded[..], secret].concat());
    }

    pub fn channel_text(self, world: &mut World, channel: u8, text: &str) {
        let time = world.unix_time().to_le_bytes();
        self.send(
            world,
            &[&[3, 0, channel], &time[..], text.as_bytes()].concat(),
        );
    }

    /// Data to a channel, as a flood.
    pub fn channel_data(self, world: &mut World, channel: u8, kind: u16, data: &[u8]) {
        const FLOOD: u8 = 0xFF;
        let kind = kind.to_le_bytes();
        self.send(world, &[&[62, channel, FLOOD], &kind[..], data].concat());
    }

    /// Control data to all neighbours. Its first byte must be 128 or more.
    pub fn control_data(self, world: &mut World, data: &[u8]) {
        self.send(world, &[&[55], data].concat());
    }

    /// The region for this node's floods, adverts aside. `None`: its default region again.
    pub fn set_region(self, world: &mut World, name: Option<&str>) {
        let scope = name.map(|name| world.region_key(self.node, name));
        match scope {
            Some(key) => self.send(world, &[&[54, 0], &key[..]].concat()),
            None => self.send(world, &[54, 0]),
        }
        world.rules(self.node).chat_region = scope.map(Scope::Region);
    }

    /// No region for this node's floods, whatever its default region is.
    pub fn set_no_region(self, world: &mut World) {
        self.send(world, &[54, 1]);
        world.rules(self.node).chat_region = Some(Scope::None);
    }

    /// The region for its adverts, and for all its floods without [`Self::set_region`].
    pub fn set_default_region(self, world: &mut World, name: &str) {
        let key = world.region_key(self.node, name);
        let mut padded = [0; 31];
        padded[..name.len()].copy_from_slice(name.as_bytes());
        self.send(world, &[&[63], &padded[..], &key].concat());
        world.rules(self.node).regions = Regions {
            table: vec![Region {
                name: name.to_owned(),
                floods: true,
            }],
            default: Some(name.to_owned()),
            ..Regions::default()
        };
    }

    /// How many bytes of its hash each relay adds to this node's floods, 1 to 3.
    pub fn set_path_hash_size(self, world: &mut World, bytes: u8) {
        assert!((1..=3).contains(&bytes));
        self.send(world, &[61, 0, bytes - 1]);
    }

    /// Whether it sends an extra copy of each acknowledgement.
    pub fn set_multi_acks(self, world: &mut World, on: bool) {
        self.send(world, &[38, 0, 0, 0, on.into()]);
        world.rules(self.node).multi_acks = on.into();
    }
}

/// Types a command at a repeater, sensor or room server, and returns the answer.
pub fn console(world: &mut World, node: NodeId, command: &str) -> String {
    world.take_app(node);
    let step = world.node::<Stock>(node).step_time();
    world.input(node, format!("{command}\r").as_bytes());
    world.run_for(step * 5);
    let answer: Vec<u8> = world
        .take_app(node)
        .into_iter()
        .flat_map(|frame| frame.bytes)
        .collect();
    String::from_utf8_lossy(&answer).replace("\r\n", "\n")
}

/// The same, and panics if the answer does not contain `expected`.
pub fn console_expect(world: &mut World, node: NodeId, command: &str, expected: &str) {
    let answer = console(world, node, command);
    assert!(
        answer.contains(expected),
        "{} answered {command:?} with {answer:?}, without {expected:?}",
        world.name(node)
    );
}

/// Gives a repeater, sensor or room server these regions, saves them, and tells the checks.
pub fn set_regions(world: &mut World, node: NodeId, regions: &Regions) {
    for Region { name, floods } in &regions.table {
        console_expect(world, node, &format!("region put {name}"), "OK");
        let verb = if *floods { "allowf" } else { "denyf" };
        console_expect(world, node, &format!("region {verb} {name}"), "OK");
    }
    let verb = if regions.wildcard { "allowf" } else { "denyf" };
    console_expect(world, node, &format!("region {verb} *"), "OK");
    if let Some(name) = &regions.default {
        console_expect(
            world,
            node,
            &format!("region default {name}"),
            "default scope is now",
        );
    }
    console_expect(world, node, "region save", "OK");
    world.rules(node).regions = regions.clone();
}

/// The key of a MeshCore program.
pub fn key_of(world: &mut World, node: NodeId) -> PublicKey {
    world.node::<Stock>(node).public_key()
}
