extern crate std;

use std::string::{String, ToString};
use std::vec::Vec;

use amigo_proto::{PathBuf, PathHashSize, PathRef, Route, TransportCode};
use amigo_radio::{Db, Dbm};

use super::*;
use crate::config::Profile;
use crate::core::tests::{Node, boot, take_calls};
use crate::core::{FEW_ACTIONS, HOOK_ACTIONS, RxOrigin, hook};
use crate::crypto::{packet_hash, verify};
use crate::event::{Body, Event, RecordRef, SendOptions};
use crate::settings::{Setting, SettingOf, SettingsChange};
use crate::types::{
    ContactFlags, IdentityKeys, InboxKind, InboxRow, Link, Origin, SendToken, ShortStr,
    SleepSnapshot, TimeSource,
};
use crate::{advert, change, sched};

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(60 * 60);
const OTHER: PublicKey = PublicKey([0xA1; 32]);

/// A node that relays and also has a chat identity.
pub(crate) fn relay_and_chat(change: impl FnOnce(&mut BootState)) -> Node {
    let mut boot = boot();
    let keys = |byte| Some(IdentityKeys::from_private(&[byte; 64]).unwrap());
    boot.keys = [keys(0x50), keys(0x60)];
    boot.settings.relay = RelayMode::On;
    change(&mut boot);
    Node::new(boot)
}

/// A node with this profile, as it is at the first start.
fn profile(profile: Profile) -> Node {
    relay_and_chat(|boot| {
        boot.config.profile = profile;
        let rules = crate::settings::Rules::new(&boot.config, true);
        boot.settings = Settings::new(rules);
        boot.settings.radio = crate::core::tests::RADIO;
    })
}

/// A received packet, for a module.
pub(crate) fn received(frame: &[u8]) -> (Packet<'_>, Rx<'_>) {
    let packet = Packet::parse(frame).unwrap();
    let none = TransportCode([0; 2]);
    let share = matches!(packet.route,
        Route::TransportFlood(codes) | Route::TransportDirect(codes) if codes == [none; 2]);
    let rx = Rx {
        from: RxOrigin::Air(Link::LORA),
        to: None,
        hash: packet_hash(&hash_input::packet(&packet)),
        flood: packet.route.is_flood(),
        path: packet.path,
        region: None,
        share,
        snr: Db(22),
        rssi: Dbm::from_whole(-90),
        frame,
    };
    (packet, rx)
}

/// An advert of [`OTHER`].
struct Heard {
    key: PublicKey,
    time: u32,
    data: Vec<u8>,
    route: Route,
    hops: usize,
}

impl Heard {
    fn new(node_type: NodeType, name: &str, time: u32) -> Self {
        Self {
            key: OTHER,
            time,
            data: Vec::new(),
            route: Route::Flood,
            hops: 0,
        }
        .data(node_type, name, None)
    }

    fn data(mut self, node_type: NodeType, name: &str, position: Option<Position>) -> Self {
        let data = AdvertData {
            node_type,
            position,
            feature_1: None,
            feature_2: None,
            name: name.as_bytes(),
        };
        self.data = data.encode().unwrap().as_slice().to_vec();
        self
    }

    fn at(self, latitude: i32) -> Self {
        let position = Position {
            latitude,
            longitude: 5,
        };
        let data = AdvertData::parse(&self.data).unwrap();
        let (node_type, name) = (data.node_type, String::from(data.name_str().unwrap()));
        self.data(node_type, &name, Some(position))
    }

    fn hops(mut self, hops: usize) -> Self {
        self.hops = hops;
        self
    }

    fn by(mut self, key: u8) -> Self {
        self.key = PublicKey([key; 32]);
        self
    }

    fn with<T>(&self, f: impl FnOnce(&Rx<'_>, &Advert<'_>) -> T) -> T {
        let advert = Advert::new(self.key, self.time, Signature([1; 64]), &self.data).unwrap();
        let payload = advert.to_payload().unwrap();
        let hops = [9; 64];
        let path = PathRef::parse(self.hops as u8, &hops[..self.hops]).unwrap();
        let packet = Packet::new(self.route, PayloadType::Advert, path, payload.as_slice());
        let frame = sched::write(&packet.unwrap()).unwrap();
        let (packet, rx) = received(frame.as_slice());
        f(&rx, &Advert::parse(packet.payload).unwrap())
    }

    fn precheck(&self, node: &mut Node) -> Precheck {
        self.with(|rx, advert| node.with(|ctx| advert::precheck(ctx, rx, advert)).0)
    }

    /// With a good signature.
    fn arrive(&self, node: &mut Node) -> Vec<Action> {
        self.find(node).0
    }

    /// The same, with what an application gets.
    fn find(&self, node: &mut Node) -> (Vec<Action>, Option<Discovered>) {
        let (found, actions) = self.with(|rx, advert| {
            node.with(|ctx| {
                hook!(ctx, HOOK_ACTIONS, advert::on_advert(rx, advert));
                delivered(ctx).first().map(discovered)
            })
        });
        (actions, found)
    }
}

/// The messages for applications from this call.
pub(crate) fn delivered(ctx: &Ctx<'_, '_>) -> Vec<InboxRow> {
    let rows = ctx.out.iter().filter_map(|action| match action {
        Action::Deliver(slot) => ctx.inbox.get(slot).cloned(),
        _ => None,
    });
    rows.collect()
}

/// The type, the key, the name, and whether there is a position.
pub(crate) type Discovered = (NodeType, PublicKey, String, bool);

pub(crate) fn discovered(row: &InboxRow) -> Discovered {
    let InboxKind::Discovered { node_type, .. } = row.kind else {
        panic!("{row:?}");
    };
    let (name, rest) = row.data.as_slice().split_at(row.name_len.into());
    let (key, position) = rest.split_first_chunk().unwrap();
    assert!([0, 8].contains(&position.len()));
    let name = String::from_utf8(name.to_vec()).unwrap();
    (node_type, PublicKey(*key), name, !position.is_empty())
}

fn contact(node: &mut Node, key: PublicKey) -> Option<ContactEntry> {
    let find = |ctx: &mut Ctx<'_, '_>| ctx.contacts.find(&key);
    let id = node.with(find).0?;
    node.with(|ctx| ctx.contacts.get(id).cloned()).0
}

fn saves(actions: &[Action]) -> Vec<(RecordKey, PersistToken)> {
    let saves = actions.iter().filter_map(|action| match action {
        Action::Persist { token, key, class } => {
            assert_eq!(*class, PersistClass::Lazy);
            Some((*key, *token))
        }
        _ => None,
    });
    saves.collect()
}

/// The adverts in the table, with their slots.
fn queued(node: &mut Node) -> Vec<(TxSlot, Scope)> {
    let scope = |row: &TxRow| {
        let packet = Packet::parse(row.bytes.as_slice()).unwrap();
        assert_eq!(packet.payload_type, PayloadType::Advert);
        match packet.route.is_flood() {
            true => Scope::Flood,
            false => Scope::ZeroHop,
        }
    };
    let all = |ctx: &mut Ctx<'_, '_>| {
        let rows = ctx.tx.rows.iter();
        rows.map(|(slot, row)| (slot, scope(row))).collect()
    };
    node.with(all).0
}

/// Lets time pass, and takes away what is sent. Returns when each advert was, from now.
fn run(node: &mut Node, time: Duration) -> Vec<(u64, IdentitySlot, Scope)> {
    let (start, mut sent) = (node.now, Vec::new());
    loop {
        let due = node.with(|ctx| next_deadline(&ctx.m.advert)).0;
        let Some(due) = due.filter(|due| *due <= start + time) else {
            break;
        };
        node.now = node.now.max(due);
        let (_, actions) = node.with(|ctx| hook!(ctx, HOOK_ACTIONS, advert::on_timer()));
        assert_eq!(actions, []);
        for (slot, scope) in queued(node) {
            let row = node.with(|ctx| ctx.tx.rows.get(slot).cloned()).0.unwrap();
            let TxOwner::Advert(from) = row.owner else {
                panic!("{row:?}");
            };
            sent.push((node.now.since(start).as_secs(), from, scope));
            node.with(|ctx| {
                hook!(
                    ctx,
                    HOOK_ACTIONS,
                    advert::on_tx_result(slot, TxResult::Done)
                )
            });
        }
        assert!(queued(node).is_empty());
        forget_signatures(node);
    }
    node.now = start + time;
    sent
}

/// Of packets that are gone. They would fill the queue.
fn forget_signatures(node: &mut Node) {
    while node.core.work(node.now, &mut node.out) {
        assert_eq!(node.out.iter().count(), 0);
    }
}

pub(crate) fn set(node: &mut Node, setting: Setting<'_>) {
    let all = [setting];
    let change = |ctx: &mut Ctx<'_, '_>| change::settings(ctx, SettingsChange(&all), Origin::Usb);
    let (result, actions) = node.with(change);
    result.unwrap();
    let [Action::Persist { token, .. }] = actions[..] else {
        panic!("{actions:?}");
    };
    node.with(|ctx| change::on_persisted(ctx, token, Ok(())));
}

fn sign(node: &mut Node, slot: TxSlot) -> Vec<Action> {
    let signature = |ctx: &mut Ctx<'_, '_>| {
        let wanted = to_sign(ctx, slot).unwrap();
        let keys = ctx.cfg.ids().get(wanted.by).unwrap();
        keys.sign(&[wanted.bytes.as_slice()])
    };
    let signature = node.with(signature).0;
    let signed = |ctx: &mut Ctx<'_, '_>| {
        hook!(ctx, FEW_ACTIONS, advert::on_signed(slot, &signature));
    };
    node.with(signed).1
}

fn bytes_in(node: &mut Node, slot: TxSlot) -> Vec<u8> {
    let bytes = |ctx: &mut Ctx<'_, '_>| ctx.tx.rows.get(slot).unwrap().bytes.as_slice().to_vec();
    node.with(bytes).0
}

// ---- Our adverts ----

/// Against packets that MeshCore's own functions have made.
#[test]
fn advert_bytes_match_stock() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../testdata/golden/packets.jsonl"
    );
    let rows = std::fs::read_to_string(path).unwrap();
    let rows = rows
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap());
    let mut compared = 0;
    for row in rows {
        let scope = match row["name"].as_str() {
            Some("advert") => Scope::Flood,
            Some("advert, zero hops") => Scope::ZeroHop,
            _ => continue,
        };
        let hex = |name: &str| -> Vec<u8> {
            let text = row[name].as_str().unwrap();
            let digits = (0..text.len()).step_by(2);
            digits
                .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
                .collect()
        };
        let time = u32::try_from(row["time"].as_u64().unwrap()).unwrap();
        let private: [u8; 64] = hex("sender_private").try_into().unwrap();
        let mut node = relay_and_chat(|boot| {
            boot.keys[0] = Some(IdentityKeys::from_private(&private).unwrap());
            boot.config.build_time = EpochSecs(time - 1000);
            boot.time = Some((EpochSecs(time - 1), TimeSource::Gps));
            boot.clock_mark.time = EpochSecs(time);
            boot.settings.identities[0].name = ShortStr::new("Golden").unwrap();
            (boot.settings.latitude, boot.settings.longitude) = (52.1, -1.5);
            boot.settings.advert_position = AdvertPosition::Prefs;
        });
        let from = IdentitySlot::Endpoint;
        let made = node.with(|ctx| announce(ctx, from, scope, RegionChoice::Default, None));
        let slot = made.0.unwrap();
        // The node signs it and sends it at once.
        assert!(node.core.work(node.now, &mut node.out));
        let is_sent =
            |action| matches!(action, Action::Transmit { slot: sent, .. } if sent == slot);
        assert!(node.out.iter().any(is_sent));
        assert_eq!(node.core.frame(slot), hex("wire"), "{scope:?}");
        compared += 1;
    }
    assert_eq!(compared, 2);
}

/// `simple_repeater/main.cpp:114`. A companion sends none by itself.
#[test]
fn first_advert_sixteen_seconds_after_start() {
    use IdentitySlot::{Endpoint, Relay};
    let first = |slot| std::vec![(16, slot, Scope::ZeroHop)];
    for (kind, expected) in [
        (Profile::Repeater, first(Relay)),
        (Profile::Sensor, first(Endpoint)),
        (Profile::Companion, std::vec![]),
        // Its relay is off until somebody turns it on.
        (Profile::Combined(EndpointKind::Sensor), first(Endpoint)),
    ] {
        let mut node = profile(kind);
        assert_eq!(run(&mut node, MINUTE), expected, "{kind:?}");
    }
}

/// It is made when it is sent, so a name that is set in time is in it.
#[test]
fn first_advert_has_the_newest_name() {
    let mut node = profile(Profile::Repeater);
    node.now += SECOND * 5;
    set(&mut node, SettingOf::Name(IdentitySlot::Relay, "Hill"));
    node.now += START_DELAY;
    node.with(on_timer);
    let (slot, scope) = queued(&mut node)[0];
    assert_eq!(scope, Scope::ZeroHop);
    let bytes = bytes_in(&mut node, slot);
    let packet = Packet::parse(&bytes).unwrap();
    let advert = Advert::parse(packet.payload).unwrap();
    assert_eq!(advert.data().unwrap().name_str(), Some("Hill"));
}

/// `simple_repeater/MyMesh.cpp:1432-1444`
#[test]
fn flood_advert_restarts_local_timer() {
    let mut node = relay_and_chat(|boot| {
        boot.start = StartKind::Wake;
        let [_, relay] = &mut boot.settings.identities;
        (relay.advert_interval, relay.flood_advert_interval) = (100, 3);
    });
    let sent: Vec<_> = run(&mut node, HOUR * 7)
        .into_iter()
        .map(|(at, from, scope)| {
            assert_eq!(from, IdentitySlot::Relay);
            (at / 60, scope)
        })
        .collect();
    let (near, far) = (Scope::ZeroHop, Scope::Flood);
    let expected = [(100, near), (180, far), (280, near), (360, far)];
    assert_eq!(sent, expected);
}

#[test]
fn new_interval_starts_its_timer_only() {
    let mut node = profile(Profile::Companion);
    assert_eq!(run(&mut node, HOUR), []);
    let endpoint = IdentitySlot::Endpoint;
    set(&mut node, SettingOf::AdvertInterval(endpoint, 60));
    run(&mut node, MINUTE * 30);
    set(&mut node, SettingOf::FloodAdvertInterval(endpoint, 3));
    let sent = run(&mut node, MINUTE * 40);
    assert_eq!(sent, [(30 * 60, IdentitySlot::Endpoint, Scope::ZeroHop)]);
    set(&mut node, SettingOf::AdvertInterval(endpoint, 0));
    set(&mut node, SettingOf::FloodAdvertInterval(endpoint, 0));
    assert_eq!(run(&mut node, HOUR * 100), []);
}

#[test]
fn disabled_relay_is_silent_and_a_paused_one_is_not() {
    let start = |relay| {
        relay_and_chat(|boot| {
            boot.settings.relay = relay;
            boot.settings.identities[1].advert_interval = 60;
        })
    };
    assert_eq!(run(&mut start(RelayMode::Paused), HOUR).len(), 2);
    let mut node = start(RelayMode::Disabled);
    assert_eq!(run(&mut node, HOUR * 100), []);
    let refused = node.with(|ctx| request(ctx, IdentitySlot::Relay, Scope::Flood, SECOND));
    assert_eq!(refused.0, Err(FailReason::NotAllowed));

    set(&mut node, SettingOf::Relay(RelayMode::On));
    // One because it is new to the others, and one by its timer.
    assert_eq!(run(&mut node, HOUR).len(), 2);
    // Also one that waits for its signature.
    let asked = node.with(|ctx| request(ctx, IdentitySlot::Relay, Scope::Flood, Duration::ZERO));
    assert_eq!(asked.0, Ok(()));
    node.with(on_timer);
    let (slot, _) = queued(&mut node)[0];
    set(&mut node, SettingOf::Relay(RelayMode::Disabled));
    assert!(node.with(|ctx| to_sign(ctx, slot).is_none()).0);
}

#[test]
fn second_request_is_merged() {
    let mut node = profile(Profile::Companion);
    let from = IdentitySlot::Endpoint;
    let ask = |node: &mut Node, scope, delay| {
        let asked = node.with(|ctx| request(ctx, from, scope, delay));
        assert_eq!(asked, (Ok(()), Vec::new()));
    };
    let delay = Duration::from_millis(1500);
    ask(&mut node, Scope::Flood, delay);
    node.now += SECOND;
    ask(&mut node, Scope::Flood, delay);
    ask(&mut node, Scope::ZeroHop, delay);
    let mut count = |time| run(&mut node, time).len();
    assert_eq!([count(Duration::from_millis(499)), count(MINUTE)], [0, 2]);

    // Also if the first one is in the table already.
    ask(&mut node, Scope::Flood, Duration::ZERO);
    node.with(on_timer);
    ask(&mut node, Scope::Flood, Duration::ZERO);
    node.with(on_timer);
    assert_eq!(queued(&mut node).len(), 1);
}

/// After a start without a clock, timestamps could repeat until the first mark is saved.
#[test]
fn advert_waits_until_the_time_is_known() {
    let mut boot = boot();
    boot.keys[1] = Some(IdentityKeys::from_private(&[0x60; 64]).unwrap());
    boot.config.profile = Profile::Repeater;
    boot.settings.relay = RelayMode::On;
    boot.time = None;
    let mut node = Node::just_started(boot);
    let actions = node.handle(Event::Tick);
    let mark = actions.iter().find_map(|action| match action {
        Action::Persist { token, .. } => Some(*token),
        _ => None,
    });
    assert_eq!(run(&mut node, MINUTE), []);
    node.handle(Event::Persisted {
        token: mark.unwrap(),
        result: Ok(()),
    });
    assert_eq!(run(&mut node, SECOND * 2).len(), 1);
    assert_eq!(run(&mut node, HOUR), []);
}

#[test]
fn advert_waits_for_room_and_for_a_frequency() {
    let mut node = profile(Profile::Companion);
    let from = IdentitySlot::Endpoint;
    let fill = |ctx: &mut Ctx<'_, '_>| {
        while announce(ctx, from, Scope::Flood, RegionChoice::Default, None).is_ok() {}
        let rows: Vec<_> = ctx.tx.rows.iter().map(|(slot, _)| slot).collect();
        request(ctx, from, Scope::ZeroHop, Duration::ZERO).unwrap();
        on_timer(ctx);
        rows
    };
    let rows = node.with(fill).0;
    assert_eq!(rows.len(), 2);
    let next = node.with(|ctx| next_deadline(&ctx.m.advert)).0;
    assert_eq!(next, Some(node.now + RETRY));
    node.with(|ctx| {
        for slot in rows {
            ctx.tx.rows.take(slot);
        }
    });
    assert_eq!(run(&mut node, MINUTE).len(), 1);

    let mut node = relay_and_chat(|boot| {
        boot.settings.radio.frequency = None;
        boot.config.profile = Profile::Sensor;
    });
    assert_eq!(run(&mut node, HOUR), []);
    let refused = node.with(|ctx| request(ctx, from, Scope::Flood, SECOND)).0;
    assert_eq!(refused, Err(FailReason::NoFrequency));
    let radio = Some(crate::core::tests::RADIO);
    node.with(|ctx| change::set_temporary_radio(ctx, radio).unwrap());
    assert_eq!(run(&mut node, START_DELAY).len(), 1);
}

#[test]
fn each_token_gets_its_own_advert() {
    let mut node = profile(Profile::Companion);
    let ask = |node: &mut Node, token, route| {
        let request = SendRequest {
            token: SendToken(token),
            from: IdentitySlot::Endpoint,
            to: Destination::Neighbours,
            body: Body::Advert,
            options: SendOptions {
                route,
                deadline: Some(MINUTE),
                ..SendOptions::default()
            },
        };
        node.with(|ctx| hook!(ctx, HOOK_ACTIONS, advert::on_send(&request)))
            .1
    };
    for (token, route) in [
        (1, RouteChoice::Flood),
        (2, RouteChoice::Flood),
        (3, RouteChoice::Auto),
    ] {
        assert_eq!(ask(&mut node, token, route), []);
        // Only half of the table may wait for signatures.
        let (slot, _) = *queued(&mut node).last().unwrap();
        assert_eq!(sign(&mut node, slot), []);
    }
    let path = PathRef::empty(PathHashSize::One);
    let failed = |token, why| Action::Outcome {
        token: SendToken(token),
        outcome: Outcome::Failed(why),
    };
    let refused = ask(&mut node, 4, RouteChoice::Direct(path));
    assert_eq!(refused, [failed(4, FailReason::NotAllowed)]);
    let adverts = queued(&mut node);
    assert_eq!(
        adverts.iter().map(|(_, scope)| *scope).collect::<Vec<_>>(),
        [Scope::Flood, Scope::Flood, Scope::ZeroHop]
    );
    let times: Vec<_> = (1..)
        .zip(adverts)
        .map(|(token, (slot, _))| {
            let row = node.with(|ctx| ctx.tx.rows.get(slot).cloned()).0.unwrap();
            assert_eq!(row.owner, TxOwner::Send(SendToken(token)));
            assert_eq!(row.expects, TxExpects::Nothing);
            assert_eq!(row.deadline, Some(Uptime::at(node.now + MINUTE)));
            let packet = Packet::parse(row.bytes.as_slice()).unwrap();
            Advert::parse(packet.payload).unwrap().timestamp
        })
        .collect();
    assert!(times.is_sorted_by(|a, b| a < b), "{times:?}");
}

#[test]
fn signature_covers_what_is_sent() {
    let mut node = relay_and_chat(|boot| {
        boot.settings.identities[1].name = ShortStr::new("Hill €€€€€€€€").unwrap();
        // It leaves less room for the name.
        boot.settings.advert_position = AdvertPosition::Prefs;
    });
    let from = IdentitySlot::Relay;
    let made = node.with(|ctx| announce(ctx, from, Scope::Flood, RegionChoice::Default, None));
    let slot = made.0.unwrap();
    sign(&mut node, slot);
    let bytes = bytes_in(&mut node, slot);
    let packet = Packet::parse(&bytes).unwrap();
    let advert = Advert::parse(packet.payload).unwrap();
    assert!(!advert.has_excess());
    let data = advert.data().unwrap();
    assert_eq!(data.node_type, NodeType::REPEATER);
    assert_eq!(data.name_str(), Some("Hill €€€€€€"));
    let message = hash_input::advert_message(&advert.key, advert.timestamp, advert.app_data());
    assert!(verify(
        &advert.key,
        &[message.unwrap().as_slice()],
        &advert.signature
    ));
}

/// Others ignore an advert without a name.
#[test]
fn node_without_a_name_sends_the_start_of_its_key() {
    let mut node = profile(Profile::Companion);
    set(&mut node, SettingOf::AdvertPosition(AdvertPosition::None));
    let from = IdentitySlot::Endpoint;
    let made = node.with(|ctx| announce(ctx, from, Scope::Flood, RegionChoice::Default, None));
    let bytes = bytes_in(&mut node, made.0.unwrap());
    let packet = Packet::parse(&bytes).unwrap();
    let advert = Advert::parse(packet.payload).unwrap();
    let data = advert.data().unwrap();
    let start: String = advert.key.0[..4]
        .iter()
        .map(|byte| std::format!("{byte:02X}"))
        .collect();
    assert_eq!((data.name_str(), data.position), (Some(&*start), None));
}

/// Our key is another one by the time of the signature.
#[test]
fn advert_of_an_old_key_is_not_signed() {
    let mut node = profile(Profile::Companion);
    let from = IdentitySlot::Endpoint;
    let made = node.with(|ctx| announce(ctx, from, Scope::Flood, RegionChoice::Default, None));
    let slot = made.0.unwrap();
    let change = |ctx: &mut Ctx<'_, '_>| {
        let row = ctx.tx.rows.get_mut(slot).unwrap();
        let mut bytes = row.bytes.as_slice().to_vec();
        bytes[2] ^= 1;
        row.bytes = ShortBytes::new(&bytes).unwrap();
        to_sign(ctx, slot).is_none()
    };
    assert!(node.with(change).0);
}

#[test]
fn timers_go_on_after_a_sleep() {
    let start = |sleep| {
        relay_and_chat(move |boot| {
            boot.start = StartKind::Wake;
            boot.sleep = sleep;
            boot.settings.identities[1].advert_interval = 60;
        })
    };
    let mut node = start(None);
    node.now += MINUTE * 50;
    let adverts = node.with(|ctx| timers(&ctx.m.advert, ctx.now)).0;
    assert_eq!(adverts[0], AdvertTimers::default());
    assert_eq!(adverts[1].local, Some(MINUTE * 10));
    let sleep = SleepSnapshot {
        budget: Duration::ZERO,
        budget_age: Duration::ZERO,
        seen: [None; SleepSnapshot::SEEN],
        adverts,
        trials: [None; 3],
        last_timestamp: EpochSecs(0),
    };
    let mut node = start(Some(sleep));
    node.with(|ctx| ctx.m.advert.on_woke(MINUTE * 4));
    let sent = run(&mut node, MINUTE * 7);
    assert_eq!(sent, [(360, IdentitySlot::Relay, Scope::ZeroHop)]);
}

// ---- Adverts from others ----

#[test]
fn replayed_advert_relayed_not_learned() {
    let mut node = relay_and_chat(|_| {});
    let first = Heard::new(NodeType::CHAT, "a", 100);
    let is_awake = || take_calls().contains(&"mailbox::on_heard");
    assert_eq!(saves(&first.arrive(&mut node)).len(), 2);
    assert!(is_awake());
    let before = contact(&mut node, OTHER).unwrap();
    node.now += HOUR;
    for time in [100, 99, 0] {
        let old = Heard::new(NodeType::ROOM, "b", time);
        assert_eq!(old.arrive(&mut node), []);
        assert!(!is_awake());
        assert_eq!(contact(&mut node, OTHER).as_ref(), Some(&before));
        // It can still go on, so its signature matters.
        assert_eq!(old.precheck(&mut node), Precheck::Verify);
    }
    set(&mut node, SettingOf::Relay(RelayMode::Paused));
    let old = Heard::new(NodeType::CHAT, "a", 100);
    assert_eq!(old.precheck(&mut node), Precheck::Skip);
    let new = Heard::new(NodeType::CHAT, "a", 101);
    assert_eq!(new.precheck(&mut node), Precheck::Verify);
    // A neighbour may have set its clock back.
    let old = Heard::new(NodeType::REPEATER, "a", 99);
    assert_eq!(old.precheck(&mut node), Precheck::Verify);
    assert_eq!(old.hops(1).precheck(&mut node), Precheck::Skip);
}

#[test]
fn advert_without_name_relayed() {
    let mut node = relay_and_chat(|_| {});
    let nameless = Heard::new(NodeType::CHAT, "", 100);
    assert_eq!(nameless.precheck(&mut node), Precheck::Verify);
    assert_eq!(nameless.arrive(&mut node), []);
    assert_eq!(contact(&mut node, OTHER), None);
    set(&mut node, SettingOf::Relay(RelayMode::Disabled));
    assert_eq!(nameless.precheck(&mut node), Precheck::Skip);
}

#[test]
fn advert_short_fields_rejected() {
    let mut node = relay_and_chat(|_| {});
    for data in [&[][..], &[0x91, 1, 2, 3, 4, 5, 6, 7], &[0xB2; 10]] {
        let short = Heard {
            data: data.to_vec(),
            ..Heard::new(NodeType::CHAT, "a", 100)
        };
        assert_eq!(short.arrive(&mut node), [], "{data:?}");
    }
    assert_eq!(contact(&mut node, OTHER), None);
}

#[test]
fn contact_learned_and_updated() {
    let mut node = relay_and_chat(|_| {});
    let mut hear = |heard: Heard| {
        let actions = heard.arrive(&mut node);
        let meta = node.core.record(RecordKey::ContactMeta(ContactRow(0)));
        let RecordRef::ContactMeta(meta) = meta else {
            panic!("{meta:?}");
        };
        let meta = meta.map(|meta| (meta.name.to_vec(), meta.position.is_some()));
        let changed = actions.contains(&Action::Changed(Area::Contacts));
        assert_eq!(changed, meta.is_some());
        let saves = saves(&actions);
        assert_eq!(saves[0].0, RecordKey::Contact(ContactRow(0)));
        assert_eq!(saves.len(), if changed { 2 } else { 1 });
        (meta, contact(&mut node, OTHER).unwrap())
    };
    let chat = |name, time| Heard::new(NodeType::CHAT, name, time);
    let (meta, entry) = hear(chat("a", 100));
    assert_eq!(meta, Some((b"a".to_vec(), false)));
    assert_eq!((entry.node_type, entry.path), (NodeType::CHAT, None));
    assert_eq!(entry.last_advert, EpochSecs(100));
    assert_eq!(entry.secret, None);

    // Only the time is new.
    let (meta, entry) = hear(chat("a", 101));
    assert_eq!((meta, entry.last_advert), (None, EpochSecs(101)));
    // Another position, then none, which leaves the old one, and then the same again.
    assert_eq!(hear(chat("a", 102).at(7)).0, Some((b"a".to_vec(), true)));
    assert_eq!(hear(chat("a", 103)).0, None);
    assert_eq!(hear(chat("a", 104).at(7)).0, None);
    assert_eq!(hear(chat("a", 105).at(8)).0, Some((b"a".to_vec(), true)));
    assert_eq!(hear(chat("b", 106)).0, Some((b"b".to_vec(), false)));
    let (meta, entry) = hear(Heard::new(NodeType::ROOM, "b", 107));
    assert!(meta.is_some());
    assert_eq!(entry.node_type, NodeType::ROOM);
}

#[test]
fn failed_save_is_repeated_at_the_next_advert() {
    let mut node = relay_and_chat(|_| {});
    let mut time = 100;
    let mut hear = |node: &mut Node| {
        time += 1;
        saves(&Heard::new(NodeType::CHAT, "a", time).arrive(node))
    };
    let finish = |node: &mut Node, token, result| {
        node.with(|ctx| hook!(ctx, HOOK_ACTIONS, advert::on_persisted(token, result)))
            .1
    };
    let first = hear(&mut node);
    let [(_, entry), (name, meta)] = first[..] else {
        panic!("{first:?}");
    };
    let failed = Err(PersistError::Full);
    assert_eq!(finish(&mut node, entry, failed), []);
    assert_eq!(hear(&mut node).len(), 1);
    let actions = finish(&mut node, meta, failed);
    assert_eq!(actions[0], Action::Note(Note::SaveFailed(name)));
    assert_eq!(saves(&actions)[0].0, RecordKey::Contact(ContactRow(0)));
    let second = hear(&mut node);
    assert_eq!(second.len(), 2);
    assert_eq!(finish(&mut node, second[1].1, Ok(())), []);
    assert_eq!(hear(&mut node).len(), 1);
    // Said twice, it changes nothing.
    assert_eq!(finish(&mut node, second[1].1, failed), []);
    assert_eq!(hear(&mut node).len(), 1);
}

/// With so many at once, the last ones are not followed, and are saved again.
#[test]
fn more_saves_than_can_be_followed() {
    let mut node = relay_and_chat(|_| {});
    let hear = |node: &mut Node, time: u32| {
        let name = time.to_string();
        saves(&Heard::new(NodeType::CHAT, &name, time).arrive(node)).len()
    };
    for time in 1..=8 {
        assert_eq!(hear(&mut node, time), 2);
        assert_ne!(contact(&mut node, OTHER).unwrap().meta, MetaDigest::NONE);
    }
    assert_eq!(hear(&mut node, 9), 2);
    assert_eq!(contact(&mut node, OTHER).unwrap().meta, MetaDigest::NONE);
}

#[test]
fn max_hops_one_means_direct() {
    let heard = |max_hops, hops| {
        let mut node = relay_and_chat(|boot| boot.settings.auto_add.max_hops = max_hops);
        let heard = Heard::new(NodeType::CHAT, "a", 1).at(3).hops(hops);
        let found = heard.find(&mut node).1;
        let stored = contact(&mut node, OTHER).is_some();
        let expected = (NodeType::CHAT, OTHER, String::from("a"), true);
        assert_eq!(found, (!stored).then_some(expected));
        stored
    };
    assert_eq!([0, 1, 2].map(|hops| heard(1, hops)), [true, false, false]);
    assert_eq!([0, 2, 3].map(|hops| heard(3, hops)), [true, true, false]);
    assert!(heard(0, 63));
}

#[test]
fn only_wanted_types_become_contacts() {
    let types = [1, 2, 3, 4, 0, 9].map(NodeType::from_bits);
    let stored = |node: &mut Node| {
        types.map(|node_type| {
            let heard = Heard::new(node_type, "a", 1).by(node_type.bits()).hops(1);
            heard.arrive(node);
            contact(node, heard.key).is_some()
        })
    };
    let (yes, no) = (true, false);
    let mut chat = profile(Profile::Companion);
    assert_eq!(stored(&mut chat), [yes, yes, yes, yes, no, no]);
    let mut sensor = profile(Profile::Sensor);
    assert_eq!(stored(&mut sensor), [no; 6]);
    let only_chat = AutoAdd {
        chat: true,
        ..AutoAdd::NONE
    };
    set(&mut sensor, SettingOf::AutoAdd(only_chat));
    assert_eq!(stored(&mut sensor), [yes, no, no, no, no, no]);
    let mut repeater = profile(Profile::Repeater);
    let heard = Heard::new(NodeType::CHAT, "a", 1);
    assert_eq!(heard.arrive(&mut repeater), []);
}

#[test]
fn eviction_spares_favourites() {
    let mut node = profile(Profile::Companion);
    let hear = |node: &mut Node, key| {
        node.now += SECOND;
        Heard::new(NodeType::CHAT, "a", 1).by(key).find(node)
    };
    let favour = |node: &mut Node, key| {
        let set = |ctx: &mut Ctx<'_, '_>| {
            let id = ctx.contacts.find(&PublicKey([key; 32])).unwrap();
            ctx.contacts.get_mut(id).unwrap().flags = ContactFlags::FAVOURITE;
        };
        node.with(set);
    };
    for key in 1..=4 {
        hear(&mut node, key);
    }
    favour(&mut node, 1);
    hear(&mut node, 5);
    let mut is_there = |key| contact(&mut node, PublicKey([key; 32])).is_some();
    assert_eq!(
        [1, 2, 3, 4, 5].map(&mut is_there),
        [true, false, true, true, true]
    );
    for key in 3..=5 {
        favour(&mut node, key);
    }
    let (actions, found) = hear(&mut node, 6);
    assert_eq!(actions[0], Action::Note(Note::ContactsFull));
    assert_eq!(found.unwrap().1, PublicKey([6; 32]));
    assert_eq!(contact(&mut node, PublicKey([6; 32])), None);
}

#[test]
fn evicted_contact_leaves_nothing_behind() {
    let mut node = profile(Profile::Companion);
    for key in 1..=5 {
        node.now += SECOND;
        let heard = Heard::new(NodeType::CHAT, "a", 9).by(key);
        assert_eq!(saves(&heard.arrive(&mut node)).len(), 2);
        let set = |ctx: &mut Ctx<'_, '_>| {
            let id = ctx.contacts.find(&PublicKey([key; 32])).unwrap();
            ctx.contacts.get_mut(id).unwrap().path =
                Some(PathBuf::from(PathRef::empty(PathHashSize::One)));
        };
        if key < 5 {
            node.with(set);
        }
    }
    let new = contact(&mut node, PublicKey([5; 32])).unwrap();
    assert_eq!((new.path, new.last_advert), (None, EpochSecs(9)));
    // The evicted one is new again, so its old time does not count.
    let heard = Heard::new(NodeType::CHAT, "a", 9).by(1);
    assert_eq!(heard.precheck(&mut node), Precheck::Verify);
}

#[test]
fn full_inbox_drops_what_was_found() {
    let mut node = profile(Profile::Sensor);
    let heard = Heard::new(NodeType::CHAT, "a", 1);
    let twice = heard.with(|rx, advert| {
        node.with(|ctx| (0..3).for_each(|_| on_advert(ctx, rx, advert)))
            .1
    });
    assert_eq!(twice.len(), 2);
}

// ---- Neighbours ----

fn neighbours(node: &mut Node) -> Vec<PublicKey> {
    let keys = |ctx: &mut Ctx<'_, '_>| ctx.neighbours.iter().map(|row| row.key).collect();
    node.with(keys).0
}

#[test]
fn share_is_not_a_neighbour() {
    let mut node = relay_and_chat(|_| {});
    let code = |byte| TransportCode([byte; 2]);
    let shared = Heard {
        route: Route::TransportDirect([code(0); 2]),
        ..Heard::new(NodeType::REPEATER, "a", 1)
    };
    shared.arrive(&mut node);
    assert_eq!(neighbours(&mut node), []);
    assert!(contact(&mut node, OTHER).is_some());
    let in_region = Heard {
        route: Route::TransportDirect([code(1), code(0)]),
        ..shared
    };
    let actions = in_region.arrive(&mut node);
    assert_eq!(actions, [Action::Changed(Area::Neighbours)]);
    assert_eq!(neighbours(&mut node), [OTHER]);
}

#[test]
fn neighbour_needs_repeater_type() {
    let mut node = relay_and_chat(|_| {});
    for node_type in [0, 1, 3, 4].map(NodeType::from_bits) {
        Heard::new(node_type, "a", 1).arrive(&mut node);
    }
    Heard::new(NodeType::REPEATER, "a", 2)
        .hops(1)
        .arrive(&mut node);
    assert_eq!(neighbours(&mut node), []);
    // A name is not needed.
    Heard::new(NodeType::REPEATER, "", 1).arrive(&mut node);
    assert_eq!(neighbours(&mut node), [OTHER]);

    let learns = |relay| {
        let mut node = relay_and_chat(|boot| boot.settings.relay = relay);
        Heard::new(NodeType::REPEATER, "a", 1).arrive(&mut node);
        !neighbours(&mut node).is_empty()
    };
    assert!(learns(RelayMode::Paused));
    assert!(!learns(RelayMode::Disabled));
}

// ---- The digest ----

#[test]
fn digest_parts_are_apart() {
    let data = |name: &'static str, position| AdvertData {
        node_type: NodeType::CHAT,
        position,
        feature_1: None,
        feature_2: None,
        name: name.as_bytes(),
    };
    let place = |latitude| {
        Some(Position {
            latitude,
            longitude: 0,
        })
    };
    let MetaDigest([a, b, c]) = digest(&data("a", place(1)), MetaDigest::NONE);
    let MetaDigest([d, e, f]) = digest(&data("a", place(2)), MetaDigest::NONE);
    assert_eq!((a, b & 0xF0), (d, e & 0xF0));
    assert_ne!((b & 0x0F, c), (e & 0x0F, f));
    let old = MetaDigest([a, b, c]);
    assert_eq!(digest(&data("a", None), old), old);
    let MetaDigest([_, g, h]) = digest(&data("b", None), old);
    assert_eq!((g & 0x0F, h), (b & 0x0F, c));
}

#[test]
fn digest_is_never_that_of_nothing() {
    for number in 0..20_000_u32 {
        let [first, second] = short_hash(&[&number.to_le_bytes()]);
        assert_ne!([first, second], [0, 0]);
        assert_eq!(second & 0x0F, 0);
    }
}

/// The whole core has 12 KB for what is outside its tables.
#[test]
fn state_is_small() {
    assert!(size_of::<State>() <= 320, "{}", size_of::<State>());
}
