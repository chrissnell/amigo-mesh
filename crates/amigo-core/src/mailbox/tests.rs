extern crate std;

use std::collections::{BTreeMap, BTreeSet};
use std::vec;
use std::vec::Vec;

use amigo_proto::{
    AckCode, Addressed, Advert, AdvertData, NodeType, Packet, PayloadType, PlainBuf, Request,
    SharedSecret, Text, TraceHashSize, build, hash_input,
};
use proptest::prelude::*;

use super::*;
use crate::IdentityKeys;
use crate::core::tests::{Node, add_contact, relaying};
use crate::crypto::{Opened, ack_code, open, seal};
use crate::envelope::{self, APP_REQUEST_TYPE};
use crate::event::{Action, Event};
use crate::settings::LegalLimit;
use crate::types::{EpochSecs, TimeSource, TxExpects, TxToken};

const ENDPOINT: IdentitySlot = IdentitySlot::Endpoint;
const HOUR: Duration = Duration::from_secs(3600);
const TEXT: Body<'static> = Body::Text(b"hello");

const fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

/// A node with two contacts, and with this test in place of the radio and of the contacts.
struct Run {
    node: Node,
    contacts: [(ContactId, IdentityKeys, SharedSecret); 2],
    /// Those who hear us and answer.
    awake: [bool; 2],
    /// Every packet, by the contact that it is for, and what that one reads in it.
    sent: Vec<(Instant, usize, Vec<u8>)>,
    ended: Vec<(u32, Outcome)>,
    on_air: Option<TxToken>,
    /// Makes each packet of the contacts another one.
    count: u8,
}

fn write(packet: &Packet<'_>) -> Vec<u8> {
    let mut frame = [0; amigo_proto::MAX_FRAME];
    let len = packet.write(&mut frame).unwrap();
    frame[..len].to_vec()
}

fn path(bytes: &[u8]) -> PathRef<'_> {
    PathRef::parse(u8::try_from(bytes.len()).unwrap(), bytes).unwrap()
}

impl Run {
    fn new() -> Self {
        let mut boot = relaying();
        // It holds back packets for minutes, and has tests of its own.
        boot.settings.legal_limit = LegalLimit::Off;
        let mut node = Node::without_adverts(boot);
        let contacts = [3, 4].map(|n| {
            let (id, keys) = add_contact(&mut node, n);
            let secret = node.with(|ctx| ctx.contacts.get(id).unwrap().secret.clone());
            (id, keys, secret.0.unwrap())
        });
        Self {
            node,
            contacts,
            awake: [false; 2],
            sent: vec![],
            ended: vec![],
            on_air: None,
            count: 0,
        }
    }

    fn take(&mut self, actions: &[Action]) {
        if let Some((token, frame)) = self.node.transmitted(actions) {
            self.on_air = Some(token);
            self.note(&frame);
        }
        for action in actions {
            if let Action::Outcome { token, outcome } = action {
                self.ended.push((token.0, *outcome));
            }
        }
    }

    fn note(&mut self, frame: &[u8]) {
        let packet = Packet::parse(frame).unwrap();
        let sealed = match packet.payload_type {
            PayloadType::AnonReq => amigo_proto::Anon::parse(packet.payload).unwrap().sealed,
            PayloadType::TxtMsg | PayloadType::Req => {
                Addressed::parse(packet.payload).unwrap().sealed
            }
            _ => return,
        };
        for (i, (_, _, secret)) in self.contacts.iter().enumerate() {
            let mut plain = PlainBuf::new();
            if let Opened::Plain(_) = open(secret, &sealed, &mut plain) {
                self.sent
                    .push((self.node.now, i, plain.as_slice().to_vec()));
            }
        }
    }

    fn event(&mut self, event: Event<'_>) {
        let actions = self.node.handle(event);
        self.take(&actions);
    }

    fn work(&mut self) -> bool {
        let worked = self.node.core.work(self.node.now, &mut self.node.out);
        let actions: Vec<_> = self.node.out.iter().collect();
        self.node.out.clear();
        self.take(&actions);
        worked
    }

    /// Lets time pass. Each transmission takes no time and succeeds.
    fn wait(&mut self, time: Duration) {
        let end = self.node.now + time;
        for _ in 0..10_000 {
            while self.work() {}
            if let Some(token) = self.on_air.take() {
                self.event(Event::TxDone(token));
                self.answer();
                continue;
            }
            let Some(due) = self.node.core.next_deadline().filter(|due| *due <= end) else {
                self.node.now = end;
                return;
            };
            self.node.now = self.node.now.max(due);
            self.event(Event::Tick);
        }
        panic!("it never comes to rest");
    }

    /// Those who are awake answer what waits for an answer.
    fn answer(&mut self) {
        let waiting = self.node.with(|ctx| {
            let rows = ctx.tx.rows.iter();
            let rows = rows
                .filter(|(_, row)| matches!(row.state, crate::types::TxState::AwaitingAck { .. }));
            rows.map(|(_, row)| (row.peer, row.expects, row.acks[usize::from(row.attempt)]))
                .collect::<Vec<_>>()
        });
        for (peer, expects, AckCode([a, b, c, d])) in waiting.0 {
            let is_it =
                |i: &usize| Some(crate::types::PeerId::Contact(self.contacts[*i].0)) == peer;
            let Some(i) = (0..2).find(is_it).filter(|i| self.awake[*i]) else {
                continue;
            };
            if expects == TxExpects::Ack {
                self.count += 1;
                let ack = [a, b, c, d, 0, self.count];
                self.hear_packet(PayloadType::Ack, &ack);
            } else {
                // What our envelope and MeshCore's requests both take for an answer.
                let reply = [a, b, c, d, 0, 0];
                self.hear_from(i, PayloadType::Response, &reply);
            }
        }
    }

    fn hear_packet(&mut self, kind: PayloadType, payload: &[u8]) -> Vec<u8> {
        let frame =
            write(&Packet::new(amigo_proto::Route::Direct, kind, path(&[]), payload).unwrap());
        let actions = self.node.hear(&frame);
        self.take(&actions);
        frame
    }

    fn sealed(&self, secret: &SharedSecret, from: usize, data: &[u8]) -> PlainBuf {
        let mut buffer = PlainBuf::new();
        let sealed = seal(secret, data, &mut buffer).unwrap();
        let packet = Addressed {
            to: self.node.core.public_key(ENDPOINT).unwrap().node_hash(),
            from: self.contacts[from].1.public().node_hash(),
            sealed,
        };
        PlainBuf::from_slice(packet.to_payload().unwrap().as_slice()).unwrap()
    }

    fn hear_from(&mut self, i: usize, kind: PayloadType, data: &[u8]) -> Vec<u8> {
        let payload = self.sealed(&self.contacts[i].2, i, data);
        self.hear_packet(kind, payload.as_slice())
    }

    /// A text that proves that the contact is awake.
    fn heard(&mut self, i: usize) -> Vec<u8> {
        self.count += 1;
        let text = build::text(self.count.into(), 0, b"I am awake").unwrap();
        self.hear_from(i, PayloadType::TxtMsg, text.as_slice())
    }

    fn send(
        &mut self,
        token: u32,
        to: usize,
        body: Body<'_>,
        change: impl FnOnce(&mut SendOptions<'_>),
    ) {
        let mut request = SendRequest {
            token: SendToken(token),
            from: ENDPOINT,
            to: Destination::Contact(*self.contacts[to].1.public()),
            body,
            options: SendOptions {
                hold: true,
                deadline: Some(HOUR),
                ..SendOptions::default()
            },
        };
        change(&mut request.options);
        self.event(Event::Send(request));
    }

    fn hold(&mut self, token: u32, to: usize, body: Body<'_>) {
        self.send(token, to, body, |_| {});
    }

    fn held(&mut self) -> Vec<(u32, Stage)> {
        let rows = |ctx: &mut Ctx<'_, '_>| {
            let rows = ctx.m.mailbox.rows();
            rows.map(|row| (row.token.0, row.stage)).collect()
        };
        self.node.with(rows).0
    }

    fn take_ended(&mut self) -> Vec<(u32, Outcome)> {
        core::mem::take(&mut self.ended)
    }

    /// The texts sent, each attempt, with the contact.
    fn take_texts(&mut self) -> Vec<(usize, u32, Vec<u8>)> {
        let sent = core::mem::take(&mut self.sent).into_iter();
        sent.map(|(_, to, plain)| {
            let text = Text::parse(&plain).unwrap();
            (to, text.timestamp, text.text().to_vec())
        })
        .collect()
    }
}

const fn failed(token: u32, why: FailReason) -> (u32, Outcome) {
    (token, Outcome::Failed(why))
}

// ---- When a message goes ----

#[test]
fn held_request_gets_fresh_timestamp() {
    let mut run = Run::new();
    let time = |run: &mut Run| run.node.with(|ctx| ctx.time.calendar(ctx.now)).0;
    run.hold(
        1,
        0,
        Body::Request {
            kind: 1,
            bytes: &[7],
        },
    );
    run.wait(secs(600));
    assert_eq!(run.sent, []);
    let before = time(&mut run);
    run.awake[0] = true;
    run.heard(0);
    run.wait(secs(1));
    let (_, _, plain) = run.sent[0].clone();
    let request = Request::parse(&plain).unwrap();
    assert!(
        request.timestamp >= before.0,
        "{} {before:?}",
        request.timestamp
    );
    assert!(
        matches!(run.ended[..], [(1, Outcome::Replied(_))]),
        "{:?}",
        run.ended
    );
    assert_eq!(run.held(), []);
}

/// All attempts after one hearing are the same text for the receiver.
#[test]
fn attempts_keep_their_timestamp() {
    let mut run = Run::new();
    run.hold(1, 0, TEXT);
    run.heard(0);
    run.wait(secs(100));
    let texts = run.take_texts();
    assert_eq!(texts.len(), 3);
    assert!(texts.iter().all(|text| text == &texts[0]));
}

/// The first byte of a key is in every packet, and anybody can write it there.
#[test]
fn forged_hash_does_not_release() {
    let mut run = Run::new();
    run.hold(1, 0, TEXT);
    run.awake[0] = true;
    let text = build::text(5, 0, b"I am awake").unwrap();
    for kind in [
        PayloadType::TxtMsg,
        PayloadType::Req,
        PayloadType::Response,
        PayloadType::Path,
    ] {
        let forged = run.sealed(&SharedSecret([9; 32]), 0, text.as_slice());
        run.hear_packet(kind, forged.as_slice());
    }
    // An acknowledgement names nobody.
    run.hear_packet(PayloadType::Ack, &[1, 2, 3, 4]);
    // The other contact is not the one.
    run.heard(1);
    run.wait(secs(60));
    assert_eq!((run.sent.len(), run.held()), (0, vec![(1, Stage::Waiting)]));
    run.heard(0);
    run.wait(secs(1));
    assert_eq!(run.take_ended(), [(1, Outcome::Delivered)]);
}

/// An advert of the first contact.
fn advert(run: &mut Run, time: u32, good: bool) {
    let keys = &run.contacts[0].1;
    let data = AdvertData {
        node_type: NodeType::CHAT,
        position: None,
        feature_1: None,
        feature_2: None,
        name: b"Peak",
    };
    let data = data.encode().unwrap();
    let message = hash_input::advert_message(keys.public(), time, data.as_slice()).unwrap();
    let mut signature = keys.sign(&[message.as_slice()]);
    if !good {
        signature.0[5] ^= 1;
    }
    let advert = Advert::new(*keys.public(), time, signature, data.as_slice()).unwrap();
    let payload = advert.to_payload().unwrap();
    run.hear_packet(PayloadType::Advert, payload.as_slice());
    run.wait(secs(3));
}

#[test]
fn only_a_new_and_valid_advert_releases() {
    let mut run = Run::new();
    advert(&mut run, 100, true);
    run.hold(1, 0, TEXT);
    run.awake[0] = true;
    advert(&mut run, 200, false);
    // So old that nobody remembers having seen it.
    for other in 0..20 {
        run.hear_packet(PayloadType::Ack, &[1, 1, 1, other]);
    }
    advert(&mut run, 100, true);
    assert_eq!((run.sent.len(), run.held()), (0, vec![(1, Stage::Waiting)]));
    advert(&mut run, 200, true);
    assert_eq!(run.take_ended(), [(1, Outcome::Delivered)]);
}

/// An old packet that somebody has recorded still opens. It costs the time on air of one try, and
/// neither the message nor its place.
#[test]
fn replayed_packet_loses_nothing() {
    let mut run = Run::new();
    let old = run.heard(0);
    run.hold(1, 0, TEXT);
    run.hold(2, 0, TEXT);
    for other in 0..20 {
        run.hear_packet(PayloadType::Ack, &[1, 1, 1, other]);
    }
    let actions = run.node.hear(&old);
    run.take(&actions);
    run.wait(secs(300));
    assert_eq!(run.take_texts().len(), 3);
    assert_eq!(run.held(), [(1, Stage::Waiting), (2, Stage::Waiting)]);
    run.awake[0] = true;
    run.heard(0);
    run.wait(secs(3));
    assert_eq!(
        run.take_ended(),
        [(1, Outcome::Delivered), (2, Outcome::Delivered)]
    );
}

#[test]
fn message_without_hold_goes_at_once() {
    let mut run = Run::new();
    run.awake[0] = true;
    run.hold(1, 0, TEXT);
    run.send(2, 0, TEXT, |options| options.hold = false);
    run.wait(secs(1));
    assert_eq!(run.take_ended(), [(2, Outcome::Delivered)]);
    assert_eq!(run.held(), [(1, Stage::Waiting)]);
}

// ---- One after the other ----

#[test]
fn messages_to_one_contact_go_in_order() {
    let mut run = Run::new();
    for (token, text) in [(1, b"a"), (2, b"b"), (3, b"c")] {
        run.hold(token, 0, Body::Text(text));
    }
    run.hold(4, 1, Body::Text(b"other"));
    run.heard(0);
    run.heard(1);
    run.awake[1] = true;
    // Nobody confirms the first, so nobody gets the second.
    run.wait(secs(100));
    let texts = run.take_texts();
    let to_first = texts.iter().filter(|(to, ..)| *to == 0);
    assert!(to_first.clone().count() == 3);
    assert!(to_first.clone().all(|(.., text)| text == b"a"));
    // The other contact does not wait for that.
    assert_eq!(run.take_ended(), [(4, Outcome::Delivered)]);

    run.awake[0] = true;
    run.heard(0);
    run.wait(secs(3));
    let texts = run.take_texts();
    let texts: Vec<_> = texts.iter().map(|(.., text)| text.as_slice()).collect();
    assert_eq!(texts, [b"a", b"b", b"c"]);
    let delivered = [1, 2, 3].map(|token| (token, Outcome::Delivered));
    assert_eq!(run.take_ended(), delivered);
}

/// The contact is heard again while the first message still waits for its answer.
#[test]
fn second_message_does_not_overtake_the_first() {
    let mut run = Run::new();
    run.hold(1, 0, Body::Text(b"a"));
    run.hold(2, 0, Body::Text(b"b"));
    run.heard(0);
    run.wait(secs(1));
    run.heard(0);
    run.wait(secs(1));
    assert_eq!(run.held(), [(1, Stage::Sending), (2, Stage::Waiting)]);
    assert!(run.take_texts().iter().all(|(.., text)| text == b"a"));
    // It was heard since the first try began, so after the last one there is another try.
    run.awake[0] = true;
    run.wait(secs(100));
    let delivered = [1, 2].map(|token| (token, Outcome::Delivered));
    assert_eq!(run.take_ended(), delivered);
}

/// The numbers of signed commands rise in the order in which they arrive.
#[test]
fn commands_get_their_numbers_in_order() {
    let mut run = Run::new();
    for token in 1..=3_u8 {
        let body = Body::Signed {
            port: Port(20),
            bytes: &[token],
            want_reply: false,
        };
        run.hold(token.into(), 0, body);
    }
    // This one is not held, and takes its number first.
    let now = Body::Signed {
        port: Port(20),
        bytes: &[9],
        want_reply: false,
    };
    run.awake[0] = true;
    run.send(9, 0, now, |options| options.hold = false);
    run.wait(secs(1));
    run.heard(0);
    run.wait(secs(3));
    let numbers: Vec<_> = run
        .sent
        .iter()
        .map(|(.., plain)| {
            let (request, signature) = envelope::Request::parse(plain).unwrap();
            assert!(signature.is_some());
            (request.data[0], request.number.unwrap())
        })
        .collect();
    assert_eq!(
        numbers.iter().map(|(data, _)| *data).collect::<Vec<_>>(),
        [9, 1, 2, 3]
    );
    assert!(
        numbers.windows(2).all(|pair| pair[0].1 < pair[1].1),
        "{numbers:?}"
    );
    assert_eq!(run.ended.len(), 4);
}

// ---- Later releases ----

/// Moves our clock.
fn clock(run: &mut Run, days: i64) {
    let now = run.node.with(|ctx| ctx.time.calendar(ctx.now)).0;
    let time = EpochSecs(u32::try_from(i64::from(now.0) + days * 86_400).unwrap());
    let source = TimeSource::Gps;
    run.event(Event::TimeSet { time, source });
}

/// Three times heard without an answer, with a clock that jumps in between. Returns what was sent
/// each time, always three attempts.
fn three_releases(run: &mut Run) -> Vec<Vec<Vec<u8>>> {
    let releases = [300, -200, 0].map(|days| {
        run.heard(0);
        run.wait(secs(200));
        clock(run, days);
        assert_eq!(run.take_ended(), []);
        assert_eq!(run.held().len(), 1);
        let sent = core::mem::take(&mut run.sent);
        let sent: Vec<_> = sent.into_iter().map(|(.., plain)| plain).collect();
        assert_eq!(sent.len(), 3);
        sent
    });
    // Relays and the receiver would drop a copy.
    let all: BTreeSet<_> = releases.iter().flatten().collect();
    assert_eq!(all.len(), 9);
    releases.to_vec()
}

/// The receiver may have carried it out, and only the answer was lost. So it must know it again.
#[test]
fn unanswered_command_keeps_its_number() {
    let mut run = Run::new();
    let body = Body::Signed {
        port: Port(20),
        bytes: b"open",
        want_reply: true,
    };
    run.hold(1, 0, body);
    let mut seen = BTreeSet::new();
    let mut times = vec![];
    for release in three_releases(&mut run) {
        for plain in &release {
            let (request, signature) = envelope::Request::parse(plain).unwrap();
            seen.insert((request.number.unwrap(), signature.unwrap().0));
            times.push(request.tag);
        }
    }
    assert_eq!(seen.len(), 1);
    // The receiver says nothing to a command with an old time.
    times.dedup();
    assert_eq!(times.len(), 3);
    assert!(times.is_sorted(), "{times:?}");
    run.awake[0] = true;
    run.heard(0);
    run.wait(secs(3));
    assert_eq!(run.take_ended(), [(1, Outcome::Delivered)]);
}

/// Another attempt is made from the packet, which has padding.
#[test]
fn longest_contents_have_all_attempts() {
    let long = [b'x'; envelope::MAX_DATA];
    let data = Body::Port {
        port: Port(20),
        bytes: &long,
        want_reply: false,
    };
    let request = Body::Request {
        kind: 1,
        bytes: &long,
    };
    for body in [data, request] {
        let mut run = Run::new();
        run.send(1, 0, body, |options| options.hold = false);
        run.wait(secs(200));
        assert_eq!(run.take_ended(), [failed(1, FailReason::NoReply)]);
        assert_eq!(run.sent.len(), 3, "{body:?}");
    }
}

#[test]
fn text_and_data_keep_their_time() {
    let long = [b'x'; MAX_DATAGRAM];
    for text in [&b"hello"[..], &long[..MAX_TEXT]] {
        let mut run = Run::new();
        run.hold(1, 0, Body::Text(text));
        let releases = three_releases(&mut run);
        let times: BTreeSet<_> = releases
            .iter()
            .flatten()
            .map(|plain| {
                let parsed = Text::parse(plain).unwrap();
                assert_eq!(parsed.text(), text);
                parsed.timestamp
            })
            .collect();
        assert_eq!(times.len(), 1);
    }
    for bytes in [&b"data"[..], &long[..MAX_HELD_DATA]] {
        let mut run = Run::new();
        let body = Body::Port {
            port: Port(20),
            bytes,
            want_reply: false,
        };
        run.hold(1, 0, body);
        let releases = three_releases(&mut run);
        let times: BTreeSet<_> = releases
            .iter()
            .flatten()
            .map(|plain| {
                let (request, _) = envelope::Request::parse(plain).unwrap();
                assert_eq!(request.data, bytes);
                request.tag
            })
            .collect();
        assert_eq!(times.len(), 1);
    }
    let mut run = Run::new();
    let body = Body::Port {
        port: Port(20),
        bytes: &long[..=MAX_HELD_DATA],
        want_reply: false,
    };
    run.hold(1, 0, body);
    assert_eq!(run.take_ended(), [failed(1, FailReason::TooLarge)]);
}

/// Nobody confirms a text command, so only a failure of our own makes it wait again.
#[test]
fn text_command_keeps_its_time() {
    let mut run = Run::new();
    run.hold(1, 0, Body::Command(b"reboot"));
    for _ in 0..2 {
        run.heard(0);
        for _ in 0..100 {
            while run.work() {}
            if run.on_air.is_some() {
                break;
            }
            let due = run.node.core.next_deadline().unwrap();
            run.node.now = run.node.now.max(due);
            run.event(Event::Tick);
        }
        assert_eq!(run.held(), [(1, Stage::Sending)]);
        run.event(Event::RadioState(RadioState::Failed));
        run.on_air = None;
        assert_eq!(run.held(), [(1, Stage::Waiting)]);
        run.event(Event::RadioState(RadioState::Starting));
        clock(&mut run, 1);
    }
    let packets: BTreeSet<_> = run.sent.iter().map(|(.., plain)| plain.clone()).collect();
    assert_eq!(packets.len(), 2, "{:?}", run.sent);
    let texts = run.take_texts();
    assert_eq!(texts[0], texts[1]);
}

/// MeshCore's servers answer only what is newer than the last request.
#[test]
fn request_and_login_get_a_new_time() {
    let request = Body::Request {
        kind: 1,
        bytes: &[],
    };
    let login = Body::Login { password: b"pass" };
    for body in [request, login] {
        let mut run = Run::new();
        run.hold(1, 0, body);
        let releases = three_releases(&mut run);
        let time = |plain: &Vec<u8>| u32::from_le_bytes(*plain.first_chunk().unwrap());
        let times: Vec<_> = releases.iter().flatten().map(time).collect();
        assert!(times.windows(2).all(|pair| pair[0] < pair[1]), "{times:?}");
    }
}

/// A confirmation says which attempt of a text it is for, and not which release.
#[test]
fn late_confirmation_of_an_earlier_release() {
    let mut run = Run::new();
    run.hold(1, 0, TEXT);
    run.heard(0);
    run.wait(secs(100));
    let ours = *run.node.core.public_key(ENDPOINT).unwrap();
    let codes: Vec<_> = core::mem::take(&mut run.sent)
        .iter()
        .map(|(.., plain)| ack_code(Text::parse(plain).unwrap().acknowledged(), &ours).0)
        .collect();
    let confirm = |run: &mut Run, attempt: usize| {
        run.count += 1;
        let [a, b, c, d] = codes[attempt];
        run.hear_packet(PayloadType::Ack, &[a, b, c, d, 0, run.count]);
    };
    // Nothing waits for it now.
    confirm(&mut run, 0);
    assert_eq!(run.held(), [(1, Stage::Waiting)]);
    run.heard(0);
    run.wait(secs(1));
    assert_eq!(run.sent.len(), 1);
    // The third attempt of this release is still to come.
    confirm(&mut run, 2);
    assert_eq!(run.held(), [(1, Stage::Sending)]);
    assert_eq!(run.take_ended(), []);
    confirm(&mut run, 0);
    assert_eq!(run.take_ended(), [(1, Outcome::Delivered)]);
    run.wait(secs(100));
    assert_eq!((run.sent.len(), run.take_ended()), (1, vec![]));
}

/// The number of the release has to fit in one byte with the attempt.
#[test]
fn many_releases() {
    let mut run = Run::new();
    run.send(1, 0, TEXT, |options| {
        options.attempts = 1;
        options.deadline = Some(secs(1_000_000));
    });
    for _ in 0..130 {
        run.heard(0);
        run.wait(secs(60));
    }
    let sent: Vec<_> = run.sent.iter().map(|(.., plain)| plain.clone()).collect();
    assert_eq!(sent.len(), 130);
    for some in sent.windows(usize::from(Release::LAST)) {
        assert_eq!(some.iter().collect::<BTreeSet<_>>().len(), some.len());
    }
    let texts = run.take_texts();
    assert!(texts.iter().all(|text| text == &texts[0]));
}

// ---- Failures ----

#[test]
fn message_waits_again_after_a_failure() {
    let mut run = Run::new();
    run.hold(1, 0, TEXT);
    let data = Body::Port {
        port: Port(20),
        bytes: b"data",
        want_reply: false,
    };
    run.hold(2, 1, data);
    for _ in 0..3 {
        run.heard(0);
        run.heard(1);
        run.wait(secs(200));
        assert_eq!(run.take_ended(), []);
        assert_eq!(run.held(), [(1, Stage::Waiting), (2, Stage::Waiting)]);
    }
    assert_eq!(run.sent.len(), 18);
    assert!(
        run.sent
            .iter()
            .filter(|sent| sent.1 == 1)
            .all(|sent| sent.2[4] == APP_REQUEST_TYPE)
    );
    run.wait(HOUR);
    let expired = [1, 2].map(|token| failed(token, FailReason::Expired));
    assert_eq!(run.take_ended(), expired);
}

/// The limit counts from the start, also over a failure and while the message is on its way.
#[test]
fn limit_ends_with_expired() {
    let mut run = Run::new();
    run.send(1, 0, TEXT, |options| options.deadline = Some(secs(60)));
    run.wait(secs(50));
    run.heard(0);
    run.wait(secs(9));
    assert_eq!(run.take_ended(), []);
    run.wait(secs(2));
    assert_eq!(run.take_ended(), [failed(1, FailReason::Expired)]);
    let sent = run.sent.len();
    assert!(sent > 0);
    run.heard(0);
    run.wait(secs(60));
    assert_eq!(run.sent.len(), sent);
}

#[test]
fn no_room_to_send_is_tried_again_soon() {
    let mut run = Run::new();
    // Two that wait for an answer are all that the small table takes.
    for token in [11, 12] {
        run.send(token, 1, TEXT, |options| {
            options.hold = false;
            options.attempts = 1;
        });
    }
    run.hold(1, 0, TEXT);
    run.awake[0] = true;
    run.heard(0);
    run.wait(secs(1));
    assert_eq!(
        (run.take_ended(), run.held()),
        (vec![], vec![(1, Stage::Waiting)])
    );
    // It was never on air, so nobody can know it.
    let release = run
        .node
        .with(|ctx| ctx.m.mailbox.rows().next().unwrap().release);
    assert_eq!(release.0, Release::default());
    run.wait(secs(60));
    assert!(run.take_ended().contains(&(1, Outcome::Delivered)));
}

#[test]
fn contact_that_lost_its_place() {
    let mut run = Run::new();
    run.hold(1, 0, TEXT);
    let id = run.contacts[0].0;
    run.node.with(|ctx| ctx.contacts.remove(id));
    run.heard(1);
    run.wait(secs(1));
    assert_eq!(run.take_ended(), [failed(1, FailReason::UnknownContact)]);
}

// ---- What is held ----

/// All options and contents come out as they went in, also after others have left.
#[test]
fn contents_survive_the_others() {
    let long = [b'x'; MAX_TEXT];
    let mut run = Run::new();
    run.hold(1, 1, Body::Text(b"first"));
    run.send(2, 0, Body::Text(&long), |options| {
        options.route = RouteChoice::Direct(PathRef::parse(3, &[7, 8, 9]).unwrap());
        options.attempts = 2;
    });
    run.hold(3, 1, Body::Text(b"third"));
    run.hold(
        4,
        0,
        Body::Login {
            password: b"secret",
        },
    );
    run.event(Event::Cancel(SendToken(1)));
    assert_eq!(run.take_ended(), [failed(1, FailReason::Cancelled)]);
    run.heard(0);
    let actions = run.node.handle(Event::Tick);
    run.take(&actions);
    let row = |ctx: &mut Ctx<'_, '_>| {
        let mut rows = ctx.tx.rows.values().iter().flatten();
        let row = rows.find(|row| row.owner == crate::types::TxOwner::Send(SendToken(2)));
        let row = row.unwrap();
        let packet = Packet::parse(row.bytes.as_slice()).unwrap();
        (packet.path.as_bytes().to_vec(), row.attempts_left)
    };
    assert_eq!(run.node.with(row).0, (vec![7, 8, 9], 1));
    run.awake = [true; 2];
    run.wait(secs(3));
    assert_eq!(run.sent[0].2[5..][..MAX_TEXT], long);
    assert_eq!(run.sent[1].2[4..][..6], *b"secret");
    run.sent.clear();
    run.heard(1);
    run.wait(secs(1));
    assert_eq!(run.take_texts()[0].2, b"third");
    let used = |ctx: &mut Ctx<'_, '_>| {
        let contents = &ctx.m.mailbox.contents;
        (contents.used, contents.bytes.iter().all(|byte| *byte == 0))
    };
    assert_eq!(run.node.with(used).0, (0, true));
}

#[test]
fn room_for_eight_short_or_four_long() {
    for (len, places) in [(1, 8), (80, 8), (MAX_TEXT, 4)] {
        let mut run = Run::new();
        let text = vec![b'x'; len];
        for token in 1..=places {
            run.hold(token, 0, Body::Text(&text));
        }
        assert_eq!(run.take_ended(), []);
        run.hold(20, 1, Body::Text(&text));
        assert_eq!(
            run.take_ended(),
            [failed(20, FailReason::QueueFull)],
            "{len}"
        );
        // They take no room from anything else.
        assert_eq!(
            run.node
                .with(|ctx| ctx.tx.rows.values().iter().flatten().count())
                .0,
            0
        );
    }
}

#[test]
fn refused_at_once() {
    let mut run = Run::new();
    let key = *run.contacts[0].1.public();
    let long = [b'x'; MAX_TEXT + 1];
    let too_long = [b'x'; MAX_DATAGRAM + 1];
    let relay = run
        .node
        .core
        .public_key(IdentitySlot::Relay)
        .copied()
        .unwrap();
    for (to, body, why) in [
        (key, Body::Text(&long), FailReason::TooLarge),
        (
            key,
            Body::Request {
                kind: 1,
                bytes: &too_long,
            },
            FailReason::TooLarge,
        ),
        (key, Body::Text(b"a\0b"), FailReason::NotAllowed),
        (PublicKey([9; 32]), TEXT, FailReason::UnknownContact),
    ] {
        let options = SendOptions {
            hold: true,
            ..SendOptions::default()
        };
        let to = Destination::Contact(to);
        run.event(Event::Send(SendRequest {
            token: SendToken(1),
            from: ENDPOINT,
            to,
            body,
            options,
        }));
        assert_eq!(run.take_ended(), [failed(1, why)]);
    }
    let options = SendOptions {
        hold: true,
        ..SendOptions::default()
    };
    let to = Destination::Channel(crate::types::ChannelId(0));
    run.event(Event::Send(SendRequest {
        token: SendToken(1),
        from: ENDPOINT,
        to,
        body: TEXT,
        options,
    }));
    assert_eq!(run.take_ended(), [failed(1, FailReason::NotAllowed)]);
    assert_eq!(run.held(), []);
    // Our other identity is always awake.
    let to = Destination::Contact(relay);
    run.event(Event::Send(SendRequest {
        token: SendToken(1),
        from: ENDPOINT,
        to,
        body: TEXT,
        options,
    }));
    assert_eq!(run.held(), []);

    let mut run = Run::new();
    for (event, why) in [
        (
            Event::RadioState(RadioState::Failed),
            FailReason::RadioFailed,
        ),
        (Event::Power(PowerState::NoTransmit), FailReason::LowPower),
    ] {
        run.hold(1, 0, TEXT);
        run.event(event);
        run.hold(2, 0, TEXT);
        // What was held before can still go when that is over.
        assert_eq!(run.take_ended(), [failed(2, why)]);
        assert_eq!(run.held(), [(1, Stage::Waiting)]);
        run.event(Event::Cancel(SendToken(1)));
        run.take_ended();
        run.event(Event::RadioState(RadioState::Starting));
    }
}

// ---- Tokens ----

#[test]
fn token_of_a_held_message_is_in_use() {
    let mut run = Run::new();
    run.hold(1, 0, TEXT);
    let in_use = |run: &mut Run| run.node.with(|ctx| in_use(&ctx.m.mailbox, SendToken(1))).0;
    assert!(in_use(&mut run));
    for hold in [true, false] {
        run.send(1, 1, TEXT, |options| options.hold = hold);
        assert_eq!(run.take_ended(), [failed(1, FailReason::Duplicate)]);
    }
    // The same after it was let go.
    run.heard(0);
    let actions = run.node.handle(Event::Tick);
    run.take(&actions);
    assert_eq!(run.held(), [(1, Stage::Sending)]);
    for hold in [true, false] {
        run.send(1, 1, TEXT, |options| options.hold = hold);
        assert_eq!(run.take_ended(), [failed(1, FailReason::Duplicate)]);
    }
    assert_eq!(run.held(), [(1, Stage::Sending)]);
    // And for one that was never held.
    run.send(2, 1, TEXT, |options| options.hold = false);
    run.hold(2, 1, TEXT);
    assert_eq!(run.take_ended(), [failed(2, FailReason::Duplicate)]);
}

/// A trace, a search and an advert are refused too, and the message still goes.
#[test]
fn others_with_the_same_token() {
    let mut run = Run::new();
    run.hold(1, 0, TEXT);
    let trace = Body::Trace {
        route: &[1],
        hash_size: TraceHashSize::One,
    };
    let search = Body::Discover { types: 0xFF };
    for body in [trace, search, Body::Advert] {
        run.event(Event::Send(SendRequest {
            token: SendToken(1),
            from: ENDPOINT,
            to: Destination::Neighbours,
            body,
            options: SendOptions::default(),
        }));
        assert_eq!(run.take_ended(), [failed(1, FailReason::Duplicate)]);
    }
    run.awake[0] = true;
    run.heard(0);
    run.wait(secs(60));
    assert_eq!(run.take_ended(), [(1, Outcome::Delivered)]);
}

#[test]
fn cancelled_before_and_after_it_goes() {
    let mut run = Run::new();
    run.hold(1, 0, TEXT);
    run.hold(2, 0, TEXT);
    run.event(Event::Cancel(SendToken(2)));
    assert_eq!(run.take_ended(), [failed(2, FailReason::Cancelled)]);
    run.heard(0);
    let actions = run.node.handle(Event::Tick);
    run.take(&actions);
    assert_eq!(run.held(), [(1, Stage::Sending)]);
    run.event(Event::Cancel(SendToken(1)));
    assert_eq!(run.take_ended(), [failed(1, FailReason::Cancelled)]);
    assert_eq!(run.held(), []);
}

// ---- Power ----

#[test]
fn sleep_ends_every_held_message() {
    let mut run = Run::new();
    for token in 1..=8 {
        run.hold(token, token as usize % 2, TEXT);
    }
    run.heard(0);
    let actions = run.node.handle(Event::Tick);
    run.take(&actions);
    assert!(run.held().iter().any(|(_, stage)| *stage == Stage::Sending));
    run.event(Event::Power(PowerState::PrepareSleep {
        wake_after: secs(60),
    }));
    run.heard(1);
    run.hold(9, 0, TEXT);
    run.wait(Duration::ZERO);
    let mut ended = run.take_ended();
    ended.sort_by_key(|(token, _)| *token);
    let all: Vec<_> = (1..=9)
        .map(|token| failed(token, FailReason::ShuttingDown))
        .collect();
    assert_eq!(ended, all);

    // The sleep was called off.
    run.event(Event::Power(PowerState::Normal));
    run.hold(10, 0, TEXT);
    assert_eq!(run.held(), [(10, Stage::Waiting)]);
}

// ---- Everything at random ----

#[derive(Clone, Debug)]
enum Step {
    Send {
        to: usize,
        body: u8,
        hold: bool,
        limit: Option<u16>,
    },
    Heard(usize),
    Awake(usize, bool),
    Cancel(u8),
    Wait(u16),
    Power(u8),
    RadioWorks(bool),
}

fn step() -> impl Strategy<Value = Step> {
    let yes = any::<bool>;
    prop_oneof![
        6 => (0..2_usize, 0..6_u8, prop::bool::weighted(0.8), prop::option::of(0..300_u16))
            .prop_map(|(to, body, hold, limit)| Step::Send { to, body, hold, limit }),
        4 => (0..2_usize).prop_map(Step::Heard),
        3 => (0..2_usize, yes()).prop_map(|(who, awake)| Step::Awake(who, awake)),
        1 => any::<u8>().prop_map(Step::Cancel),
        5 => (0..30_000_u16).prop_map(Step::Wait),
        1 => (0..6_u8).prop_map(Step::Power),
        1 => prop::bool::weighted(0.8).prop_map(Step::RadioWorks),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 1_000,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn one_outcome_for_each(steps in prop::collection::vec(step(), 1..50)) {
        let mut run = Run::new();
        let mut sent = 0;
        let mut ended = BTreeMap::new();
        for step in steps {
            match step {
                Step::Send { to, body, hold, limit } => {
                    sent += 1;
                    let text = [b'x'; 100];
                    let port = Port(20);
                    let body = match body {
                        0 | 1 => Body::Text(&text[..usize::from(body) * 90 + 5]),
                        2 => Body::Command(b"ver"),
                        3 => Body::Port { port, bytes: &text, want_reply: true },
                        4 => Body::Signed { port, bytes: b"on", want_reply: false },
                        _ => Body::Request { kind: 1, bytes: &[] },
                    };
                    run.send(sent, to, body, |options| {
                        options.hold = hold;
                        options.deadline = limit.map(|limit| secs(limit.into()));
                    });
                }
                Step::Heard(who) => { run.heard(who); }
                Step::Awake(who, awake) => run.awake[who] = awake,
                Step::Cancel(token) => {
                    run.event(Event::Cancel(SendToken(u32::from(token) % (sent + 1))));
                }
                Step::Wait(time) => run.wait(Duration::from_millis(time.into())),
                Step::Power(state) => run.event(Event::Power(match state {
                    0 => PowerState::NoTransmit,
                    1 => PowerState::PrepareSleep { wake_after: secs(9) },
                    _ => PowerState::Normal,
                })),
                Step::RadioWorks(works) => run.event(Event::RadioState(match works {
                    true => RadioState::Starting,
                    false => RadioState::Failed,
                })),
            }
            let rows = run.held().len();
            let bytes = run.node.with(|ctx| {
                let state = &ctx.m.mailbox;
                (state.start(rows), state.contents.used)
            }).0;
            prop_assert_eq!(bytes.0, bytes.1);
        }
        run.event(Event::Power(PowerState::PrepareSleep { wake_after: secs(9) }));
        run.wait(secs(300));
        prop_assert_eq!(run.held(), []);
        for (token, outcome) in run.take_ended() {
            prop_assert_eq!(ended.insert(token, outcome), None);
        }
        prop_assert_eq!(ended.into_keys().collect::<Vec<_>>(), (1..=sent).collect::<Vec<_>>());
    }
}
