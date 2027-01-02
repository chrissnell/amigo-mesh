use amigo_core::command::{Command, Reply, SettingName, Shown, parse};
use amigo_core::config::{BoardLimits, EndpointKind, Profile};
use amigo_core::event::{ChangeError, PersistError};
use amigo_core::settings::{RelayMode, Rules, SettingOf, SettingsError, TextAttempts};
use amigo_core::{IdentityKeys, Origin, SettingsChange};
use amigo_radio::{Dbm, Hertz};

use super::node::{ADMIN, ENDPOINT, Node, RELAY, RULES, SIGNED};

const USB: Origin = Origin::Usb;

const BOARD: Rules = Rules {
    board: BoardLimits {
        min_frequency: Hertz(863_000_000),
        max_frequency: Hertz(928_500_000),
        min_power: Dbm(-35),
        max_power: Dbm(111),
        default_power: Dbm(87),
        fem_rx_gain: true,
        fem_tx_gain: false,
        adc_multiplier: true,
    },
    ..RULES
};

/// The private key is hex in both ways of writing it.
fn with_keys(rules: Rules) -> (Node, String) {
    let mut node = Node::new(rules);
    let mut private = [0x5a; 64];
    private[0] = 0x58;
    private[31] = 0x5a;
    node.keys = Some(IdentityKeys::from_private(&private).unwrap());
    (node, private.iter().map(|b| format!("{b:02X}")).collect())
}

/// What the website that sets up a node asks for and saves. It wants `> ` before a value and `OK`
/// before the result of a change, and appends `.0` to numbers.
#[test]
fn config_page_session() {
    let mut node = Node::new(BOARD);
    node.compare_with_whole();
    for name in [
        "radio",
        "repeat",
        "name",
        "lat",
        "lon",
        "owner.info",
        "advert.interval",
        "role",
        "flood.advert.interval",
        "path.hash.mode",
        "af",
        "tx",
        "rxdelay",
        "txdelay",
        "direct.txdelay",
        "guest.password",
    ] {
        let answer = node.usb(&format!("get {name}"));
        assert!(answer.starts_with("> "), "{name}: {answer}");
        if name == "radio" {
            assert_eq!(answer.split(',').count(), 4);
        }
    }
    for line in [
        "set radio 910.525.0,62.5.0,7.0,5.0",
        "set repeat on",
        "set name Hill",
        "set lat 47.606.0",
        "set lon -122.332.0",
        "set owner.info Ask Ann|or Bob",
        "set advert.interval 120.0",
        "set flood.advert.interval 12.0",
        "set path.hash.mode 1.0",
        "set guest.password guest",
        "region put west",
        "region denyf west",
        "region allowf west",
        "region save",
    ] {
        assert!(node.usb(line).starts_with("OK"), "{line}");
    }
    let password = node.usb("password secret");
    assert_eq!(password, "password now: secret");
    for (line, answer) in [
        ("get radio", "> 910.5250244,62.5,7,5"),
        ("get name", "> Hill"),
        ("get lat", "> 47.6059989"),
        ("get owner.info", "> Ask Ann|or Bob"),
        ("get advert.interval", "> 120"),
        ("get flood.advert.interval", "> 12"),
        ("get path.hash.mode", "> 1"),
        ("region default west", " default scope is now west"),
        ("region default", " default scope is west"),
        ("region default <null>", " default scope is now <null>"),
        ("region default", " default scope is <null>"),
        ("region list allowed", "*,west"),
        ("region list denied", "-none-"),
    ] {
        node.expect(line, USB, answer);
    }
}

/// The website that sets up a node appends `.0` to every number.
#[test]
fn values_with_an_extra_zero_are_saved() {
    let mut node = Node::new(BOARD);
    for (line, get, value) in [
        (
            "set radio 910.525.0,62.5.0,7.0,5.0",
            "get radio",
            "> 910.5250244,62.5,7,5",
        ),
        (
            "set radio 869.618,31.25,12,8",
            "get radio",
            "> 869.6179809,31.25,12,8",
        ),
        ("set tx 14.0", "get tx", "> 14"),
        ("set af 1.5.0", "get af", "> 1.5"),
        ("set lat 47.606.0", "get lat", "> 47.6059989"),
        ("set flood.max 12.0", "get flood.max", "> 12"),
    ] {
        assert!(node.usb(line).starts_with("OK"), "{line}");
        node.expect(get, USB, value);
    }
    assert_eq!(node.settings.radio.frequency, Some(Hertz(869_618_000)));
}

#[test]
fn a_typed_frequency_is_not_changed_by_rounding() {
    let mut node = Node::new(RULES);
    for khz in (863_000..=928_000).step_by(125) {
        node.usb(&format!("set freq {}.{:03}", khz / 1000, khz % 1000));
        assert_eq!(node.settings.radio.frequency, Some(Hertz(khz * 1000)));
    }
}

#[test]
fn every_name_reaches_its_own_setting() {
    for name in SettingName::ALL.iter().copied() {
        if name == SettingName::AdminPassword {
            continue;
        }
        let line = format!("get {}", name.text());
        assert_eq!(parse(&line, USB, RELAY), Ok(Command::Get(name)), "{line}");
        for value in ["on", "off", "1", "none", "910.525,62.5,7,5", "info", "1,2"] {
            let line = format!("set {} {value}", name.text());
            if let Ok(Command::Set(set)) = parse(&line, USB, RELAY) {
                assert_eq!(set.name, name, "{line}");
            }
        }
    }
}

#[test]
fn limits_of_the_board_are_named() {
    let mut node = Node::new(BOARD);
    for (line, answer) in [
        ("get tx", "> 21.75"),
        ("set tx 28", "Error, must be -8 to 27"),
        ("set tx -9", "Error, must be -8 to 27"),
        ("set tx 27", "OK"),
        ("set tx -8", "OK"),
        ("get tx", "> -8"),
        ("set freq 433", "Error, must be 863 to 928.5 MHz"),
        ("set radio 433,62.5,7,5", "Error, invalid radio params"),
        ("set dutycycle 0.9", "ERROR: dutycycle must be 1-100"),
        ("set dutycycle 1", "OK - 1.0%"),
        ("set dutycycle 100.1", "ERROR: dutycycle must be 1-100"),
        ("get radio", "> 0.0,62.5,8,5"),
        ("get radio.fem.rxgain", "> on"),
        ("set radio.fem.rxgain off", "OK - LoRa FEM RX gain off"),
        ("get radio.fem.rxgain", "> off"),
        ("set radio.fem.rxgain on", "OK - LoRa FEM RX gain on"),
        ("set radio.fem.rxgain x", "Error: state must be on or off"),
        ("get adc.multiplier", "> 0.000"),
        ("set adc.multiplier 1.2345", "OK - multiplier set to 1.235"),
        ("get adc.multiplier", "> 1.235"),
        ("set adc.multiplier 11", "Error, must be 0-10"),
        (
            "set adc.multiplier 0",
            "OK - using default board multiplier",
        ),
    ] {
        node.expect(line, USB, answer);
    }
    Node::new(RULES).expect("set radio.fem.rxgain on", USB, "Error: unsupported");
}

#[test]
fn our_own_settings() {
    let mut node = Node::new(RULES);
    for (line, answer) in [
        ("get admin.login", "> on"),
        ("set admin.login off", "OK"),
        ("get admin.login", "> off"),
        ("get key.export", "> off"),
        ("set key.export on", "OK"),
        ("get key.export", "> on"),
        ("set key.export yes", "Error, must be on or off"),
        ("get airtime.limit", "> on"),
        ("set airtime.limit off", "OK"),
        ("get airtime.limit", "> off"),
        ("get usb.log", "> warnings"),
        ("set usb.log packets", "OK"),
        ("get usb.log", "> packets"),
        ("set usb.log details", "OK"),
        ("get usb.log", "> details"),
        ("set usb.log info", "OK"),
        ("get usb.log", "> info"),
        (
            "set usb.log all",
            "Error, must be: warnings, info, packets, or details",
        ),
        ("get flood.second.chance", "> off"),
        ("set flood.second.chance on", "OK"),
        ("get flood.second.chance", "> on"),
        ("get text.attempts", "> 3,1"),
        ("set text.attempts 2,2", "OK"),
        ("get text.attempts", "> 2,2"),
        ("set text.attempts 3,2", "Error, must be 1-4 in total"),
        ("set text.attempts 0,0", "Error, must be 1-4 in total"),
        ("set text.attempts 2", "Error, must be 1-4 in total"),
        ("set text.attempts 256,1", "Error, must be 1-4 in total"),
        ("get auto.add", "> off"),
        ("set auto.add on", "OK"),
        ("get auto.add", "> on"),
        ("set flood.second.chance onX", "Error, must be on or off"),
        ("get usb.logs", "??: usb.logs"),
    ] {
        node.expect(line, USB, answer);
    }
}

#[test]
fn what_a_command_does_not_name_stays() {
    let mut node = Node::new(RULES);
    node.settings.auto_add.max_hops = 3;
    node.settings.text_attempts = TextAttempts {
        direct: 3,
        flood: 1,
        no_path: 2,
    };
    node.usb("set auto.add on");
    node.usb("set text.attempts 1,1");
    assert_eq!(node.settings.auto_add.max_hops, 3);
    assert_eq!(
        node.settings.text_attempts,
        TextAttempts {
            direct: 1,
            flood: 1,
            no_path: 2
        }
    );
    node.settings.auto_add.room = false;
    node.expect("get auto.add", USB, "> partly");
}

#[test]
fn the_airtime_limit_in_force_is_shown() {
    let node = Node::new(RULES);
    let shown = Shown {
        settings: &node.settings,
        slot: RELAY,
        keys: None,
        legal_limit: Some(1),
    };
    let mut reply = Reply::new("");
    SettingName::AirtimeLimit.show(&shown, USB, &mut reply);
    assert_eq!(reply.as_str(), "> on, 0.1%");
}

#[test]
fn relay_not_allowed_says_why() {
    let not_allowed = Rules {
        relay_allowed: false,
        ..RULES
    };
    let combined = Rules {
        profile: Profile::Combined(EndpointKind::Sensor),
        ..RULES
    };
    let sensor = Rules {
        profile: Profile::Sensor,
        ..RULES
    };
    for (rules, origin, line, answer) in [
        (
            not_allowed,
            ADMIN,
            "set repeat on",
            "Error, relaying is not allowed on this node",
        ),
        (
            not_allowed,
            ADMIN,
            "set repeat off",
            "OK - repeat is now OFF",
        ),
        (
            sensor,
            USB,
            "set repeat on",
            "Error, this kind of node does not relay",
        ),
        (sensor, USB, "set repeat off", "OK - repeat is now OFF"),
        (
            combined,
            ADMIN,
            "set repeat on",
            "Error, relaying cannot be enabled or disabled over the mesh",
        ),
        (combined, ADMIN, "set repeat off", "OK - repeat is now OFF"),
        (RULES, ADMIN, "set repeat off", "OK - repeat is now OFF"),
        (RULES, ADMIN, "set repeat on", "OK - repeat is now ON"),
    ] {
        Node::new(rules).expect(line, origin, answer);
    }

    // Turning off what is disabled must not enable it.
    let mut node = Node::new(combined);
    assert_eq!(node.settings.relay, RelayMode::Disabled);
    node.usb("set repeat off");
    assert_eq!(node.settings.relay, RelayMode::Disabled);
    node.usb("set repeat on");
    node.usb("set repeat off");
    assert_eq!(node.settings.relay, RelayMode::Paused);
}

#[test]
fn trial_on_lower_power() {
    let mut node = Node::new(RULES);
    node.expect("set tx 20", USB, "OK");
    assert_eq!(node.settings.power_trial, None);
    node.expect("set tx 21", ADMIN, "OK");
    assert_eq!(node.settings.power_trial, None);
    node.expect("set tx 10", ADMIN, "OK");
    assert_eq!(node.settings.power_trial.unwrap().old, Dbm::from_whole(21));
    node.expect("set radio 910.525,62.5,7,5", SIGNED, "OK - reboot to apply");
    assert!(node.settings.radio_trial.is_some());
}

#[test]
fn roles() {
    for (profile, slot, role) in [
        (Profile::Repeater, RELAY, "> repeater"),
        (Profile::Sensor, ENDPOINT, "> sensor"),
        (Profile::Companion, ENDPOINT, "> companion"),
        (Profile::Combined(EndpointKind::Sensor), RELAY, "> repeater"),
        (
            Profile::Combined(EndpointKind::Sensor),
            ENDPOINT,
            "> sensor",
        ),
    ] {
        let mut node = Node::new(Rules { profile, ..RULES });
        node.slot = slot;
        node.expect("get role", USB, role);
    }
}

#[test]
fn a_command_changes_the_identity_it_was_sent_to() {
    let mut node = Node::new(Rules {
        profile: Profile::Combined(EndpointKind::Chat),
        ..RULES
    });
    for (slot, name) in [(ENDPOINT, "Cabin"), (RELAY, "Hill")] {
        node.slot = slot;
        node.usb(&format!("set name {name}"));
        node.usb(&format!("password {name}"));
        node.usb("set advert.interval 60");
    }
    for (slot, name) in [(ENDPOINT, "Cabin"), (RELAY, "Hill")] {
        assert_eq!(node.settings.identity(slot).name.as_str(), name);
        assert_eq!(
            node.settings
                .passwords(slot)
                .admin
                .as_ref()
                .unwrap()
                .reveal(),
            name
        );
    }
    node.slot = ENDPOINT;
    node.expect("set name X", ADMIN, "Error, belongs to the other identity");
    node.expect("set name X", SIGNED, "OK");
}

#[test]
fn only_usb_and_signers() {
    let (mut node, key) = with_keys(RULES);
    let signature = "Error, needs USB or a signed command";
    for (line, admin, signed) in [
        ("get prv.key", "Error, USB only", "Error, USB only"),
        ("get key.export", "Error, USB only", "Error, USB only"),
        ("set key.export on", "Error, USB only", "Error, USB only"),
        ("get admin.login", signature, "> on"),
        ("set admin.login on", signature, "OK"),
        ("get acl", "??: acl", "??: acl"),
        (
            "set freq 910",
            "unknown config: freq 910",
            "unknown config: freq 910",
        ),
    ] {
        node.expect(line, ADMIN, admin);
        node.expect(line, SIGNED, signed);
    }
    for origin in [ADMIN, SIGNED, Origin::Application] {
        node.expect(&format!("set prv.key {key}"), origin, "Error, USB only");
    }
}

/// Over the mesh, whatever is set and however the command is written.
#[test]
fn secret_never_leaves() {
    let (mut node, key) = with_keys(RULES);
    node.expect("get prv.key", USB, "Error, key export is off");
    node.usb("set key.export on");
    node.expect("get prv.key", USB, &format!("> {key}"));
    let public = node.usb("get public.key");
    node.expect(
        &format!("set prv.key {key}"),
        USB,
        &format!("OK, reboot to apply! New pubkey: {}", &public[2..]),
    );

    let lower = key.to_lowercase();
    let mut lines: Vec<_> = SettingName::ALL
        .iter()
        .map(|name| format!("get {}", name.text()))
        .collect();
    for key in [&key, &lower] {
        for start in [
            "set prv.key ",
            "set prvkey ",
            "set  prv.key ",
            "set key=",
            "get prv.key ",
            "get ",
            "get  prv.key ",
            "1a|set prv.ky ",
            "set prv.key 0x",
            "",
            "prv.key ",
            "region def ",
            "region def a|",
        ] {
            lines.push(format!("{start}{key}"));
        }
    }
    for line in &lines {
        for origin in [ADMIN, SIGNED] {
            let Some(reply) = node.try_line(line, origin) else {
                continue;
            };
            assert!(
                !reply.to_uppercase().contains(&key[..16]),
                "{line:?} gave {reply:?}"
            );
        }
    }
    node.expect(
        &format!("set prvkey {key}"),
        ADMIN,
        "unknown config: prvkey ",
    );
    node.expect(
        &format!("set prvkey {key}"),
        USB,
        &format!("unknown config: prvkey {key}"),
    );

    // The second check, should the first ever be left out.
    let shown = Shown {
        settings: &node.settings,
        slot: RELAY,
        keys: node.keys.as_ref(),
        legal_limit: None,
    };
    for origin in [ADMIN, SIGNED, Origin::Application] {
        let mut reply = Reply::new("");
        SettingName::PrivateKey.show(&shown, origin, &mut reply);
        assert_eq!(reply.as_str(), "Error, USB only");
    }
}

#[test]
fn a_bad_key_is_refused() {
    let (mut node, key) = with_keys(RULES);
    for bad in [
        &key[2..],
        &key[..126],
        &format!("{key}00"),
        &key.replacen("58", "5g", 1),
        &key.replacen("58", "59", 1),
    ] {
        node.expect(&format!("set prv.key {bad}"), USB, "Error, bad key");
    }
    node.keys = None;
    node.usb("set key.export on");
    node.expect("get prv.key", USB, "Error, no identity");
    node.expect("get public.key", ADMIN, "Error, no identity");
}

#[test]
fn debug_hides_what_was_typed() {
    let (_, key) = with_keys(RULES);
    for line in [
        "password hunter2".to_owned(),
        "set guest.password hunter2".to_owned(),
        "set ro.password hunter2".to_owned(),
        "set gest.password hunter2".to_owned(),
        "get hunter2".to_owned(),
        "sensor set pin hunter2".to_owned(),
        format!("set prv.key {key}"),
    ] {
        let shown = format!("{:?}", parse(&line, USB, RELAY));
        assert!(
            !shown.contains("hunter2") && !shown.contains("88") && !shown.contains("5A5A"),
            "{shown}"
        );
        let shown = format!("{:?}", amigo_core::command::Line::new(&line));
        assert!(!shown.contains("hunter2"), "{shown}");
    }
    let mut node = Node::new(RULES);
    assert_eq!(node.usb("password hunter2"), "password now: hunter2");
    let mut reply = Reply::new("");
    SettingName::AdminPassword.accepted(&node.settings, RELAY, &mut reply);
    assert_eq!(reply.as_str(), "password now: hunter2");
    assert_eq!(format!("{reply:?}"), "Reply(21 bytes)");
}

#[test]
fn a_change_that_cannot_be_saved_says_so() {
    let node = Node::new(RULES);
    for (error, answer) in [
        (ChangeError::Busy, "Err - busy"),
        (ChangeError::Save(PersistError::Full), "Err - save failed"),
    ] {
        let mut reply = Reply::new("");
        SettingName::Name.refused(&error, &node.settings, &mut reply);
        assert_eq!(reply.as_str(), answer);
    }
    let waits = Rules {
        image_confirmed: false,
        ..RULES
    };
    Node::new(waits).expect(
        "set radio 910.525,62.5,7,5",
        ADMIN,
        "Error, new firmware is not confirmed yet",
    );
}

/// Asking for what is set gives a value that can be set again.
#[test]
fn what_is_shown_can_be_typed() {
    let mut node = Node::new(BOARD);
    node.usb("set radio 910.525,62.5,7,5");
    node.usb("set tx 20");
    node.usb("set owner.info Hill|Ask Ann");
    node.usb("set name Hill");
    for name in SettingName::ALL.iter().map(|name| name.text()) {
        let shown = node.usb(&format!("get {name}"));
        let Some(value) = shown.strip_prefix("> ") else {
            continue;
        };
        let value = value.trim_end_matches('%');
        let line = format!("set {name} {value}");
        let Ok(Command::Set(set)) = parse(&line, USB, RELAY) else {
            continue;
        };
        let mut new = node.settings.clone();
        new.apply(SettingsChange(&[set.change(&node.settings)]), USB)
            .unwrap();
        // The frequency is shown with the precision that MeshCore has.
        new.radio.frequency = node.settings.radio.frequency;
        assert_eq!(new, node.settings, "{line}");
    }
}

/// Every refusal of a setting has a text of its own.
#[test]
fn every_range_has_a_text() {
    let node = Node::new(BOARD);
    for line in [
        "set int.thresh 256",
        "set tx 99",
        "set rxdelay 21",
        "set agc.reset.interval 1021",
        "set path.hash.mode 3",
        "set multi.acks 2",
        "set txdelay 3",
        "set direct.txdelay -1",
        "set flood.advert.interval 2",
        "set advert.interval 59",
        "set lat 91",
        "set lon 181",
        "set flood.max.advert 65",
        "set flood.max.unscoped 65",
        "set flood.max -1",
        "set adc.multiplier 11",
        "set text.attempts 5,0",
        "set freq 1",
    ] {
        let Ok(Command::Set(set)) = parse(line, USB, RELAY) else {
            panic!("{line}")
        };
        let change = set.change(&node.settings);
        let error = node
            .settings
            .clone()
            .apply(SettingsChange(&[change]), USB)
            .unwrap_err();
        assert_eq!(error, SettingsError::OutOfRange(change.key()));
        let mut reply = Reply::new("");
        set.name.refused(&error.into(), &node.settings, &mut reply);
        assert!(reply.as_str().len() > 10, "{line}: {reply:?}");
    }
    let Ok(Command::Set(set)) = parse("set tx 99999", USB, RELAY) else {
        panic!()
    };
    assert_eq!(
        set.change(&node.settings),
        SettingOf::TxPower(Dbm(i16::MAX))
    );
}
