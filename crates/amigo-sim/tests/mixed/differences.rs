//! What ours does differently on purpose. Each mesh runs once with MeshCore's node in one place and once with
//! ours there, and the test says what is to come of both.

use std::fmt::Debug;

use amigo_core::Event as CoreEvent;
use amigo_core::types::{ContactRow, LocalOrigin};
use amigo_proto::{DiscoverRequest, NodeType, Packet, PayloadType, PublicKey};
use amigo_radio::{Duration, Instant};
use amigo_sim::app::Event;
use amigo_sim::core_node::CoreNode;
use amigo_sim::{App, Fault, NodeId, Stock, World, millis, secs};
use amigo_stock::{Functions, PacketSpec, Version};

use crate::letters::{introduce, letter, people, shown};
use crate::mesh::{Mix, Relay, Script, Who, count, mixes, run_all, swaps};
use crate::people::{add_contact, ask, contacts, log_in, reply};

const ADMIN: &str = "top secret";

/// Runs a mesh with MeshCore's node in its first place, and with ours. `is_right` gets what came of it, and
/// whether the node was ours.
fn differ<T: Debug>(
    places: usize,
    scenario: impl Fn(&mut World, &Mix) -> T,
    is_right: impl Fn(&T, bool) -> bool,
) {
    let arrangements = &swaps(places)[..2];
    run_all(
        mixes(arrangements),
        |w, mix| {
            let result = scenario(w, mix);
            assert!(is_right(&result, mix.is_ours(0)), "{result:?}");
            result
        },
        |_, _| {},
    );
}

/// Waits this long, then sends these frames at this interval. Everybody in `to` hears them, and nobody else.
fn script(w: &mut World, to: NodeId, frames: Vec<Vec<u8>>, wait: Duration, every: Duration) {
    let from = w.now().since(Instant::from_micros(0)) + wait;
    let count = frames.len() as u32;
    let script = w.add("Script", (0, 0), Script::new(frames, from, every));
    w.only_links(&[(script, to)]);
    w.run_for(wait + every * count);
}

/// A server with a password, and people in its reach who know it.
struct Office<const N: usize> {
    server: Relay,
    key: PublicKey,
    people: [App; N],
}

fn office<const N: usize>(w: &mut World, mix: &Mix, kind: NodeType) -> Office<N> {
    let server = if kind == NodeType::SENSOR {
        mix.sensor(w, 0, "Server")
    } else {
        mix.repeater(w, 0)
    };
    let nodes: [NodeId; N] = std::array::from_fn(|i| mix.companion(w, &format!("P{i}")));
    w.run_for(secs(40));
    server.quiet(w);
    let key = server.key(w);
    let people = nodes.map(|node| {
        let app = App::open(w, node);
        add_contact(w, app, &key, kind);
        app
    });
    Office {
        server,
        key,
        people,
    }
}

fn office_with_admins<const N: usize>(w: &mut World, mix: &Mix) -> Office<N> {
    let office = office(w, mix, NodeType::REPEATER);
    office.server.expect(w, &format!("password {ADMIN}"), "now");
    for person in office.people {
        log_in(w, person, &office.key, ADMIN);
    }
    office
}

/// A command over the air, and how the answers of MeshCore and of ours begin.
type Refused = (&'static str, &'static str, &'static str);

const REFUSED: &[Refused] = &[
    ("set tx 31", "OK", "Error"),
    ("set agc.reset.interval 1021", "OK", "Error"),
    ("set agc.reset.interval -1", "OK", "Error"),
    ("set multi.acks 2", "OK", "Error"),
    ("set lat 91", "OK", "Error"),
    ("set radio 869.618,100,8,5", "OK", "Error"),
    ("set name a name that is as long as 32 byt", "OK", "Error"),
    (
        "set owner.info 012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789",
        "OK",
        "Error",
    ),
    ("password sixteen--letters", "password now", "Error"),
    ("region put $hidden", "OK", "Err"),
    ("region put a-name-that-has-just-31-letters", "OK", "Err"),
    (
        "region default home",
        " default scope is now home",
        " default scope is now home",
    ),
    ("region remove home", "OK", "Err"),
    ("time 1900000000", "OK", "ERR"),
    (
        "set prv.key 40404040404040404040404040404040404040404040404040404040404040404040404040404040404040404040404040404040404040404040404040404040",
        "OK, reboot",
        "Error",
    ),
];

#[test]
fn commands_that_ours_refuses() {
    let scenario = |w: &mut World, mix: &Mix| {
        let office: Office<1> = office_with_admins(w, mix);
        let answers = REFUSED.iter().map(|(line, ..)| {
            let answer = reply(w, office.people[0], &office.key, line);
            (*line, answer)
        });
        let mut answers: Vec<_> = answers.collect();
        answers.push(("set freq 10", Some(office.server.tell(w, "set freq 10"))));
        w.finish();
        answers
    };
    let at_the_node = [("set freq 10", "OK", "Error")];
    differ(1, scenario, |answers, ours| {
        let expected = REFUSED.iter().chain(&at_the_node);
        answers.iter().zip(expected).all(|((_, answer), line)| {
            let begins = if ours { line.2 } else { line.1 };
            answer.as_ref().is_some_and(|text| text.starts_with(begins))
        })
    });
}

/// MeshCore restarts without an answer at anything that begins with the command.
#[test]
fn restarts_have_to_be_typed_exactly() {
    for line in ["rebooting", "clkreboot"] {
        let scenario = |w: &mut World, mix: &Mix| {
            let Office {
                server,
                key,
                people: [alice],
            } = office_with_admins(w, mix);
            alice.events(w);
            alice.command(w, &key, line);
            w.run_for(secs(15));
            let events = alice.events(w);
            let answered = events
                .iter()
                .any(|(_, event)| matches!(event, Event::Text { kind: 1, .. }));
            let restarts =
                (!mix.is_ours(0)).then(|| w.node::<Stock>(server.node).inner().reboots());
            w.finish();
            (answered, restarts)
        };
        differ(1, scenario, |result, ours| match ours {
            false => *result == (false, Some(1)),
            true => *result == (true, None),
        });
    }
}

/// The phone sends the same command again, because it got no answer. It goes as a text, as from older apps: for
/// commands, the companion makes up a new time itself.
#[test]
fn a_retried_command_is_answered_again() {
    let scenario = |w: &mut World, mix: &Mix| {
        let office: Office<1> = office_with_admins(w, mix);
        let [alice] = office.people;
        let time = w.unix_time().to_le_bytes();
        let answers = [0, 1].map(|attempt| {
            alice.events(w);
            let head = [&[2, 0, attempt], &time[..], &office.key.0[..6]].concat();
            alice.send(w, &[&head[..], b"get name"].concat());
            w.run_for(secs(15));
            let events = alice.events(w).into_iter();
            let is_reply = |event: &Event| matches!(event, Event::Text { kind: 1, .. });
            events.filter(|(_, event)| is_reply(event)).count()
        });
        w.finish();
        answers
    };
    differ(1, scenario, |answers, ours| {
        *answers == [1, usize::from(ours)]
    });
}

/// While one admin loads a list of regions, the other one gives commands.
#[test]
fn a_list_of_regions_belongs_to_who_began_it() {
    let scenario = |w: &mut World, mix: &Mix| {
        let office: Office<2> = office_with_admins(w, mix);
        let [alice, bob] = office.people;
        alice.command(w, &office.key, "region load");
        w.run_for(secs(5));
        let answers = ["region load", "get role"].map(|line| {
            bob.events(w);
            bob.command(w, &office.key, line);
            w.run_for(secs(15));
            bob.events(w)
                .into_iter()
                .find_map(|(_, event)| match event {
                    Event::Text { kind: 1, text, .. } => Some(String::from_utf8(text).unwrap()),
                    _ => None,
                })
        });
        w.finish();
        answers
    };
    differ(1, scenario, |[load, role], ours| match ours {
        false => load.is_none() && role.is_none(),
        true => {
            load.as_ref().is_some_and(|text| text.starts_with("Err"))
                && role.as_ref().is_some_and(|text| text == "> repeater")
        }
    });
}

/// New nodes, and then one whose guests have a blank password.
#[test]
fn nobody_gets_in_without_a_password() {
    let scenario = |w: &mut World, mix: &Mix| {
        let office: Office<2> = office(w, mix, NodeType::REPEATER);
        office.server.expect(w, "set guest.password ", "OK");
        let [alice, bob] = office.people;
        let result = [(alice, ""), (bob, "password")].map(|(app, password)| {
            let accepted = |event| matches!(event, Event::LoggedIn(_)).then_some(());
            ask(w, app, |w| app.log_in(w, &office.key, password), accepted).is_some()
        });
        w.finish();
        result
    };
    differ(1, scenario, |accepted, ours| *accepted == [!ours; 2]);
}

/// Somebody has recorded a command, and sends it again after the repeater has restarted.
#[test]
fn old_commands_stay_old_after_a_restart() {
    let scenario = |w: &mut World, mix: &Mix| {
        let office: Office<1> = office_with_admins(w, mix);
        let [alice] = office.people;
        w.take_sent();
        reply(w, alice, &office.key, "set name Old").expect("an answer");
        let sent = w.take_sent();
        let mut commands = sent.iter().filter(|sent| sent.node == alice.node());
        let recorded = commands.next().unwrap().frame.clone();
        reply(w, alice, &office.key, "set name New").expect("an answer");
        w.run_for(secs(30));
        w.fault(office.server.node, Fault::Reboot);
        w.run_for(secs(30));
        script(w, office.server.node, vec![recorded], secs(1), secs(20));
        let name = office.server.tell(w, "get name");
        w.finish();
        name
    };
    differ(1, scenario, |name, ours| {
        name == if ours { "> New" } else { "> Old" }
    });
}

/// An admin asks for the list of thirty others, which is longer than an answer. What counts here is whether an
/// answer is sent: MeshCore's companion does not hand one of this length to its app.
#[test]
fn a_long_list_is_cut() {
    let scenario = |w: &mut World, mix: &Mix| {
        let office: Office<1> = office_with_admins(w, mix);
        let [alice] = office.people;
        let functions = Functions::open(Version::Current).unwrap();
        for n in 0..30 {
            let key = functions.key_pair(&[n; 32]).public;
            let key: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
            office.server.expect(w, &format!("setperm {key} 3"), "OK");
        }
        w.run_for(secs(10));
        w.take_sent();
        alice.send(w, &[&[50], &office.key.0[..], &[5, 0, 0]].concat());
        w.run_for(secs(15));
        let answers = count(w, PayloadType::Response, &[office.server]);
        w.finish();
        answers
    };
    differ(1, scenario, |answers, ours| *answers == [usize::from(ours)]);
}

/// Eight searches in a minute.
#[test]
fn a_sensor_answers_few_searches() {
    let scenario = |w: &mut World, mix: &Mix| {
        let office: Office<1> = office(w, mix, NodeType::SENSOR);
        let [alice] = office.people;
        alice.events(w);
        for tag in 1..=8 {
            let request = DiscoverRequest {
                short_key: false,
                types: 1 << NodeType::SENSOR.bits(),
                tag,
                since: Some(0),
            };
            alice.control_data(w, request.to_payload().unwrap().as_slice());
            w.run_for(secs(8));
        }
        let events = alice.events(w).into_iter();
        let is_answer = |event: &Event| matches!(event, Event::Other(frame) if frame[0] == 0x8E);
        let answers = events.filter(|(_, event)| is_answer(event)).count();
        w.finish();
        answers
    };
    differ(1, scenario, |answers, ours| {
        *answers == if ours { 4 } else { 8 }
    });
}

#[test]
fn a_new_sensor_detects_loops_and_hears_better() {
    let scenario = |w: &mut World, mix: &Mix| {
        let office: Office<0> = office(w, mix, NodeType::SENSOR);
        let settings = ["loop.detect", "radio.rxgain"]
            .map(|name| office.server.tell(w, &format!("get {name}")));
        w.finish();
        settings
    };
    differ(1, scenario, |settings, ours| {
        *settings
            == if ours {
                ["> minimal", "> on"]
            } else {
                ["> off", "> off"]
            }
    });
}

/// A flood that no node of the mesh has made, with this path of one byte for each hop.
fn flood(path: &[u8], payload: &[u8]) -> Vec<u8> {
    let head = PayloadType::GrpTxt.bits() << 2 | 1;
    [&[head, path.len() as u8], path, payload].concat()
}

/// Which of these frames a relay sends on.
fn relayed(w: &mut World, relay: Relay, frames: Vec<Vec<u8>>) -> Vec<bool> {
    let count = frames.len();
    w.run_for(secs(40));
    relay.quiet(w);
    w.take_sent();
    let start = w.now() + secs(5);
    script(w, relay.node, frames, secs(5), secs(10));
    let sent = w.take_sent().into_iter();
    let times: Vec<_> = sent
        .filter(|sent| sent.node == relay.node)
        .map(|sent| sent.at.since(start).as_millis() / 10_000)
        .collect();
    (0..count).map(|i| times.contains(&(i as u64))).collect()
}

#[test]
fn floods_that_ours_does_not_relay() {
    let scenario = |w: &mut World, mix: &Mix| {
        let relay = mix.repeater(w, 0);
        // One more hop does not fit in the count.
        let hops = |count| (1..=count).collect::<Vec<u8>>();
        let full = flood(&hops(63), &[63; 19]);
        let less = flood(&hops(62), &[62; 19]);
        // The signature covers only 32 bytes of what an advert says.
        let functions = Functions::open(Version::Current).unwrap();
        let sender = functions.key_pair(&[9; 32]).private;
        let spec = PacketSpec {
            kind: PayloadType::Advert.bits(),
            route: 1,
            hash_size: 1,
            sender: Some(&sender),
            plain: b"\x81a name that is just 31 bytes long"[..32].as_ref(),
            time: 1_800_000_000,
            ..PacketSpec::default()
        };
        let advert = functions.packet(&spec).unwrap();
        let longer = [&advert[..], b"and more"].concat();
        let relayed = relayed(w, relay, vec![less, full, longer, advert]);
        w.finish();
        relayed
    };
    differ(1, scenario, |relayed, ours| {
        // The short advert is another packet than the long one.
        *relayed == [true, !ours, !ours, true]
    });
}

/// A flood comes by a way that is too long, and then by a short one. Ours can relay the second copy.
#[test]
fn a_later_copy_can_be_relayed() {
    for later_copy in [false, true] {
        let scenario = |w: &mut World, mix: &Mix| {
            let relay = mix.repeater_with(w, 0, |s| s.relay_later_copy = later_copy);
            w.run_for(secs(30));
            relay.expect(w, "set flood.max 2", "OK");
            relay.quiet(w);
            let start = w.now().since(Instant::from_micros(0));
            // From two nodes, as one alone may not send a packet twice.
            let scripts = [(&[1, 2, 3][..], 10), (&[4], 20)].map(|(path, wait)| {
                let script = Script::new(vec![flood(path, &[7; 19])], start + secs(wait), secs(1));
                w.add(&format!("Script {wait}"), (0, 0), script)
            });
            w.only_links(&scripts.map(|script| (script, relay.node)));
            w.run_for(secs(5));
            let relayed = [0, 1].map(|_| {
                w.take_sent();
                w.run_for(secs(10));
                count(w, PayloadType::GrpTxt, &[relay])[0] == 1
            });
            w.finish();
            relayed
        };
        differ(1, scenario, |relayed, ours| {
            *relayed == [false, ours && later_copy]
        });
    }
}

/// An hour of floods, one right after the other, at a frequency where a node may send for a tenth of the time.
#[test]
fn ours_keeps_to_the_legal_limit() {
    let scenario = |w: &mut World, mix: &Mix| {
        let relay = match mix.places[0] {
            Who::Ours => mix.repeater(w, 0),
            Who::Stock(version) => {
                let node = Stock::repeater(version).step(millis(10));
                let node = w.add("R0", (0, 0), node);
                Relay { node, ours: None }
            }
        };
        let frames = (0..720_u16)
            .map(|n| flood(&[1], &n.to_le_bytes().repeat(82)[..163]))
            .collect();
        w.run_for(secs(40));
        relay.quiet(w);
        w.take_sent();
        script(w, relay.node, frames, secs(1), secs(5));
        let sent = w.take_sent().into_iter();
        let airtime = sent
            .filter(|sent| sent.node == relay.node)
            .fold(Duration::ZERO, |sum, sent| sum + sent.airtime);
        w.finish();
        airtime.as_millis() / 1000
    };
    differ(1, scenario, |seconds, ours| match ours {
        false => *seconds > 500,
        true => (300..=360).contains(seconds),
    });
}

/// Sixty new nodes advertise in a minute. Each signature that is checked takes time.
#[test]
fn a_burst_of_adverts_is_not_read_in_full() {
    const NODES: u8 = 60;
    let scenario = |w: &mut World, mix: &Mix| {
        let functions = Functions::open(Version::Current).unwrap();
        let frames = (0..NODES).map(|n| {
            let sender = functions.key_pair(&[n; 32]).private;
            let spec = PacketSpec {
                kind: PayloadType::Advert.bits(),
                route: 2,
                sender: Some(&sender),
                plain: &[0x81, b'N'],
                time: 1_800_000_000,
                ..PacketSpec::default()
            };
            functions.packet(&spec).unwrap()
        });
        let frames = frames.collect();
        let [alice, _] = people(w, mix, [0, 1]);
        w.run_for(secs(5));
        // One of them is the other person, whom ours knows from the start.
        let known = |w: &mut World| match alice.app {
            Some(app) => contacts(w, app).len(),
            None => {
                let core = w.node::<CoreNode>(alice.node).core();
                let rows = (0..=u8::MAX).filter(|row| core.contact(ContactRow(*row)).is_some());
                rows.count()
            }
        };
        let before = known(w);
        script(w, alice.node, frames, secs(1), secs(1));
        w.run_for(secs(10));
        let learned = known(w) - before;
        w.finish();
        learned
    };
    differ(2, scenario, |learned, ours| match ours {
        false => *learned == usize::from(NODES),
        true => (8..usize::from(NODES)).contains(learned),
    });
}

/// Alice's own text comes back to her, changed so that it seems to come from Bob.
#[test]
fn own_texts_that_come_back_are_refused() {
    let scenario = |w: &mut World, mix: &Mix| {
        let pair = people(w, mix, [0, 1]);
        w.run_for(secs(5));
        introduce(w, &pair);
        let [alice, bob] = &pair;
        letter(w, alice, bob, "hello");
        w.take_sent();
        letter(w, alice, bob, "pay me");
        let sent = w.take_sent();
        let text = sent.iter().find(|sent| sent.node == alice.node).unwrap();
        let mut frame = text.frame.clone();
        let payload = frame.len() - Packet::parse(&frame).unwrap().payload.len();
        frame.swap(payload, payload + 1);
        shown(w, alice, "pay me");
        script(w, alice.node, vec![frame], secs(1), secs(20));
        let times = shown(w, alice, "pay me");
        w.finish();
        // If both keys begin alike, this is the packet that she has sent, and nobody takes it for a new one.
        (times, alice.key.0[0] != bob.key.0[0])
    };
    differ(2, scenario, |(times, is_new), ours| {
        *times == usize::from(!ours && *is_new)
    });
}

/// A repeater sends an advert to its neighbours and a flooded one in the same second. MeshCore gives both the
/// same timestamp, so they are the same packet, and a neighbour that has heard the first drops the flood. Ours
/// never uses a timestamp twice.
#[test]
fn two_adverts_of_the_same_second_are_two_packets() {
    let scenario = |w: &mut World, mix: &Mix| {
        let first = mix.repeater(w, 0);
        let next = w.add_later(secs(5), "Next", (0, 0), Stock::repeater(mix.rest));
        let next = Relay {
            node: next,
            ours: None,
        };
        w.run_for(secs(40));
        for relay in [first, next] {
            relay.quiet(w);
        }
        w.run_until(Instant::from_micros(0) + secs(60) + millis(100));
        w.take_sent();
        for line in ["advert.zerohop", "advert"] {
            let from = LocalOrigin::Usb;
            match first.ours {
                Some(_) => CoreNode::give(w, first.node, CoreEvent::Command { from, line }),
                None => w.input(first.node, format!("{line}\r").as_bytes()),
            }
            w.run_for(millis(50));
        }
        w.run_for(secs(20));
        let adverts = count(w, PayloadType::Advert, &[first, next]);
        w.finish();
        adverts
    };
    differ(1, scenario, |adverts, ours| {
        *adverts == [2, usize::from(ours)]
    });
}
