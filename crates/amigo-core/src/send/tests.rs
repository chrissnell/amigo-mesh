extern crate std;

use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

use amigo_proto::{AckCode, Group, PathHashSize, PathReturn, TextKind, TraceHashSize, hash_input};
use amigo_radio::{Db, Dbm};
use proptest::prelude::*;

use super::*;
use crate::config::CodeChannel;
use crate::core::tests::{Node, add_contact, boot, relaying};
use crate::crypto::seal;
use crate::event::{Action, Event, RegionEdit};
use crate::settings::{LegalLimit, RelayMode};
use crate::types::{
    ChannelKeyLen, ContactEntry, ContactId, EpochSecs, Link, PersistOwner, PersistToken, RegionId,
    ShortStr, TxToken,
};
use crate::{IdentityKeys, ack};

pub(crate) const TOKEN: SendToken = SendToken(1);
pub(crate) const CONTACT: PublicKey = PublicKey([0xC0; 32]);
pub(crate) const SECRET: SharedSecret = SharedSecret([5; 32]);
const ENDPOINT: IdentitySlot = IdentitySlot::Endpoint;

pub(crate) fn path(bytes: &[u8]) -> PathRef<'_> {
    let count = u8::try_from(bytes.len()).unwrap();
    let path = PathRef::parse(count, bytes).unwrap();
    assert_eq!(path.hash_size(), PathHashSize::One);
    path
}

/// A node with both identities and one contact, whose secret is known.
pub(crate) fn node() -> (Node, ContactId) {
    node_from(boot())
}

fn node_from(mut boot: BootState) -> (Node, ContactId) {
    for (slot, seed) in boot.keys.iter_mut().zip([0x50, 0x60]) {
        *slot = Some(IdentityKeys::from_private(&[seed; 64]).unwrap());
    }
    let mut node = Node::new(boot);
    let mut contact = ContactEntry::new(CONTACT, NodeType::CHAT, EpochSecs(0));
    contact.secret = Some(SECRET);
    let id = add(&mut node, contact);
    (node, id)
}

/// The same, with a path of two hops to the contact.
pub(crate) fn node_with_path() -> (Node, ContactId) {
    let (mut node, id) = node();
    learn(&mut node, id, Some(path(&[1, 2]).into()));
    (node, id)
}

pub(crate) fn add(node: &mut Node, contact: ContactEntry) -> ContactId {
    node.with(|ctx| ctx.contacts.insert(contact).unwrap().slot())
        .0
}

fn change(node: &mut Node, id: ContactId, change: impl FnOnce(&mut ContactEntry)) {
    node.with(|ctx| change(ctx.contacts.get_mut(id).unwrap()));
}

fn learn(node: &mut Node, id: ContactId, path: Option<PathBuf>) {
    change(node, id, |contact| contact.path = path);
}

fn known(node: &mut Node, id: ContactId) -> Option<PathBuf> {
    node.with(|ctx| ctx.contacts.get(id).unwrap().path).0
}

pub(crate) fn peer(id: ContactId) -> Peer {
    Peer {
        key: CONTACT,
        contact: Some(id),
        client: None,
        own: None,
    }
}

pub(crate) fn rx(flood: bool, path: PathRef<'_>) -> Rx<'_> {
    Rx {
        from: RxOrigin::Air(Link::LORA),
        to: Some(ENDPOINT),
        hash: PacketHash([9; 8]),
        flood,
        path,
        region: None,
        share: false,
        snr: Db(0),
        rssi: Dbm::from_whole(-80),
        frame: &[],
    }
}

pub(crate) fn request<'a>(body: Body<'a>) -> SendRequest<'a> {
    SendRequest {
        token: TOKEN,
        from: ENDPOINT,
        to: Destination::Contact(CONTACT),
        body,
        options: SendOptions::default(),
    }
}

const HELLO: Body<'static> = Body::Text(b"hello");

fn outcomes(actions: &[Action]) -> Vec<Outcome> {
    let outcome = |action: &Action| match action {
        Action::Outcome { outcome, .. } => Some(*outcome),
        _ => None,
    };
    actions.iter().filter_map(outcome).collect()
}

fn failed(why: FailReason) -> Vec<Outcome> {
    vec![Outcome::Failed(why)]
}

/// Sends, and returns the outcomes that come at once.
fn send(node: &mut Node, request: &SendRequest<'_>) -> Vec<Outcome> {
    outcomes(&node.with(|ctx| on_send(ctx, request)).1)
}

pub(crate) fn rows(node: &mut Node) -> Vec<(TxSlot, TxRow)> {
    node.with(|ctx| {
        let rows = ctx.tx.rows.iter();
        rows.map(|(slot, row)| (slot, row.clone())).collect()
    })
    .0
}

fn row(node: &mut Node) -> (TxSlot, TxRow) {
    let rows = rows(node);
    let [(slot, row)] = rows.as_slice() else {
        panic!("{rows:?}");
    };
    (*slot, row.clone())
}

/// Waits until a packet goes on air.
fn start(node: &mut Node) -> TxToken {
    for _ in 0..100 {
        let actions = node.handle(Event::Tick);
        if let Some((token, _)) = node.transmitted(&actions) {
            return token;
        }
        node.now = node.now.max(node.core.next_deadline().unwrap());
    }
    panic!("nothing is sent");
}

fn result(node: &mut Node, result: Event<'_>) -> Vec<Outcome> {
    node.now += Duration::from_millis(100);
    outcomes(&node.handle(result))
}

/// Sends the only packet.
fn transmit(node: &mut Node) -> Vec<Outcome> {
    let token = start(node);
    result(node, Event::TxDone(token))
}

fn deadline(node: &mut Node) -> Option<Instant> {
    node.with(|ctx| next_deadline(&ctx.m.send, ctx.tx)).0
}

/// Waits until this module has something to do, and lets it.
fn wait(node: &mut Node) -> Vec<Action> {
    node.now = deadline(node).unwrap().max(node.now);
    node.with(on_timer).1
}

fn direct(row: &TxRow) -> Option<Vec<u8>> {
    let packet = Packet::parse(row.bytes.as_slice()).unwrap();
    (!packet.route.is_flood()).then(|| packet.path.as_bytes().to_vec())
}

fn hash(row: &TxRow) -> PacketHash {
    let packet = Packet::parse(row.bytes.as_slice()).unwrap();
    packet_hash(&hash_input::packet(&packet))
}

/// What the contact reads in it.
pub(crate) fn plain(row: &TxRow) -> PlainBuf {
    let packet = Packet::parse(row.bytes.as_slice()).unwrap();
    let mut out = PlainBuf::new();
    let sealed = sealed(&packet).unwrap();
    assert!(matches!(open(&SECRET, &sealed, &mut out), Opened::Plain(_)));
    out
}

fn confirmed(node: &mut Node, rx: &Rx<'_>, code: AckCode) -> (Handled, Vec<Outcome>) {
    let (handled, actions) = node.with(|ctx| ack::on_ack(ctx, rx, code));
    (handled, outcomes(&actions))
}

fn answer(node: &mut Node, id: ContactId, rx: &Rx<'_>, data: &[u8]) -> (Handled, Vec<Outcome>) {
    let (handled, actions) = node.with(|ctx| {
        let handled = on_response(ctx, rx, &peer(id), data);
        keep_inbox(ctx);
        handled
    });
    (handled, outcomes(&actions))
}

/// Or the next call frees its rows.
fn keep_inbox(ctx: &mut Ctx<'_, '_>) {
    let token = PersistToken {
        owner: PersistOwner::Contacts,
        number: 0,
    };
    let slots: Vec<_> = ctx.inbox.iter().map(|(slot, _)| slot).collect();
    for slot in slots {
        ctx.inbox.get_mut(slot).unwrap().state = InboxState::Saving(token);
    }
}

// ---- Attempts ----

#[test]
fn attempt_changes_packet_hash() {
    let (mut node, _) = node();
    assert!(send(&mut node, &request(HELLO)).is_empty());
    let (mut hashes, mut codes) = (vec![], vec![]);
    for attempt in 0..3 {
        let row = row(&mut node).1;
        assert_eq!((row.attempt, row.attempts_left), (attempt, 2 - attempt));
        let data = plain(&row);
        let text = Text::parse(data.as_slice()).unwrap();
        assert_eq!((text.kind, text.text()), (TextKind::Plain, &b"hello"[..]));
        assert_eq!(data.as_slice()[4], attempt);
        hashes.push(hash(&row));
        codes.push(row.acks[usize::from(attempt)]);
        assert!(transmit(&mut node).is_empty());
        let actions = wait(&mut node);
        let last = attempt == 2;
        let expected = if last {
            failed(FailReason::NoAck)
        } else {
            vec![]
        };
        assert_eq!(outcomes(&actions), expected);
    }
    for list in [
        hashes
            .iter()
            .map(|hash| hash.0.to_vec())
            .collect::<Vec<_>>(),
        codes.iter().map(|code| code.0.to_vec()).collect(),
    ] {
        assert!(list[0] != list[1] && list[1] != list[2] && list[0] != list[2]);
    }
    assert!(rows(&mut node).is_empty());
}

#[test]
fn attempts_follow_settings_and_options() {
    let (known, unknown) = (4, 3);
    for (attempts, path_known, expected) in [
        (0, true, known),
        (0, false, unknown),
        (1, true, 1),
        (2, true, 2),
        (4, false, 4),
        (200, true, 4),
    ] {
        let (mut node, _) = if path_known { node_with_path() } else { node() };
        let mut request = request(HELLO);
        request.options.attempts = attempts;
        send(&mut node, &request);
        let mut sent = 0;
        while !rows(&mut node).is_empty() {
            transmit(&mut node);
            sent += 1;
            wait(&mut node);
        }
        assert_eq!(sent, expected, "{attempts} {path_known}");
    }
}

#[test]
fn third_failure_forgets_path_and_floods() {
    let (mut node, id) = node_with_path();
    send(&mut node, &request(HELLO));
    for _ in 0..3 {
        assert_eq!(direct(&row(&mut node).1), Some(vec![1, 2]));
        assert!(known(&mut node, id).is_some());
        transmit(&mut node);
        assert!(outcomes(&wait(&mut node)).is_empty());
    }
    assert_eq!(direct(&row(&mut node).1), None);
    assert_eq!(known(&mut node, id), None);
    transmit(&mut node);
    assert_eq!(outcomes(&wait(&mut node)), failed(FailReason::NoAck));
}

#[test]
fn path_learned_between_attempts_is_used() {
    let (mut node, id) = node();
    send(&mut node, &request(HELLO));
    assert_eq!(direct(&row(&mut node).1), None);
    transmit(&mut node);
    learn(&mut node, id, Some(path(&[7]).into()));
    wait(&mut node);
    assert_eq!(direct(&row(&mut node).1), Some(vec![7]));
    // Another one replaces it in the meantime, and this send leaves that alone.
    transmit(&mut node);
    learn(&mut node, id, Some(path(&[8, 9]).into()));
    wait(&mut node);
    assert_eq!(direct(&row(&mut node).1), Some(vec![8, 9]));
    assert!(known(&mut node, id).is_some());
}

#[test]
fn chosen_route_stays() {
    for (route, expected) in [
        (RouteChoice::Flood, None),
        (RouteChoice::Direct(path(&[4, 5, 6])), Some(vec![4, 5, 6])),
        (RouteChoice::ZeroHop, Some(vec![])),
    ] {
        let (mut node, id) = node_with_path();
        let mut request = request(HELLO);
        request.options.route = route;
        request.options.attempts = 4;
        send(&mut node, &request);
        for _ in 0..4 {
            assert_eq!(direct(&row(&mut node).1), expected);
            transmit(&mut node);
            wait(&mut node);
        }
        assert!(rows(&mut node).is_empty());
        assert!(known(&mut node, id).is_some());
    }
}

#[test]
fn timeout_starts_when_sent() {
    let lora = crate::core::tests::RADIO.lora;
    let (mut node, _) = node_with_path();
    send(&mut node, &request(HELLO));
    assert_eq!(deadline(&mut node), None);
    node.now += Duration::from_secs(60);
    transmit(&mut node);
    // Two hash bytes, two check bytes, and one block.
    let a = time_on_air(&lora, 20 + 6).as_millis();
    let wait = Duration::from_millis(500 + (6 * a + 250) * 3);
    assert_eq!(deadline(&mut node), Some(node.now + wait));
    assert_eq!(
        flood_timeout(&lora, 20),
        Duration::from_millis(500 + 16 * a)
    );
}

#[test]
fn failure_of_radio_counts_as_attempt() {
    let (mut node, _) = node();
    send(&mut node, &request(HELLO));
    for left in [2, 1] {
        let before = row(&mut node).1;
        assert_eq!(before.attempts_left, left);
        let token = start(&mut node);
        assert!(result(&mut node, Event::TxFailed(token)).is_empty());
        wait(&mut node);
    }
    let token = start(&mut node);
    let outcome = result(&mut node, Event::TxFailed(token));
    assert_eq!(outcome, failed(FailReason::RadioFailed));
}

#[test]
fn new_key_ends_retries() {
    let (mut node, id) = node();
    send(&mut node, &request(HELLO));
    transmit(&mut node);
    change(&mut node, id, |contact| {
        contact.secret = Some(SharedSecret([6; 32]))
    });
    assert_eq!(outcomes(&wait(&mut node)), failed(FailReason::NoAck));

    send(&mut node, &request(HELLO));
    transmit(&mut node);
    node.with(|ctx| ctx.contacts.remove(id));
    assert_eq!(
        outcomes(&wait(&mut node)),
        failed(FailReason::UnknownContact)
    );
}

// ---- Acknowledgements ----

#[test]
fn ack_for_older_attempt_delivers() {
    let (mut node, _) = node();
    send(&mut node, &request(HELLO));
    let first = row(&mut node).1.acks[0];
    for _ in 0..2 {
        transmit(&mut node);
        wait(&mut node);
    }
    // The third waits, and is not sent any more.
    let (handled, outcome) = confirmed(&mut node, &rx(false, path(&[])), first);
    assert_eq!((handled, outcome), (Handled::Yes, vec![Outcome::Delivered]));
    assert!(rows(&mut node).is_empty());
    let again = confirmed(&mut node, &rx(false, path(&[])), first);
    assert_eq!(again, (Handled::No, vec![]));
}

#[test]
fn ack_while_retry_on_air() {
    let (mut node, _) = node();
    send(&mut node, &request(HELLO));
    transmit(&mut node);
    wait(&mut node);
    let on_its_way = row(&mut node).1;
    let token = start(&mut node);
    let (handled, outcome) = confirmed(&mut node, &rx(false, path(&[])), on_its_way.acks[0]);
    assert_eq!((handled, outcome), (Handled::Yes, vec![Outcome::Delivered]));
    // The radio still has the packet, so its result has to find the row.
    let row = row(&mut node).1;
    assert_eq!(row.owner, TxOwner::Reply);
    assert!(matches!(row.state, TxState::Transmitting { .. }));
    assert_eq!(deadline(&mut node), None);
    assert!(result(&mut node, Event::TxDone(token)).is_empty());
}

#[test]
fn ack_all_zero_matches_nothing() {
    let (mut node, _) = node();
    send(&mut node, &request(HELLO));
    transmit(&mut node);
    assert_eq!(row(&mut node).1.acks[3], NO_CODE);
    let zero = confirmed(&mut node, &rx(false, path(&[])), NO_CODE);
    assert_eq!(zero, (Handled::No, vec![]));
    let other = confirmed(&mut node, &rx(false, path(&[])), AckCode([1, 2, 3, 4]));
    assert_eq!(other, (Handled::No, vec![]));
}

/// The pipeline sends the path in return itself then.
#[test]
fn ack_with_path_repeats_nothing() {
    let (mut node, _) = node_with_path();
    send(&mut node, &request(HELLO));
    transmit(&mut node);
    let code = row(&mut node).1.acks[0];
    let packet = Packet::new(Route::Flood, PayloadType::Path, path(&[3]), &[0; 20]).unwrap();
    let mut frame = [0; MAX_FRAME];
    let len = packet.write(&mut frame).unwrap();
    let mut rx = rx(true, path(&[3]));
    rx.frame = &frame[..len];
    let (_, outcome) = confirmed(&mut node, &rx, code);
    assert_eq!(outcome, [Outcome::Delivered]);
    assert!(rows(&mut node).is_empty());
}

#[test]
fn flood_ack_with_known_path_repeats_reciprocal() {
    let came_by = path(&[3, 4]);
    for (flood, known, expected) in [(true, true, 1), (false, true, 0), (true, false, 0)] {
        let (mut node, _) = if known { node_with_path() } else { node() };
        send(&mut node, &request(HELLO));
        transmit(&mut node);
        let code = row(&mut node).1.acks[0];
        let _ = confirmed(&mut node, &rx(flood, came_by), code);
        let rows = rows(&mut node);
        assert_eq!(rows.len(), expected);
        let Some((_, row)) = rows.first() else {
            continue;
        };
        assert_eq!(direct(row), Some(vec![1, 2]));
        let not_before = node.now + Duration::from_secs(3);
        assert!(
            matches!(row.state, TxState::Waiting { not_before: time, .. } if time == not_before)
        );
        assert_eq!(row.owner, TxOwner::Reply);
        let data = plain(row);
        let told = PathReturn::parse(data.as_slice()).unwrap();
        assert_eq!(told.path, came_by);
    }
}

// ---- Requests ----

#[test]
fn each_attempt_of_a_request_has_a_new_time() {
    let (mut node, id) = node();
    let body = Body::Request {
        kind: 1,
        bytes: &[0; 4],
    };
    send(&mut node, &request(body));
    let first = row(&mut node).1;
    assert_eq!(first.expects, TxExpects::Reply);
    transmit(&mut node);
    wait(&mut node);
    let second = row(&mut node).1;
    let tag = |row: &TxRow, n: usize| u32::from_le_bytes(row.acks[n].0);
    assert!(tag(&second, 1) > tag(&first, 0));
    assert_eq!(plain(&second).as_slice()[..4], second.acks[1].0);
    assert_eq!(
        plain(&second).as_slice()[4..],
        plain(&first).as_slice()[4..]
    );

    let wrong = [1, 0, 0, 0, 42];
    let rx = rx(false, path(&[]));
    assert_eq!(answer(&mut node, id, &rx, &wrong), (Handled::No, vec![]));
    // The answer to the first is as good.
    let data = [&first.acks[0].0[..], b"fine"].concat();
    // The next call frees the row in the inbox, so this reads it in the same.
    let (inbox, actions) = node.with(|ctx| {
        assert_eq!(on_response(ctx, &rx, &peer(id), &data), Handled::Yes);
        let rows: Vec<_> = ctx
            .inbox
            .iter()
            .map(|(slot, row)| (slot, row.clone()))
            .collect();
        rows
    });
    let [(slot, inbox)] = inbox.as_slice() else {
        panic!("{inbox:?}");
    };
    assert_eq!(outcomes(&actions), [Outcome::Replied(*slot)]);
    assert_eq!(inbox.data.as_slice(), b"fine");
    assert_eq!(inbox.tag, tag(&first, 0));
}

#[test]
fn answer_of_another_node_is_not_taken() {
    let (mut node, _) = node();
    let body = Body::Request {
        kind: 1,
        bytes: &[],
    };
    send(&mut node, &request(body));
    transmit(&mut node);
    let tag = row(&mut node).1.acks[0].0;
    let mut other = ContactEntry::new(PublicKey([0xC1; 32]), NodeType::CHAT, EpochSecs(0));
    other.secret = Some(SECRET);
    let other = add(&mut node, other);
    let data = [&tag[..], b"fine"].concat();
    let answer = answer(&mut node, other, &rx(false, path(&[])), &data);
    assert_eq!(answer, (Handled::No, vec![]));
}

#[test]
fn full_inbox_keeps_request_waiting() {
    let (mut node, id) = node();
    let rx = rx(false, path(&[]));
    let body = Body::Request {
        kind: 1,
        bytes: &[],
    };
    // The inbox of this node has two rows.
    for expected in [1, 1, 0] {
        send(&mut node, &request(body));
        transmit(&mut node);
        let data = [&row(&mut node).1.acks[0].0[..], b"fine"].concat();
        let (handled, outcome) = answer(&mut node, id, &rx, &data);
        assert_eq!((handled, outcome.len()), (Handled::Yes, expected));
    }
    while !rows(&mut node).is_empty() {
        let actions = wait(&mut node);
        if let Some((_, row)) = rows(&mut node).first() {
            assert!(row.attempt > 0);
            transmit(&mut node);
        } else {
            assert_eq!(outcomes(&actions), failed(FailReason::NoReply));
        }
    }
}

#[test]
fn login_is_answered_with_time_of_server() {
    let (mut node, id) = node();
    send(&mut node, &request(Body::Login { password: b"pw" }));
    let sent = row(&mut node).1;
    let packet = Packet::parse(sent.bytes.as_slice()).unwrap();
    assert_eq!(packet.payload_type, PayloadType::AnonReq);
    let data = plain(&sent);
    assert_eq!(data.as_slice()[4..6], *b"pw");
    transmit(&mut node);
    let mut response = [0; 13];
    response[..4].copy_from_slice(&77_u32.to_le_bytes());
    let (handled, outcome) = answer(&mut node, id, &rx(false, path(&[])), &response);
    assert_eq!(handled, Handled::Yes);
    assert!(matches!(outcome[..], [Outcome::Replied(_)]), "{outcome:?}");
}

#[test]
fn keep_alive_waits_for_ack() {
    let (mut node, _) = node();
    let body = Body::Request {
        kind: KEEP_ALIVE,
        bytes: &5_u32.to_le_bytes(),
    };
    send(&mut node, &request(body));
    let row = row(&mut node).1;
    assert_eq!(row.expects, TxExpects::Ack);
    let data = plain(&row);
    let ours = node
        .with(|ctx| *ctx.cfg.ids().get(ENDPOINT).unwrap().public())
        .0;
    assert_eq!(row.acks[0], ack_code(&data.as_slice()[..9], &ours));
}

// ---- Without an answer ----

#[test]
fn echo_by_relay_only() {
    for (path_known, as_sent, repeated) in [
        (false, (true, &[][..]), (true, &[9][..])),
        (true, (false, &[1, 2][..]), (false, &[2][..])),
    ] {
        for relayed in [true, false] {
            let (mut node, _) = if path_known { node_with_path() } else { node() };
            let mut request = request(HELLO);
            request.options.confirm = false;
            send(&mut node, &request);
            let hash = hash(&row(&mut node).1);
            assert!(transmit(&mut node).is_empty());
            assert!(rows(&mut node).is_empty());
            let mut hear = |(flood, hops): (bool, &[u8])| {
                let mut rx = rx(flood, path(hops));
                rx.hash = hash;
                outcomes(&node.with(|ctx| on_echo(ctx, &rx)).1)
            };
            assert!(hear(as_sent).is_empty());
            if relayed {
                assert_eq!(hear(repeated), [Outcome::Relayed]);
                assert!(hear(repeated).is_empty());
                assert_eq!(deadline(&mut node), None);
            } else {
                assert_eq!(outcomes(&wait(&mut node)), [Outcome::Sent]);
            }
        }
    }
}

#[test]
fn nobody_repeats_zero_hop() {
    let (mut node, _) = node();
    let mut request = request(HELLO);
    request.options.confirm = false;
    request.options.route = RouteChoice::ZeroHop;
    send(&mut node, &request);
    assert_eq!(transmit(&mut node), [Outcome::Sent]);
}

#[test]
fn full_echo_watch_ends_oldest() {
    let (mut node, _) = node();
    let mut request = request(HELLO);
    request.options.confirm = false;
    for token in 1..=9 {
        request.token = SendToken(token);
        send(&mut node, &request);
        let slot = row(&mut node).0;
        let actions = node.with(|ctx| on_tx_result(ctx, slot, TxResult::Done)).1;
        let ended = (token == 9).then_some(Action::Outcome {
            token: SendToken(1),
            outcome: Outcome::Sent,
        });
        assert_eq!(actions, ended.into_iter().collect::<Vec<_>>());
        node.now += Duration::from_millis(1);
    }
}

#[test]
fn channel_text_has_name_of_sender() {
    let mut boot = boot();
    boot.config.channels = &[CodeChannel {
        name: "a",
        secret: SECRET,
        key_len: ChannelKeyLen::Bytes32,
    }];
    boot.settings.identities[0].name = ShortStr::new("Me").unwrap();
    let (mut node, _) = node_from(boot);
    let mut request = request(HELLO);
    request.to = Destination::Channel(ChannelId(0));
    send(&mut node, &request);
    let row = row(&mut node).1;
    let packet = Packet::parse(row.bytes.as_slice()).unwrap();
    assert!(packet.route.is_flood());
    assert_eq!(packet.payload_type, PayloadType::GrpTxt);
    let group = Group::parse(packet.payload).unwrap();
    let mut out = PlainBuf::new();
    let Opened::Plain(data) = open(&SECRET, &group.sealed, &mut out) else {
        panic!();
    };
    assert_eq!(data[5..14], *b"Me: hello");
    assert!(transmit(&mut node).is_empty());
    assert_eq!(outcomes(&wait(&mut node)), [Outcome::Sent]);
}

#[test]
fn command_is_sent_once_and_not_confirmed() {
    let (mut node, _) = node_with_path();
    send(&mut node, &request(Body::Command(b"ver")));
    let row = row(&mut node).1;
    assert_eq!((row.expects, row.attempts_left), (TxExpects::Echo, 0));
    let data = plain(&row);
    let text = Text::parse(data.as_slice()).unwrap();
    assert_eq!(
        (text.kind, text.text()),
        (TextKind::CliCommand, &b"ver"[..])
    );
}

#[test]
fn retry_by_flood_has_codes_of_its_region() {
    let (mut node, _) = node_with_path();
    let edit = RegionEdit::Put {
        name: "europe",
        parent: RegionId::WILDCARD,
    };
    node.with(|ctx| crate::change::region(ctx, edit)).0.unwrap();
    let region = RegionChoice::Named(node.core.region("europe").unwrap());
    let mut request = request(HELLO);
    request.options.region = region;
    send(&mut node, &request);
    for _ in 0..3 {
        transmit(&mut node);
        wait(&mut node);
    }
    let row = row(&mut node).1;
    let packet = Packet::parse(row.bytes.as_slice()).unwrap();
    let expected = node
        .cfg()
        .regions()
        .flood_route(region, PayloadType::TxtMsg, packet.payload);
    assert!(matches!(packet.route, Route::TransportFlood(_)));
    assert_eq!(Some(packet.route), expected);
}

// ---- What is refused ----

#[test]
fn refused_at_once() {
    let long = [b'a'; 161];
    let named = RegionChoice::Named(RegionId(99));
    let (mut node, _) = node();
    let other = PublicKey([0xEE; 32]);
    let check = |node: &mut Node, change: &dyn Fn(&mut SendRequest<'_>), why| {
        let mut request = request(HELLO);
        change(&mut request);
        assert_eq!(send(node, &request), failed(why));
        assert!(rows(node).is_empty());
    };
    let node = &mut node;
    check(
        node,
        &|request| request.to = Destination::Contact(other),
        FailReason::UnknownContact,
    );
    check(
        node,
        &|request| request.to = Destination::Channel(ChannelId(0)),
        FailReason::UnknownChannel,
    );
    check(
        node,
        &|request| request.to = Destination::Neighbours,
        FailReason::NotAllowed,
    );
    check(
        node,
        &|request| request.from = IdentitySlot::Relay,
        FailReason::NotAllowed,
    );
    check(
        node,
        &|request| request.options.region = named,
        FailReason::UnknownRegion,
    );
    let mut too_long = request(Body::Text(&long));
    assert_eq!(send(node, &too_long), failed(FailReason::TooLarge));
    too_long.body = Body::Text(&long[..160]);
    assert!(send(node, &too_long).is_empty());
    assert_eq!(send(node, &too_long), failed(FailReason::Duplicate));
}

#[test]
fn refused_texts_use_up_no_time() {
    let (mut node, _) = node();
    let before = node.with(|ctx| ctx.time.last_unique()).0;
    assert_eq!(
        send(&mut node, &request(Body::Text(&[b'a'; 161]))),
        failed(FailReason::TooLarge)
    );
    assert_eq!(node.with(|ctx| ctx.time.last_unique()).0, before);
}

#[test]
fn half_of_table_stays_free() {
    let (mut node, _) = node();
    for (token, expected) in [(1, vec![]), (2, vec![]), (3, failed(FailReason::QueueFull))] {
        let mut request = request(HELLO);
        request.token = SendToken(token);
        assert_eq!(send(&mut node, &request), expected);
    }
}

#[test]
fn own_other_identity_is_reached_without_path() {
    let (mut node, _) = node_from(relaying());
    let relay = IdentitySlot::Relay;
    let key = node
        .with(|ctx| *ctx.cfg.ids().get(relay).unwrap().public())
        .0;
    let mut request = request(HELLO);
    request.to = Destination::Contact(key);
    assert!(send(&mut node, &request).is_empty());
    let row = row(&mut node).1;
    assert_eq!(row.peer, Some(PeerId::Own(relay)));
    assert_eq!(direct(&row), Some(vec![]));
}

const TRACE: Body<'static> = Body::Trace {
    route: &[1],
    hash_size: TraceHashSize::One,
};
const SEARCH: Body<'static> = Body::Discover { types: 4 };

/// Whichever module sends it.
fn give(node: &mut Node, from: IdentitySlot, body: Body<'_>) -> Vec<Outcome> {
    let request = SendRequest {
        from,
        to: match body {
            Body::Text(_) => Destination::Contact(CONTACT),
            _ => Destination::Neighbours,
        },
        ..request(body)
    };
    outcomes(&node.handle(Event::Send(request)))
}

#[test]
fn token_is_refused_while_it_is_in_use() {
    let all = [HELLO, TRACE, SEARCH, Body::Advert];
    for first in all {
        for second in all {
            let mut node = node_from(relaying()).0;
            assert!(give(&mut node, ENDPOINT, first).is_empty(), "{first:?}");
            let before = rows(&mut node).len();
            let refused = give(&mut node, ENDPOINT, second);
            assert_eq!(refused, failed(FailReason::Duplicate), "{second:?}");
            assert_eq!(rows(&mut node).len(), before);
            node.handle(Event::Cancel(TOKEN));
            assert!(give(&mut node, ENDPOINT, second).is_empty(), "{second:?}");
        }
    }
}

/// It would not get the answers. The endpoint goes on, but not to that identity.
#[test]
fn disabled_relay_identity_sends_nothing() {
    let relay = IdentitySlot::Relay;
    let refused = failed(FailReason::NotAllowed);
    for (mode, sends) in [(RelayMode::Paused, true), (RelayMode::Disabled, false)] {
        let mut state = relaying();
        state.settings.relay = mode;
        let mut node = node_from(state).0;
        let key = |slot| *node.core.public_key(slot).unwrap();
        let (ours, theirs) = (key(ENDPOINT), key(relay));
        let (mut out, mut back) = (request(HELLO), request(HELLO));
        (out.from, out.to) = (relay, Destination::Contact(ours));
        back.to = Destination::Contact(theirs);
        for request in [out, back] {
            let result = send(&mut node, &request);
            assert_eq!(result.is_empty(), sends, "{mode:?}");
            assert!(sends || result == refused);
            node.with(|ctx| on_cancel(ctx, TOKEN));
        }
        for body in [TRACE, SEARCH, Body::Advert] {
            let result = give(&mut node, relay, body);
            assert_eq!(result.is_empty(), sends, "{mode:?} {body:?}");
            assert!(sends || result == refused);
            node.handle(Event::Cancel(TOKEN));
        }
        assert!(give(&mut node, ENDPOINT, HELLO).is_empty());
    }
}

// ---- The end ----

const ON_BATTERY: PowerState = PowerState::NoTransmit;

#[test]
fn cancel_every_state() {
    let cancelled = failed(FailReason::Cancelled);
    for state in 0..5 {
        let (mut node, id) = node();
        let mut request = request(HELLO);
        if state == 0 {
            // Waits for its secret.
            change(&mut node, id, |contact| contact.secret = None);
        }
        request.options.confirm = state != 4;
        send(&mut node, &request);
        match state {
            0 | 1 => {}
            2 => {
                start(&mut node);
            }
            _ => assert!(transmit(&mut node).is_empty()),
        }
        let actions = node.with(|ctx| on_cancel(ctx, TOKEN)).1;
        assert_eq!(outcomes(&actions), cancelled, "{state}");
        assert!(node.with(|ctx| on_cancel(ctx, TOKEN)).1.is_empty());
        assert_eq!(rows(&mut node).len(), usize::from(state == 2));
        assert_eq!(deadline(&mut node), None);
    }
}

#[test]
fn own_deadline_ends_any_wait() {
    for (sent, why) in [(false, FailReason::Expired), (true, FailReason::NoAck)] {
        let (mut node, _) = node();
        let mut request = request(HELLO);
        request.options.deadline = Some(Duration::from_secs(1));
        send(&mut node, &request);
        if sent {
            transmit(&mut node);
        }
        assert_eq!(outcomes(&wait(&mut node)), failed(why));
    }
}

#[test]
fn without_radio_or_power_all_end() {
    for why in [
        FailReason::RadioFailed,
        FailReason::LowPower,
        FailReason::ShuttingDown,
    ] {
        let (mut node, _) = node();
        send(&mut node, &request(HELLO));
        transmit(&mut node);
        let actions = node.handle(match why {
            FailReason::RadioFailed => Event::RadioState(RadioState::Failed),
            FailReason::LowPower => Event::Power(ON_BATTERY),
            _ => Event::Power(PowerState::PrepareSleep {
                wake_after: Duration::from_secs(60),
            }),
        });
        assert_eq!(outcomes(&actions), failed(why));
        assert_eq!(send(&mut node, &request(HELLO)), failed(why));
        node.handle(Event::RadioState(RadioState::Starting));
        node.handle(Event::Power(PowerState::Normal));
        assert!(send(&mut node, &request(HELLO)).is_empty());
    }
}

#[test]
fn missing_secret_ends_send() {
    for (result, expected) in [
        (Ok(()), vec![]),
        (Err(NoSecret::BadKey), failed(FailReason::NoKey)),
        (Err(NoSecret::Gone), failed(FailReason::UnknownContact)),
    ] {
        let (mut node, id) = node();
        change(&mut node, id, |contact| contact.secret = None);
        send(&mut node, &request(HELLO));
        let slot = row(&mut node).0;
        let actions = node.with(|ctx| on_secret(ctx, slot, result)).1;
        assert_eq!(outcomes(&actions), expected);
    }
}

#[test]
fn trace_waits_for_its_whole_route() {
    let (mut node, _) = node();
    let trace = Trace::new(1, 0, 0, &[1, 2, 3]).unwrap();
    let payload = trace.to_payload().unwrap();
    let len = payload.as_slice().len();
    let sending = reply::Sending {
        owner: TxOwner::Send(TOKEN),
        way: reply::Way::ZeroHop,
        delay: Duration::ZERO,
        expects: TxExpects::Reply,
        sign: false,
    };
    let queued =
        node.with(|ctx| reply::plain(ctx, PayloadType::Trace, payload.as_slice(), &sending));
    queued.0.unwrap();
    assert!(transmit(&mut node).is_empty());
    let lora = crate::core::tests::RADIO.lora;
    let wait_for = direct_timeout(&lora, len, 3);
    assert_eq!(deadline(&mut node), Some(node.now + wait_for));
    assert_eq!(outcomes(&wait(&mut node)), failed(FailReason::NoReply));
}

// ---- One outcome, whatever happens ----

#[derive(Clone, Debug)]
enum Step {
    Send {
        body: u8,
        route: u8,
        attempts: u8,
        confirm: bool,
        deadline: Option<u8>,
    },
    /// What the radio says about the packet on air.
    Radio(Said),
    /// The contact answers one of our packets, one of its attempts, by a flood or not, and with a
    /// path or not.
    Answer(u8, u8, bool, bool),
    /// A relay repeats a packet that we have sent.
    Echo(u8),
    Cancel(u8),
    Wait(u16),
    Work,
    Path(Option<u8>),
    RadioWorks(bool),
    Power(bool),
    /// The contact goes, or comes back.
    Contact(bool),
    Secret(bool),
    /// A packet to relay, which takes room.
    Foreign,
    /// The inbox is full, or empty.
    Inbox(bool),
}

#[derive(Clone, Copy, Debug)]
enum Said {
    Done,
    Failed,
    Busy,
    Nothing,
}

fn step() -> impl Strategy<Value = Step> {
    let any8 = any::<u8>;
    let yes = any::<bool>;
    let deadline = prop::option::weighted(0.2, any8());
    let said = prop_oneof![
        8 => Just(Said::Done),
        2 => Just(Said::Failed),
        2 => Just(Said::Busy),
        1 => Just(Said::Nothing),
    ];
    prop_oneof![
        6 => (0..7_u8, 0..8_u8, 0..6_u8, yes(), deadline).prop_map(
            |(body, route, attempts, confirm, deadline)| {
                Step::Send { body, route, attempts, confirm, deadline }
            }
        ),
        8 => said.prop_map(Step::Radio),
        3 => (any8(), 0..4_u8, yes(), yes()).prop_map(|(n, a, f, p)| Step::Answer(n, a, f, p)),
        1 => any8().prop_map(Step::Echo),
        1 => any8().prop_map(Step::Cancel),
        6 => (0..20_000_u16).prop_map(Step::Wait),
        2 => Just(Step::Work),
        1 => prop::option::of(any8()).prop_map(Step::Path),
        1 => prop::bool::weighted(0.7).prop_map(Step::RadioWorks),
        1 => prop::bool::weighted(0.7).prop_map(Step::Power),
        1 => prop::bool::weighted(0.8).prop_map(Step::Contact),
        1 => yes().prop_map(Step::Secret),
        2 => Just(Step::Foreign),
        1 => yes().prop_map(Step::Inbox),
    ]
}

/// A node with the scheduler and the jobs, and with this test in place of the radio.
struct Run {
    node: Node,
    theirs: IdentityKeys,
    secret: SharedSecret,
    sent: u32,
    ended: BTreeMap<u32, Vec<Outcome>>,
    on_air: Option<(TxToken, Instant)>,
    frames: Vec<Vec<u8>>,
    /// Makes each packet of the others another one.
    count: u8,
}

fn frame(packet: &Packet<'_>) -> Vec<u8> {
    let mut frame = [0; MAX_FRAME];
    let len = packet.write(&mut frame).unwrap();
    frame[..len].to_vec()
}

impl Run {
    fn new() -> Self {
        let mut boot = relaying();
        // It holds back packets for minutes, and has tests of its own.
        boot.settings.legal_limit = LegalLimit::Off;
        let mut node = Node::new(boot);
        let (id, theirs) = add_contact(&mut node, 3);
        let secret = node.with(|ctx| ctx.contacts.get(id).unwrap().secret.clone());
        learn(&mut node, id, Some(path(&[1, 2]).into()));
        Self {
            node,
            theirs,
            secret: secret.0.unwrap(),
            sent: 0,
            ended: BTreeMap::new(),
            on_air: None,
            frames: vec![],
            count: 0,
        }
    }

    fn take(&mut self, actions: &[Action]) {
        if let Some((token, frame)) = self.node.transmitted(actions) {
            if let Some((_, since)) = self.on_air.replace((token, self.node.now)) {
                // It has given up waiting for the radio.
                assert!(self.node.now.since(since) > Duration::from_secs(10));
            }
            self.frames.push(frame);
        }
        for action in actions {
            if let Action::Outcome { token, outcome } = action {
                self.ended.entry(token.0).or_default().push(*outcome);
            }
        }
    }

    fn event(&mut self, event: Event<'_>) {
        let actions = self.node.handle(event);
        self.take(&actions);
    }

    fn with(&mut self, f: impl FnOnce(&mut Ctx<'_, '_>)) {
        let actions = self.node.with(f).1;
        self.take(&actions);
    }

    fn work(&mut self) -> bool {
        let worked = self.node.core.work(self.node.now, &mut self.node.out);
        let actions: Vec<_> = self.node.out.iter().collect();
        self.node.out.clear();
        self.take(&actions);
        worked
    }

    /// Lets time pass, with everything that the core wants to do in it.
    fn wait(&mut self, time: Duration) {
        let end = self.node.now + time;
        for _ in 0..1000 {
            while self.work() {}
            let Some(due) = self.node.core.next_deadline().filter(|due| *due <= end) else {
                self.node.now = end;
                return;
            };
            self.node.now = self.node.now.max(due);
            self.event(Event::Tick);
        }
        panic!("it never comes to rest");
    }

    fn radio(&mut self, said: Said) {
        let Some((token, _)) = self.on_air.take() else {
            return;
        };
        self.wait(Duration::from_millis(100));
        match said {
            Said::Done => self.event(Event::TxDone(token)),
            Said::Failed => self.event(Event::TxFailed(token)),
            Said::Busy => self.event(Event::ChannelBusy(token)),
            Said::Nothing => self.wait(Duration::from_secs(30)),
        }
    }

    fn contact(&mut self) -> Option<ContactId> {
        let key = *self.theirs.public();
        self.node.with(|ctx| ctx.contacts.find(&key)).0
    }

    fn hear(&mut self, flood: bool, kind: PayloadType, payload: &[u8]) {
        let (route, hops) = match flood {
            true => (Route::Flood, &[6, 7][..]),
            false => (Route::Direct, &[][..]),
        };
        let frame = frame(&Packet::new(route, kind, path(hops), payload).unwrap());
        let actions = self.node.hear(&frame);
        self.take(&actions);
    }

    fn answer(&mut self, n: u8, attempt: u8, flood: bool, with_path: bool) {
        let mut rows = rows(&mut self.node);
        rows.retain(|(_, row)| matches!(row.expects, TxExpects::Ack | TxExpects::Reply));
        if rows.is_empty() {
            return;
        }
        let row = &rows[usize::from(n) % rows.len()].1;
        let AckCode([a, b, c, d]) = row.acks[usize::from(attempt)];
        self.count = self.count.wrapping_add(1);
        let ack = [a, b, c, d, 0, self.count];
        let response = [&ack[..4], &[0; 8], &[self.count]].concat();
        let is_ack = row.expects == TxExpects::Ack;
        let (kind, data) = match (is_ack, with_path) {
            (true, false) => {
                self.hear(flood, PayloadType::Ack, &ack);
                return;
            }
            (false, false) => (
                PayloadType::Response,
                PlainBuf::from_slice(&response).unwrap(),
            ),
            (_, true) => {
                let extra = match is_ack {
                    true => build::PathExtra::Ack(&ack),
                    false => build::PathExtra::Response(&response),
                };
                let data = build::path_return(path(&[self.count]), extra).unwrap();
                (PayloadType::Path, data)
            }
        };
        let ours = self.node.core.public_key(ENDPOINT).unwrap().node_hash();
        let mut buffer = PlainBuf::new();
        let sealed = seal(&self.secret, data.as_slice(), &mut buffer).unwrap();
        let from = self.theirs.public().node_hash();
        let packet = Addressed {
            to: ours,
            from,
            sealed,
        };
        let payload = packet.to_payload().unwrap();
        self.hear(flood, kind, payload.as_slice());
    }

    fn echo(&mut self, n: u8) {
        if self.frames.is_empty() {
            return;
        }
        let sent = self.frames[usize::from(n) % self.frames.len()].clone();
        let packet = Packet::parse(&sent).unwrap();
        let mut longer = PathBuf::from(packet.path);
        let path = if packet.route.is_flood() {
            longer
                .push(PublicKey([0xAB; 32]).path_hash(longer.as_ref().hash_size()))
                .unwrap();
            longer.as_ref()
        } else {
            let Some(shorter) = packet.path.without_first() else {
                return;
            };
            shorter
        };
        let actions = self.node.hear(&frame(&Packet { path, ..packet }));
        self.take(&actions);
    }

    fn send(&mut self, step: (u8, u8, u8, bool, Option<u8>)) {
        let (body, route, attempts, confirm, deadline) = step;
        self.sent += 1;
        let hops = [3, 2, 1];
        let request = SendRequest {
            token: SendToken(self.sent),
            from: ENDPOINT,
            to: Destination::Contact(*self.theirs.public()),
            body: match body {
                0..=2 => HELLO,
                3 => Body::Command(b"ver"),
                4 => Body::Request {
                    kind: 1,
                    bytes: &[],
                },
                5 => Body::Login { password: b"" },
                _ => Body::Request {
                    kind: KEEP_ALIVE,
                    bytes: &[0; 4],
                },
            },
            options: SendOptions {
                route: match route {
                    0 => RouteChoice::Flood,
                    1 => RouteChoice::Direct(path(&hops)),
                    2 => RouteChoice::ZeroHop,
                    _ => RouteChoice::Auto,
                },
                attempts,
                confirm,
                deadline: deadline.map(|time| Duration::from_millis(u64::from(time) * 50)),
                ..SendOptions::default()
            },
        };
        self.event(Event::Send(request));
    }

    fn step(&mut self, step: &Step) {
        match *step {
            Step::Send {
                body,
                route,
                attempts,
                confirm,
                deadline,
            } => self.send((body, route, attempts, confirm, deadline)),
            Step::Radio(said) => self.radio(said),
            Step::Answer(n, attempt, flood, path) => self.answer(n, attempt, flood, path),
            Step::Echo(n) => self.echo(n),
            Step::Cancel(n) => {
                let token = SendToken(u32::from(n) % (self.sent + 1));
                self.event(Event::Cancel(token));
            }
            Step::Wait(time) => self.wait(Duration::from_millis(time.into())),
            Step::Work => {
                self.work();
            }
            Step::Path(hop) => {
                if let Some(id) = self.contact() {
                    learn(&mut self.node, id, hop.map(|hop| path(&[hop]).into()));
                }
            }
            Step::RadioWorks(works) => self.event(Event::RadioState(match works {
                true => RadioState::Starting,
                false => RadioState::Failed,
            })),
            Step::Power(enough) => self.event(Event::Power(match enough {
                true => PowerState::Normal,
                false => ON_BATTERY,
            })),
            Step::Contact(there) => match self.contact() {
                Some(id) if !there => self.with(|ctx| {
                    ctx.contacts.remove(id);
                }),
                None if there => {
                    add_contact(&mut self.node, 3);
                }
                _ => {}
            },
            Step::Secret(known) => {
                let secret = known.then(|| self.secret.clone());
                if let Some(id) = self.contact() {
                    change(&mut self.node, id, |contact| contact.secret = secret);
                }
            }
            Step::Foreign => {
                self.count = self.count.wrapping_add(1);
                self.hear(true, PayloadType::Ack, &[9, 9, 9, self.count]);
            }
            Step::Inbox(full) => self.with(|ctx| {
                for index in 0..2 {
                    if let Some(slot) = ctx.inbox.slot(index) {
                        ctx.inbox.take(slot);
                    }
                    if full {
                        ctx.inbox.put(index, unsaved()).unwrap();
                    }
                }
            }),
        }
    }

    /// Everything that is left is sent, and nobody answers.
    fn finish(&mut self) {
        for _ in 0..1000 {
            self.radio(Said::Done);
            if rows(&mut self.node).is_empty() && deadline(&mut self.node).is_none() {
                return;
            }
            if self.on_air.is_none() {
                while self.work() {}
                let due = self.node.core.next_deadline().expect("something is left");
                self.node.now = self.node.now.max(due);
                self.event(Event::Tick);
            }
        }
        panic!("{:?}", rows(&mut self.node));
    }
}

/// A message that the next call does not free.
fn unsaved() -> InboxRow {
    InboxRow {
        state: InboxState::Saving(PersistToken {
            owner: PersistOwner::Contacts,
            number: 0,
        }),
        identity: ENDPOINT,
        link: Some(Link::LORA),
        trust: Trust::Contact,
        from: InboxSender::Peer(PeerId::Own(IdentitySlot::Relay)),
        channel: None,
        kind: InboxKind::Response { more: false },
        sent_at: None,
        tag: 0,
        snr: Db(0),
        rssi: Dbm::from_whole(0),
        hops: 0,
        flooded: false,
        admin_session: false,
        reply: None,
        name_len: 0,
        data: ShortBytes::new(&[]).unwrap(),
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 10_000,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn one_outcome_property(steps in prop::collection::vec(step(), 1..60)) {
        let mut run = Run::new();
        for step in &steps {
            run.step(step);
            prop_assert!(run.ended.values().all(|outcomes| outcomes.len() == 1), "{:?}", run.ended);
        }
        run.finish();
        let tokens: Vec<u32> = run.ended.keys().copied().collect();
        prop_assert_eq!(tokens, (1..=run.sent).collect::<Vec<_>>());
        prop_assert!(run.ended.values().all(|outcomes| outcomes.len() == 1), "{:?}", run.ended);
    }
}
