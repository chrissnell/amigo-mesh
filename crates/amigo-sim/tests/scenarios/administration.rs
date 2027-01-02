//! What an admin, a signer and the console can do to our nodes, and what the mesh sees of it.

use amigo_core::Event as CoreEvent;
use amigo_core::config::{EndpointKind, Profile};
use amigo_core::event::{Body, Destination, PowerState, SendOptions, SendRequest, TelemetryUpdate};
use amigo_core::settings::{AutoAdd, RelayMode};
use amigo_core::types::{
    ContactEntry, EpochSecs, IdentityKeys, IdentitySlot, LocalOrigin, Port, SendToken,
};
use amigo_proto::{NodeType, PublicKey};
use amigo_radio::Dbm;
use amigo_sim::app::{App, Event, console, key_of};
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::{Fault, NodeId, Stock, World, secs};
use amigo_stock::Version;

const V: Version = Version::Current;
const ADMIN: &str = "top secret";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}

fn our_keys(n: u8) -> IdentityKeys {
    let mut private = [0x40; 64];
    private[2] = n;
    IdentityKeys::from_private(&private).unwrap()
}

/// A line over USB to our node, and its reply, which must come within the second.
fn type_line(w: &mut World, node: NodeId, line: &str) -> String {
    let from = LocalOrigin::Usb;
    CoreNode::said(w, node);
    CoreNode::give(w, node, CoreEvent::Command { from, line });
    w.run_for(secs(1));
    let said = CoreNode::said(w, node).into_iter();
    let mut replies = said.filter_map(|(_, said)| match said {
        Said::Reply(text) => Some(text),
        _ => None,
    });
    let reply = replies
        .next()
        .unwrap_or_else(|| panic!("no reply to {line:?}"));
    assert_eq!(replies.next(), None, "{line:?}");
    reply
}

/// The replies that an app gets to a command.
fn ask(w: &mut World, app: App, server: &PublicKey, line: &str) -> Vec<String> {
    app.events(w);
    app.command(w, server, line);
    w.run_for(secs(15));
    replies(w, app)
}

fn replies(w: &mut World, app: App) -> Vec<String> {
    let events = app.events(w).into_iter();
    let replies = events.filter_map(|(_, event)| match event {
        Event::Text { kind: 1, text, .. } => Some(String::from_utf8(text).unwrap()),
        _ => None,
    });
    replies.collect()
}

fn logs_in(w: &mut World, app: App, server: &PublicKey, password: &str) -> bool {
    app.events(w);
    app.log_in(w, server, password);
    w.run_for(secs(15));
    let events = app.events(w);
    let start = server.0[..6].try_into().unwrap();
    events
        .iter()
        .any(|(_, event)| *event == Event::LoggedIn(start))
}

/// A list of neighbours without the time since each was heard.
fn without_times(reply: &str) -> String {
    let lines = reply.lines().map(|line| {
        let parts: Vec<_> = line.split(':').collect();
        match parts[..] {
            [key, seconds, snr] if seconds.parse::<u32>().is_ok() => format!("{key}:{snr}"),
            _ => line.to_owned(),
        }
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// What an app's administration screens send to a repeater: every reply, and whether the commands
/// did what they say.
fn administer(server: Option<Profile>) -> Vec<String> {
    let w = &mut World::new(3);
    let people = ["Alice", "Bob"].map(|name| w.add(name, (0, 0), Stock::companion(V)));
    let at = secs(5);
    let node = match server {
        Some(profile) => {
            let node = CoreNode::new(profile).settings(|s| s.relay = RelayMode::On);
            w.add_later(at, "Server", (0, 0), node)
        }
        None => w.add_later(at, "Server", (0, 0), Stock::repeater(V)),
    };
    let near = w.add_later(secs(12), "Near", (0, 0), Stock::repeater(V));
    let [alice, bob] = people;
    w.only_links(&[(alice, node), (bob, node), (near, node)]);
    w.run_for(secs(3));
    let apps = people.map(|node| App::open(w, node));
    w.run_for(secs(50));
    console(w, near, "set advert.interval 0");

    let mut all = Vec::new();
    for line in [
        "use relay",
        &format!("password {ADMIN}"),
        // Without one, MeshCore takes everybody as a guest.
        "set guest.password visitor",
        "set advert.interval 0",
        "advert",
    ] {
        let reply = match server {
            Some(_) => type_line(w, node, line),
            None => console(w, node, line),
        };
        // Only a node with two identities knows the first.
        if line != "use relay" {
            let reply = reply.trim().trim_start_matches(line).trim();
            all.push(reply.trim_start_matches("-> ").to_owned());
        }
    }
    w.run_for(secs(20));
    let key = match server {
        Some(_) => w.node::<CoreNode>(node).public_key(IdentitySlot::Relay),
        None => key_of(w, node),
    };
    let own = key_of(w, bob);
    let near_key = hex(&key_of(w, near).0[..4]);
    let [alice, bob] = apps;
    assert!(!logs_in(w, bob, &key, ""), "he is a stranger");
    assert!(logs_in(w, alice, &key, ADMIN));

    let mut ask = |w: &mut World, app, line: &str| {
        let replies = ask(w, app, &key, line);
        let [reply] = &replies[..] else {
            panic!("{server:?}: {line:?} gave {replies:?}");
        };
        let reply = without_times(reply);
        all.push(reply.clone());
        reply
    };
    let listed = ask(w, alice, "01|neighbors");
    assert!(listed.starts_with(&format!("01|{near_key}:")), "{listed}");
    ask(w, alice, &format!("02|neighbor.remove {near_key}"));
    assert_eq!(ask(w, alice, "03|neighbors"), "03|-none-");
    ask(w, alice, "04|discover.neighbors");
    let listed = ask(w, alice, "05|neighbors");
    assert!(listed.starts_with(&format!("05|{near_key}:")), "{listed}");

    ask(w, alice, &format!("06|setperm {} 3", hex(&own.0)));
    w.run_for(secs(10));
    assert!(logs_in(w, bob, &key, ""), "{server:?}: he has rights now");
    ask(w, bob, "07|get role");
    ask(w, alice, &format!("08|setperm {} 0", hex(&own.0[..4])));
    assert_eq!(self::ask(w, bob, &key, "09|get role"), [""; 0]);

    for line in [
        "0a|advert",
        "0b|advert.zerohop",
        "0c|sensor list",
        "0d|sensor get rate",
        "0e|get acl",
        "0f|setperm zz",
        "10|neighbor.remove 1",
        "discover.neighbors now",
    ] {
        ask(w, alice, line);
    }
    w.finish();
    all
}

#[test]
fn an_app_administers_ours_like_stock() {
    let theirs = administer(None);
    assert_eq!(theirs.len(), 20, "{theirs:?}");
    for profile in [Profile::Repeater, Profile::Combined(EndpointKind::Chat)] {
        assert_eq!(administer(Some(profile)), theirs, "{profile:?}");
    }
}

/// An application has a setting. Whether it takes a value, only it knows.
#[test]
fn a_sensor_is_set_over_the_mesh() {
    let w = &mut World::new(4);
    let alice = w.add("Alice", (0, 0), Stock::companion(V));
    let node = CoreNode::new(Profile::Sensor).settings(|s| s.auto_add = AutoAdd::ALL);
    let node = w.add("Sensor", (0, 0), node);
    w.run_for(secs(3));
    let alice = App::open(w, alice);
    w.run_for(secs(40));
    let password = format!("password {ADMIN}");
    assert_eq!(
        type_line(w, node, &password),
        format!("password now: {ADMIN}")
    );
    assert_eq!(type_line(w, node, "advert"), "OK - Advert sent");
    w.run_for(secs(10));
    let key = w.node::<CoreNode>(node).public_key(IdentitySlot::Endpoint);
    assert!(logs_in(w, alice, &key, ADMIN));

    let set = |w: &mut World, value: &str| {
        let name = "rate";
        let setting = TelemetryUpdate::SensorSetting { name, value };
        CoreNode::give(w, node, CoreEvent::Telemetry(setting));
    };
    set(w, "5");
    assert_eq!(ask(w, alice, &key, "1a|sensor get rate"), ["1a|> 5"]);
    for (value, text, reply) in [
        ("9", Some(Ok("ok")), "1b|ok"),
        ("7", Some(Err(())), "1b|can't find custom var"),
        // It never answers.
        ("8", None, "1b|can't find custom var"),
    ] {
        CoreNode::said(w, node);
        alice.events(w);
        alice.command(w, &key, &format!("1b|sensor set rate {value}"));
        w.run_for(secs(2));
        assert_eq!(replies(w, alice), [""; 0]);
        let said = CoreNode::said(w, node).into_iter();
        let asked: Vec<_> = said
            .filter_map(|(_, said)| match said {
                Said::Asked { question, about } => Some((question, about)),
                _ => None,
            })
            .collect();
        let [(question, about)] = &asked[..] else {
            panic!("{asked:?}");
        };
        assert_eq!(*about, format!("rate {value}"));
        if let Some(text) = text {
            if text.is_ok() {
                set(w, value);
            }
            let question = *question;
            CoreNode::give(w, node, CoreEvent::Answer { question, text });
        }
        w.run_for(secs(15));
        assert_eq!(replies(w, alice), [reply]);
        let list = ask(w, alice, &key, "1c|sensor list");
        assert_eq!(list, ["1c|1 vars\nrate=9"]);
    }
    w.finish();
}

/// A signed command from the endpoint of one node to another.
fn sign(w: &mut World, from: NodeId, to: PublicKey, token: u32, line: &str) -> Vec<String> {
    let request = SendRequest {
        token: SendToken(token),
        from: IdentitySlot::Endpoint,
        to: Destination::Contact(to),
        body: Body::Signed {
            port: Port::ADMIN,
            bytes: line.as_bytes(),
            want_reply: true,
        },
        options: SendOptions::default(),
    };
    CoreNode::said(w, from);
    CoreNode::give(w, from, CoreEvent::Send(request));
    w.run_for(secs(30));
    let said = CoreNode::said(w, from).into_iter();
    said.map(|(_, said)| match said {
        Said::Delivered { text, .. } => String::from_utf8(text).unwrap(),
        Said::Ended { outcome, .. } => outcome,
        other => panic!("{other:?}"),
    })
    .collect()
}

/// A signer that removes itself gets the reply, is refused from then on, and stays so after a
/// restart.
#[test]
fn a_signer_removes_itself() {
    for (seed, fault) in [(1, Fault::Reboot), (2, Fault::PowerCut), (3, Fault::Reboot)] {
        let w = &mut World::new(seed);
        let keys = [1, 2].map(our_keys);
        let public = [0, 1].map(|i: usize| *keys[i].public());
        let [sender, receiver] = [0, 1].map(|i| {
            let contact = ContactEntry::new(public[1 - i], NodeType::CHAT, EpochSecs(0));
            let node = CoreNode::companion()
                .key(IdentitySlot::Endpoint, keys[i].clone())
                .contact(contact);
            w.add(["Sender", "Receiver"][i], (0, 0), node)
        });
        w.run_for(secs(60));
        let add = format!("signer add {}", hex(&public[0].0));
        assert_eq!(type_line(w, receiver, &add), "OK");

        let start = hex(&public[0].0[..4]);
        let list = sign(w, sender, public[1], 1, "signer");
        assert_eq!(list.len(), 2, "{list:?}");
        let row = format!("{start} operator ");
        assert!(list.iter().any(|text| text.starts_with(&row)), "{list:?}");

        let remove = format!("7c|signer remove {start}");
        let mut told = sign(w, sender, public[1], 2, &remove);
        told.sort();
        assert_eq!(told, ["7c|OK", "Replied"]);
        let refused = ["Failed(Refused)"];
        assert_eq!(sign(w, sender, public[1], 3, "set name Mine"), refused);
        w.fault(receiver, fault);
        w.run_for(secs(10));
        assert_eq!(sign(w, sender, public[1], 4, "set name Mine"), refused);
        let removed = type_line(w, receiver, "signer");
        let row = format!("{start} operator removed ");
        assert!(removed.starts_with(&row), "{removed}");
        assert_eq!(type_line(w, receiver, "get name"), "> ");
        w.finish();
    }
}

/// Whether a channel text gets from one phone to the other.
fn arrives(w: &mut World, from: App, to: App, text: &str) -> bool {
    to.events(w);
    from.channel_text(w, 1, text);
    w.run_for(secs(8));
    to.events(w).iter().any(|(_, event)| {
        matches!(event, Event::ChannelText { text: got, .. } if got.ends_with(text.as_bytes()))
    })
}

/// A node with a chat and a relay carries the texts of others as the console says.
#[test]
fn the_console_turns_the_relay_on_and_off() {
    let w = &mut World::new(7);
    let people = ["Alice", "Bob"].map(|name| w.add(name, (0, 0), Stock::companion(V)));
    let node = CoreNode::combined().settings(|s| s.tx_power = Dbm::from_whole(10));
    let node = w.add("Ours", (0, 0), node);
    w.only_links(&[(people[0], node), (node, people[1])]);
    w.run_for(secs(3));
    let [alice, bob] = people.map(|node| {
        let app = App::open(w, node);
        app.set_channel(w, 1, "test", &[7; 16]);
        app
    });
    w.run_for(secs(40));

    assert!(!arrives(w, alice, bob, "off at first"));
    let steps = [
        ("relay enable", "OK - relay enabled", "> enabled"),
        ("set repeat off", "OK - repeat is now OFF", "> paused"),
        (
            "relay enable",
            "OK - relay enabled, still paused",
            "> paused",
        ),
        ("set repeat on", "OK - repeat is now ON", "> enabled"),
        ("relay disable", "OK - relay disabled", "> disabled"),
        ("relay enable", "OK - relay enabled", "> enabled"),
    ];
    for (line, reply, state) in steps {
        assert_eq!(type_line(w, node, line), reply);
        assert_eq!(type_line(w, node, "relay"), state);
        // Its first advert after that.
        w.run_for(secs(20));
        let text = format!("{line}, {reply}");
        assert_eq!(
            arrives(w, alice, bob, &text),
            state == "> enabled",
            "{text}"
        );
    }

    CoreNode::give(w, node, CoreEvent::Power(PowerState::NoRelay));
    let reply = "OK - repeat is now ON, paused while the battery is low";
    assert_eq!(type_line(w, node, "set repeat on"), reply);
    assert!(!arrives(w, alice, bob, "low battery"));
    CoreNode::give(w, node, CoreEvent::Power(PowerState::Normal));
    assert!(arrives(w, alice, bob, "full battery"));

    w.fault(node, Fault::Reboot);
    w.run_for(secs(30));
    assert_eq!(type_line(w, node, "relay"), "> enabled");
    assert!(arrives(w, alice, bob, "after a restart"));
    w.finish();
}
