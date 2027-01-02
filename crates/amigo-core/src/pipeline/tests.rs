extern crate std;

use std::cell::Cell;
use std::vec::Vec;

use amigo_proto::{MAX_FRAME, NodeType, PathRef, Route, SharedSecret, Signature};
use proptest::prelude::*;

use super::*;
use crate::config::{BootState, CodeChannel};
use crate::core::tests::{Node, add_contact, keys, relaying, take_calls};
use crate::crypto::{channel_hash, seal};
use crate::event::{Event, RegionEdit};
use crate::settings::{LoopDetect, RelayMode};
use crate::types::{
    ChannelKeyLen, ClientEntry, ContactEntry, EpochSecs, IdentityKeys, RegionChoice, RegionId,
};

std::thread_local! {
    static EXPECTED: Cell<Option<AckCode>> = const { Cell::new(None) };
}

/// The acknowledgement that the node waits for in this test. Else the module decides.
pub(super) fn expected(code: AckCode) -> Option<Handled> {
    (EXPECTED.get() == Some(code)).then_some(Handled::Yes)
}

// ---- Packets ----

fn frame(route: Route, kind: PayloadType, path: PathRef<'_>, payload: &[u8]) -> Vec<u8> {
    let packet = Packet::new(route, kind, path, payload).unwrap();
    let mut out = [0; MAX_FRAME];
    let len = packet.write(&mut out).unwrap();
    out[..len].to_vec()
}

fn empty() -> PathRef<'static> {
    PathRef::empty(PathHashSize::One)
}

/// A direct packet, with hashes of one byte in its path.
pub(crate) fn direct_frame(kind: PayloadType, path: &[u8], payload: &[u8]) -> Vec<u8> {
    let len = u8::try_from(path.len()).unwrap();
    let path = PathRef::parse(len, path).unwrap();
    frame(Route::Direct, kind, path, payload)
}

pub(crate) fn flood_frame(kind: PayloadType, path: &[u8], payload: &[u8]) -> Vec<u8> {
    let len = u8::try_from(path.len()).unwrap();
    let path = PathRef::parse(len, path).unwrap();
    frame(Route::Flood, kind, path, payload)
}

/// Encrypted from one node to one of ours.
pub(crate) fn sealed(from: &IdentityKeys, to: &PublicKey, data: &[u8]) -> Vec<u8> {
    let secret = from.exchange(to).unwrap();
    sealed_with(&secret, from.public(), to, data)
}

fn sealed_with(secret: &SharedSecret, from: &PublicKey, to: &PublicKey, data: &[u8]) -> Vec<u8> {
    let mut buffer = PlainBuf::new();
    let packet = Addressed {
        to: to.node_hash(),
        from: from.node_hash(),
        sealed: seal(secret, data, &mut buffer).unwrap(),
    };
    packet.to_payload().unwrap().as_slice().to_vec()
}

pub(crate) fn anonymous(from: &IdentityKeys, to: &PublicKey, data: &[u8]) -> Vec<u8> {
    let secret = from.exchange(to).unwrap();
    let mut buffer = PlainBuf::new();
    let packet = Anon {
        to: to.node_hash(),
        from: *from.public(),
        sealed: seal(&secret, data, &mut buffer).unwrap(),
    };
    packet.to_payload().unwrap().as_slice().to_vec()
}

/// A chat node with a name. One without is of no interest to our endpoint.
const ADVERT_DATA: &[u8] = b"\x81Bob";

pub(crate) fn signed_advert(from: &IdentityKeys, timestamp: u32) -> Vec<u8> {
    let message = hash_input::advert_message(from.public(), timestamp, ADVERT_DATA).unwrap();
    let signature = from.sign(&[message.as_slice()]);
    advert_with(from.public(), timestamp, signature)
}

fn advert_with(key: &PublicKey, timestamp: u32, signature: Signature) -> Vec<u8> {
    let advert = Advert::new(*key, timestamp, signature, ADVERT_DATA).unwrap();
    advert.to_payload().unwrap().as_slice().to_vec()
}

fn trace(flags: u8, route: &[u8]) -> Vec<u8> {
    [&[1, 2, 3, 4, 5, 6, 7, 8, flags], route].concat()
}

/// The number of keys that the node does not know.
const OTHERS: u8 = 22;
pub(crate) const TEXT: &[u8] = &[1, 0, 0, 0, 0, b'h', b'i'];
const ACK: [u8; 6] = [1, 2, 3, 4, 5, 6];
const ACK_CODE: AckCode = AckCode([1, 2, 3, 4]);

// ---- What comes of them ----

fn first_byte(node: &Node, slot: IdentitySlot) -> u8 {
    node.core.public_key(slot).unwrap().0[0]
}

fn relay(node: &Node) -> u8 {
    first_byte(node, IdentitySlot::Relay)
}

pub(crate) fn endpoint(node: &Node) -> PublicKey {
    *node.core.public_key(IdentitySlot::Endpoint).unwrap()
}

/// What a frame leads to: what is sent, and which functions of other modules are called.
pub(crate) struct After {
    pub sent: Vec<Vec<u8>>,
    pub calls: Vec<&'static str>,
}

impl After {
    /// The only packet that is sent.
    pub(crate) fn one(&self) -> Packet<'_> {
        assert_eq!(self.sent.len(), 1, "{:?}", self.calls);
        Packet::parse(&self.sent[0]).unwrap()
    }

    pub(crate) fn called(&self, name: &str) -> bool {
        self.calls.contains(&name)
    }

    pub(crate) fn count(&self, name: &str) -> usize {
        self.calls.iter().filter(|call| **call == name).count()
    }
}

/// Hears a frame, does all work, and sends all that is queued within 5 seconds.
pub(crate) fn hear(node: &mut Node, frame: &[u8]) -> After {
    take_calls();
    let end = node.now + Duration::from_secs(5);
    let mut sent = Vec::new();
    let mut actions = node.hear(frame);
    loop {
        if let Some((token, frame)) = node.transmitted(&actions) {
            sent.push(frame);
            actions = node.handle(Event::TxDone(token));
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
    After {
        sent,
        calls: take_calls(),
    }
}

// ---- Direct packets with hops left ----

#[test]
fn direct_trace() {
    let mut node = Node::new(relaying());
    let us = relay(&node);
    let other = us.wrapping_add(1);
    // Another node is next, then the trace has ended, then we are next.
    let frame = direct_frame(PayloadType::Trace, &[], &trace(0, &[other, us]));
    let result = hear(&mut node, &frame);
    assert!(result.sent.is_empty() && !result.called("trace::on_end"));
    assert_eq!(node.dropped(DropReason::NotForUs), 1);

    let payload = trace(0, &[other, us]);
    let ended = direct_frame(PayloadType::Trace, &[30, 31], &payload);
    for _ in 0..2 {
        // It can end at several nodes, and each copy counts.
        let result = hear(&mut node, &ended);
        assert!(result.sent.is_empty() && result.called("trace::on_end"));
    }

    let ours = direct_frame(PayloadType::Trace, &[30], &payload);
    let result = hear(&mut node, &ours);
    let packet = result.one();
    // 8 dB in quarters.
    assert_eq!(packet.path.as_bytes(), [30, 32]);
    assert_eq!(packet.payload, payload);
    assert_eq!(packet.route, Route::Direct);
    assert!(!result.called("trace::on_end"));
    assert!(hear(&mut node, &ours).sent.is_empty());
    assert_eq!(node.dropped(DropReason::DuplicateDirect), 1);
}

#[test]
fn direct_trace_with_long_hashes() {
    let mut node = Node::new(relaying());
    let key = *node.core.public_key(IdentitySlot::Relay).unwrap();
    for (flags, len) in [(1, 2), (2, 4)] {
        let payload = trace(flags, &key.0[..len]);
        let result = hear(&mut node, &direct_frame(PayloadType::Trace, &[], &payload));
        assert_eq!(result.one().path.as_bytes(), [32]);
        let mut wrong = payload;
        *wrong.last_mut().unwrap() ^= 1;
        let result = hear(&mut node, &direct_frame(PayloadType::Trace, &[], &wrong));
        assert!(result.sent.is_empty());
    }
}

#[test]
fn direct_control() {
    let mut node = Node::new(relaying());
    let near = direct_frame(PayloadType::Control, &[], &[0x80, 1, 2, 3]);
    for _ in 0..2 {
        // No copy is refused, because nothing marks it.
        let result = hear(&mut node, &near);
        assert!(result.called("neighbour::on_control") && result.sent.is_empty());
    }
    let us = relay(&node);
    let with_hop = direct_frame(PayloadType::Control, &[us], &[0x80, 1, 2, 3]);
    let result = hear(&mut node, &with_hop);
    assert!(!result.called("neighbour::on_control") && result.sent.is_empty());
    // Without the top bit, it is relayed like any other.
    let other = direct_frame(PayloadType::Control, &[us], &[0x10, 1, 2, 3]);
    assert!(hear(&mut node, &other).one().path.is_empty());
}

#[test]
fn direct_ack() {
    let mut node = Node::new(relaying());
    let us = relay(&node);
    let other = us.wrapping_add(1);
    // For another next hop it is looked at, and not marked: we can be a later hop.
    let result = hear(
        &mut node,
        &direct_frame(PayloadType::Ack, &[other, us], &ACK),
    );
    assert!(result.called("ack::on_ack") && result.sent.is_empty());

    let codes = Route::TransportDirect([TransportCode([1, 2]), TransportCode([3, 4])]);
    let path = [us, other];
    let path = PathRef::parse(2, &path).unwrap();
    let ours = frame(codes, PayloadType::Ack, path, &ACK);
    let result = hear(&mut node, &ours);
    let packet = result.one();
    assert!(result.called("ack::on_ack"));
    assert_eq!(packet.route, Route::Direct);
    assert_eq!(packet.payload_type, PayloadType::Ack);
    assert_eq!(
        (packet.path.as_bytes(), packet.payload),
        (&[other][..], &ACK[..])
    );
    // A copy is still looked at, but not relayed.
    let result = hear(&mut node, &ours);
    assert!(result.called("ack::on_ack") && result.sent.is_empty());
}

#[test]
fn direct_ack_goes_out_in_copies() {
    let mut state = relaying();
    state.settings.multi_acks = 1;
    let mut node = Node::new(state);
    let us = relay(&node);
    let start = node.now;
    // Also with only 4 bytes.
    for (round, ack) in [&ACK[..], &[9, 9, 9, 9]].into_iter().enumerate() {
        let result = hear(&mut node, &direct_frame(PayloadType::Ack, &[us], ack));
        let sent: Vec<_> = result
            .sent
            .iter()
            .map(|sent| Packet::parse(sent).unwrap())
            .collect();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].payload_type, PayloadType::Multipart);
        assert_eq!(sent[0].payload, [&[0x13], ack].concat());
        assert_eq!(
            (sent[1].payload_type, sent[1].payload),
            (PayloadType::Ack, ack)
        );
        if round == 0 {
            assert_eq!(node.now.since(start), Duration::from_millis(300));
        }
    }
}

#[test]
fn direct_multipart() {
    let mut node = Node::new(relaying());
    let us = relay(&node);
    let payload = |remaining: u8| [&[remaining << 4 | 3], &ACK[..]].concat();
    let start = node.now;
    let result = hear(
        &mut node,
        &direct_frame(PayloadType::Multipart, &[us, 7], &payload(2)),
    );
    // It waits for the two that are to come.
    assert_eq!(node.now.since(start), Duration::from_millis(900));
    let packet = result.one();
    assert_eq!(
        (packet.payload_type, packet.payload),
        (PayloadType::Ack, &ACK[..])
    );
    assert_eq!(packet.path.as_bytes(), [7]);
    // The next part is a copy, and the plain one is not. So two go out, as from MeshCore.
    let next = direct_frame(PayloadType::Multipart, &[us, 7], &payload(1));
    assert!(hear(&mut node, &next).sent.is_empty());
    let plain = direct_frame(PayloadType::Ack, &[us, 7], &ACK);
    assert_eq!(hear(&mut node, &plain).sent.len(), 1);

    // Something else in parts, an acknowledgement that is too short, and another next hop.
    for (path, payload) in [
        (us, &[0x12, 1, 2, 3, 4, 5][..]),
        (us, &[0x13, 1, 2, 3]),
        (us ^ 1, &[0x13, 8, 8, 8, 8]),
    ] {
        let result = hear(
            &mut node,
            &direct_frame(PayloadType::Multipart, &[path], payload),
        );
        assert!(result.sent.is_empty(), "{payload:?}");
    }
}

/// Every other type, known or not, with its region codes.
#[test]
fn direct_others() {
    let mut node = Node::new(relaying());
    let us = relay(&node);
    let codes = Route::TransportDirect([TransportCode([1, 2]), TransportCode([3, 4])]);
    for (kind, payload) in [
        (PayloadType::Reserved12, &[1, 2][..]),
        (PayloadType::RawCustom, &[3; 30]),
        (PayloadType::GrpTxt, &[4; 30]),
        (PayloadType::TxtMsg, &[0, 0, 5, 5, 5, 5]),
        (PayloadType::Advert, &[6; 10]),
    ] {
        let path = [us, 7, 8];
        let other = direct_frame(kind, &[7, us], payload);
        assert!(hear(&mut node, &other).sent.is_empty());
        let ours = frame(codes, kind, PathRef::parse(3, &path).unwrap(), payload);
        let result = hear(&mut node, &ours);
        let packet = result.one();
        assert_eq!((packet.route, packet.payload_type), (codes, kind));
        assert_eq!(
            (packet.path.as_bytes(), packet.payload),
            (&[7, 8][..], payload)
        );
        assert!(hear(&mut node, &ours).sent.is_empty());
    }
    let long = [1, 2, 3];
    let key = *node.core.public_key(IdentitySlot::Relay).unwrap();
    let path = [&key.0[..3], &long].concat();
    let path = PathRef::parse(0x80 | 2, &path).unwrap();
    let ours = frame(Route::Direct, PayloadType::RawCustom, path, &[9; 9]);
    assert_eq!(hear(&mut node, &ours).one().path.as_bytes(), long);
}

#[test]
fn direct_is_not_relayed_if_relaying_is_off() {
    let mut state = relaying();
    state.settings.relay = RelayMode::Paused;
    let mut node = Node::new(state);
    let us = relay(&node);
    for (kind, payload) in [
        (PayloadType::Trace, &trace(0, &[us])[..]),
        (PayloadType::Ack, &ACK),
        (PayloadType::Multipart, &[0x13, 1, 2, 3, 4]),
        (PayloadType::RawCustom, &[1]),
    ] {
        let path: &[u8] = if kind == PayloadType::Trace {
            &[]
        } else {
            &[us]
        };
        let frame = direct_frame(kind, path, payload);
        for _ in 0..2 {
            // It is not marked, so the second one is no copy.
            assert!(hear(&mut node, &frame).sent.is_empty());
        }
    }
    assert_eq!(node.dropped(DropReason::RelayOff), 8);
}

/// It is there, but keeps quiet. The endpoint goes on as before.
#[test]
fn disabled_relay_identity_takes_no_part() {
    for (mode, answers) in [(RelayMode::Paused, true), (RelayMode::Disabled, false)] {
        let mut state = with_channel();
        state.settings.relay = mode;
        let mut node = Node::without_adverts(state);
        let to = *node.core.public_key(IdentitySlot::Relay).unwrap();
        let login = anonymous(&keys(9), &to, &[1; 9]);
        let result = hear(&mut node, &flood_frame(PayloadType::AnonReq, &[], &login));
        assert_eq!(result.called("server::on_anonymous"), answers);
        assert!(result.sent.is_empty());
        let us = relay(&node);
        hear(
            &mut node,
            &direct_frame(PayloadType::RawCustom, &[us], &[1]),
        );
        assert_eq!(node.dropped(DropReason::NotForUs), u32::from(!answers));
        for (kind, payload, function) in for_us(&mut node) {
            let result = hear(&mut node, &flood_frame(kind, &[], &payload));
            assert!(result.called(function), "{kind:?}");
            assert_only_answer(kind, &result);
        }
    }
}

/// Nothing is relayed. Only for a path, our endpoint sends its own one back.
fn assert_only_answer(kind: PayloadType, result: &After) {
    if kind == PayloadType::Path {
        let packet = result.one();
        assert_eq!(
            (packet.route, packet.payload_type),
            (Route::Direct, PayloadType::Path)
        );
    } else {
        assert!(result.sent.is_empty(), "{kind:?}");
    }
}

/// A path that somebody has typed can end at us instead of at the relay before.
#[test]
fn direct_to_our_endpoint_over_our_relay() {
    let mut node = Node::new(relaying());
    let (_, theirs) = add_contact(&mut node, 3);
    let us = relay(&node);
    let text = sealed(&theirs, &endpoint(&node), TEXT);
    let result = hear(&mut node, &direct_frame(PayloadType::TxtMsg, &[us], &text));
    assert!(result.called("app::on_text") && result.sent.is_empty());

    let login = anonymous(&keys(9), &endpoint(&node), &[1; 9]);
    let result = hear(
        &mut node,
        &direct_frame(PayloadType::AnonReq, &[us], &login),
    );
    assert!(result.called("server::on_anonymous") && result.sent.is_empty());

    // With more hops, or if it is for somebody else with the same first byte, it goes on.
    let text = sealed(&theirs, &endpoint(&node), b"12345 again");
    let result = hear(
        &mut node,
        &direct_frame(PayloadType::TxtMsg, &[us, 7], &text),
    );
    assert!(!result.called("app::on_text") && result.sent.len() == 1);
    let foreign = sealed(&keys(8), &endpoint(&node), TEXT);
    let result = hear(
        &mut node,
        &direct_frame(PayloadType::TxtMsg, &[us], &foreign),
    );
    assert!(!result.called("app::on_text") && result.sent.len() == 1);
}

// ---- Direct packets at their last hop ----

/// The types that are for everybody or for us, with the function that gets each.
fn for_us(node: &mut Node) -> Vec<(PayloadType, Vec<u8>, &'static str)> {
    let (_, theirs) = add_contact(node, 3);
    let to = endpoint(node);
    let ack = [&[2], &ACK[..]].concat();
    let message = sealed_group(&[&TEXT[..5], b"bob: hi"].concat());
    std::vec![
        (PayloadType::Ack, ACK.to_vec(), "ack::on_ack"),
        (
            PayloadType::Path,
            sealed(&theirs, &to, &[&[1, 7, 3], &ack[..]].concat()),
            "path::on_path"
        ),
        (
            PayloadType::Req,
            sealed(&theirs, &to, &[1, 0, 0, 0, 9]),
            "server::on_request"
        ),
        (
            PayloadType::Response,
            sealed(&theirs, &to, &[1, 0, 0, 0, 9]),
            "send::on_response"
        ),
        (
            PayloadType::TxtMsg,
            sealed(&theirs, &to, TEXT),
            "app::on_text"
        ),
        (
            PayloadType::AnonReq,
            anonymous(&keys(9), &to, &[1; 9]),
            "server::on_anonymous"
        ),
        (PayloadType::GrpTxt, message, "app::on_group"),
        (
            PayloadType::Advert,
            signed_advert(&keys(8), 5),
            "advert::on_advert"
        ),
        (
            PayloadType::Multipart,
            [&[0x13], &ACK[..]].concat(),
            "ack::on_ack"
        ),
    ]
}

const CHANNEL: SharedSecret = SharedSecret([6; 32]);

fn with_channel() -> BootState {
    let mut state = relaying();
    state.config.channels = &[CodeChannel {
        name: "test",
        secret: CHANNEL,
        key_len: ChannelKeyLen::Bytes32,
    }];
    state
}

fn sealed_group(data: &[u8]) -> Vec<u8> {
    let mut buffer = PlainBuf::new();
    let group = Group {
        channel: channel_hash(&CHANNEL),
        sealed: seal(&CHANNEL, data, &mut buffer).unwrap(),
    };
    group.to_payload().unwrap().as_slice().to_vec()
}

#[test]
fn last_hop_is_handled_and_never_relayed() {
    let mut node = Node::new(with_channel());
    let mut packets = for_us(&mut node);
    packets.push((PayloadType::RawCustom, std::vec![1, 2], "app::on_raw"));
    for (kind, payload, function) in packets {
        let frame = direct_frame(kind, &[], &payload);
        let result = hear(&mut node, &frame);
        assert_eq!(result.count(function), 1, "{kind:?}: {:?}", result.calls);
        assert!(result.sent.is_empty(), "{kind:?}");
        let before = node.dropped(DropReason::DuplicateDirect);
        let result = hear(&mut node, &frame);
        assert_eq!(result.count(function), 0, "{kind:?}");
        assert_eq!(
            node.dropped(DropReason::DuplicateDirect),
            before + 1,
            "{kind:?}"
        );
    }
}

#[test]
fn last_hop_for_others_is_dropped() {
    let mut node = Node::new(relaying());
    let payload = sealed(&keys(3), keys(OTHERS).public(), TEXT);
    for kind in [PayloadType::TxtMsg, PayloadType::Reserved13] {
        let result = hear(&mut node, &direct_frame(kind, &[], &payload));
        assert!(result.sent.is_empty());
    }
    assert_eq!(node.dropped(DropReason::NotForUs), 2);
}

// ---- Floods ----

#[test]
fn flood_for_everybody_is_handled_and_relayed() {
    let mut node = Node::new(with_channel());
    let us = relay(&node);
    for (kind, payload, function) in for_us(&mut node) {
        let goes_on = [PayloadType::Ack, PayloadType::GrpTxt, PayloadType::Advert].contains(&kind);
        let frame = flood_frame(kind, &[7], &payload);
        let result = hear(&mut node, &frame);
        assert_eq!(result.count(function), 1, "{kind:?}: {:?}", result.calls);
        if goes_on {
            let packet = result.one();
            assert_eq!((packet.route, packet.payload_type), (Route::Flood, kind));
            assert_eq!(
                (packet.path.as_bytes(), packet.payload),
                (&[7, us][..], &payload[..])
            );
        } else {
            assert_only_answer(kind, &result);
        }
        let before = node.dropped(DropReason::DuplicateFlood);
        let result = hear(&mut node, &flood_frame(kind, &[7, 8], &payload));
        assert!(
            result.count(function) == 0 && result.sent.is_empty(),
            "{kind:?}"
        );
        assert_eq!(
            node.dropped(DropReason::DuplicateFlood),
            before + 1,
            "{kind:?}"
        );
    }
}

/// Also if the address is that of one of our identities, but no key opens it.
#[test]
fn flood_for_others_is_relayed() {
    let mut node = Node::new(relaying());
    let us = relay(&node);
    add_contact(&mut node, 3);
    let to = endpoint(&node);
    for (to, kind) in [
        (*keys(OTHERS).public(), PayloadType::TxtMsg),
        (*keys(OTHERS).public(), PayloadType::AnonReq),
        (to, PayloadType::Path),
        (to, PayloadType::Req),
        (to, PayloadType::Response),
        (to, PayloadType::TxtMsg),
    ] {
        let payload = match kind {
            PayloadType::AnonReq => anonymous(&keys(23), &to, TEXT),
            _ => sealed(&keys(23), &to, TEXT),
        };
        let result = hear(&mut node, &flood_frame(kind, &[], &payload));
        let packet = result.one();
        assert_eq!(
            (packet.path.as_bytes(), packet.payload),
            (&[us][..], &payload[..])
        );
    }
    // An anonymous one whose check is wrong, after the secret was calculated.
    let mut payload = anonymous(&keys(23), &to, TEXT);
    *payload.last_mut().unwrap() ^= 1;
    let result = hear(&mut node, &flood_frame(PayloadType::AnonReq, &[], &payload));
    assert!(!result.called("server::on_anonymous"));
    assert_eq!(result.sent.len(), 1);
    assert_eq!(node.core.status().counters.failed_checks, [5, 0]);
}

/// A group message without the key, and group data.
#[test]
fn flood_of_a_group() {
    let mut node = Node::new(with_channel());
    let data = sealed_group(&[1, 0, 2, 8, 8]);
    let result = hear(&mut node, &flood_frame(PayloadType::GrpData, &[], &data));
    assert!(result.called("app::on_group") && result.sent.len() == 1);
    let mut foreign = sealed_group(TEXT);
    *foreign.last_mut().unwrap() ^= 1;
    let result = hear(&mut node, &flood_frame(PayloadType::GrpTxt, &[], &foreign));
    assert!(!result.called("app::on_group") && result.sent.len() == 1);
}

/// These go no further, and a direct copy is still new.
#[test]
fn flood_of_other_types_is_not_even_marked() {
    let mut node = Node::new(relaying());
    let us = relay(&node);
    for (kind, payload) in [
        (PayloadType::RawCustom, &[1, 2, 3][..]),
        (PayloadType::Trace, &trace(0, &[us])),
        (PayloadType::Control, &[0x80, 1]),
        (PayloadType::Reserved12, &[1, 2, 3]),
    ] {
        // By hand, because nothing here builds a flooded trace.
        let flood = [&[(kind as u8) << 2 | 1, 0], payload].concat();
        for _ in 0..2 {
            let result = hear(&mut node, &flood);
            assert!(result.sent.is_empty(), "{kind:?}");
            for function in ["app::on_raw", "trace::on_end", "neighbour::on_control"] {
                assert!(!result.called(function), "{kind:?}");
            }
        }
    }
    assert_eq!(node.dropped(DropReason::NotForUs), 8);
    assert_eq!(node.dropped(DropReason::DuplicateFlood), 0);
}

#[test]
fn flood_too_short_is_not_marked() {
    let mut node = Node::new(relaying());
    let mut count = 0;
    for (kind, len) in [
        (PayloadType::Ack, 3),
        (PayloadType::Path, 4),
        (PayloadType::Req, 4),
        (PayloadType::Response, 4),
        (PayloadType::TxtMsg, 4),
        (PayloadType::AnonReq, 35),
        (PayloadType::GrpTxt, 3),
        (PayloadType::GrpData, 3),
        (PayloadType::Advert, 99),
        (PayloadType::Multipart, 2),
    ] {
        for _ in 0..2 {
            let result = hear(&mut node, &flood_frame(kind, &[], &[9; 99][..len]));
            assert!(result.sent.is_empty());
            count += 1;
            assert_eq!(node.dropped(DropReason::Malformed), count, "{kind:?}");
        }
        // One byte more is enough to be relayed. An advert needs a signature, and parts of a
        // message are not relayed.
        if !matches!(kind, PayloadType::Advert | PayloadType::Multipart) {
            let result = hear(&mut node, &flood_frame(kind, &[], &[9; 99][..=len]));
            assert_eq!(result.sent.len(), 1, "{kind:?}");
        }
    }
}

#[test]
fn flood_advert_of_ours_is_reflected() {
    let mut node = Node::new(relaying());
    for (n, key) in [(1, 1), (2, 2)] {
        let advert = signed_advert(&keys(key), 5);
        for _ in 0..2 {
            // Dropped before it can be a copy.
            hear(&mut node, &flood_frame(PayloadType::Advert, &[], &advert));
        }
        assert_eq!(node.dropped(DropReason::Reflected), 2 * n);
    }
    assert_eq!(node.core.key_operations(), 0);
}

/// Anybody can send an old advert again, so it does not show that its node is awake.
#[test]
fn flood_of_an_old_advert_releases_no_messages() {
    let mut node = Node::new(relaying());
    let advert = |time| flood_frame(PayloadType::Advert, &[], &signed_advert(&keys(8), time));
    hear(&mut node, &advert(5));
    let result = hear(&mut node, &advert(4));
    assert!(result.called("advert::on_advert") && !result.called("mailbox::on_heard"));
}

/// Each rule of relaying, by its counter.
#[test]
fn flood_is_relayed_by_the_rules() {
    let mut state = relaying();
    state.settings.flood_max = 20;
    state.settings.flood_max_unscoped = 10;
    state.settings.flood_max_advert = 2;
    state.settings.loop_detect = LoopDetect::Strict;
    let mut node = Node::new(state);
    let us = relay(&node);
    let other = us ^ 1;
    let mut count = 0_u8;
    let mut kept = |node: &mut Node, route, path: &[u8]| {
        count += 1;
        let path = PathRef::parse(u8::try_from(path.len()).unwrap(), path).unwrap();
        let frame = frame(route, PayloadType::GrpTxt, path, &[count; 9]);
        hear(node, &frame).sent.is_empty()
    };
    assert!(!kept(&mut node, Route::Flood, &[other; 9]));
    assert!(kept(&mut node, Route::Flood, &[other; 10]));
    assert_eq!(node.dropped(DropReason::HopLimit), 1);
    assert!(kept(&mut node, Route::Flood, &[other, us]));
    assert_eq!(node.dropped(DropReason::Loop), 1);
    let unknown = Route::TransportFlood([TransportCode([9, 9]), TransportCode([0; 2])]);
    assert!(kept(&mut node, unknown, &[]));
    assert_eq!(node.dropped(DropReason::Region), 1);
    // Code 0 counts as no region.
    let zero = Route::TransportFlood([TransportCode([0; 2]); 2]);
    assert!(!kept(&mut node, zero, &[other; 9]));
    assert!(kept(&mut node, zero, &[other; 10]));

    let advert = signed_advert(&keys(8), 5);
    let result = hear(
        &mut node,
        &flood_frame(PayloadType::Advert, &[other; 2], &advert),
    );
    assert!(result.called("advert::on_advert") && result.sent.is_empty());
}

#[test]
fn flood_in_a_region() {
    let mut node = Node::new(relaying());
    node.with(|ctx| {
        let name = "home";
        let parent = RegionId::WILDCARD;
        crate::change::region(ctx, RegionEdit::Put { name, parent }).unwrap();
    });
    let home = node.core.region("home").unwrap();
    let payload = sealed(&keys(3), keys(OTHERS).public(), TEXT);
    let scoped = |node: &Node, payload: &[u8]| {
        let regions = node.core.regions();
        let route = regions.flood_route(RegionChoice::Named(home), PayloadType::TxtMsg, payload);
        frame(route.unwrap(), PayloadType::TxtMsg, empty(), payload)
    };
    node.with(|ctx| crate::change::region(ctx, RegionEdit::AllowFloods(home, false)).unwrap());
    let denied = scoped(&node, &payload);
    assert!(hear(&mut node, &denied).sent.is_empty());
    assert_eq!(node.dropped(DropReason::Region), 1);
    node.with(|ctx| {
        let edit = RegionEdit::AllowFloods(home, true);
        crate::change::region(ctx, edit).unwrap();
    });
    let allowed = scoped(&node, &sealed(&keys(4), keys(OTHERS).public(), TEXT));
    let result = hear(&mut node, &allowed);
    // The codes stay as they are.
    assert_eq!(result.one().route, Packet::parse(&allowed).unwrap().route);
}

/// A better copy of a flood that could not go on, if the settings allow it.
#[test]
fn flood_gets_a_second_chance_if_wanted() {
    for wanted in [true, false] {
        let mut state = with_channel();
        state.settings.relay_later_copy = wanted;
        state.settings.flood_max = 3;
        let mut node = Node::new(state);
        let payload = sealed_group(&[&TEXT[..5], b"bob: hi"].concat());
        let far = flood_frame(PayloadType::GrpTxt, &[1, 2, 3], &payload);
        let near = flood_frame(PayloadType::GrpTxt, &[1], &payload);
        let result = hear(&mut node, &far);
        assert!(result.called("app::on_group") && result.sent.is_empty());
        let result = hear(&mut node, &near);
        assert!(!result.called("app::on_group"));
        assert_eq!(result.sent.len(), usize::from(wanted));
        // Once only.
        assert!(hear(&mut node, &near).sent.is_empty());
    }
}

// ---- Traps of MeshCore ----

/// MeshCore marks an opened packet in its header, and then counts it as another kind.
#[test]
fn t1_opened_ack_keeps_header() {
    let mut node = Node::new(relaying());
    EXPECTED.set(Some(ACK_CODE));
    let flood = flood_frame(PayloadType::Ack, &[7], &ACK);
    assert!(hear(&mut node, &flood).sent.is_empty());
    assert!(hear(&mut node, &flood).sent.is_empty());
    EXPECTED.set(None);
    let counters = node.core.status().counters;
    assert_eq!((counters.received_flood, counters.received_direct), (2, 0));
    assert_eq!(node.dropped(DropReason::DuplicateFlood), 1);
}

#[test]
fn t2_ack_for_us_is_not_sent_on() {
    let mut node = Node::new(relaying());
    let us = relay(&node);
    let ack = direct_frame(PayloadType::Ack, &[us, 7], &ACK);
    EXPECTED.set(Some(ACK_CODE));
    let result = hear(&mut node, &ack);
    EXPECTED.set(None);
    assert!(result.called("ack::on_ack") && result.sent.is_empty());
}

/// The count would run over into the size of the hashes, and the path would be lost.
#[test]
fn t3_flood_with_63_hops_ends() {
    let mut state = relaying();
    state.settings.flood_max_unscoped = 64;
    state.settings.loop_detect = LoopDetect::Off;
    let mut node = Node::new(state);
    let path = [7; 64];
    let result = hear(
        &mut node,
        &flood_frame(PayloadType::GrpTxt, &path[..62], &[1; 9]),
    );
    assert_eq!(result.one().path.count(), 63);
    let result = hear(
        &mut node,
        &flood_frame(PayloadType::GrpTxt, &path[..63], &[2; 9]),
    );
    assert!(result.sent.is_empty());
    let two = PathRef::parse(0x40 | 32, &path).unwrap();
    let full = frame(Route::Flood, PayloadType::GrpTxt, two, &[3; 9]);
    assert!(hear(&mut node, &full).sent.is_empty());
    assert_eq!(node.dropped(DropReason::PathFull), 2);
}

#[test]
fn t4_trace_with_63_hops_ends() {
    let mut node = Node::new(relaying());
    let us = relay(&node);
    let payload = trace(0, &[us; 70]);
    let path = [4; 63];
    let result = hear(
        &mut node,
        &direct_frame(PayloadType::Trace, &path[..62], &payload),
    );
    assert_eq!(result.one().path.count(), 63);
    let result = hear(
        &mut node,
        &direct_frame(PayloadType::Trace, &path, &payload),
    );
    assert!(result.sent.is_empty() && !result.called("trace::on_end"));
    assert_eq!(node.dropped(DropReason::PathFull), 1);
}

/// Too short to hold its fixed fields, or a last hash that is cut short.
#[test]
fn t5_trace_too_short_is_dropped() {
    let mut node = Node::new(relaying());
    let key = *node.core.public_key(IdentitySlot::Relay).unwrap();
    let whole = trace(0, &[]);
    for payload in [
        &whole[..0],
        &whole[..1],
        &whole[..8],
        &trace(1, &key.0[..1]),
        &trace(2, &key.0[..3]),
    ] {
        let result = hear(&mut node, &direct_frame(PayloadType::Trace, &[], payload));
        assert!(
            result.sent.is_empty() && !result.called("trace::on_end"),
            "{payload:?}"
        );
    }
}

/// It is not delivered, answered or relayed. MeshCore relays one whose length byte is invalid.
#[test]
fn t6_inner_path_longer_than_its_data() {
    let mut node = Node::new(relaying());
    let (_, theirs) = add_contact(&mut node, 3);
    let ours = endpoint(&node);
    // 40 hops of 1 byte, 10 of 3 bytes, and an invalid length. 15 bytes follow each.
    for (len, mark) in [(40, 1), (0x80 | 10, 2), (0xC1, 3)] {
        let payload = sealed(&theirs, &ours, &[&[len], &[mark; 15][..]].concat());
        let flood = flood_frame(PayloadType::Path, &[], &payload);
        let before = node.dropped(DropReason::Malformed);
        let result = hear(&mut node, &flood);
        assert!(result.sent.is_empty());
        assert_eq!(node.dropped(DropReason::Malformed), before + 1);
        for hook in ["path::on_path", "ack::on_ack", "send::on_response"] {
            assert!(!result.called(hook), "{hook}");
        }
        assert_eq!(node.core.status().queue, 0);
        // A copy does not get any further.
        hear(&mut node, &flood);
        assert_eq!(node.dropped(DropReason::DuplicateFlood), u32::from(mark));
    }
    // The same with a path that fits is taken.
    let payload = sealed(&theirs, &ours, &[&[2], &[9; 15][..]].concat());
    let result = hear(&mut node, &flood_frame(PayloadType::Path, &[], &payload));
    assert!(result.called("path::on_path"));
}

/// Anyone could change the bytes that no signature covers, and have the advert relayed again.
#[test]
fn t7_advert_excess_dropped() {
    let mut node = Node::new(relaying());
    let advert = signed_advert(&keys(8), 5);
    let padded = [&advert[..], &[0; 31], &[1]].concat();
    let result = hear(&mut node, &flood_frame(PayloadType::Advert, &[], &padded));
    assert!(result.sent.is_empty());
    assert_eq!(node.core.key_operations(), 0);
    let before = node.dropped(DropReason::Malformed);
    hear(&mut node, &flood_frame(PayloadType::Advert, &[], &padded));
    assert_eq!(node.dropped(DropReason::Malformed), before + 1);
}

/// Invented contacts with the same first byte cannot hide a real one.
#[test]
fn t8_every_sender_with_the_same_hash_is_tried() {
    let mut node = Node::new(relaying());
    let theirs = keys(3);
    for n in 0..3 {
        let mut key = [n + 1; 32];
        key[0] = theirs.public().0[0];
        let mut contact = ContactEntry::new(PublicKey(key), NodeType::CHAT, EpochSecs(0));
        contact.secret = Some(SharedSecret([n; 32]));
        node.with(|ctx| ctx.contacts.insert(contact).unwrap());
    }
    add_contact(&mut node, 3);
    let text = sealed(&theirs, &endpoint(&node), TEXT);
    let result = hear(&mut node, &flood_frame(PayloadType::TxtMsg, &[], &text));
    assert!(result.called("app::on_text") && result.sent.is_empty());
}

/// An echo that comes before the packet is even on air is a copy.
#[test]
fn t9_own_packet_is_marked_when_queued() {
    let mut node = Node::new(relaying());
    let (slot, _) = node.with(|ctx| {
        let sending = Sending {
            owner: TxOwner::Reply,
            way: Way::Flood {
                region: RegionChoice::None,
                hash_size: PathHashSize::One,
            },
            delay: Duration::from_secs(1),
            expects: TxExpects::Nothing,
            sign: false,
        };
        reply::plain(ctx, PayloadType::Ack, &ACK, &sending).unwrap()
    });
    let frame = node.core.frame(slot).to_vec();
    take_calls();
    let actions = node.hear(&frame);
    assert_eq!(actions, []);
    assert!(take_calls().contains(&"send::on_echo"));
    assert_eq!(node.dropped(DropReason::DuplicateFlood), 1);
    assert_eq!(node.core.status().queue, 1);
}

/// The length after decryption is a multiple of 16, whatever was sent.
#[test]
fn t10_padding_not_length() {
    let secret = SharedSecret([4; 32]);
    let mut buffer = PlainBuf::new();
    let sealed = seal(&secret, TEXT, &mut buffer).unwrap();
    let mut plain = PlainBuf::new();
    let Opened::Plain(data) = open(&secret, &sealed, &mut plain) else {
        panic!("it does not open");
    };
    assert_eq!(data.len(), 16);
    let text = Text::parse(data).unwrap();
    assert_eq!((text.text(), text.acknowledged()), (&b"hi"[..], TEXT));
    let padded = [&[1, 7, 3], &ACK[..4], &[0; 9]].concat();
    assert_eq!(PathReturn::parse(&padded).unwrap().ack(), Some(ACK_CODE));
}

// ---- Packets of ours that come back ----

/// Both directions have the same key, so it would open with its two addresses exchanged.
fn reflected(kind: PayloadType) {
    let mut node = Node::new(relaying());
    let (contact, _) = add_contact(&mut node, 3);
    let sending = Sending {
        owner: TxOwner::Reply,
        way: Way::Direct(empty()),
        delay: Duration::ZERO,
        expects: TxExpects::Nothing,
        sign: false,
    };
    let peer = PeerId::Contact(contact);
    let (slot, _) = node.with(|ctx| reply::datagram(ctx, peer, kind, TEXT, &sending).unwrap());
    let sent = node.core.frame(slot).to_vec();
    let mut payload = Packet::parse(&sent).unwrap().payload.to_vec();
    payload.swap(0, 1);
    for frame in [
        flood_frame(kind, &[], &payload),
        direct_frame(kind, &[relay(&node)], &payload),
    ] {
        take_calls();
        node.hear(&frame);
        let calls = take_calls();
        for function in [
            "app::on_text",
            "server::on_text",
            "server::on_request",
            "app::on_request",
        ] {
            assert!(!calls.contains(&function), "{function}");
        }
    }
    assert_eq!(node.dropped(DropReason::Reflected), 1);
    assert_eq!(node.dropped(DropReason::DuplicateDirect), 1);
    // Only our own packet is there.
    assert_eq!(node.core.status().queue, 1);
}

#[test]
fn reflected_text_refused() {
    reflected(PayloadType::TxtMsg);
}

#[test]
fn reflected_request_refused() {
    reflected(PayloadType::Req);
}

// ---- Notes for the log ----

/// A repeater whose log has this level.
fn logging(level: UsbLog) -> Node {
    let mut state = relaying();
    state.settings.usb_log = level;
    Node::without_adverts(state)
}

/// Hears a frame, does what follows, and returns the notes but those about the packets themselves.
fn notes(node: &mut Node, frame: &[u8]) -> Vec<Note> {
    let mut notes = Vec::new();
    let mut actions = node.hear(frame);
    for _ in 0..20 {
        notes.extend(actions.iter().filter_map(|action| match action {
            Action::Note(Note::Packet { .. }) => None,
            Action::Note(note) => Some(*note),
            _ => None,
        }));
        actions = if let Some((token, _)) = node.transmitted(&actions) {
            node.pass(Duration::from_millis(100));
            node.handle(Event::TxDone(token))
        } else if node.core.work(node.now, &mut node.out) {
            let actions = node.out.iter().collect();
            node.out.clear();
            actions
        } else {
            node.pass(Duration::from_millis(250));
            node.handle(Event::Tick)
        };
    }
    notes
}

fn repeats(node: &mut Node, frame: &[u8]) -> Vec<Repeated> {
    let of = |note| match note {
        Note::Repeat { of, .. } => Some(of),
        _ => None,
    };
    notes(node, frame).into_iter().filter_map(of).collect()
}

fn came_back(node: &Node) -> (u32, u32) {
    let counters = node.core.status().counters;
    (counters.relayed_flood, counters.came_back)
}

const GROUP: [u8; 19] = [9; 19];

#[test]
fn a_relayed_flood_comes_back_only_with_all_of_our_path() {
    let node = &mut logging(UsbLog::Details);
    let us = relay(node);
    let copy = |path: &[u8]| flood_frame(PayloadType::GrpTxt, path, &GROUP);
    assert!(repeats(node, &copy(&[11, 12])).is_empty());
    assert_eq!(came_back(node), (1, 0));
    for (path, through) in [
        // Another way.
        (&[11, 12][..], Through::Others),
        (&[11, 12, 13], Through::Others),
        // Our prefix, but not where we have put it.
        (&[us, 11, 12, 13], Through::Others),
        (&[11, us, 12, 13], Through::Others),
        (&[11, 12, 13, us, 14], Through::Others),
        (&[12, 11, us, 13], Through::Others),
        // What we sent, which nobody has passed on.
        (&[11, 12, us], Through::Others),
    ] {
        assert_eq!(
            repeats(node, &copy(path)),
            [Repeated::Flood(through)],
            "{path:?}"
        );
        assert_eq!(came_back(node), (1, 0), "{path:?}");
    }
    // Each packet counts once, however many pass it on.
    for path in [
        &[11, 12, us, 13][..],
        &[11, 12, us, 14],
        &[11, 12, us, 14, 15],
    ] {
        assert_eq!(repeats(node, &copy(path)), [Repeated::Flood(Through::Us)]);
        assert_eq!(came_back(node), (1, 1));
    }
}

#[test]
fn a_copy_with_longer_prefixes_is_another_path() {
    let node = &mut logging(UsbLog::Details);
    let key = *node.core.public_key(IdentitySlot::Relay).unwrap();
    let copy = |path: &[u8]| {
        let path = PathRef::parse(0x40 | u8::try_from(path.len() / 2).unwrap(), path).unwrap();
        frame(Route::Flood, PayloadType::GrpTxt, path, &GROUP)
    };
    assert!(repeats(node, &copy(&[11, 12])).is_empty());
    let [first, second, ..] = key.0;
    for (path, through) in [
        ([11, 12, first, second, 13, 14], Through::Us),
        // The same first byte, but another node.
        ([11, 12, first, second ^ 1, 13, 14], Through::Others),
    ] {
        assert_eq!(repeats(node, &copy(&path)), [Repeated::Flood(through)]);
    }
}

/// Before we have sent it, no copy can have come from us.
#[test]
fn a_copy_from_before_our_own_transmission_does_not_count() {
    let node = &mut logging(UsbLog::Details);
    let us = relay(node);
    let copy = |path: &[u8]| flood_frame(PayloadType::GrpTxt, path, &GROUP);
    let (token, _) = {
        let actions = node.hear(&copy(&[11]));
        node.transmitted(&actions).unwrap()
    };
    for (path, through) in [
        (&[12][..], Through::Others),
        (&[11, us, 12], Through::Unknown),
    ] {
        let actions = node.hear(&copy(path));
        let of = Repeated::Flood(through);
        let is_it = |action: &Action| matches!(action, Action::Note(Note::Repeat { of: found, .. }) if *found == of);
        assert!(actions.iter().any(is_it), "{path:?} {actions:?}");
    }
    node.handle(Event::TxDone(token));
    assert_eq!(came_back(node), (1, 0));
}

#[test]
fn repeats_of_own_and_of_direct_packets() {
    let node = &mut logging(UsbLog::Details);
    let (contact, _) = add_contact(node, 3);
    let sending = Sending {
        owner: TxOwner::Reply,
        way: Way::Flood {
            region: RegionChoice::None,
            hash_size: PathHashSize::One,
        },
        delay: Duration::ZERO,
        expects: TxExpects::Nothing,
        sign: false,
    };
    let peer = PeerId::Contact(contact);
    let (slot, _) =
        node.with(|ctx| reply::datagram(ctx, peer, PayloadType::TxtMsg, TEXT, &sending).unwrap());
    let sent = node.core.frame(slot).to_vec();
    let payload = Packet::parse(&sent).unwrap().payload.to_vec();
    let copy = flood_frame(PayloadType::TxtMsg, &[11], &payload);
    assert_eq!(repeats(node, &copy), [Repeated::Own]);

    let us = relay(node);
    let direct = direct_frame(PayloadType::RawCustom, &[us, 11], &GROUP);
    assert!(repeats(node, &direct).is_empty());
    let passed_on = direct_frame(PayloadType::RawCustom, &[us], &GROUP);
    assert_eq!(repeats(node, &passed_on), [Repeated::Direct]);
    assert_eq!(came_back(node), (0, 0));
}

#[test]
fn the_wait_before_relaying_is_noted() {
    let mut state = relaying();
    state.settings.usb_log = UsbLog::Details;
    let node = &mut Node::without_adverts(state);
    let other = flood_frame(PayloadType::GrpTxt, &[], &[1; 19]);
    let actions = node.hear(&other);
    let (token, _) = node.transmitted(&actions).unwrap();
    // The second one waits for the first.
    node.hear(&flood_frame(PayloadType::GrpTxt, &[], &GROUP));
    node.pass(Duration::from_millis(700));
    let mut waits = Vec::new();
    let mut actions = node.handle(Event::TxDone(token));
    for _ in 0..40 {
        waits.extend(actions.iter().filter_map(|action| match action {
            Action::Note(Note::Waited { waited, .. }) => Some(waited.as_millis()),
            _ => None,
        }));
        let sent = node.transmitted(&actions);
        node.pass(Duration::from_millis(100));
        actions = node.handle(sent.map_or(Event::Tick, |(token, _)| Event::TxDone(token)));
    }
    assert_eq!(waits.len(), 2);
    assert_eq!(waits[0], 0);
    assert!((700..5000).contains(&waits[1]), "{waits:?}");
}

#[test]
fn the_signature_of_an_advert_is_noted() {
    let node = &mut logging(UsbLog::Details);
    let them = keys(5);
    let good = signed_advert(&them, 1_900_000_000);
    let mut bad = signed_advert(&them, 1_900_000_001);
    bad[40] ^= 1;
    for (payload, expected) in [(bad, false), (good, true)] {
        let frame = flood_frame(PayloadType::Advert, &[], &payload);
        let notes = notes(node, &frame);
        let of = |note: &Note| match note {
            Note::Signature { good, .. } => Some(*good),
            _ => None,
        };
        let found: Vec<_> = notes.iter().filter_map(of).collect();
        assert_eq!(found, [expected]);
    }
}

/// Lower levels get the same notes as before, and the lowest does not even count.
#[test]
fn details_only_at_their_level() {
    for (level, counted) in [
        (UsbLog::Warnings, 0),
        (UsbLog::Info, 1),
        (UsbLog::Packets, 1),
    ] {
        let node = &mut logging(level);
        let us = relay(node);
        let advert = signed_advert(&keys(5), 1_900_000_000);
        for frame in [
            flood_frame(PayloadType::GrpTxt, &[11], &GROUP),
            flood_frame(PayloadType::GrpTxt, &[11, us, 12], &GROUP),
            flood_frame(PayloadType::Advert, &[], &advert),
        ] {
            assert_eq!(notes(node, &frame), [], "{level:?}");
        }
        assert_eq!(came_back(node), (2, counted), "{level:?}");
    }
}

// ---- Packets that wait ----

#[test]
fn job_copy_while_pending_is_duplicate() {
    let mut node = Node::new(relaying());
    let advert = signed_advert(&keys(8), 5);
    take_calls();
    node.hear(&flood_frame(PayloadType::Advert, &[1], &advert));
    node.hear(&flood_frame(PayloadType::Advert, &[2], &advert));
    assert_eq!(node.dropped(DropReason::DuplicateFlood), 1);
    let result = hear(&mut node, &flood_frame(PayloadType::Advert, &[3], &advert));
    assert_eq!(result.count("advert::on_advert"), 1);
    // The first copy is the one that goes on.
    assert_eq!(result.one().path.as_bytes()[0], 1);
    assert_eq!(node.core.key_operations(), 1);
}

#[test]
fn job_dropped_is_not_seen() {
    let mut node = Node::new(relaying());
    let [first, second] = [8, 9].map(|n| {
        let advert = signed_advert(&keys(n), 5);
        flood_frame(PayloadType::Advert, &[], &advert)
    });
    node.hear(&first);
    // Three of the four rows are kept for more important packets.
    node.hear(&second);
    assert_eq!(node.dropped(DropReason::HeldFull), 1);
    hear(&mut node, &first);
    let result = hear(&mut node, &second);
    assert!(result.called("advert::on_advert"));
    assert_eq!(result.sent.len(), 1);
}

#[test]
fn forged_advert_verified_once() {
    let mut node = Node::new(relaying());
    let forged = advert_with(keys(8).public(), 5, Signature([3; 64]));
    let frame = flood_frame(PayloadType::Advert, &[], &forged);
    for _ in 0..3 {
        let result = hear(&mut node, &frame);
        assert!(!result.called("advert::on_advert") && result.sent.is_empty());
    }
    assert_eq!(node.core.key_operations(), 1);
    assert_eq!(node.dropped(DropReason::BadSignature), 1);
    assert_eq!(node.dropped(DropReason::DuplicateFlood), 2);
}

/// Somebody floods the node with logins under invented names. A client whose secret is known does
/// not wait behind them.
#[test]
fn known_client_login_skips_lane() {
    let mut node = Node::new(relaying());
    let theirs = keys(3);
    let to = endpoint(&node);
    let mut client = ClientEntry::new(IdentitySlot::Endpoint, *theirs.public());
    client.secret = Some(theirs.exchange(&to).unwrap());
    node.with(|ctx| {
        let id = ctx
            .clients
            .pin(IdentitySlot::Endpoint, theirs.public())
            .unwrap();
        *ctx.clients.get_mut(id.slot()).unwrap() = client;
    });
    for n in 30..40 {
        let login = anonymous(&keys(n), &to, &[1; 9]);
        node.hear(&flood_frame(PayloadType::AnonReq, &[], &login));
    }
    assert!(node.dropped(DropReason::OverLimit) > 0);
    take_calls();
    let login = anonymous(&theirs, &to, &[1; 9]);
    node.hear(&flood_frame(PayloadType::AnonReq, &[], &login));
    assert!(take_calls().contains(&"server::on_anonymous"));
    assert_eq!(node.core.key_operations(), 0);
}

#[test]
fn reserved_slots_survive_advert_flood() {
    let mut node = Node::new(relaying());
    let (contact, theirs) = add_contact(&mut node, 3);
    node.with(|ctx| ctx.contacts.get_mut(contact).unwrap().secret = None);
    for n in 30..50 {
        let forged = advert_with(keys(n).public(), 5, Signature([3; 64]));
        node.hear(&flood_frame(PayloadType::Advert, &[], &forged));
    }
    let to = endpoint(&node);
    let login = anonymous(&keys(9), &to, &[1; 9]);
    node.hear(&flood_frame(PayloadType::AnonReq, &[], &login));
    let text = sealed(&theirs, &to, TEXT);
    let result = hear(&mut node, &flood_frame(PayloadType::TxtMsg, &[], &text));
    let place = |name| result.calls.iter().position(|call| *call == name);
    let (text, login) = (place("app::on_text"), place("server::on_anonymous"));
    assert!(
        text.is_some() && login.is_some() && text < login,
        "{text:?} {login:?}"
    );
}

/// Of the copies of one flood, the one that was heard best is relayed.
#[test]
fn rxdelay_earlier_copy_wins() {
    let mut state = relaying();
    state.settings.rx_delay_base = 10.0;
    let payload = [1; 20];
    for (first, second, winner) in [(-9, -4, 2), (-4, -9, 1)] {
        let mut node = Node::new(state.clone());
        let heard = |node: &mut Node, tag: u8, snr| {
            let event = Event::Received {
                link: Link::LORA,
                bytes: &flood_frame(PayloadType::GrpTxt, &[tag], &payload),
                snr: Db::from_whole(snr),
                rssi: Dbm::from_whole(-100),
                airtime: Duration::from_millis(400),
            };
            assert_eq!(node.handle(event), []);
        };
        heard(&mut node, 1, first);
        let alone = node.core.next_deadline().unwrap();
        node.pass(Duration::from_millis(50));
        heard(&mut node, 2, second);
        assert_eq!(node.dropped(DropReason::DuplicateFlood), 1);
        let due = node.core.next_deadline().unwrap();
        assert_eq!(due < alone, winner == 2);
        node.now = due;
        let actions = node.handle(Event::Tick);
        let (_, frame) = node.transmitted(&actions).unwrap();
        assert_eq!(Packet::parse(&frame).unwrap().path.as_bytes()[0], winner);
        assert!(node.core.next_deadline() > Some(due + Duration::from_secs(1)));
    }
}

/// Only some rows are for packets that wait for a delay. The others go on at once.
#[test]
fn rxdelay_without_room_does_not_drop() {
    let mut state = relaying();
    state.settings.rx_delay_base = 10.0;
    let mut node = Node::new(state);
    for n in 0..2 {
        let actions = node.handle(Event::Received {
            link: Link::LORA,
            bytes: &flood_frame(PayloadType::GrpTxt, &[], &[n; 20]),
            snr: Db::from_whole(-9),
            rssi: Dbm::from_whole(-100),
            airtime: Duration::from_millis(400),
        });
        assert_eq!(node.transmitted(&actions).is_some(), n == 1);
    }
}

/// The same packet on two links is handled once, and goes on where it came from first.
#[test]
fn copy_on_another_link_is_a_copy() {
    let mut node = Node::new(with_channel());
    let payload = sealed_group(&[&TEXT[..5], b"bob: hi"].concat());
    let bytes = flood_frame(PayloadType::GrpTxt, &[], &payload);
    take_calls();
    let mut links = Vec::new();
    for link in [Link(1), Link::LORA] {
        let actions = node.handle(Event::Received {
            link,
            bytes: &bytes,
            snr: Db(0),
            rssi: Dbm(0),
            airtime: Duration::ZERO,
        });
        links.extend(actions.iter().filter_map(|action| match action {
            Action::Transmit { link, .. } => Some(*link),
            _ => None,
        }));
    }
    assert_eq!(links, [Link(1)]);
    let calls = take_calls();
    let delivered = calls.iter().filter(|call| **call == "app::on_group");
    assert_eq!(delivered.count(), 1);
}

proptest! {
    /// No bytes from the air, in any number, do harm.
    #[test]
    fn any_frame_can_be_heard(
        frames in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..=255), 1..8),
    ) {
        let mut node = Node::new(with_channel());
        for frame in frames {
            hear(&mut node, &frame);
        }
    }
}
