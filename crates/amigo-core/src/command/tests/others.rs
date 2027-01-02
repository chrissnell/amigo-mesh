//! Commands that other modules carry out: rights, signers, the relay, adverts, neighbours and
//! sensors.

use amigo_proto::NodeType;

use super::*;
use crate::event::{PowerState, TelemetryUpdate};
use crate::types::{ClientEntry, NeighbourRow, NeighbourSource, Permissions};

const APPLICATION: Origin = Origin::Application;

impl Talk {
    /// The line must be answered with this after all work and all saves, and not before. Returns
    /// how many saves it took.
    #[track_caller]
    fn expect_late(&mut self, origin: Origin, line: &str, reply: &str) -> usize {
        assert_eq!(self.line(origin, line), None, "{line:?}");
        let mut saves = 0;
        loop {
            self.work_off();
            let save = self.actions.iter().find_map(|action| match action {
                Action::Persist { token, .. } => Some(*token),
                _ => None,
            });
            let Some(token) = save else {
                break;
            };
            assert_eq!(take_done(), [], "{line:?}");
            saves += 1;
            self.saved(token, Ok(()));
        }
        assert_eq!(take_done(), [(origin, reply.into())], "{line:?}");
        saves
    }

    /// The same, but the save fails.
    #[track_caller]
    fn expect_failed_save(&mut self, origin: Origin, line: &str) {
        assert_eq!(self.line(origin, line), None, "{line:?}");
        self.work_off();
        let token = self.saving();
        self.saved(token, SAVE_FAILED);
        assert_eq!(take_done(), [(origin, "Err - save failed".into())]);
    }

    /// Every part of the answer at the node itself, with whether it is framed.
    fn parts(&mut self, from: LocalOrigin, line: &str) -> Vec<(String, bool)> {
        let mut parts = Vec::new();
        let mut actions = self.node.handle(Event::Command { from, line });
        loop {
            let [Action::CommandReply(slot)] = actions[..] else {
                panic!("{actions:?}");
            };
            let reply = self.node.core.reply(slot);
            assert_eq!(reply.to, from.into());
            assert!(reply.text.len() <= MAX_COMMAND_REPLY);
            parts.push((reply.text.to_string(), reply.framed));
            if !reply.more {
                return parts;
            }
            actions = self.node.handle(Event::CommandMore(from));
        }
    }

    fn whole(&mut self, line: &str) -> String {
        let parts = self.parts(LocalOrigin::Usb, line);
        parts.into_iter().map(|(text, _)| text).collect()
    }

    fn power(&mut self, state: PowerState) {
        self.node.handle(Event::Power(state));
    }

    fn sensor(&mut self, name: &str, value: &str) {
        let setting = TelemetryUpdate::SensorSetting { name, value };
        self.node.handle(Event::Telemetry(setting));
    }
}

fn hex(key: &PublicKey) -> String {
    key.0.iter().map(|byte| format!("{byte:02X}")).collect()
}

fn hex_of(n: u8) -> String {
    hex(keys(n).public())
}

fn repeater() -> Talk {
    let mut state = boot();
    state.config.profile = Profile::Repeater;
    state.settings =
        crate::settings::Settings::new(crate::settings::Rules::new(&state.config, true));
    state.settings.radio = RADIO;
    Talk::to(state)
}

// ---- Rights ----

#[test]
fn rights_are_given_and_taken() {
    let mut talk = Talk::new();
    let (third, fourth) = (hex_of(3), hex_of(4));
    assert_eq!(talk.whole("get acl"), "ACL:");
    talk.line(USB, "use relay");
    assert_eq!(
        talk.expect_late(USB, &format!("1a|setperm {third} 3"), "1a|OK"),
        1
    );
    talk.expect_late(ADMIN, &format!("setperm {fourth} 1"), "OK");
    assert_eq!(
        talk.whole("get acl"),
        format!("ACL:\n03 {third}\n01 {fourth}")
    );
    // Others than MeshCore's four bits stay as they are.
    talk.expect_late(SIGNED, &format!("setperm {fourth} 131"), "OK");
    assert_eq!(
        talk.whole("get acl"),
        format!("ACL:\n03 {third}\n83 {fourth}")
    );

    // The start of a key is enough to take rights away.
    talk.expect_failed_save(USB, &format!("setperm {} 1", third));
    talk.expect_late(USB, &format!("setperm {} 0", &third[..8]), "OK");
    assert_eq!(talk.whole("get acl"), format!("ACL:\n83 {fourth}"));
    for line in [
        format!("setperm {} 0", &third[..8]),
        format!("setperm {} 1", &fourth[..8]),
        "setperm  3".into(),
        "setperm  0".into(),
    ] {
        talk.expect(USB, &line, "Err - invalid params");
        assert_eq!(talk.actions, []);
    }
    talk.expect(USB, "setperm 00", "Err - bad params");
    talk.expect(ADMIN, "get acl", "??: acl");
}

#[test]
fn rights_wait_for_the_last_change() {
    let mut talk = Talk::new();
    assert_eq!(talk.line(ADMIN, &format!("setperm {} 3", hex_of(3))), None);
    talk.expect(USB, &format!("setperm {} 3", hex_of(4)), "Err - busy");
}

/// A list of many clients comes in parts, each when the last one was shown.
#[test]
fn a_long_list_comes_in_parts() {
    let mut talk = Talk::new();
    let mut all = String::from("ACL:");
    talk.node.with(|ctx| {
        for n in 1..=4 {
            let mut client = ClientEntry::new(ENDPOINT, PublicKey([n; 32]));
            client.permissions = Permissions(3);
            all += &format!("\n03 {}", hex(&client.key));
            let (key, rights) = (client.key, client.permissions);
            ctx.clients.grant(ENDPOINT, &key, rights).unwrap();
        }
    });
    for from in [LocalOrigin::Usb, LocalOrigin::Application] {
        let parts = talk.parts(from, "get acl");
        assert_eq!(parts.len(), 2);
        assert!(parts.iter().all(|(_, framed)| !framed));
        let text: String = parts.into_iter().map(|(text, _)| text).collect();
        assert_eq!(text, all);
    }
    // Nothing is left over.
    let more = Event::CommandMore(LocalOrigin::Usb);
    assert_eq!(talk.node.handle(more), []);

    // Each has a place of its own in its list.
    let begin = |talk: &mut Talk, from| {
        let line = "get acl";
        talk.node.handle(Event::Command { from, line });
    };
    begin(&mut talk, LocalOrigin::Usb);
    begin(&mut talk, LocalOrigin::Application);
    for from in [LocalOrigin::Usb, LocalOrigin::Application] {
        let actions = talk.node.handle(Event::CommandMore(from));
        let [Action::CommandReply(slot)] = actions[..] else {
            panic!("{actions:?}");
        };
        let reply = talk.node.core.reply(slot);
        assert_eq!((reply.to, reply.more), (from.into(), false));
        assert!(all.ends_with(reply.text));
    }
}

/// An admin of one identity has no say over the other, and a signer has over both.
#[test]
fn stock_admin_of_one_half_cannot_change_the_other() {
    let mut talk = Talk::new();
    talk.expect_saved(ADMIN, "set name Relay", "OK");
    talk.expect_saved(ADMIN, "password boss", "password now: boss");
    talk.expect_saved(ADMIN, "set advert.interval 60", "OK");
    talk.expect_late(ADMIN, &format!("setperm {} 3", hex_of(3)), "OK");
    let settings = talk.node.core.settings();
    assert_eq!(settings.identity(ENDPOINT).name.as_str(), "");
    assert!(settings.passwords(ENDPOINT).admin.is_none());
    assert!(settings.passwords(RELAY).admin.is_some());
    assert_eq!(talk.whole("get acl"), "ACL:");
    talk.expect(USB, "get advert.interval", "> 0");
    talk.expect(ADMIN, "use endpoint", "Error, USB only");
}

#[test]
fn signer_manages_both_halves() {
    let mut talk = Talk::new();
    for (identity, name) in [(ENDPOINT, "Chat"), (RELAY, "Relay")] {
        let signer = Origin::Signed {
            signer: SignerId(0),
            identity,
        };
        talk.expect_saved(signer, &format!("set name {name}"), "OK");
        talk.expect_saved(signer, "password boss", "password now: boss");
        talk.expect_saved(signer, "set advert.interval 60", "OK");
        talk.expect_late(signer, &format!("setperm {} 3", hex_of(3)), "OK");
    }
    let of_both = format!("ACL:\n03 {}", hex_of(3));
    for (line, name) in [("use relay", "> Relay"), ("use endpoint", "> Chat")] {
        talk.expect(USB, line, "OK");
        talk.expect(USB, "get name", name);
        talk.expect(USB, "get advert.interval", "> 60");
        assert_eq!(talk.whole("get acl"), of_both);
    }
}

// ---- Signers ----

#[test]
fn signers_are_added_listed_removed_and_cleared() {
    let mut talk = Talk::new();
    let key = hex_of(3);
    talk.expect(USB, "signer", "-none-");
    talk.expect_late(USB, &format!("signer add {key}"), "OK");
    let start = NOW;
    let row = format!("{} operator {start}", &key[..8]);
    talk.expect(ADMIN, "signer", &row);
    talk.expect(SIGNED, "signer", &row);
    talk.expect(USB, "signer", &row);
    // It is a client without rights.
    assert_eq!(talk.whole("get acl"), "ACL:");

    talk.expect(USB, &format!("signer clear {key}"), "Err - remove it first");
    talk.expect_failed_save(USB, &format!("signer remove {}", &key[..4]));
    talk.expect(USB, "signer", &row);
    talk.expect_late(USB, &format!("signer remove {}", &key[..4]), "OK");
    let row = format!("{} operator removed {start}", &key[..8]);
    talk.expect(USB, "signer", &row);
    talk.expect_late(USB, &format!("signer clear {}", &key[..4]), "OK");
    talk.expect(USB, "signer", "-none-");
    for action in ["remove", "clear"] {
        let line = format!("signer {action} {key}");
        talk.expect(USB, &line, "Err - not found");
    }
}

#[test]
fn signers_that_are_refused() {
    let mut talk = Talk::new();
    for n in [1, 2] {
        let line = format!("signer add {}", hex_of(n));
        talk.expect(USB, &line, "Err - key of this node");
    }
    for bad in ["", "11", "zz", &format!("{}00", hex_of(3))] {
        let line = format!("signer add {bad}");
        talk.expect(USB, &line, "Err - bad pubkey");
    }
    // A whole key that is none.
    let none = format!("signer add {}", "00".repeat(32));
    match talk.line(USB, &none) {
        Some(reply) => assert_eq!(reply, "Err - bad pubkey"),
        None => {
            talk.work_off();
            assert_eq!(take_done(), [(USB, "Err - bad pubkey".into())]);
        }
    }
    talk.expect(USB, "signer", "-none-");

    let row = |key: [u8; 32], source| SignerRow {
        key: PublicKey(key),
        source,
        removed: false,
        last_number: 7,
        last_signature: [0; 4],
    };
    let mut other = [9; 32];
    other[31] = 8;
    talk.node.with(|ctx| {
        ctx.signers.rows = [
            Some(row([9; 32], SignerSource::Code)),
            Some(row(other, SignerSource::Operator)),
            None,
            None,
            None,
            None,
            None,
            None,
        ];
    });
    let whole = "09".repeat(32);
    for (line, reply) in [
        (
            "signer remove 09",
            "Err - more than one key starts like this",
        ),
        (
            "signer clear 0909",
            "Err - more than one key starts like this",
        ),
        (
            &format!("signer remove {whole}"),
            "Err - set by the application",
        ),
        ("signer", "09090909 code 7\n09090909 operator 7"),
    ] {
        talk.expect(USB, line, reply);
    }

    talk.node.with(|ctx| {
        ctx.signers.rows = core::array::from_fn(|n| {
            let n = u8::try_from(n).unwrap();
            Some(SignerRow {
                removed: true,
                last_number: u32::MAX,
                ..row([0xA0 + n; 32], SignerSource::Operator)
            })
        });
    });
    let add = format!("signer add {}", hex_of(3));
    talk.expect(USB, &add, "Err - list full");

    // All at the node. Over the mesh, what does not fit is counted.
    let rows: Vec<_> = (0xA0..0xA8)
        .map(|n: u8| {
            format!(
                "{} operator removed 4294967295",
                format!("{n:02X}").repeat(4)
            )
        })
        .collect();
    let parts = talk.parts(LocalOrigin::Usb, "signer");
    let framed: Vec<_> = parts.iter().map(|(_, framed)| *framed).collect();
    assert_eq!(framed, [true, false]);
    let all: String = parts.into_iter().map(|(text, _)| text).collect();
    assert_eq!(all, rows.join("\n"));
    let first = format!("{}\n... 4 more", rows[..4].join("\n"));
    talk.expect(ADMIN, "signer", &first);

    // Six of these would fit, but not with the count of the others.
    talk.node.with(|ctx| {
        for row in ctx.signers.rows.iter_mut().flatten() {
            (row.source, row.removed) = (SignerSource::Code, false);
        }
    });
    let rows: Vec<_> = (0xA0..0xA5)
        .map(|n: u8| format!("{} code 4294967295", format!("{n:02X}").repeat(4)))
        .collect();
    let first = format!("{}\n... 3 more", rows.join("\n"));
    talk.expect(ADMIN, "signer", &first);
}

/// What a signer has begun does not go on for the next one in its row.
#[test]
fn a_cleared_signer_leaves_nothing_behind() {
    for load in [false, true] {
        let mut talk = Talk::new();
        let (old, new) = (hex_of(3), hex_of(4));
        talk.expect_late(USB, &format!("signer add {old}"), "OK");
        if load {
            talk.expect(SIGNED, "region load", "");
        } else {
            assert_eq!(talk.line(SIGNED, "crash"), None);
        }
        assert_eq!(talk.line(ADMIN, "events"), None);
        talk.expect_late(USB, &format!("signer remove {old}"), "OK");
        talk.expect_late(USB, &format!("signer clear {old}"), "OK");
        talk.expect_late(USB, &format!("signer add {new}"), "OK");
        talk.expect(SIGNED, "board", "Test board");
        talk.expect(ADMIN, "board", "Err - busy");
        talk.pass(ANSWER_TIME);
        talk.pass(ANSWER_TIME);
        assert_eq!(take_done(), [(ADMIN, UNSUPPORTED.into())]);
    }
}

// ---- The relay ----

#[test]
fn relay_is_enabled_and_disabled() {
    let mut talk = Talk::new();
    talk.expect(USB, "relay", "> disabled");
    talk.expect_late(USB, "relay enable", "OK - relay enabled");
    for origin in [USB, ADMIN, SIGNED] {
        talk.expect(origin, "relay", "> enabled");
    }
    talk.expect_saved(ADMIN, "set repeat off", "OK - repeat is now OFF");
    talk.expect(USB, "relay", "> paused");
    talk.expect_late(USB, "relay enable", "OK - relay enabled, still paused");
    talk.expect_late(USB, "relay disable", "OK - relay disabled");
    talk.expect(USB, "relay", "> disabled");
    talk.expect_failed_save(USB, "relay enable");
    talk.expect(USB, "relay", "> disabled");
    for origin in [ADMIN, SIGNED] {
        talk.expect(origin, "relay enable", "Error, USB only");
        talk.expect(origin, "relay disable", "Error, USB only");
    }
}

#[test]
fn a_new_relay_gets_its_key_first() {
    let mut talk = Talk::new();
    talk.node
        .with(|ctx| assert!(ctx.cfg.ids().get(RELAY).is_some()));
    let mut state = boot();
    state.config.version = "v1.2.3";
    state.keys = [Some(keys(1)), None];
    take_done();
    talk.node = Node::new(state);
    // The key, and then the setting.
    let saves = talk.expect_late(USB, "relay enable", "OK - relay enabled");
    assert_eq!(saves, 2);
    assert!(talk.node.core.public_key(RELAY).is_some());

    // Without noise at the start there are no keys.
    let mut state = boot();
    state.keys = [Some(keys(1)), None];
    state.random = false;
    talk.node = Node::new(state);
    talk.expect(USB, "relay enable", "Error, no random numbers");

    // No key in all tries that were usable.
    let mut state = boot();
    state.keys = [Some(keys(1)), None];
    talk.node = Node::new(state);
    assert_eq!(talk.line(USB, "relay enable"), None);
    talk.node.with(|ctx| {
        let id = CommandId(ctx.m.command.waiting[0].unwrap().id);
        on_done(ctx, id, Err(CommandError::Key(KeyError::Reserved)));
    });
    assert_eq!(take_done(), [(USB, "Error, no usable key".into())]);
}

#[test]
fn relay_not_allowed_says_why() {
    let node = |profile, relay_allowed, sleeps| {
        let mut state = boot();
        state.config.profile = profile;
        state.config.relay_allowed = relay_allowed;
        state.config.sleeps = sleeps;
        state.settings =
            crate::settings::Settings::new(crate::settings::Rules::new(&state.config, true));
        Talk::to(state)
    };
    let combined = Profile::Combined(crate::config::EndpointKind::Chat);
    for (mut talk, why) in [
        (
            node(Profile::Companion, true, false),
            "this kind of node does not relay",
        ),
        (
            node(combined, false, false),
            "relaying is not allowed on this node",
        ),
        (
            node(combined, true, true),
            "a node that sleeps cannot relay",
        ),
    ] {
        talk.expect(USB, "relay", "> not allowed");
        talk.expect(USB, "relay enable", &format!("Error, {why}"));
        talk.expect(USB, "discover.neighbors", "Error, relay is disabled");
        assert_eq!(talk.actions, []);
    }
    let mut talk = repeater();
    talk.expect(USB, "relay", "> enabled");
    let why = "Error, a repeater can be paused but not disabled";
    talk.expect(USB, "relay disable", why);
}

#[test]
fn a_low_battery_is_named() {
    let mut talk = Talk::new();
    talk.expect_late(USB, "relay enable", "OK - relay enabled");
    talk.power(PowerState::NoRelay);
    for origin in [USB, ADMIN, SIGNED] {
        talk.expect(origin, "relay", "> paused");
        talk.expect_saved(origin, "set repeat off", "OK - repeat is now OFF");
        talk.expect_saved(
            origin,
            "set repeat on",
            "OK - repeat is now ON, paused while the battery is low",
        );
        talk.expect(origin, "get repeat", "> on");
        talk.expect_saved(origin, "set cad on", "OK");
    }
    talk.expect_late(USB, "relay enable", "OK - relay enabled, still paused");
    talk.expect_late(USB, &format!("setperm {} 3", hex_of(3)), "OK");
    talk.power(PowerState::Normal);
    talk.expect(USB, "relay", "> enabled");
    talk.expect_saved(USB, "set repeat on", "OK - repeat is now ON");
}

#[test]
fn use_selects_the_identity_of_one_console() {
    let mut talk = Talk::new();
    talk.expect(USB, "get role", "> companion");
    talk.expect(USB, "use relay", "OK");
    talk.expect(USB, "get role", "> repeater");
    talk.expect(APPLICATION, "get role", "> companion");
    talk.expect_saved(USB, "set name Relay", "OK");
    assert_eq!(
        talk.node.core.settings().identity(RELAY).name.as_str(),
        "Relay"
    );
    talk.expect(USB, "use endpoint", "OK");
    talk.expect(USB, "get name", "> ");
    talk.expect(APPLICATION, "use relay", "OK");
    talk.expect(APPLICATION, "get name", "> Relay");
    talk.expect(USB, "get role", "> companion");

    let mut talk = repeater();
    for line in ["use endpoint", "use relay"] {
        talk.expect(USB, line, "Error, this node has one identity");
        talk.expect(SIGNED, line, "Error, USB only");
    }
    talk.expect(USB, "get role", "> repeater");
}

// ---- Adverts and neighbours ----

#[test]
fn adverts_leave_after_the_reply() {
    let mut talk = Talk::new();
    talk.expect_late(USB, "relay enable", "OK - relay enabled");
    talk.expect_saved(ADMIN, "set name Relay", "OK");
    // The first ones after the start.
    for _ in 0..40 {
        talk.pass(seconds(1));
        talk.work_off();
    }
    let sent = |talk: &mut Talk, identity| {
        let owner = crate::types::TxOwner::Advert(identity);
        talk.node
            .with(|ctx| {
                ctx.tx
                    .rows
                    .iter()
                    .filter(|(_, row)| row.owner == owner)
                    .count()
            })
            .0
    };
    for (origin, identity, line, reply) in [
        (USB, ENDPOINT, "advert", "OK - Advert sent"),
        (ADMIN, RELAY, "advert.zerohop", "OK - zerohop advert sent"),
    ] {
        let before = sent(&mut talk, identity);
        talk.expect(origin, line, reply);
        talk.pass(Duration::from_millis(1499));
        assert_eq!(sent(&mut talk, identity), before);
        talk.pass(Duration::from_millis(1));
        assert_eq!(sent(&mut talk, identity), before + 1, "{line}");
    }
}

#[test]
fn what_cannot_be_sent_says_so() {
    let mut talk = Talk::new();
    talk.expect(USB, "discover.neighbors", "Error, relay is disabled");
    talk.expect(USB, "use relay", "OK");
    talk.expect(USB, "advert", "Error, relay is disabled");
    talk.expect_late(USB, "relay enable", "OK - relay enabled");
    talk.expect(USB, "discover.neighbors", "OK - Discover sent");

    let mut state = boot();
    state.settings.radio.frequency = None;
    let mut talk = Talk::to(state);
    talk.expect(USB, "advert", "Error, no frequency");
    let mut state = boot();
    state.random = false;
    let mut talk = Talk::to(state);
    talk.expect(USB, "advert.zerohop", "Error, no random numbers");
}

fn neighbour(talk: &mut Talk, n: u8, snr: i16) {
    talk.node.with(|ctx| {
        let now = ctx.now;
        let key = PublicKey([n; 32]);
        ctx.neighbours
            .heard_discovery(&key, NodeType::REPEATER, Db(snr), now);
    });
}

#[test]
fn neighbours_are_listed_newest_first() {
    let mut talk = Talk::new();
    talk.expect(ADMIN, "neighbors", "-none-");
    neighbour(&mut talk, 1, 50);
    talk.pass(seconds(100));
    neighbour(&mut talk, 2, -13);
    neighbour(&mut talk, 3, 0);
    talk.pass(seconds(5));
    for origin in [USB, ADMIN, SIGNED] {
        talk.expect(
            origin,
            "1a|neighbors",
            "1a|02020202:5:-13\n03030303:5:0\n01010101:105:50",
        );
    }
    talk.expect(ADMIN, "neighbor.remove 0303", "OK");
    talk.expect(ADMIN, "neighbor.remove 04", "OK");
    talk.expect(ADMIN, "neighbors", "02020202:5:-13\n01010101:105:50");
    talk.expect(ADMIN, "neighbor.remove ", "OK");
    talk.expect(ADMIN, "neighbors", "-none-");
}

/// No line begins after 134 bytes, and the longest one still fits after that.
#[test]
fn a_long_list_of_neighbours_ends_with_a_whole_line() {
    let list = |snrs: &[i16]| {
        let rows: Vec<_> = (0..)
            .zip(snrs)
            .map(|(n, snr)| {
                Some(NeighbourRow {
                    key: PublicKey([n; 32]),
                    last_advert: EpochSecs(0),
                    heard_at: 0,
                    heard_in: NeighbourSource::Advert,
                    snr: Db(*snr),
                })
            })
            .collect();
        let mut talk = Talk::new();
        talk.pass(seconds(u64::from(u32::MAX) - 1));
        let (reply, _) = talk.node.with(|ctx| {
            let mut table = crate::tables::Neighbours::new(Vec::leak(rows));
            core::mem::swap(ctx.neighbours, &mut table);
            let mut reply = Reply::new("");
            nearby::neighbours(ctx, &mut reply);
            core::mem::swap(ctx.neighbours, &mut table);
            reply
        });
        assert!(!reply.is_cut());
        reply.text().to_string()
    };
    let lines = |snrs: &[i16]| {
        let lines = (0_u8..).zip(snrs);
        let lines = lines.map(|(n, snr)| format!("{n:02X}{n:02X}{n:02X}{n:02X}:4294967295:{snr}"));
        lines.collect::<Vec<_>>().join("\n")
    };
    // 133 bytes after six lines, and then 134.
    let snrs = [0, 0, 0, 0, 0, -10, -100, 0];
    assert_eq!(lines(&snrs[..6]).len(), 133);
    assert_eq!(list(&snrs), lines(&snrs[..7]));
    let snrs = [0, 0, 0, 0, 0, -100, 0, 0];
    assert_eq!(lines(&snrs[..6]).len(), 134);
    assert_eq!(list(&snrs), lines(&snrs[..6]));
}

// ---- Settings of sensors ----

#[test]
fn sensor_settings_are_shown() {
    let mut talk = Talk::new();
    talk.expect(USB, "sensor get rate", "null");
    talk.expect(USB, "sensor list", "no custom var");
    talk.sensor("rate", "5");
    talk.sensor("unit", "deg C");
    for origin in [USB, ADMIN, SIGNED] {
        talk.expect(origin, "sensor get rate", "> 5");
        talk.expect(origin, "sensor get unit", "> deg C");
        talk.expect(origin, "sensor get Rate", "null");
        talk.expect(origin, "sensor list", "2 vars\nrate=5\nunit=deg C");
        talk.expect(origin, "sensor list 1", "2 vars\nunit=deg C");
        talk.expect(origin, "sensor list 2", "no custom var");
        talk.expect(origin, "sensor list junk", "2 vars\nrate=5\nunit=deg C");
    }
}

/// The places where a page ends were calculated with MeshCore's rule: a line of `n` bytes with its
/// line break needs more than `n` bytes of 144, less those that are there.
#[test]
fn sensor_settings_come_in_pages() {
    let mut talk = Talk::new();
    // The first page has 7 bytes, then lines of 45.
    let line = |n: u32| format!("s{n}={}", "x".repeat(41));
    for n in 0..8 {
        talk.sensor(&format!("s{n}"), &"x".repeat(41));
    }
    let pages = [
        ("sensor list", 0..3, "\n... next:3"),
        ("sensor list 3", 3..6, "\n... next:6"),
        ("sensor list 6", 6..8, ""),
    ];
    for (typed, rows, end) in pages {
        let rows: Vec<_> = rows.map(line).collect();
        let reply = format!("8 vars\n{}{end}", rows.join("\n"));
        talk.expect(ADMIN, typed, &reply);
    }
    // One byte more in the third line fits just so, and with two it goes to the next page.
    talk.sensor("s2", &"x".repeat(42));
    let Some(reply) = talk.line(ADMIN, "sensor list") else {
        panic!("no answer");
    };
    assert!(reply.ends_with("x\n... next:3"), "{reply}");
    talk.sensor("s2", &"x".repeat(43));
    let rows = [line(0), line(1)].join("\n");
    talk.expect(ADMIN, "sensor list", &format!("8 vars\n{rows}\n... next:2"));
}
