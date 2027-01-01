//! Runs of stock nodes only. Each checks its own outcome, so a capture always shows a run that worked.

use crate::mini::World;
use crate::{Error, Functions, Program, StockLib, Version};

pub const NAMES: [&str; 3] = ["admin", "room", "region"];

/// The versions of one run. `relay` is the first repeater's, `rest` everything else's.
#[derive(Clone, Copy, Debug)]
pub struct Versions {
    pub rest: Version,
    pub relay: Version,
}

impl Versions {
    pub fn all(version: Version) -> Versions {
        Versions {
            rest: version,
            relay: version,
        }
    }
}

pub fn run(name: &str, versions: Versions, seed: u64) -> Result<World, Error> {
    match name {
        "admin" => admin(versions, seed),
        "room" => room(versions, seed),
        "region" => region(versions, seed),
        _ => panic!("no scenario {name}"),
    }
}

fn add(
    w: &mut World,
    name: &str,
    version: Version,
    program: Program,
    seed: u64,
) -> Result<usize, Error> {
    w.add(name, &StockLib::open(version, program)?, seed)
}

/// The app frames that arrived since the last call.
fn news(w: &mut World) -> Vec<(usize, Vec<u8>)> {
    std::mem::take(&mut w.app)
}

/// Panics, showing the log, unless one of the new app frames of `node` starts with `start` and contains
/// `text`.
fn expect(w: &mut World, node: usize, start: u8, text: &str) {
    let found = news(w).iter().any(|(n, frame)| {
        *n == node
            && frame[0] == start
            && (text.is_empty() || frame.windows(text.len()).any(|t| t == text.as_bytes()))
    });
    assert!(
        found,
        "{} did not get frame {start:#x} with {text:?}\n{}",
        w.name(node),
        w.log
    );
}

fn command(w: &mut World, node: usize, line: &str, reply: &str) {
    let got = w.cli(node, line);
    assert!(
        got.contains(reply),
        "{} answered {line:?} with {got:?}, without {reply:?}",
        w.name(node)
    );
}

const SENT: u8 = 6;
const MESSAGE: u8 = 7;
const ACKNOWLEDGED: u8 = 0x82;
const LOGIN_ACCEPTED: u8 = 0x85;
const STATUS: u8 = 0x87;
const TRACE: u8 = 0x89;
const TELEMETRY: u8 = 0x8b;

/// Stock does not answer a wrong password.
fn log_in(w: &mut World, from: usize, to: &[u8; 32], password: &str, accepted: bool) {
    w.app_send(
        from,
        "login",
        &[&[26], &to[..], password.as_bytes()].concat(),
    );
    w.run(20_000);
    let answered = news(w)
        .iter()
        .any(|(n, frame)| *n == from && frame[0] == LOGIN_ACCEPTED);
    assert_eq!(answered, accepted, "login with {password:?}\n{}", w.log);
}

/// Alice - R1 - R2 - Bob, and Sens at R2. Adverts, messages, administration over the air, telemetry, a trace
/// and a reboot.
fn admin(versions: Versions, seed: u64) -> Result<World, Error> {
    let mut world = World::new();
    let w = &mut world;
    let alice = add(w, "Alice", versions.rest, Program::Companion, seed)?;
    let r1 = add(w, "R1", versions.relay, Program::Repeater, seed + 1)?;
    let r2 = add(w, "R2", versions.rest, Program::Repeater, seed + 2)?;
    let sens = add(w, "Sens", versions.rest, Program::Sensor, seed + 3)?;
    let bob = add(w, "Bob", versions.rest, Program::Companion, seed + 4)?;
    for (a, b) in [(alice, r1), (r1, r2), (r2, sens), (r2, bob)] {
        w.link(a, b);
    }
    w.run(3000);
    for i in [r1, r2, sens] {
        command(w, i, "ver", "-> v1.");
    }
    for i in [alice, bob] {
        w.app_start(i);
    }
    for i in [r1, r2, sens] {
        let line = format!("set name {}", w.name(i));
        command(w, i, &line, "OK");
    }
    w.run(30_000);
    for i in [r1, r2, sens] {
        command(w, i, "advert", "OK");
        w.run(15_000);
    }
    for i in [alice, bob] {
        w.app_send(i, "", &[7, 1]);
        w.run(15_000);
    }
    let [k1, k2, ks, kb] = [r1, r2, sens, bob].map(|i| w.stock(i).public_key());
    news(w);

    for text in ["hello bob", "second, direct"] {
        w.app_text(alice, &kb, 0, text);
        w.run(20_000);
        let frames = news(w);
        let got = |node, start| frames.iter().any(|(n, f)| *n == node && f[0] == start);
        assert!(
            got(alice, SENT) && got(bob, MESSAGE) && got(alice, ACKNOWLEDGED),
            "{text}\n{}",
            w.log
        );
    }

    log_in(w, alice, &k2, "nope", false);
    log_in(w, alice, &k2, "password", true);
    for (line, reply) in [
        ("ver", "v1."),
        ("get name", "R2"),
        ("clock", "2027"),
        ("neighbors", ""),
        ("set flood.max 32", "OK"),
        ("get flood.max", "32"),
        ("region", "*"),
    ] {
        w.app_text(alice, &k2, 1, line);
        w.run(15_000);
        expect(w, alice, MESSAGE, reply);
    }
    w.app_send(alice, "status R2", &[&[27], &k2[..]].concat());
    w.run(15_000);
    expect(w, alice, STATUS, "");

    log_in(w, alice, &ks, "password", true);
    w.app_send(alice, "telemetry Sens", &[&[39, 0, 0, 0], &ks[..]].concat());
    w.run(15_000);
    expect(w, alice, TELEMETRY, "");
    w.app_text(alice, &ks, 1, "magic");
    w.run(15_000);
    expect(w, alice, MESSAGE, "");

    w.app_send(
        alice,
        "trace R1,R2,R1",
        &[36, 1, 2, 3, 4, 0, 0, 0, 0, 0, k1[0], k2[0], k1[0]],
    );
    w.run(15_000);
    expect(w, alice, TRACE, "");

    w.app_text(alice, &k2, 1, "reboot");
    w.run(15_000);
    assert_eq!((w.stock(r2).reboots(), w.stock(r2).public_key()), (1, k2));
    command(w, r2, "get flood.max", "32");
    w.app_text(alice, &k2, 1, "get name");
    w.run(15_000);
    expect(w, alice, MESSAGE, "R2");
    Ok(world)
}

/// Alice - R1 - Room - Bob. Both log in; Alice posts, and the room server passes it on to Bob.
fn room(versions: Versions, seed: u64) -> Result<World, Error> {
    let mut world = World::new();
    let w = &mut world;
    let alice = add(w, "Alice", versions.rest, Program::Companion, seed)?;
    let r1 = add(w, "R1", versions.relay, Program::Repeater, seed + 1)?;
    let room = add(w, "Room", versions.rest, Program::Room, seed + 2)?;
    let bob = add(w, "Bob", versions.rest, Program::Companion, seed + 3)?;
    for (a, b) in [(alice, r1), (r1, room), (room, bob)] {
        w.link(a, b);
    }
    w.run(3000);
    for i in [alice, bob] {
        w.app_start(i);
    }
    command(w, room, "set name Room", "OK");
    w.run(30_000);
    command(w, room, "advert", "OK");
    w.run(15_000);
    let key = w.stock(room).public_key();
    news(w);

    log_in(w, alice, &key, "wrong", false);
    log_in(w, alice, &key, "hello", true);
    log_in(w, bob, &key, "hello", true);
    w.app_text(alice, &key, 0, "first post");
    w.run(60_000);
    let author = w.stock(alice).public_key();
    let frames = news(w);
    let pushed = |(n, f): &(usize, Vec<u8>)| {
        *n == bob
            && f[0] == MESSAGE
            && f[1..7] == key[..6]
            && f[8] == 2
            && f[13..17] == author[..4]
            && &f[17..] == b"first post"
    };
    assert!(
        frames
            .iter()
            .any(|(n, f)| *n == alice && f[0] == ACKNOWLEDGED),
        "not acknowledged\n{}",
        w.log
    );
    assert!(
        frames.iter().any(pushed),
        "Bob did not get the post\n{}",
        w.log
    );
    assert!(
        !frames.iter().any(|(n, f)| *n == alice && f[0] == MESSAGE),
        "Alice got her own post\n{}",
        w.log
    );
    Ok(world)
}

/// Alice - R1 - R2 - Bob, with two bytes of path for each hop. The repeaters relay only the region "test".
fn region(versions: Versions, seed: u64) -> Result<World, Error> {
    let mut world = World::new();
    let w = &mut world;
    let alice = add(w, "Alice", versions.rest, Program::Companion, seed)?;
    let r1 = add(w, "R1", versions.relay, Program::Repeater, seed + 1)?;
    let r2 = add(w, "R2", versions.rest, Program::Repeater, seed + 2)?;
    let bob = add(w, "Bob", versions.rest, Program::Companion, seed + 3)?;
    for (a, b) in [(alice, r1), (r1, r2), (r2, bob)] {
        w.link(a, b);
    }
    w.run(3000);
    for i in [alice, bob] {
        w.app_start(i);
        w.app_send(i, "two-byte paths", &[61, 0, 1]);
        w.run(10);
    }
    w.run(30_000);
    for i in [alice, bob] {
        w.app_send(i, "", &[7, 1]);
        w.run(15_000);
    }
    for i in [r1, r2] {
        command(w, i, "region put test", "OK");
        command(w, i, "region denyf *", "OK");
        command(w, i, "region save", "OK");
    }
    let to = w.stock(bob).public_key();
    news(w);

    w.app_text(alice, &to, 0, "no region");
    w.run(20_000);
    let first = w.sent.len();
    assert!(
        !news(w).iter().any(|(n, _)| *n == bob),
        "relayed without a region\n{}",
        w.log
    );

    let key = Functions::open(versions.rest)?.region_key("#test");
    for i in [alice, bob] {
        w.app_send(i, "region test", &[&[54, 0], &key[..]].concat());
        w.run(10);
    }
    w.app_text(alice, &to, 0, "in the region");
    w.run(20_000);
    let frames = news(w);
    let got = |node, start| frames.iter().any(|(n, f)| *n == node && f[0] == start);
    assert!(
        got(bob, MESSAGE) && got(alice, ACKNOWLEDGED),
        "not delivered\n{}",
        w.log
    );
    let relayed = |by, hops| {
        w.sent[first..].iter().any(|s| {
            s.node == by
                && s.kind() == 2
                && s.route() == 0
                && s.hash_size() == 2
                && s.hops() == hops
        })
    };
    assert!(
        relayed(r1, 1) && relayed(r2, 2),
        "no scoped flood with two-byte hops\n{}",
        w.log
    );
    Ok(world)
}
