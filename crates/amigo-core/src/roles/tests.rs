//! What each state of relaying does, keys, and packets between our two identities.

extern crate std;

use std::cell::RefCell;
use std::vec;
use std::vec::Vec;

use amigo_proto::{
    Advert, AdvertData, DiscoverRequest, NodeType, Packet, PayloadType, PublicKey, Route,
    hash_input,
};
use amigo_radio::{Db, Dbm};

use super::*;
use crate::config::EndpointKind;
use crate::core::tests::{Node, add_contact, keys, relaying};
use crate::core::{Rx, RxOrigin};
use crate::event::{
    Action, Body, Destination, Event, FailReason, Outcome, PersistError, SendOptions, SendRequest,
};
use crate::pipeline::tests::{
    TEXT, anonymous, direct_frame, endpoint, flood_frame, hear, sealed, signed_advert,
};
use crate::reply;
use crate::settings::SettingsError;
use crate::settings::{RelayRefusal, Setting};
use crate::types::{ClientEntry, DropReason, Link, PeerId, SendToken, TxOwner};

const ENDPOINT: IdentitySlot = IdentitySlot::Endpoint;
const RELAY: IdentitySlot = IdentitySlot::Relay;
const COMMAND: CommandId = CommandId(77);

type Ended = (Option<CommandId>, Result<(), CommandError>);

std::thread_local! {
    static ENDED: RefCell<Vec<Ended>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn ended(command: Option<CommandId>, result: &Result<(), CommandError>) {
    ENDED.with_borrow_mut(|ended| ended.push((command, *result)));
}

fn take_ended() -> Vec<Ended> {
    ENDED.take()
}

// ---- A node ----

/// Saves everything or nothing, does all work, and sends at once. Returns the frames that were
/// sent in this time.
fn run_with(node: &mut Node, time: Duration, save: Result<(), PersistError>) -> Vec<Vec<u8>> {
    let end = node.now + time;
    let mut sent = Vec::new();
    let mut actions: Vec<Action> = node.handle(Event::Tick);
    loop {
        for action in core::mem::take(&mut actions) {
            actions.extend(match action {
                Action::Transmit { token, slot, .. } => {
                    sent.push(node.core.frame(slot).to_vec());
                    node.handle(Event::TxDone(token))
                }
                Action::Persist { token, .. } => node.handle(Event::Persisted {
                    token,
                    result: save,
                }),
                _ => continue,
            });
        }
        if !actions.is_empty() {
            continue;
        }
        if node.core.work(node.now, &mut node.out) {
            actions = node.out.iter().collect();
            node.out.clear();
            continue;
        }
        match node.core.next_deadline() {
            Some(due) if due <= end => node.now = node.now.max(due),
            _ => break,
        }
        actions = node.handle(Event::Tick);
    }
    node.now = end;
    sent
}

fn run(node: &mut Node, time: Duration) -> Vec<Vec<u8>> {
    run_with(node, time, Ok(()))
}

const SECOND: Duration = Duration::from_secs(1);

/// Both identities and no timers of adverts.
fn sensor_and_relay(mode: RelayMode) -> BootState {
    let mut state = relaying();
    state.config.profile = Profile::Combined(EndpointKind::Sensor);
    state.settings.rules.profile = state.config.profile;
    state.settings.relay = mode;
    state
}

fn without_relay_key() -> BootState {
    let mut state = sensor_and_relay(RelayMode::Disabled);
    state.keys[1] = None;
    state
}

fn mode_of(node: &Node) -> RelayMode {
    node.core.status().relay
}

fn relay_key(node: &Node) -> Option<PublicKey> {
    node.core.public_key(RELAY).copied()
}

/// As an application or a console changes it.
fn set(node: &mut Node, mode: RelayMode) {
    let change = [SettingOf::Relay(mode)];
    let changed = node.with(|ctx| change::settings(ctx, SettingsChange(&change), Origin::Usb));
    changed.0.unwrap();
    save(node, &changed.1, Ok(()));
}

/// The end of a save that is one of these actions.
fn save(node: &mut Node, actions: &[Action], result: Result<(), PersistError>) -> Vec<Action> {
    let mut saves = actions.iter().filter_map(|action| match action {
        Action::Persist { token, .. } => Some(*token),
        _ => None,
    });
    let token = saves.next().expect("something is to be saved");
    assert_eq!(saves.next(), None);
    node.handle(Event::Persisted { token, result })
}

fn enable(node: &mut Node, enabled: bool) -> (Result<(), CommandError>, Vec<Action>) {
    node.with(|ctx| enable_relay(ctx, COMMAND, enabled))
}

/// One piece of work.
fn work(node: &mut Node) -> Vec<Action> {
    assert!(node.core.work(node.now, &mut node.out));
    let actions = node.out.iter().collect();
    node.out.clear();
    actions
}

fn kind(frame: &[u8]) -> PayloadType {
    Packet::parse(frame).unwrap().payload_type
}

// ---- The states ----

/// How a node is that has this mode, or is not allowed to relay.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Is {
    On,
    Paused,
    PausedByBattery,
    Disabled,
    NotAllowed,
}

const STATES: [Is; 5] = [
    Is::On,
    Is::Paused,
    Is::PausedByBattery,
    Is::Disabled,
    Is::NotAllowed,
];

impl Is {
    fn boot(self) -> BootState {
        let mut state = sensor_and_relay(match self {
            Self::On | Self::PausedByBattery | Self::NotAllowed => RelayMode::On,
            Self::Paused => RelayMode::Paused,
            Self::Disabled => RelayMode::Disabled,
        });
        // Else a repeater hides from searches.
        state.settings.identities[1].flood_advert_interval = 12;
        if self == Self::NotAllowed {
            state.config.relay_allowed = false;
            state.settings.rules.relay_allowed = false;
        }
        state
    }

    fn node(self) -> Node {
        let mut node = Node::without_adverts(self.boot());
        if self == Self::PausedByBattery {
            node.handle(Event::Power(PowerState::NoRelay));
        }
        node
    }

    fn relays(self) -> bool {
        self == Self::On
    }

    /// Whether the relay identity takes part.
    fn takes_part(self) -> bool {
        !matches!(self, Self::Disabled | Self::NotAllowed)
    }
}

/// The public key that the relay has or would have.
fn key_of_relay() -> PublicKey {
    *keys(2).public()
}

#[test]
fn state_matrix_relaying() {
    let us = key_of_relay().0[0];
    let others = [&[us.wrapping_add(1), 9, 9, 9][..], &[0; 16]].concat();
    let trace = [&[1, 2, 3, 4, 5, 6, 7, 8, 0], &[us, 9][..]].concat();
    let frames = [
        flood_frame(PayloadType::GrpTxt, &[7], &others),
        direct_frame(PayloadType::TxtMsg, &[us, 9], &others),
        direct_frame(PayloadType::Trace, &[], &trace),
        direct_frame(PayloadType::Ack, &[us, 9], &[1, 2, 3, 4, 5, 6]),
        direct_frame(PayloadType::Multipart, &[us, 9], &[0x13, 1, 2, 3, 4, 5, 7]),
        flood_frame(PayloadType::Advert, &[7], &signed_advert(&keys(8), 5)),
    ];
    for is in STATES {
        for frame in &frames {
            let sent = hear(&mut is.node(), frame).sent;
            assert_eq!(sent.len(), usize::from(is.relays()), "{is:?}: {frame:?}");
        }
    }
}

/// An acknowledgement that is only overheard.
#[test]
fn state_matrix_acknowledgements() {
    for is in STATES {
        let ack = direct_frame(PayloadType::Ack, &[1, 2], &[1, 2, 3, 4, 5, 6]);
        let result = hear(&mut is.node(), &ack);
        assert!(result.called("ack::on_ack") && result.sent.is_empty());
    }
}

fn repeater_advert() -> Vec<u8> {
    let from = keys(8);
    let data = AdvertData {
        node_type: NodeType::REPEATER,
        position: None,
        feature_1: None,
        feature_2: None,
        name: b"Hill",
    };
    let data = data.encode().unwrap();
    let message = hash_input::advert_message(from.public(), 5, data.as_slice()).unwrap();
    let signature = from.sign(&[message.as_slice()]);
    let advert = Advert::new(*from.public(), 5, signature, data.as_slice()).unwrap();
    advert.to_payload().unwrap().as_slice().to_vec()
}

#[test]
fn state_matrix_adverts_of_others() {
    for is in STATES {
        let mut state = is.boot();
        state.settings.auto_add = crate::settings::AutoAdd::ALL;
        let mut node = Node::without_adverts(state);
        if is == Is::PausedByBattery {
            node.handle(Event::Power(PowerState::NoRelay));
        }
        hear(
            &mut node,
            &direct_frame(PayloadType::Advert, &[], &repeater_advert()),
        );
        let (neighbours, _) = node.with(|ctx| ctx.neighbours.iter().count());
        assert_eq!(neighbours, usize::from(is.takes_part()), "{is:?}");
        let (contact, _) = node.with(|ctx| ctx.contacts.find(keys(8).public()).is_some());
        assert!(contact, "{is:?}");
    }
}

#[test]
fn state_matrix_searches() {
    let request = DiscoverRequest {
        short_key: false,
        types: 0xFF,
        tag: 5,
        since: None,
    };
    let request = request.to_payload().unwrap();
    for is in STATES {
        let mut node = is.node();
        let frame = direct_frame(PayloadType::Control, &[], request.as_slice());
        let answers = hear(&mut node, &frame).sent.len();
        assert_eq!(answers, 1 + usize::from(is.relays()), "{is:?}");

        // Its own search.
        let search = SendRequest {
            token: SendToken(1),
            from: RELAY,
            to: Destination::Neighbours,
            body: Body::Discover { types: 4 },
            options: SendOptions::default(),
        };
        let actions = node.handle(Event::Send(search));
        let refused = Action::Outcome {
            token: SendToken(1),
            outcome: Outcome::Failed(FailReason::NotAllowed),
        };
        assert_eq!(actions.contains(&refused), !is.takes_part(), "{is:?}");
    }
}

/// A client of the relay whose secret is known.
fn add_client(node: &mut Node) -> crate::types::IdentityKeys {
    let theirs = keys(4);
    let mut client = ClientEntry::new(RELAY, *theirs.public());
    client.secret = theirs.exchange(&key_of_relay()).ok();
    node.with(|ctx| {
        let id = ctx.clients.pin(RELAY, theirs.public()).unwrap();
        *ctx.clients.get_mut(id.slot()).unwrap() = client;
    });
    theirs
}

#[test]
fn state_matrix_requests_to_the_relay() {
    for is in STATES {
        let mut node = is.node();
        let client = add_client(&mut node);
        let to = key_of_relay();
        for (kind, payload, function) in [
            (
                PayloadType::AnonReq,
                anonymous(&keys(9), &to, &[1; 9]),
                "server::on_anonymous",
            ),
            (
                PayloadType::Req,
                sealed(&client, &to, &[1, 0, 0, 0, 9]),
                "server::on_request",
            ),
            (
                PayloadType::TxtMsg,
                sealed(&client, &to, TEXT),
                "server::on_text",
            ),
        ] {
            let result = hear(&mut node, &flood_frame(kind, &[], &payload));
            assert_eq!(result.called(function), is.takes_part(), "{is:?} {kind:?}");
            assert!(result.sent.is_empty());
        }
    }
}

#[test]
fn state_matrix_own_adverts() {
    for is in STATES {
        let mut node = Node::new(is.boot());
        if is == Is::PausedByBattery {
            node.handle(Event::Power(PowerState::NoRelay));
        }
        let sent = run(&mut node, Duration::from_secs(13 * 3600));
        let of = |key: &PublicKey| {
            let adverts = sent.iter().filter(|frame| {
                let packet = Packet::parse(frame).unwrap();
                packet.payload_type == PayloadType::Advert && packet.payload.starts_with(&key.0)
            });
            adverts.count()
        };
        // The first after the start, and one by the timer.
        let expected = if is.takes_part() { 2 } else { 0 };
        assert_eq!(of(&key_of_relay()), expected, "{is:?}");
        assert!(of(&endpoint(&node)) > 0, "{is:?}");
    }
}

#[test]
fn state_matrix_messages_to_the_endpoint() {
    for is in STATES {
        let mut node = is.node();
        let (_, theirs) = add_contact(&mut node, 3);
        let text = sealed(&theirs, &endpoint(&node), TEXT);
        let result = hear(&mut node, &flood_frame(PayloadType::TxtMsg, &[], &text));
        assert!(result.called("app::on_text"), "{is:?}");
    }
}

/// Waiting packets of the node, by owner.
fn owners(node: &mut Node) -> Vec<TxOwner> {
    let owners = |ctx: &mut Ctx<'_, '_>| ctx.tx.rows.iter().map(|(_, row)| row.owner).collect();
    node.with(owners).0
}

/// Two packets that wait, and one on air.
fn with_queued_relays() -> Node {
    let mut node = Node::without_adverts(sensor_and_relay(RelayMode::On));
    let busy = flood_frame(PayloadType::GrpTxt, &[7], &[1; 19]);
    let actions = node.hear(&busy);
    assert!(node.transmitted(&actions).is_some());
    for n in [2, 3] {
        node.hear(&flood_frame(PayloadType::GrpTxt, &[7], &[n; 19]));
    }
    assert_eq!(owners(&mut node), [TxOwner::Relay; 3]);
    node
}

fn on_air(node: &mut Node) -> crate::types::TxToken {
    let token = |ctx: &mut Ctx<'_, '_>| {
        ctx.tx.rows.iter().find_map(|(_, row)| match row.state {
            crate::types::TxState::Transmitting { token, .. } => Some(token),
            _ => None,
        })
    };
    node.with(token).0.expect("one is on air")
}

#[test]
fn state_matrix_queued_relays() {
    for (mode, more) in [(RelayMode::Paused, 2), (RelayMode::Disabled, 0)] {
        let mut node = with_queued_relays();
        set(&mut node, mode);
        let token = on_air(&mut node);
        let after = node.handle(Event::TxDone(token));
        let mut sent = usize::from(node.transmitted(&after).is_some());
        if sent > 0 {
            let token = on_air(&mut node);
            let after = node.handle(Event::TxDone(token));
            sent += usize::from(node.transmitted(&after).is_some());
        }
        sent += run(&mut node, SECOND * 10).len();
        assert_eq!(sent, more, "{mode:?}");
        let dropped = if more == 0 { 2 } else { 0 };
        assert_eq!(node.dropped(DropReason::RelayOff), dropped);
    }
    // The battery only pauses.
    let mut node = with_queued_relays();
    node.handle(Event::Power(PowerState::NoRelay));
    assert_eq!(owners(&mut node), [TxOwner::Relay; 3]);
}

/// Its own packets end too, each send with an outcome. Those of the endpoint stay.
#[test]
fn packets_of_a_disabled_relay_end() {
    let mut node = Node::without_adverts(sensor_and_relay(RelayMode::On));
    add_contact(&mut node, 3);
    add_client(&mut node);
    // Nothing else can be sent while this one is on air.
    node.hear(&flood_frame(PayloadType::GrpTxt, &[7], &[1; 19]));
    let to = Destination::Contact(endpoint(&node));
    let request = |token, from, to| {
        Event::Send(SendRequest {
            token: SendToken(token),
            from,
            to,
            body: Body::Text(b"hello"),
            options: SendOptions::default(),
        })
    };
    node.handle(request(1, RELAY, to));
    let contact = Destination::Contact(*keys(3).public());
    node.handle(request(2, ENDPOINT, contact));
    node.with(|ctx| {
        let client = ctx.clients.find(RELAY, keys(4).public()).unwrap();
        let sending = to_send_now();
        let to = PeerId::Client(client);
        reply::datagram(ctx, to, PayloadType::Response, &[1; 8], &sending).unwrap();
    });
    let all = [
        TxOwner::Relay,
        TxOwner::Send(SendToken(1)),
        TxOwner::Send(SendToken(2)),
        TxOwner::Reply,
    ];
    let queued = owners(&mut node);
    assert!(all.iter().all(|owner| queued.contains(owner)), "{queued:?}");
    assert_eq!(queued.len(), all.len());

    let change = [SettingOf::Relay(RelayMode::Disabled)];
    let (_, actions) = node.with(|ctx| change::settings(ctx, SettingsChange(&change), Origin::Usb));
    let mut after = save(&mut node, &actions, Ok(()));
    for _ in 0..4 {
        after.extend(node.handle(Event::Tick));
    }
    let outcomes = after.iter().filter_map(|action| match action {
        Action::Outcome { token, outcome } => Some((*token, *outcome)),
        _ => None,
    });
    let ended = Outcome::Failed(FailReason::NotAllowed);
    assert_eq!(outcomes.collect::<Vec<_>>(), [(SendToken(1), ended)]);
    // The one on air cannot be taken back.
    let left = owners(&mut node);
    assert_eq!(left, [TxOwner::Relay, TxOwner::Send(SendToken(2))]);
}

#[test]
fn advert_of_a_disabled_relay_ends() {
    let mut node = Node::without_adverts(sensor_and_relay(RelayMode::On));
    node.hear(&flood_frame(PayloadType::GrpTxt, &[7], &[1; 19]));
    for slot in IdentitySlot::ALL {
        let asked = node.with(|ctx| advert::request(ctx, slot, Scope::Flood, Duration::ZERO));
        asked.0.unwrap();
        node.handle(Event::Tick);
    }
    while node.core.work(node.now, &mut node.out) {}
    let of_endpoint = TxOwner::Advert(ENDPOINT);
    let before = owners(&mut node);
    assert_eq!(
        before,
        [TxOwner::Relay, of_endpoint, TxOwner::Advert(RELAY)]
    );
    set(&mut node, RelayMode::Disabled);
    node.handle(Event::Tick);
    assert_eq!(owners(&mut node), [TxOwner::Relay, of_endpoint]);
}

const fn to_send_now() -> reply::Sending<'static> {
    reply::Sending {
        owner: TxOwner::Reply,
        way: reply::Way::ZeroHop,
        delay: Duration::ZERO,
        expects: crate::types::TxExpects::Nothing,
        sign: false,
    }
}

#[test]
fn repeat_on_during_low_battery() {
    let mut node = Node::new(sensor_and_relay(RelayMode::Paused));
    let low = node.handle(Event::Power(PowerState::NoRelay));
    assert!(!low.contains(&Action::Changed(Area::Power)), "{low:?}");
    set(&mut node, RelayMode::On);
    assert_eq!(mode_of(&node), RelayMode::Paused);
    assert_eq!(node.cfg().settings().relay, RelayMode::On);
    node.handle(Event::Power(PowerState::NoTransmit));
    assert_eq!(mode_of(&node), RelayMode::Paused);
    let full = node.handle(Event::Power(PowerState::Normal));
    assert!(full.contains(&Action::Changed(Area::Power)));
    assert_eq!(mode_of(&node), RelayMode::On);

    // A full battery does not take back what the operator wants.
    set(&mut node, RelayMode::Paused);
    node.handle(Event::Power(PowerState::NoRelay));
    node.handle(Event::Power(PowerState::Normal));
    assert_eq!(mode_of(&node), RelayMode::Paused);
}

// ---- What is refused ----

fn refused(why: RelayRefusal) -> ChangeError {
    ChangeError::Settings(SettingsError::Relay(why))
}

#[test]
fn disable_over_mesh_refused() {
    let signer = Origin::Signed {
        signer: crate::types::SignerId(0),
        identity: RELAY,
    };
    for (now, wanted) in [
        (RelayMode::On, RelayMode::Disabled),
        (RelayMode::Disabled, RelayMode::On),
    ] {
        let mut node = Node::new(sensor_and_relay(now));
        let change = [SettingOf::Relay(wanted)];
        let (result, actions) =
            node.with(|ctx| change::settings(ctx, SettingsChange(&change), signer));
        assert_eq!(result, Err(refused(RelayRefusal::NotOverMesh)));
        assert!(actions.is_empty());
        for line in ["relay enable", "relay disable"] {
            assert!(command::parse(line, signer, RELAY).is_err());
        }
    }
}

#[test]
fn disable_plain_repeater_refused() {
    let mut state = sensor_and_relay(RelayMode::On);
    state.config.profile = Profile::Repeater;
    state.settings.rules.profile = Profile::Repeater;
    state.keys[0] = None;
    let mut node = Node::new(state);
    let (result, actions) = enable(&mut node, false);
    let why = CommandError::Change(refused(RelayRefusal::OnlyRelays));
    assert_eq!((result, actions.len()), (Err(why), 0));
    assert_eq!(mode_of(&node), RelayMode::On);
}

#[test]
fn not_allowed_has_no_key() {
    let forbidden: [(fn(&mut BootState), _); 3] = [
        (
            |state| state.settings.rules.relay_allowed = false,
            RelayRefusal::NotAllowed,
        ),
        (
            |state| state.settings.rules.sleeps = true,
            RelayRefusal::Sleeps,
        ),
        (
            |state| {
                state.settings.rules.profile = Profile::Companion;
                state.config.profile = Profile::Companion;
            },
            RelayRefusal::NoIdentity,
        ),
    ];
    for (forbid, why) in forbidden {
        for saved in [RelayMode::Disabled, RelayMode::On] {
            let mut state = sensor_and_relay(saved);
            forbid(&mut state);
            let mut node = Node::new(state);
            assert_eq!(relay_key(&node), None);
            assert_eq!(mode_of(&node), RelayMode::Disabled);
            let (result, actions) = enable(&mut node, true);
            let why = CommandError::Change(refused(why));
            assert_eq!((result, actions.len()), (Err(why), 0));
            let key = TypedKey([0x40; 64]);
            let (result, _) = node.with(|ctx| import_key(ctx, COMMAND, RELAY, key));
            assert_eq!(result, Err(CommandError::NotAllowed));
            run(&mut node, SECOND * 100);
            assert_eq!(relay_key(&node), None);
            assert_eq!(node.cfg().ids().get(RELAY).map(|_| ()), None);
        }
    }
}

// ---- Keys ----

#[test]
fn enable_again_same_key() {
    let mut node = Node::new(sensor_and_relay(RelayMode::On));
    let key = relay_key(&node);
    for enabled in [false, true, false, true] {
        let (result, actions) = enable(&mut node, enabled);
        assert_eq!(result, Ok(()));
        assert_eq!(take_ended(), []);
        save(&mut node, &actions, Ok(()));
        assert_eq!(take_ended(), [(Some(COMMAND), Ok(()))]);
        let expected = match enabled {
            true => RelayMode::On,
            false => RelayMode::Disabled,
        };
        assert_eq!(mode_of(&node), expected);
        assert_eq!(relay_key(&node), key);
    }
    assert_eq!(key, Some(key_of_relay()));
}

#[test]
fn neighbours_and_clients_stay_while_disabled() {
    let mut node = Node::without_adverts(sensor_and_relay(RelayMode::On));
    add_client(&mut node);
    let advert = direct_frame(PayloadType::Advert, &[], &repeater_advert());
    hear(&mut node, &advert);
    let known = |node: &mut Node| {
        let known = |ctx: &mut Ctx<'_, '_>| {
            let neighbours: Vec<_> = ctx.neighbours.iter().cloned().collect();
            (neighbours, ctx.clients.find(RELAY, keys(4).public()))
        };
        node.with(known).0
    };
    let before = known(&mut node);
    assert_eq!((before.0.len(), before.1.is_some()), (1, true));
    for mode in [RelayMode::Disabled, RelayMode::On] {
        set(&mut node, mode);
        run(&mut node, SECOND * 100);
        assert_eq!(known(&mut node), before);
    }
}

#[test]
fn enabling_a_paused_relay_leaves_it_paused() {
    let mut node = Node::new(sensor_and_relay(RelayMode::Paused));
    let (_, actions) = enable(&mut node, true);
    save(&mut node, &actions, Ok(()));
    assert_eq!(take_ended(), [(Some(COMMAND), Ok(()))]);
    assert_eq!(mode_of(&node), RelayMode::Paused);
}

/// Works until there is a key to save. Returns the number of tries.
fn tries(node: &mut Node) -> (u32, Vec<Action>) {
    for tries in 1..=64 {
        let before = node.core.key_operations();
        let actions = work(node);
        assert_eq!(node.core.key_operations() - before, 1);
        if !actions.is_empty() {
            return (tries, actions);
        }
    }
    panic!("no key");
}

#[test]
fn new_key_one_try_per_work() {
    let mut most = 0;
    for first in 1..=500 {
        let state = without_relay_key();
        let mut node = Node::new(state);
        // Else every node would try the same keys.
        for _ in 0..first {
            node.with(crate::neighbour::random_tag);
        }
        enable(&mut node, true).0.unwrap();
        let (tries, actions) = tries(&mut node);
        most = most.max(tries);
        save(&mut node, &actions, Ok(()));
        let key = relay_key(&node).unwrap();
        assert_ne!(key.0[0], endpoint(&node).0[0]);
        take_ended();
    }
    assert!(most > 1, "no key was refused");
}

#[test]
fn new_key_unused_until_saved() {
    let mut node = Node::new(without_relay_key());
    assert_eq!(enable(&mut node, true), (Ok(()), vec![]));
    let (_, actions) = tries(&mut node);
    assert_eq!(relay_key(&node), None);
    let actions = save(&mut node, &actions, Ok(()));
    let key = relay_key(&node);
    assert!(key.is_some());
    assert_eq!(mode_of(&node), RelayMode::Disabled);
    assert_eq!(take_ended(), []);
    save(&mut node, &actions, Ok(()));
    assert_eq!(mode_of(&node), RelayMode::On);
    assert_eq!(take_ended(), [(Some(COMMAND), Ok(()))]);
    assert_eq!(relay_key(&node), key);
}

#[test]
fn new_key_save_fails_stays_disabled() {
    let failed = [(Some(COMMAND), Err(CommandError::Save(PersistError::Flash)))];
    let mut node = Node::new(without_relay_key());
    enable(&mut node, true).0.unwrap();
    let (_, actions) = tries(&mut node);
    save(&mut node, &actions, Err(PersistError::Flash));
    assert_eq!(take_ended(), failed);
    assert_eq!(
        (relay_key(&node), mode_of(&node)),
        (None, RelayMode::Disabled)
    );

    // The key is saved, but not that the relay is on. The next time needs no new one.
    enable(&mut node, true).0.unwrap();
    let (_, actions) = tries(&mut node);
    let actions = save(&mut node, &actions, Ok(()));
    save(&mut node, &actions, Err(PersistError::Flash));
    assert_eq!(take_ended(), failed);
    let key = relay_key(&node);
    assert!(key.is_some());
    assert_eq!(mode_of(&node), RelayMode::Disabled);
    let (_, actions) = enable(&mut node, true);
    save(&mut node, &actions, Ok(()));
    assert_eq!((relay_key(&node), mode_of(&node)), (key, RelayMode::On));
    take_ended();
}

#[test]
fn new_key_avoids_clash() {
    // The same random numbers give the same key, unless the endpoint has its first byte.
    let first = |endpoint: crate::types::IdentityKeys| {
        let mut state = without_relay_key();
        state.keys[0] = Some(endpoint);
        let mut node = Node::new(state);
        enable(&mut node, true).0.unwrap();
        let (_, actions) = tries(&mut node);
        save(&mut node, &actions, Ok(()));
        take_ended();
        relay_key(&node).unwrap()
    };
    let wanted = first(keys(1));
    let clashing = (0..=u8::MAX).flat_map(|a| (0..=u8::MAX).map(move |b| [a, b]));
    let clashing = clashing
        .filter_map(|[a, b]| {
            let mut private = [0x40; 64];
            (private[2], private[3]) = (a, b);
            IdentityKeys::from_private(&private).ok()
        })
        .find(|keys| keys.public().0[0] == wanted.0[0]);
    let other = first(clashing.unwrap());
    assert_ne!(other.0[0], wanted.0[0]);
}

/// The queue refuses the 65th try, as if it were full.
#[test]
fn useless_random_numbers_end_the_command() {
    let mut node = Node::new(without_relay_key());
    node.with(|ctx| {
        go_on(ctx, Some(COMMAND), Step::Make);
        let mut others = (0..8).map(|n| Job::Sign(crate::types::Slot::new(n, 0)));
        assert!(others.any(|job| jobs::request(ctx, job).is_err()));
        on_key(ctx, RELAY, Err(KeyError::Reserved));
    });
    let why = Err(CommandError::Key(KeyError::Reserved));
    assert_eq!(take_ended(), [(Some(COMMAND), why)]);
    assert_eq!(
        (relay_key(&node), mode_of(&node)),
        (None, RelayMode::Disabled)
    );
}

#[test]
fn no_key_without_good_random_numbers() {
    let mut state = without_relay_key();
    state.random = false;
    let (result, _) = enable(&mut Node::new(state), true);
    assert_eq!(result, Err(CommandError::Change(ChangeError::NoRandom)));
}

#[test]
fn import_clash_refused() {
    let mut node = Node::new(sensor_and_relay(RelayMode::On));
    let (own, other) = (endpoint(&node), key_of_relay());
    let typed = |n| {
        let mut private = [0x40; 64];
        private[2] = n;
        TypedKey(private)
    };
    let import = |node: &mut Node, slot, n| {
        let (result, actions) = node.with(|ctx| import_key(ctx, COMMAND, slot, typed(n)));
        assert_eq!((result, actions), (Ok(()), vec![]));
        work(node)
    };
    for (slot, n, clash) in [(ENDPOINT, 2, RELAY), (RELAY, 1, ENDPOINT)] {
        assert_eq!(import(&mut node, slot, n), []);
        let why = CommandError::Change(ChangeError::KeyClash(clash));
        assert_eq!(take_ended(), [(Some(COMMAND), Err(why))]);
    }
    assert_eq!((endpoint(&node), relay_key(&node)), (own, Some(other)));

    let bad = node.with(|ctx| import_key(ctx, COMMAND, RELAY, TypedKey([0xFF; 64])));
    assert_eq!(bad.0, Ok(()));
    assert_eq!(work(&mut node), []);
    let why = CommandError::Key(KeyError::NotClamped);
    assert_eq!(take_ended(), [(Some(COMMAND), Err(why))]);

    let actions = import(&mut node, RELAY, 5);
    assert_eq!(relay_key(&node), Some(other));
    save(&mut node, &actions, Ok(()));
    assert_eq!(take_ended(), [(Some(COMMAND), Ok(()))]);
    assert_eq!(relay_key(&node), Some(*keys(5).public()));
}

/// Somebody else's change is open at each moment when a step needs its own.
#[test]
fn command_waits_for_the_change_of_another() {
    let mut node = Node::new(without_relay_key());
    let other = |node: &mut Node| {
        let change: [Setting<'_>; 1] = [SettingOf::FloodMax(5)];
        let (result, actions) =
            node.with(|ctx| change::settings(ctx, SettingsChange(&change), Origin::Usb));
        result.unwrap();
        actions
    };
    enable(&mut node, true).0.unwrap();
    let theirs = other(&mut node);
    while node.core.work(node.now, &mut node.out) {
        assert_eq!(node.out.iter().count(), 0);
    }
    assert_eq!(relay_key(&node), None);
    save(&mut node, &theirs, Ok(()));
    let (_, actions) = tries(&mut node);

    // Meanwhile, no other command of this kind is taken.
    assert_eq!(enable(&mut node, false).0, Err(CommandError::Busy));
    assert_eq!(take_ended(), []);
    let actions = save(&mut node, &actions, Ok(()));
    save(&mut node, &actions, Ok(()));
    assert_eq!(take_ended(), [(Some(COMMAND), Ok(()))]);
    assert_eq!(mode_of(&node), RelayMode::On);

    let theirs = other(&mut node);
    assert_eq!(enable(&mut node, false).0, Err(CommandError::Busy));
    save(&mut node, &theirs, Ok(()));
    assert_eq!(take_ended(), []);
}

/// An application or `set repeat on` can turn on a relay that has no key yet.
#[test]
fn relay_that_is_on_gets_a_key() {
    let mut at_start = without_relay_key();
    at_start.settings.relay = RelayMode::On;
    let mut later = Node::without_adverts(without_relay_key());
    set(&mut later, RelayMode::On);
    for mut node in [Node::without_adverts(at_start), later] {
        let tries_to_save = |node: &mut Node, save, time| {
            run_with(node, time, save);
            relay_key(node).is_some()
        };
        let failed = Err(PersistError::Flash);
        assert!(!tries_to_save(&mut node, failed, SECOND));
        let operations = node.core.key_operations();
        assert!(!tries_to_save(&mut node, Ok(()), SECOND * 500));
        assert_eq!(node.core.key_operations(), operations, "not at once again");
        assert!(tries_to_save(&mut node, Ok(()), SECOND * 200));
        assert!(take_ended().iter().all(|(command, _)| command.is_none()));
    }
}

/// One of them has to go, but its key may be in use elsewhere, so none replaces it.
#[test]
fn clash_at_the_start_makes_no_new_key() {
    let mut state = sensor_and_relay(RelayMode::On);
    state.keys = [Some(keys(1)), Some(keys(1))];
    let mut node = Node::new(state);
    run(&mut node, SECOND * 2000);
    assert_eq!(relay_key(&node), None);
    assert!(node.cfg().ids().get(ENDPOINT).is_some());
}

/// Others learn at once that it is there, and can change their paths.
#[test]
fn relay_that_is_turned_on_introduces_itself() {
    let adverts = |sent: &[Vec<u8>]| {
        let adverts = sent.iter().filter(|frame| {
            let packet = Packet::parse(frame).unwrap();
            assert!(packet.payload_type != PayloadType::Advert || packet.route == Route::Direct);
            packet.payload_type == PayloadType::Advert
        });
        adverts.count()
    };
    for state in [without_relay_key(), sensor_and_relay(RelayMode::Disabled)] {
        let mut node = Node::without_adverts(state);
        enable(&mut node, true).0.unwrap();
        // The first save, if it was started in this call, is not answered by `run`.
        let pending = node.with(|ctx| ctx.cfg.is_busy()).0;
        if pending {
            let token = node.with(|ctx| match ctx.m.roles.open {
                Some(Open {
                    step: Step::SaveMode(ChangeId(number)),
                    ..
                }) => number,
                _ => panic!("nothing is saved"),
            });
            node.handle(Event::Persisted {
                token: crate::types::PersistToken {
                    owner: crate::types::PersistOwner::Change,
                    number: token.0,
                },
                result: Ok(()),
            });
        }
        assert_eq!(adverts(&run(&mut node, SECOND * 15)), 0);
        assert_eq!(mode_of(&node), RelayMode::On);
        assert_eq!(adverts(&run(&mut node, SECOND * 5)), 1);
        // Pausing is no news.
        set(&mut node, RelayMode::Paused);
        set(&mut node, RelayMode::On);
        assert_eq!(adverts(&run(&mut node, SECOND * 60)), 0);
        take_ended();
    }
}

// ---- Between our two identities ----

fn text_to_relay(token: u32) -> Event<'static> {
    Event::Send(SendRequest {
        token: SendToken(token),
        from: ENDPOINT,
        to: Destination::Contact(key_of_relay()),
        body: Body::Text(b"ver"),
        options: SendOptions::default(),
    })
}

#[test]
fn internal_packet_is_never_sent() {
    let mut node = Node::without_adverts(sensor_and_relay(RelayMode::On));
    crate::core::tests::take_calls();
    node.handle(text_to_relay(1));
    let sent = run(&mut node, SECOND * 2);
    assert_eq!(sent, [[0; 0]; 0]);
    let calls = crate::core::tests::take_calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| **call == "server::on_text")
            .count(),
        1
    );
    let status = node.core.status();
    assert_eq!(status.counters.tx_airtime, Duration::ZERO);
}

/// Both ends are us, so the check for packets that come back must not know them. Nor is an equal
/// packet a copy.
#[test]
fn internal_not_blocked_by_guard() {
    let mut node = Node::without_adverts(sensor_and_relay(RelayMode::On));
    for token in 1..=3 {
        node.handle(text_to_relay(token));
        run(&mut node, SECOND);
        node.handle(Event::Cancel(SendToken(token)));
    }
    assert_eq!(node.dropped(DropReason::Reflected), 0);
    assert_eq!(node.dropped(DropReason::DuplicateDirect), 0);
    let calls = crate::core::tests::take_calls();
    let texts = calls.iter().filter(|call| **call == "server::on_text");
    assert_eq!(texts.count(), 3);
}

/// Each answer of one half waits for the next call.
#[test]
fn internal_ping_pong_bounded() {
    let mut node = Node::without_adverts(sensor_and_relay(RelayMode::On));
    let answer = |ctx: &mut Ctx<'_, '_>, to| {
        let sending = to_send_now();
        reply::datagram(
            ctx,
            PeerId::Own(to),
            PayloadType::Req,
            &[1, 0, 0, 0, 9],
            &sending,
        )
    };
    node.with(|ctx| answer(ctx, RELAY)).0.unwrap();
    while node.core.work(node.now, &mut node.out) {}
    crate::core::tests::take_calls();
    let mut received = 0;
    for call in 0..40 {
        assert!(node.core.next_deadline().is_some_and(|due| due <= node.now));
        assert!(node.handle(Event::Tick).is_empty());
        let calls = crate::core::tests::take_calls();
        let requests = calls.iter().filter(|call| **call == "server::on_request");
        let now = requests.count();
        assert!(now <= 1);
        if now == 1 {
            received += 1;
            node.with(|ctx| answer(ctx, [RELAY, ENDPOINT][received % 2]))
                .0
                .unwrap();
        }
        assert!(call > 3 || received <= call);
    }
    assert!(received >= 10, "{received}");
}

/// Also if our other identity is a client here, or has asked with its whole key.
#[test]
fn answers_to_our_other_identity_stay_inside() {
    let mut node = Node::without_adverts(sensor_and_relay(RelayMode::On));
    let own = keys(1);
    let (client, _) = node.with(|ctx| ctx.clients.pin(RELAY, own.public()).unwrap().slot());
    let frame = direct_frame(PayloadType::Req, &[], &[0; 20]);
    let packet = Packet::parse(&frame).unwrap();
    let rx = Rx {
        from: RxOrigin::Internal,
        to: Some(RELAY),
        hash: amigo_proto::PacketHash([1; 8]),
        flood: false,
        path: packet.path,
        region: None,
        share: false,
        snr: Db(0),
        rssi: Dbm(0),
        frame: &frame,
    };
    let peer = crate::core::Peer {
        key: *own.public(),
        contact: None,
        client: Some(client),
        own: None,
    };
    let secret = own.exchange(&key_of_relay()).unwrap();
    for from in [RxOrigin::Internal, RxOrigin::Air(Link::LORA)] {
        let rx = Rx { from, ..rx };
        for kind in [PayloadType::Response, PayloadType::TxtMsg, PayloadType::Ack] {
            node.with(|ctx| {
                let contexts = [
                    reply::context(ctx, &rx, &peer).unwrap(),
                    reply::context_for_stranger(ctx, &rx, own.public(), &secret, None).unwrap(),
                ];
                for context in contexts {
                    let sent = reply::send(ctx, &context, kind, &[1; 6], Duration::ZERO, false);
                    let row = ctx.tx.rows.take(sent.unwrap()).unwrap();
                    assert_eq!(row.peer, Some(PeerId::Own(ENDPOINT)), "{kind:?}");
                }
            });
        }
    }
    assert_eq!(run(&mut node, SECOND), [[0; 0]; 0]);
}

/// A flood names nobody's key, so our other identity does not get it.
#[test]
fn own_floods_are_not_delivered_to_the_other_identity() {
    let mut node = Node::without_adverts(sensor_and_relay(RelayMode::On));
    node.with(|ctx| advert::request(ctx, ENDPOINT, Scope::Flood, Duration::ZERO))
        .0
        .unwrap();
    crate::core::tests::take_calls();
    let sent = run(&mut node, SECOND * 5);
    assert_eq!(sent.len(), 1);
    assert_eq!(kind(&sent[0]), PayloadType::Advert);
    assert!(Packet::parse(&sent[0]).unwrap().path.is_empty());
    let calls = crate::core::tests::take_calls();
    assert!(!calls.contains(&"advert::on_advert"));
}

#[test]
fn state_is_small() {
    assert!(size_of::<State>() <= 40, "{}", size_of::<State>());
}
