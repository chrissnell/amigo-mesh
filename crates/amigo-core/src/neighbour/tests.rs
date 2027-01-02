extern crate std;

use std::vec::Vec;

use super::*;
use crate::advert::tests::{delivered, discovered, received, relay_and_chat, set};
use crate::config::{EndpointKind, Profile};
use crate::core::tests::Node;
use crate::core::{HOOK_ACTIONS, hook};
use crate::event::{Destination, SendOptions};
use crate::settings::SettingOf;
use crate::types::{TxRow, TxState};
use crate::{neighbour, sched};

const KEY: PublicKey = PublicKey([0xA1; 32]);
const REPEATERS: u8 = 1 << 2;
const SENSORS: u8 = 1 << 4;

/// Passes a control packet to the module. Returns what it asks for, and for an application.
fn hear(node: &mut Node, payload: &[u8]) -> (Vec<Action>, Vec<InboxRow>) {
    let nowhere = PathRef::empty(PathHashSize::One);
    let packet = Packet::new(Route::Direct, PayloadType::Control, nowhere, payload);
    let frame = sched::write(&packet.unwrap()).unwrap();
    let (packet, rx) = received(frame.as_slice());
    let (rows, actions) = node.with(|ctx| {
        hook!(
            ctx,
            HOOK_ACTIONS,
            neighbour::on_control(&rx, packet.payload)
        );
        delivered(ctx)
    });
    (actions, rows)
}

/// Takes what is to be sent, with its payload.
fn sent(node: &mut Node) -> Vec<(TxRow, Vec<u8>)> {
    let take = |ctx: &mut Ctx<'_, '_>| {
        let slots: Vec<_> = ctx.tx.rows.iter().map(|(slot, _)| slot).collect();
        let rows = slots.into_iter().map(|slot| {
            let row = ctx.tx.rows.take(slot).unwrap();
            let packet = Packet::parse(row.bytes.as_slice()).unwrap();
            assert_eq!(packet.payload_type, PayloadType::Control);
            assert_eq!((packet.route, packet.path.count()), (Route::Direct, 0));
            let payload = packet.payload.to_vec();
            (row, payload)
        });
        rows.collect()
    };
    node.with(take).0
}

/// The answers to a search.
fn answers(node: &mut Node, request: DiscoverRequest) -> Vec<DiscoverResponse> {
    let payload = request.to_payload().unwrap();
    assert!(hear(node, payload.as_slice()).0.is_empty());
    let sent = sent(node).into_iter();
    sent.map(|(row, payload)| {
        assert_eq!(row.owner, TxOwner::Reply);
        DiscoverResponse::parse(&payload).unwrap()
    })
    .collect()
}

fn request(types: u8) -> DiscoverRequest {
    DiscoverRequest {
        short_key: false,
        types,
        tag: 77,
        since: None,
    }
}

fn profile(profile: Profile) -> Node {
    relay_and_chat(|boot| boot.config.profile = profile)
}

#[test]
fn each_identity_answers_for_itself() {
    let both = profile(Profile::Combined(EndpointKind::Sensor));
    let chat = profile(Profile::Companion);
    for (mut node, types, expected) in [
        (both, 0xFF, &[NodeType::SENSOR, NodeType::REPEATER][..]),
        (profile(Profile::Sensor), SENSORS, &[NodeType::SENSOR]),
        (profile(Profile::Repeater), REPEATERS, &[NodeType::REPEATER]),
        (profile(Profile::Repeater), SENSORS, &[]),
        (chat, 0xFF, &[]),
    ] {
        let answers = answers(&mut node, request(types));
        let from: Vec<_> = answers.iter().map(|answer| answer.node_type).collect();
        assert_eq!(from, expected);
        for answer in answers {
            assert_eq!((answer.tag, answer.snr), (77, 22));
            let slot = match answer.node_type {
                NodeType::SENSOR => IdentitySlot::Endpoint,
                _ => IdentitySlot::Relay,
            };
            let key = *node.cfg().ids().get(slot).unwrap().public();
            assert_eq!(answer.key, DiscoveredKey::Full(key));
        }
    }
}

/// `simple_repeater/MyMesh.cpp:950`
#[test]
fn answers_are_spread_over_time() {
    let mut delays = Vec::new();
    let mut node = relay_and_chat(|_| {});
    for _ in 0..50 {
        let payload = request(REPEATERS).to_payload().unwrap();
        hear(&mut node, payload.as_slice());
        let sent = sent(&mut node);
        let TxState::Waiting { not_before, .. } = sent[0].0.state else {
            panic!("{sent:?}");
        };
        delays.push(not_before.since(node.now));
        node.now += WINDOW;
    }
    let nowhere = PathRef::empty(PathHashSize::One);
    let payload = [0; 38];
    let packet = Packet::new(Route::Direct, PayloadType::Control, nowhere, &payload).unwrap();
    let lora = node.cfg().radio().lora;
    let range = timing::discovery_delay(&packet, &lora, node.cfg().settings());
    delays.sort_unstable();
    assert!(delays[49] <= range.longest(), "{delays:?}");
    assert!(delays[0] * 4 < range.longest(), "{delays:?}");
    assert!(delays[49] * 2 > range.longest(), "{delays:?}");
}

/// `simple_repeater/MyMesh.cpp:926-942`
#[test]
fn discovery_limit_counts_other_filters() {
    let mut node = relay_and_chat(|_| {});
    for _ in 0..3 {
        assert_eq!(answers(&mut node, request(SENSORS)), []);
    }
    assert_eq!(answers(&mut node, request(REPEATERS)).len(), 1);
    // The fifth, and those after it do not make the window longer.
    node.now += Duration::from_secs(119);
    assert_eq!(answers(&mut node, request(REPEATERS)), []);
    node.now += Duration::from_secs(1);
    for _ in 0..4 {
        assert_eq!(answers(&mut node, request(REPEATERS)).len(), 1);
    }
    assert_eq!(answers(&mut node, request(REPEATERS)), []);
}

#[test]
fn discovery_since_without_region_save() {
    let since = |since| DiscoverRequest {
        since,
        ..request(REPEATERS)
    };
    let mut node = relay_and_chat(|_| {});
    assert_eq!(answers(&mut node, since(Some(1))), []);
    assert_eq!(answers(&mut node, since(Some(0))).len(), 1);
    assert_eq!(answers(&mut node, since(None)).len(), 1);
    let mut node = relay_and_chat(|boot| boot.settings.discovery_modified = EpochSecs(500));
    assert_eq!(answers(&mut node, since(Some(500))).len(), 1);
    assert_eq!(answers(&mut node, since(Some(501))), []);
}

/// `simple_repeater/MyMesh.h:200`
#[test]
fn discovery_hidden_silent() {
    let count = |relay, minutes, hours| {
        let mut node = relay_and_chat(|boot| {
            boot.settings.relay = relay;
            let [_, identity] = &mut boot.settings.identities;
            identity.advert_interval = minutes;
            identity.flood_advert_interval = hours;
        });
        answers(&mut node, request(REPEATERS)).len()
    };
    assert_eq!(count(RelayMode::On, 0, 0), 0);
    assert_eq!(count(RelayMode::On, 60, 0), 1);
    assert_eq!(count(RelayMode::On, 0, 3), 1);
    assert_eq!(count(RelayMode::Paused, 60, 3), 0);
    assert_eq!(count(RelayMode::Disabled, 60, 3), 0);
}

#[test]
fn discovery_short_key() {
    let mut node = relay_and_chat(|_| {});
    let asked = DiscoverRequest {
        short_key: true,
        ..request(REPEATERS)
    };
    let answers = answers(&mut node, asked);
    let key = node.cfg().ids().get(IdentitySlot::Relay).unwrap().public();
    let start = *key.0.first_chunk().unwrap();
    assert_eq!(answers[0].key, DiscoveredKey::Short(start));
}

#[test]
fn short_requests_and_other_control_packets_ignored() {
    let mut node = relay_and_chat(|_| {});
    let whole = request(REPEATERS).to_payload().unwrap();
    hear(&mut node, &whole.as_slice()[..5]);
    hear(&mut node, &[0xA0; 20]);
    hear(&mut node, &[]);
    assert!(sent(&mut node).is_empty());
}

// ---- Our searches ----

fn neighbours(node: &mut Node) -> Vec<(PublicKey, Db)> {
    let all = |ctx: &mut Ctx<'_, '_>| {
        ctx.neighbours
            .iter()
            .map(|row| (row.key, row.snr))
            .collect()
    };
    node.with(all).0
}

/// Sends the search of the command. Returns its tag.
fn search(node: &mut Node) -> u32 {
    let (result, actions) = node.with(discover);
    assert_eq!((result, actions), (Ok(()), Vec::new()));
    let sent = sent(node);
    let [(row, payload)] = &sent[..] else {
        panic!("{sent:?}");
    };
    assert_eq!((row.owner, payload.len()), (TxOwner::Reply, 10));
    let request = DiscoverRequest::parse(payload).unwrap();
    assert_eq!((request.types, request.since), (REPEATERS, Some(0)));
    assert!(!request.short_key);
    assert_ne!(request.tag, 0);
    request.tag
}

fn response(tag: u32, key: PublicKey, node_type: NodeType) -> DiscoverResponse {
    DiscoverResponse {
        node_type,
        snr: -7,
        tag,
        key: DiscoveredKey::Full(key),
    }
}

fn hear_response(node: &mut Node, response: DiscoverResponse) -> (Vec<Action>, Vec<InboxRow>) {
    hear(node, response.to_payload().unwrap().as_slice())
}

#[test]
fn discovery_wrong_tag_ignored() {
    let mut node = relay_and_chat(|_| {});
    let repeater = NodeType::REPEATER;
    assert_eq!(hear_response(&mut node, response(0, KEY, repeater)).0, []);
    let tag = search(&mut node);
    let own = |slot| *node.cfg().ids().get(slot).unwrap().public();
    let own = IdentitySlot::ALL.map(own);
    let short = DiscoverResponse {
        key: DiscoveredKey::Short([0xA1; 8]),
        ..response(tag, KEY, repeater)
    };
    for other in [
        response(tag ^ 1, KEY, repeater),
        response(0, KEY, repeater),
        response(tag, KEY, NodeType::SENSOR),
        response(tag, own[0], repeater),
        response(tag, own[1], repeater),
        short,
    ] {
        assert_eq!(hear_response(&mut node, other).0, [], "{other:?}");
    }
    assert_eq!(neighbours(&mut node), []);

    let good = response(tag, KEY, repeater);
    let (actions, rows) = hear_response(&mut node, good);
    assert_eq!(actions, [Action::Changed(Area::Neighbours)]);
    // Nobody hears more of a command.
    assert_eq!(rows, []);
    hear_response(&mut node, good);
    assert_eq!(neighbours(&mut node), [(KEY, Db(22))]);
}

#[test]
fn answers_count_for_a_minute_and_for_the_last_search() {
    let mut node = relay_and_chat(|_| {});
    let first = search(&mut node);
    let second = search(&mut node);
    let key = |byte| PublicKey([byte; 32]);
    let answer = |node: &mut Node, tag, byte| {
        hear_response(node, response(tag, key(byte), NodeType::REPEATER));
    };
    answer(&mut node, first, 1);
    node.now += Duration::from_millis(59_999);
    answer(&mut node, second, 2);
    node.now += Duration::from_millis(1);
    answer(&mut node, second, 3);
    assert_eq!(neighbours(&mut node), [(key(2), Db(22))]);
}

#[test]
fn search_of_a_command_needs_the_relay() {
    let mut node = relay_and_chat(|_| {});
    set(&mut node, SettingOf::Relay(RelayMode::Paused));
    search(&mut node);
    set(&mut node, SettingOf::Relay(RelayMode::Disabled));
    assert_eq!(node.with(discover).0, Err(FailReason::NotAllowed));
}

fn ask(node: &mut Node, token: u32, types: u8, route: RouteChoice<'_>) -> Vec<Action> {
    let request = SendRequest {
        token: SendToken(token),
        from: IdentitySlot::Endpoint,
        to: Destination::Neighbours,
        body: Body::Discover { types },
        options: SendOptions {
            route,
            ..SendOptions::default()
        },
    };
    node.with(|ctx| hook!(ctx, HOOK_ACTIONS, neighbour::on_send(&request)))
        .1
}

#[test]
fn application_gets_the_answers_to_its_search() {
    let mut node = relay_and_chat(|_| {});
    assert_eq!(ask(&mut node, 5, 0xFF, RouteChoice::Auto), []);
    let sent = sent(&mut node);
    assert_eq!(sent[0].0.owner, TxOwner::Send(SendToken(5)));
    assert_eq!(sent[0].0.expects, TxExpects::Nothing);
    let tag = DiscoverRequest::parse(&sent[0].1).unwrap().tag;

    let (actions, rows) = hear_response(&mut node, response(tag, KEY, NodeType::SENSOR));
    assert_eq!(actions.len(), 1);
    let [row] = &rows[..] else {
        panic!("{rows:?}");
    };
    let their_snr = Some(Db(-7));
    let node_type = NodeType::SENSOR;
    let kind = InboxKind::Discovered {
        node_type,
        their_snr,
    };
    assert_eq!((row.kind, row.tag, row.snr), (kind, tag, Db(22)));
    assert_eq!(discovered(row), (node_type, KEY, "".into(), false));
    let (actions, _) = hear_response(&mut node, response(tag, KEY, NodeType::REPEATER));
    assert_eq!(actions.len(), 2);
}

#[test]
fn search_that_cannot_be_sent_ends_at_once() {
    let mut node = relay_and_chat(|_| {});
    let failed = |token, why| Action::Outcome {
        token: SendToken(token),
        outcome: Outcome::Failed(why),
    };
    let refused = ask(&mut node, 1, 4, RouteChoice::Flood);
    assert_eq!(refused, [failed(1, FailReason::NotAllowed)]);
    let refused = ask(&mut node, 2, 0, RouteChoice::Auto);
    assert_eq!(refused, [failed(2, FailReason::NotAllowed)]);
    for token in 3..=6 {
        assert_eq!(ask(&mut node, token, 4, RouteChoice::ZeroHop), []);
        sent(&mut node);
    }
    let refused = ask(&mut node, 7, 4, RouteChoice::Auto);
    assert_eq!(refused, [failed(7, FailReason::QueueFull)]);
    node.now += SEARCH_TIME;
    assert_eq!(ask(&mut node, 8, 4, RouteChoice::Auto), []);
}

/// Nobody waits for the packet of a search, so it may have any row, but not one of a packet that
/// is as urgent.
#[test]
fn full_table_refuses_a_search() {
    let mut node = relay_and_chat(|_| {});
    for token in 1..=4 {
        assert_eq!(ask(&mut node, token, 4, RouteChoice::Auto), []);
        assert!(node.with(|ctx| send::has_room(ctx)).0);
        // Else there would be no place for another search.
        node.with(|ctx| ctx.m.neighbour.searches = [None; 4]);
    }
    let refused = Action::Outcome {
        token: SendToken(5),
        outcome: Outcome::Failed(FailReason::QueueFull),
    };
    assert_eq!(ask(&mut node, 5, 4, RouteChoice::Auto), [refused]);
    let searches = node.with(|ctx| ctx.m.neighbour.searches.iter().flatten().count());
    assert_eq!(searches.0, 0);
    let sent = sent(&mut node).into_iter();
    let owners: Vec<_> = sent.map(|(row, _)| row.owner).collect();
    assert_eq!(
        owners,
        [1, 2, 3, 4].map(|token| TxOwner::Send(SendToken(token)))
    );
}

#[test]
fn signal_strength_fits_in_a_byte() {
    for (quarters, byte) in [(22, 22), (-500, -128), (500, 127), (-128, -128)] {
        assert_eq!(one_byte(Db(quarters)), byte);
    }
}

#[test]
fn state_is_small() {
    assert!(size_of::<State>() <= 200, "{}", size_of::<State>());
}
