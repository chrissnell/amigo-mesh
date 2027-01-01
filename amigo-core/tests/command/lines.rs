use amigo_core::command::{Command, Refusal, RegionCommand, Reply, parse, parse::Text};
use amigo_core::limits::{COMMAND_PREFIX, MAX_COMMAND_REPLY};
use amigo_core::{EpochSecs, IdentitySlot, Origin, Permissions, ReplyText};
use amigo_proto::PublicKey;
use amigo_radio::{Hertz, LoraParams};
use std::fmt::Write;

use super::node::{ADMIN, ENDPOINT, Node, RELAY, RULES, SIGNED};

const USB: Origin = Origin::Usb;
const KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899AABBCCDDEEFF";

fn read(line: &str, origin: Origin) -> Result<Command<'_>, Refusal<'_>> {
    parse(line, origin, RELAY)
}

#[test]
fn app_prefix() {
    let mut node = Node::new(RULES);
    for (line, answer) in [
        ("0f|get cad", "0f|> off"),
        ("  0f|get cad", "0f|> off"),
        ("0f|nonsense", "0f|Unknown command"),
        ("0f|x", "Unknown command"),
        ("0f|xy", "0f|Unknown command"),
        ("0f| get cad", "0f|Unknown command"),
        ("0|get cad", "Unknown command"),
        ("0f|set name A|B", "0f|OK"),
        ("0f|get name", "0f|> A|B"),
        ("\u{e9}|get cad", "\u{e9}|> off"),
        ("get cad\0junk", "> off"),
        ("0f|g\0junk", "Unknown command"),
    ] {
        node.expect(line, ADMIN, answer);
    }

    let long = "x".repeat(200);
    let line = format!("0f|get {long}");
    let answer = node.line(&line, ADMIN);
    assert_eq!(answer.len(), COMMAND_PREFIX + MAX_COMMAND_REPLY);
    assert!(answer.starts_with("0f|??: xxx"));
    assert_eq!(answer.len(), ReplyText::MAX);
}

#[test]
fn a_long_reply_is_cut_at_a_character() {
    for (prefix, skipped) in [("", 0), ("", 1), ("0f|", 0), ("0f|", 1), ("0f|", 2)] {
        let mut reply = Reply::new(prefix);
        write!(reply, "{}{}", "x".repeat(skipped), "\u{20ac}".repeat(60)).unwrap();
        write!(reply, "y").unwrap();
        assert!(reply.is_cut());
        let whole = (MAX_COMMAND_REPLY - skipped) / 3 * 3 + skipped;
        assert_eq!(reply.text().len(), whole);
        assert!(reply.text().ends_with('\u{20ac}'), "nothing follows a cut");
        assert_eq!(reply.as_str(), format!("{prefix}{}", reply.text()));
    }
    let mut reply = Reply::new("0f|");
    write!(reply, "{}", "x".repeat(MAX_COMMAND_REPLY)).unwrap();
    assert!(!reply.is_cut());
}

#[test]
fn commands_are_read() {
    let whole = PublicKey(*b"\x00\x11\x22\x33\x44\x55\x66\x77\x88\x99\xaa\xbb\xcc\xdd\xee\xff\x00\x11\x22\x33\x44\x55\x66\x77\x88\x99\xaa\xbb\xcc\xdd\xee\xff");
    for (line, command) in [
        ("advert", Command::Advert { flood: true }),
        ("advert.zerohop", Command::Advert { flood: false }),
        ("advert.zerohops", Command::Advert { flood: true }),
        ("clock", Command::Clock),
        ("clock sync", Command::ClockSync),
        ("clock reset", Command::ClockReset),
        ("clock resets", Command::Clock),
        (
            "time 1767225600",
            Command::SetTime(EpochSecs(1_767_225_600)),
        ),
        ("version", Command::Version),
        ("board", Command::Board),
        ("power", Command::Power),
        ("clear stats", Command::ClearStats),
        ("stats-core", Command::StatsCore),
        ("stats-radio", Command::StatsRadio),
        ("stats-packets", Command::StatsPackets),
        ("neighbors", Command::Neighbours),
        ("discover.neighbors ", Command::DiscoverNeighbours),
        ("get acl", Command::AccessList),
        ("erase confirm", Command::Erase),
        ("signer", Command::Signers),
        (&format!("signer add {KEY}"), Command::AddSigner(whole)),
        ("relay", Command::Relay),
        ("relay enable", Command::EnableRelay(true)),
        ("relay disable", Command::EnableRelay(false)),
        ("trial", Command::Trial),
        ("trial confirm", Command::ConfirmTrial),
        ("trial revert", Command::RevertTrial),
        ("crash", Command::Crash),
        ("crash clear", Command::ClearCrash),
        ("events", Command::Events),
        ("radio status", Command::RadioStatus),
        ("use endpoint", Command::Use(IdentitySlot::Endpoint)),
        ("use relay", Command::Use(IdentitySlot::Relay)),
        ("region", Command::Region(RegionCommand::Tree)),
        ("sensor get a b", Command::SensorGet(Text("a b"))),
        (
            "sensor set a b c",
            Command::SensorSet {
                name: Text("a"),
                value: Text("b"),
            },
        ),
        (
            "sensor set a",
            Command::SensorSet {
                name: Text("a"),
                value: Text("null"),
            },
        ),
        ("sensor list", Command::SensorList { start: 0 }),
        ("sensor list 12", Command::SensorList { start: 12 }),
        (
            "tempradio 910.525.0,62.5.0,7.0,5.0,30.0",
            Command::TempRadio {
                frequency: Hertz(910_525_000),
                lora: LoraParams {
                    bandwidth: Hertz(62_500),
                    sf: 7,
                    cr: 5,
                },
                minutes: 30,
            },
        ),
    ] {
        assert_eq!(read(line, USB), Ok(command), "{line}");
    }
}

#[test]
fn keys_are_read_whole_or_from_the_start() {
    let Ok(Command::SetPermissions { key, permissions }) = read("setperm 0011aA 3", ADMIN) else {
        panic!();
    };
    assert_eq!(
        (key.as_bytes(), key.whole()),
        (&[0x00, 0x11, 0xAA][..], None)
    );
    assert_eq!(permissions, Permissions(3));
    let line = format!("neighbor.remove {KEY}");
    let Ok(Command::RemoveNeighbour(key)) = read(&line, ADMIN) else {
        panic!()
    };
    assert_eq!(key.whole().unwrap().0[..3], [0x00, 0x11, 0x22]);

    let bad = Err(Refusal::Text("Err - bad pubkey"));
    for hex in ["", "0", "0g", "+1", &format!("{KEY}00")] {
        assert_eq!(read(&format!("setperm {hex}x 1"), ADMIN), bad);
        for action in ["add", "remove", "clear"] {
            assert_eq!(
                read(&format!("signer {action} {hex}"), USB),
                bad,
                "{action} {hex}"
            );
        }
    }
    assert_eq!(read("signer add 0011", USB), bad, "the start is not enough");
    assert!(matches!(
        read("signer remove 0011", USB),
        Ok(Command::RemoveSigner(_))
    ));
    for permissions in ["-1", "256"] {
        let line = format!("setperm 00 {permissions}");
        assert_eq!(
            read(&line, ADMIN),
            Err(Refusal::Text("Err - invalid params"))
        );
    }
}

#[test]
fn signer_needs_signature() {
    for action in ["add", "remove"] {
        let line = format!("signer {action} {KEY}");
        let refusal = Refusal::Text("Error, needs USB or a signed command");
        assert_eq!(read(&line, ADMIN), Err(refusal));
        for origin in [SIGNED, USB, Origin::Application] {
            assert!(read(&line, origin).is_ok());
        }
    }
    let line = format!("signer clear {KEY}");
    for origin in [ADMIN, SIGNED] {
        assert_eq!(read(&line, origin), Err(Refusal::Text("Error, USB only")));
    }
    assert!(matches!(read(&line, USB), Ok(Command::ClearSigner(_))));
}

#[test]
fn some_commands_are_not_for_the_mesh() {
    let usb_only = Refusal::Text("Error, USB only");
    let unknown = Refusal::Text("Unknown command");
    for (line, refusal) in [
        ("clock reset", usb_only),
        ("relay enable", usb_only),
        ("relay disable", usb_only),
        ("trial confirm", usb_only),
        ("trial revert", usb_only),
        ("use endpoint", usb_only),
        ("use relay", usb_only),
        ("erase", unknown),
        ("erase confirm", unknown),
        ("stats-core", unknown),
        ("stats-radio", unknown),
        ("stats-packets", unknown),
    ] {
        for origin in [ADMIN, SIGNED] {
            assert_eq!(read(line, origin), Err(refusal), "{line}");
        }
        for origin in [USB, Origin::Application] {
            assert!(line == "erase" || read(line, origin).is_ok(), "{line}");
        }
    }
    assert_ne!(
        read("erase", USB),
        Ok(Command::Erase),
        "it must be confirmed"
    );
}

/// The official app sends these to a repeater.
#[test]
fn commands_of_the_app_are_known() {
    let set = format!("set prv.key {KEY}{KEY}");
    for line in [
        "ver",
        "neighbors",
        "region default",
        "region list allowed",
        "region list denied",
        "get radio",
        "get repeat",
        "get name",
        "get lat",
        "get lon",
        "get owner.info",
        "get advert.interval",
        "get flood.advert.interval",
        "get path.hash.mode",
        "get role",
        "get public.key",
        "set radio 910.525,62.5,7,5",
        "set repeat on",
        "set name a",
        "set lat 1",
        "set lon 1",
        "set owner.info a",
        "set advert.interval 60",
        "set flood.advert.interval 3",
        "set path.hash.mode 1",
        "set guest.password a",
        "password a",
        "time 1767225600",
        "setperm 00 1",
        "neighbor.remove 00",
        "region put a",
        "region remove a",
        "region allowf a",
        "region denyf a",
        "region default a",
        "region save",
        "region home",
        "region load",
        "discover.neighbors",
        "reboot",
        "advert",
        "clock sync",
        "clear stats",
        "get af",
        "get tx",
        "get freq",
        "get rxdelay",
        "get txdelay",
        "get direct.txdelay",
    ] {
        assert!(read(line, ADMIN).is_ok(), "{line}");
    }
    for (line, answer) in [
        (set.as_str(), "Error, USB only"),
        ("start ota", "Error"),
        ("log start", "Error: unsupported"),
    ] {
        assert_eq!(read(line, ADMIN), Err(Refusal::Text(answer)), "{line}");
    }
}

/// MeshCore's commands match by their start, so an old name could hide a new one.
#[test]
fn no_command_hides_another() {
    let (hex, mut seen) = (KEY, Vec::new());
    let lines = [
        "reboot",
        "poweroff",
        "erase confirm",
        "advert",
        "advert.zerohop",
        "clock",
        "clock sync",
        "clock reset",
        "time 1",
        "ver",
        "board",
        "power",
        "clear stats",
        "stats-core",
        "stats-radio",
        "stats-packets",
        "neighbors",
        "neighbor.remove 00",
        "discover.neighbors",
        "setperm 00 1",
        "get acl",
        "sensor get a",
        "sensor set a 1",
        "sensor list",
        "tempradio 910,62.5,7,5,1",
        "password a",
        "region",
        "region def a",
        "region load",
        "region save",
        "region allowf a",
        "region denyf a",
        "region get a",
        "region home",
        "region home a",
        "region default",
        "region default a",
        "region default <null>",
        "region put a",
        "region remove a",
        "region list allowed",
        "region list denied",
        "signer",
        &format!("signer add {hex}"),
        &format!("signer remove {hex}"),
        &format!("signer clear {hex}"),
        "relay",
        "relay enable",
        "relay disable",
        "trial",
        "trial confirm",
        "trial revert",
        "crash",
        "crash clear",
        "events",
        "radio status",
        "use endpoint",
        "use relay",
    ];
    for line in lines {
        let command = format!("{:?}", read(line, USB).unwrap());
        assert!(
            !seen.contains(&command),
            "{line:?} is taken for another: {command}"
        );
        seen.push(command);
    }
}

#[test]
fn the_slot_goes_into_the_change() {
    let node = Node::new(RULES);
    for slot in [RELAY, ENDPOINT] {
        for line in [
            "password x",
            "set name x",
            "set owner.info x",
            "set advert.interval 60",
        ] {
            let Ok(Command::Set(set)) = parse(line, USB, slot) else {
                panic!("{line}")
            };
            assert_eq!(set.change(&node.settings).identity(), Some(slot));
        }
    }
}
