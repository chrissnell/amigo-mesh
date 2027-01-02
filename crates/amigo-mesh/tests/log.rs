//! The log of whole nodes never says what nobody else may know.

mod apps_common;
mod node_common;
mod storage_common;

use std::cell::RefCell;
use std::future::pending;
use std::rc::Rc;

use amigo_core::crypto::seal;
use amigo_core::settings::{SettingOf, UsbLog};
use amigo_core::{IdentityKeys, IdentitySlot, NodeConfig};
use amigo_mesh::console::{Console, Input, Log, Output};
use amigo_mesh::handle::*;
use amigo_mesh::rng::ChaCha20Rng;
use amigo_mesh::start::ConsoleCell;
use amigo_mesh::storage::saver::SeedableRng;
use amigo_proto::{
    Anon, MAX_FRAME, Packet, PathHashSize, PathRef, PayloadType, PlainBuf, Route, build,
};
use apps_common::*;
use node_common::*;

/// Nobody types, and everything is read at once.
#[derive(Clone, Default)]
struct Reader(Rc<RefCell<Vec<u8>>>);

impl Input for Reader {
    async fn read(&mut self, _: &mut [u8]) -> usize {
        pending().await
    }
}

impl Output for Reader {
    async fn write(&mut self, bytes: &[u8]) -> usize {
        self.0.borrow_mut().extend(bytes);
        bytes.len()
    }

    async fn flush(&mut self) {}
}

fn read_log(world: &mut World, device: usize) -> Reader {
    let reader = Reader::default();
    let log: &'static Log = Box::leak(Box::new(Log::new(named("log"))));
    world.devices[device].chip.state.borrow_mut().usb = Some(log);
    let cell: &'static mut ConsoleCell = Box::leak(Box::default());
    let (_, port) = cell.port();
    let time = world.executor.time.clone();
    let console = Console::new(port, reader.clone(), reader.clone(), time, log);
    world
        .executor
        .spawn(async move { match console.run().await {} });
    reader
}

const SECRET: &str = "meet at the harbour";
const CHANNEL_SECRET: &str = "the blue boat sails";
const DATA: &[u8] = b"numbers 4711";
const ADMIN: &str = "open-sesame-1";
const GUEST: &str = "friends-only-2";
const WRONG: &str = "no-such-word-3";

/// A login with a password, from somebody new.
fn login(to: PublicKey, number: u64, password: &str) -> Vec<u8> {
    let keys = IdentityKeys::try_create(&mut ChaCha20Rng::seed_from_u64(number), None).unwrap();
    let secret = keys.exchange(&to).unwrap();
    let plain = build::login(1_900_000_000, password.as_bytes()).unwrap();
    let mut buffer = PlainBuf::new();
    let sealed = seal(&secret, plain.as_slice(), &mut buffer).unwrap();
    let (to, from) = (to.node_hash(), *keys.public());
    let payload = Anon { to, from, sealed }.to_payload().unwrap();
    let path = PathRef::empty(PathHashSize::One);
    let packet = Packet::new(Route::Flood, PayloadType::AnonReq, path, payload.as_slice()).unwrap();
    let mut frame = [0; MAX_FRAME];
    let len = packet.write(&mut frame).unwrap();
    frame[..len].to_vec()
}

/// Two nodes send each other one of everything, and one gets its passwords and a new key. Returns
/// what their logs say, and the replies on the console.
fn busy_hour(level: UsbLog, private_key: &str) -> (String, Vec<String>) {
    let with_level = |_, config: NodeConfig| {
        let slot = IdentitySlot::Endpoint;
        let more = [
            SettingOf::UsbLog(level),
            SettingOf::StockAdmin(true),
            SettingOf::AdminPassword(slot, ADMIN),
        ];
        let settings = [config.settings, &more].concat();
        let settings = settings.leak();
        in_channel("sign", NodeConfig { settings, ..config })
    };
    let (mut world, keys) = acquainted_with(["Ann", "Ben"], with_level);
    let logs = [0, 1].map(|device| read_log(&mut world, device));
    let (ann, ben) = (world.mesh(0), world.mesh(1));
    world.advance(secs(3));
    let texts = ben.subscribe(Filter::text()).unwrap();
    let texts = world.spawn(async move {
        let mut texts = texts;
        (texts.next().await, texts.next().await)
    });
    let sign = world.finish(secs(1), async move { ann.channel_named("sign").await });
    let sign = sign.unwrap().id;
    let port = Port(0xC000);
    for message in [
        Outgoing::text(keys[1], SECRET),
        Outgoing::channel_text(sign, CHANNEL_SECRET),
        Outgoing::data(keys[1], port, DATA),
        Outgoing::channel_data(sign, port, DATA),
        Outgoing::command(keys[1], port, DATA),
    ] {
        // Nobody wants the data, which does not matter here.
        let _ = world.finish(secs(180), async move { ann.send_and_wait(message).await });
    }
    assert!(texts.borrow().is_some(), "both texts arrived");

    let before = world.air.len();
    for (number, password) in [(1, ADMIN), (2, WRONG)] {
        world.hear(1, &login(keys[1], number, password));
        world.advance(secs(20));
    }
    assert!(world.air.len() > before, "one login was right");
    let replies = [
        "set guest.password friends-only-2",
        "get guest.password",
        &format!("set prv.key {private_key}"),
        "get prv.key",
        "advert",
    ]
    .map(|line| {
        world.command(1, line);
        world.advance(secs(3));
        world.reply(1).unwrap_or_default()
    });
    world.advance(secs(400));
    let logs = logs.map(|log| String::from_utf8(log.0.take()).unwrap());
    (logs.concat(), replies.into())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}

#[test]
fn no_text_password_or_secret_at_any_level() {
    let mut private_key = [0x40; 64];
    for (at, byte) in private_key.iter_mut().enumerate().skip(1).take(30) {
        *byte = u8::try_from(at * 7).unwrap();
    }
    let key = hex(&private_key);
    let levels = [
        UsbLog::Warnings,
        UsbLog::Info,
        UsbLog::Packets,
        UsbLog::Details,
    ];
    let mut lengths = Vec::new();
    for level in levels {
        let (log, replies) = busy_hour(level, &key);
        println!("{log}");
        assert!(
            replies[0].contains("OK") || replies[0].contains(GUEST),
            "{replies:?}"
        );
        assert!(replies[1].contains(GUEST), "{replies:?}");
        assert!(replies[2].contains("OK"), "{replies:?}");

        let log = log.to_uppercase();
        for secret in [
            SECRET.as_bytes(),
            CHANNEL_SECRET.as_bytes(),
            DATA,
            ADMIN.as_bytes(),
            GUEST.as_bytes(),
            WRONG.as_bytes(),
            // That of the channel.
            &[7; 32],
            &private_key,
        ] {
            // Any part of it, as text or in hex.
            for part in secret.windows(4) {
                assert!(!log.contains(&hex(part)), "{level:?}: {}", hex(part));
            }
            let Ok(text) = str::from_utf8(secret) else {
                continue;
            };
            let text = text.to_uppercase();
            for text in [text.clone(), text.replace(' ', "_")] {
                for at in 0..=text.len().saturating_sub(6) {
                    let part = &text[at..at + 6];
                    assert!(!log.contains(part), "{level:?}: {part}");
                }
            }
        }
        for event in ["PATH", "ADDRESS", "CHANNEL", "ADVERT"] {
            let has = log.contains(&format!("EVENT={event} "));
            assert_eq!(has, level == UsbLog::Details, "{event}");
        }
        lengths.push(log.len());
    }
    assert!(lengths.is_sorted(), "{lengths:?}");
}
