extern crate std;

use std::boxed::Box;
use std::collections::VecDeque;
use std::vec;
use std::vec::Vec;

use amigo_proto::{
    Packet, PathHashSize, PathRef, PathReturn, Route, SharedSecret, TransportCode, hash_input,
};
use amigo_radio::{Db, Dbm};

use super::*;
use crate::core::RxOrigin;
use crate::core::tests::{BUILD_TIME, Node, boot, keys};
use crate::crypto::packet_hash;
use crate::event::{PersistError, RecordRef, RegionEdit, SendOptions};
use crate::pipeline::tests::sealed;
use crate::types::{
    ContactEntry, Link, Origin, PersistToken, RegionChoice, RegionId, RxSlot, SendToken, SignerList,
};
use crate::{Event, Permissions};

const ENDPOINT: IdentitySlot = IdentitySlot::Endpoint;
pub(crate) const PORT: Port = Port(20);

// ---- Two nodes ----

/// What an application of a node sees.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Seen {
    Got(Got),
    Answer { bytes: Vec<u8>, more: bool },
    Ended(Outcome),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Got {
    pub trust: Trust,
    pub port: Option<Port>,
    pub bytes: Vec<u8>,
    pub reply: Option<ReplyHandle>,
    pub admin: bool,
}

/// What the storage does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Saves {
    Work,
    Fail,
    /// Only the next one fails.
    FailOnce,
    /// They end when a test says so.
    Wait,
}

type Lost = Box<dyn FnMut(usize, &Packet<'_>) -> bool>;

/// Two nodes that hear each other, and know each other's keys.
pub(crate) struct Pair {
    pub nodes: [Node; 2],
    pub keys: [IdentityKeys; 2],
    pub seen: [Vec<Seen>; 2],
    /// Every frame, and who sent it.
    pub air: Vec<(usize, Vec<u8>)>,
    pub lost: Lost,
    pub saves: Saves,
    pub held: Vec<(usize, PersistToken, RecordKey)>,
    /// The list of signers that each has saved.
    pub disk: [SignerList; 2],
    pub persisted: Vec<(usize, RecordKey, PersistClass)>,
}

impl Pair {
    /// `n` are the numbers of their keys.
    pub fn new(n: [u8; 2]) -> Self {
        let keys = n.map(keys);
        let nodes = [(0, 1), (1, 0)].map(|(own, other)| start(&keys[own], keys[other].public()));
        let mut pair = Self {
            nodes,
            keys,
            seen: [vec![], vec![]],
            air: vec![],
            lost: Box::new(|_, _| false),
            saves: Saves::Work,
            held: vec![],
            disk: [SignerList::EMPTY; 2],
            persisted: vec![],
        };
        pair.listen(1, PORT, Some(4), false);
        pair
    }

    pub fn listen(&mut self, node: usize, port: Port, room: Option<u8>, signed_only: bool) {
        self.give(
            node,
            Event::PortRoom {
                port,
                room,
                signed_only,
            },
        );
    }

    /// The same node after a loss of power, with what it has saved about signers.
    pub fn reboot(&mut self, node: usize) {
        let now = self.nodes[node].now;
        let mut new = start(&self.keys[node], self.keys[1 - node].public());
        new.now = now;
        self.nodes[node] = new;
        self.held.retain(|(of, ..)| *of != node);
        let list = self.disk[node];
        self.set_signers(node, list);
        if node == 1 {
            self.listen(1, PORT, Some(4), false);
        }
    }

    pub fn set_signers(&mut self, node: usize, list: SignerList) {
        self.disk[node] = list;
        self.nodes[node].with(|ctx| {
            *ctx.signers = list;
            signer::on_settings(ctx, Area::Identity);
        });
        self.run(Duration::from_millis(10));
    }

    pub fn give(&mut self, node: usize, event: Event<'_>) {
        let actions = self.nodes[node].handle(event);
        self.follow(node, actions);
    }

    /// Plays the part of the radio, the storage and the applications.
    fn follow(&mut self, node: usize, actions: Vec<Action>) {
        let mut all = VecDeque::from([(node, actions)]);
        while let Some((node, actions)) = all.pop_front() {
            for action in &actions {
                let core = &self.nodes[node].core;
                match *action {
                    Action::Deliver(slot) => self.seen[node].push(read(core, slot)),
                    Action::Outcome { outcome, .. } => {
                        if let Outcome::Replied(slot) = outcome {
                            self.seen[node].push(read(core, slot));
                        } else {
                            self.seen[node].push(Seen::Ended(outcome));
                        }
                    }
                    _ => {}
                }
            }
            for action in actions {
                match action {
                    Action::Transmit { token, slot, .. } => {
                        let frame = self.nodes[node].core.frame(slot).to_vec();
                        for node in &mut self.nodes {
                            node.now += Duration::from_millis(50);
                        }
                        let sent = self.nodes[node].handle(Event::TxDone(token));
                        all.push_back((node, sent));
                        let lost = (self.lost)(node, &Packet::parse(&frame).unwrap());
                        self.air.push((node, frame.clone()));
                        if !lost {
                            all.push_back((1 - node, self.nodes[1 - node].hear(&frame)));
                        }
                    }
                    Action::Persist { token, key, class } => {
                        self.persisted.push((node, key, class));
                        let waits = matches!(key, RecordKey::Signers | RecordKey::Settings);
                        if self.saves == Saves::Wait && waits {
                            self.held.push((node, token, key));
                        } else {
                            let result = self.saved(node, key);
                            let event = Event::Persisted { token, result };
                            all.push_back((node, self.nodes[node].handle(event)));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn saved(&mut self, node: usize, key: RecordKey) -> Result<(), PersistError> {
        if key == RecordKey::Signers {
            if matches!(self.saves, Saves::Fail | Saves::FailOnce) {
                if self.saves == Saves::FailOnce {
                    self.saves = Saves::Work;
                }
                return Err(PersistError::Full);
            }
            let RecordRef::Signers(list) = self.nodes[node].core.record(key) else {
                panic!("another record");
            };
            self.disk[node] = *list;
        }
        Ok(())
    }

    /// The save that waits for longest is on the disk, and its node is told or not.
    pub fn finish_save(&mut self, tell: bool) {
        let (node, token, key) = self.held.remove(0);
        let result = self.saved(node, key);
        if tell {
            self.give(node, Event::Persisted { token, result });
        }
    }

    pub fn run(&mut self, time: Duration) {
        let end = self.nodes[0].now + time;
        for _ in 0..20_000 {
            for i in 0..2 {
                let actions = self.nodes[i].handle(Event::Tick);
                self.follow(i, actions);
                while {
                    let node = &mut self.nodes[i];
                    let more = node.core.work(node.now, &mut node.out);
                    let actions = node.out.iter().collect();
                    node.out.clear();
                    self.follow(i, actions);
                    more
                } {}
            }
            let next = self
                .nodes
                .iter()
                .filter_map(|node| node.core.next_deadline());
            let now = self.nodes[0].now;
            let next = next.min().unwrap_or(end).max(now);
            if next >= end {
                for node in &mut self.nodes {
                    node.now = end.max(now);
                }
                return;
            }
            for node in &mut self.nodes {
                node.now = next;
            }
        }
        panic!("there is always something to do");
    }

    pub fn run_secs(&mut self, secs: u64) {
        self.run(Duration::from_secs(secs));
    }

    pub fn send(&mut self, from: usize, body: Body<'_>) {
        let to = *self.keys[1 - from].public();
        self.give(
            from,
            Event::Send(SendRequest {
                token: SendToken(self.air.len() as u32),
                from: ENDPOINT,
                to: Destination::Contact(to),
                body,
                options: SendOptions::default(),
            }),
        );
    }

    /// Node 1 hears a packet that somebody has made who knows the secret of both.
    pub fn forge(&mut self, kind: PayloadType, plain: &[u8]) {
        self.forge_to(1, kind, plain);
    }

    pub fn forge_to(&mut self, to: usize, kind: PayloadType, plain: &[u8]) {
        let payload = sealed(&self.keys[1 - to], self.keys[to].public(), plain);
        self.hear_payload(to, kind, &payload);
    }

    pub fn hear_payload(&mut self, to: usize, kind: PayloadType, payload: &[u8]) {
        let packet = Packet {
            route: Route::Direct,
            payload_type: kind,
            path: PathRef::empty(PathHashSize::One),
            payload,
        };
        let mut frame = [0; 255];
        let len = packet.write(&mut frame).unwrap();
        self.hear(to, &frame[..len]);
    }

    pub fn hear(&mut self, node: usize, frame: &[u8]) {
        let actions = self.nodes[node].hear(frame);
        self.follow(node, actions);
        self.run(Duration::from_millis(900));
    }

    pub fn take(&mut self, node: usize) -> Vec<Seen> {
        core::mem::take(&mut self.seen[node])
    }

    /// The messages that node 1 has delivered since the last time.
    pub fn got(&mut self) -> Vec<Got> {
        let seen = self.take(1).into_iter();
        seen.filter_map(|seen| match seen {
            Seen::Got(got) => Some(got),
            _ => None,
        })
        .collect()
    }

    /// The answers that a node has sent since the last time, as the other one reads them.
    pub fn answers(&mut self, of: usize) -> Vec<(u32, Status, Vec<u8>, bool)> {
        let air = core::mem::take(&mut self.air);
        let secret = self.keys[0].exchange(self.keys[1].public()).unwrap();
        let mut found = vec![];
        for (_, frame) in air.iter().filter(|(from, _)| *from == of) {
            let packet = Packet::parse(frame).unwrap();
            let kind = packet.payload_type;
            if !matches!(kind, PayloadType::Path | PayloadType::Response) {
                continue;
            }
            let data = opened(&secret, &packet);
            let data = match kind {
                PayloadType::Path => match PathReturn::parse(&data).unwrap().response() {
                    Some(data) => data,
                    None => continue,
                },
                _ => &data,
            };
            if let Some(reply) = Reply::parse(data) {
                found.push((reply.tag, reply.status, reply.data.to_vec(), reply.more));
            }
        }
        found
    }

    pub fn statuses(&mut self, of: usize) -> Vec<Status> {
        let answers = self.answers(of).into_iter();
        answers.map(|(_, status, ..)| status).collect()
    }

    /// A request of node 0 that arrives now.
    pub fn request<'a>(&self, tag: u32, data: &'a [u8]) -> Request<'a> {
        Request {
            tag,
            port: PORT,
            want_reply: false,
            from_greater: is_greater(self.keys[0].public(), self.keys[1].public()),
            number: None,
            data,
        }
    }

    pub fn forge_request(&mut self, request: &Request<'_>) {
        let plain = request.encode().unwrap();
        self.forge(PayloadType::Req, plain.as_slice());
    }

    pub fn reply(&mut self, to: ReplyHandle, bytes: &[u8]) {
        self.give(1, Event::Reply(ReplyRequest { to, bytes }));
    }

    pub fn pending(&mut self, node: usize) -> usize {
        let node = &mut self.nodes[node];
        let count = |ctx: &mut Ctx<'_, '_>| {
            let rows = ctx.m.app.pending.rows();
            rows.values().iter().flatten().count()
        };
        node.with(count).0
    }
}

pub(crate) fn opened(secret: &SharedSecret, packet: &Packet<'_>) -> Vec<u8> {
    let sealed = amigo_proto::Addressed::parse(packet.payload)
        .unwrap()
        .sealed;
    let mut plain = PlainBuf::new();
    let opened = crate::crypto::open(secret, &sealed, &mut plain);
    assert!(matches!(opened, crate::crypto::Opened::Plain(_)));
    plain.as_slice().to_vec()
}

fn start(own: &IdentityKeys, other: &PublicKey) -> Node {
    let mut state = boot();
    state.keys = [Some(own.clone()), Some(keys(99))];
    state.settings.tx_delay_factor = 0.0;
    let mut node = Node::new(state);
    let mut contact = ContactEntry::new(*other, NodeType::CHAT, EpochSecs(0));
    contact.secret = Some(own.exchange(other).unwrap());
    node.with(|ctx| ctx.contacts.insert(contact).unwrap());
    node
}

fn read(core: &crate::core::Core<'_>, slot: RxSlot) -> Seen {
    let delivery = core.delivery(slot);
    let (port, bytes) = match delivery.body {
        DeliveryBody::Port { port, bytes } => (Some(port), bytes),
        DeliveryBody::Text(bytes) => (None, bytes),
        DeliveryBody::Response { bytes, more, .. } => {
            return Seen::Answer {
                bytes: bytes.to_vec(),
                more,
            };
        }
        other => panic!("{other:?}"),
    };
    Seen::Got(Got {
        trust: delivery.trust,
        port,
        bytes: bytes.to_vec(),
        reply: delivery.reply,
        admin: delivery.admin_session,
    })
}

fn data(bytes: &[u8]) -> Body<'_> {
    Body::Port {
        port: PORT,
        bytes,
        want_reply: false,
    }
}

fn question(bytes: &[u8]) -> Body<'_> {
    Body::Port {
        port: PORT,
        bytes,
        want_reply: true,
    }
}

const T: u32 = BUILD_TIME.0 + 1000;

// ---- Data ----

/// Both ways, because the direction bit is different.
#[test]
fn data_arrives_and_is_confirmed() {
    for n in [[1, 2], [2, 1]] {
        let mut pair = Pair::new(n);
        pair.send(0, data(b"21.5"));
        pair.run_secs(5);
        assert_eq!(pair.take(0), [Seen::Ended(Outcome::Delivered)]);
        let got = pair.got();
        let [got] = got.as_slice() else {
            panic!("{got:?}");
        };
        assert_eq!((got.trust, got.port), (Trust::Contact, Some(PORT)));
        assert_eq!((&got.bytes[..], got.reply), (&b"21.5"[..], None));
        assert_eq!(pair.pending(1), 0);
    }
}

#[test]
fn application_answers() {
    let mut pair = Pair::new([1, 2]);
    pair.send(0, question(b"how warm?"));
    pair.run_secs(2);
    let to = pair.got()[0].reply.unwrap();
    assert!(pair.nodes[1].core.awaits_reply(to));
    assert_eq!(pair.take(0), []);
    pair.reply(to, b"21.5");
    assert!(!pair.nodes[1].core.awaits_reply(to));
    pair.reply(to, b"again");
    pair.run_secs(20);
    let answer = Seen::Answer {
        bytes: b"21.5".to_vec(),
        more: false,
    };
    assert_eq!(pair.take(0), [answer]);
}

#[test]
fn silent_application_gives_received_after_its_time() {
    let mut pair = Pair::new([1, 2]);
    let request = Request {
        want_reply: true,
        ..pair.request(T, b"hello?")
    };
    pair.forge_request(&request);
    let to = pair.got()[0].reply.unwrap();
    pair.run_secs(6);
    assert_eq!(pair.statuses(1), []);
    assert!(pair.nodes[1].core.awaits_reply(to));
    pair.run_secs(3);
    assert_eq!(pair.statuses(1), [Status::Received]);
    assert!(!pair.nodes[1].core.awaits_reply(to));
    pair.reply(to, b"too late");
    pair.run_secs(2);
    assert_eq!(pair.statuses(1), []);
}

#[test]
fn long_answer_is_cut() {
    let mut pair = Pair::new([1, 2]);
    pair.send(0, question(b"all?"));
    pair.run_secs(2);
    let to = pair.got()[0].reply.unwrap();
    pair.reply(to, &[7; 200]);
    pair.run_secs(5);
    let answer = Seen::Answer {
        bytes: vec![7; to.limit.into()],
        more: true,
    };
    assert_eq!(pair.take(0), [answer]);
}

fn is_request(from: usize, packet: &Packet<'_>) -> bool {
    from == 0 && packet.payload_type == PayloadType::Req
}

#[test]
fn retry_delivers_once() {
    let mut pair = Pair::new([1, 2]);
    let mut requests = 0;
    // Only the answer to the third attempt arrives.
    pair.lost = Box::new(move |from, packet| {
        requests += usize::from(is_request(from, packet));
        from == 1 && requests < 3
    });
    pair.send(0, data(b"once"));
    pair.run_secs(90);
    assert_eq!(pair.take(0), [Seen::Ended(Outcome::Delivered)]);
    assert_eq!(pair.got().len(), 1);
    let sent = pair.air.iter();
    let attempts = sent.filter(|(from, frame)| is_request(*from, &Packet::parse(frame).unwrap()));
    assert_eq!(attempts.count(), 3);
}

#[test]
fn retry_repeats_reply() {
    let mut pair = Pair::new([1, 2]);
    let request = Request {
        want_reply: true,
        ..pair.request(T, b"ask")
    };
    pair.forge_request(&request);
    let to = pair.got()[0].reply.unwrap();
    let again = |pair: &mut Pair, attempt| {
        let mut plain = request.encode().unwrap();
        set_attempt(&mut plain, attempt);
        pair.forge(PayloadType::Req, plain.as_slice());
    };
    // There is no answer yet.
    again(&mut pair, 1);
    assert_eq!(pair.answers(1), []);
    pair.reply(to, b"42");
    pair.run_secs(1);
    let answer = (T, Status::Reply, b"42".to_vec(), false);
    assert_eq!(pair.answers(1), core::slice::from_ref(&answer));
    again(&mut pair, 2);
    assert_eq!(pair.answers(1), [answer]);
    assert_eq!(pair.got(), []);
}

fn set_attempt(plain: &mut PlainBuf, attempt: u8) {
    envelope::set_attempt(plain.as_mut_slice(), attempt);
}

#[test]
fn lost_reply_then_retry() {
    let mut pair = Pair::new([1, 2]);
    let mut answers = 0;
    pair.lost = Box::new(move |from, _| {
        answers += usize::from(from == 1);
        from == 1 && answers == 1
    });
    pair.send(0, question(b"ask"));
    pair.run_secs(2);
    let to = pair.got()[0].reply.unwrap();
    pair.reply(to, b"42");
    pair.run_secs(60);
    let answer = Seen::Answer {
        bytes: b"42".to_vec(),
        more: false,
    };
    assert_eq!(pair.take(0), [answer]);
    assert_eq!(pair.got(), []);
}

/// The answers are kept for the last four only. After that, a repeat is still not delivered.
#[test]
fn forgotten_answer_is_received() {
    let mut pair = Pair::new([1, 2]);
    for i in 0..5 {
        let request = pair.request(T + i, b"a");
        pair.forge_request(&request);
    }
    assert_eq!(pair.got().len(), 5);
    assert_eq!(pair.statuses(1).len(), 5);
    let mut plain = pair.request(T, b"a").encode().unwrap();
    set_attempt(&mut plain, 1);
    pair.forge(PayloadType::Req, plain.as_slice());
    assert_eq!(pair.statuses(1), [], "older than the last");
    // The cache does not survive a restart, and neither does it deliver twice.
    let forget = |ctx: &mut Ctx<'_, '_>| ctx.m.app.answered = [const { None }; PENDING_REPLIES];
    pair.nodes[1].with(forget);
    let mut plain = pair.request(T + 4, b"a").encode().unwrap();
    set_attempt(&mut plain, 1);
    pair.forge(PayloadType::Req, plain.as_slice());
    assert_eq!(pair.statuses(1), [Status::Received]);
    assert_eq!(pair.got(), []);
}

#[test]
fn statuses_of_ports() {
    let mut pair = Pair::new([1, 2]);
    let other = Port(21);
    let mut time = T;
    let mut ask = |pair: &mut Pair, port| {
        time += 1;
        let request = Request {
            port,
            ..pair.request(time, b"a")
        };
        pair.forge_request(&request);
        pair.statuses(1)
    };
    assert_eq!(ask(&mut pair, other), [Status::NoListener]);
    assert_eq!(ask(&mut pair, Port::ADMIN), [Status::Refused]);
    pair.listen(1, other, Some(1), true);
    assert_eq!(ask(&mut pair, other), [Status::Refused]);
    assert_eq!(pair.got(), []);
    for (room, signed_only) in [(None, false), (Some(0), false)] {
        pair.listen(1, other, room, signed_only);
        assert_eq!(ask(&mut pair, other), [Status::Received]);
        assert_eq!(pair.got().len(), 1);
    }
    pair.listen(1, other, None, true);
    assert_eq!(ask(&mut pair, other), [Status::NoListener]);
}

#[test]
fn refusals_end_a_send() {
    for (port, why) in [
        (Port(21), FailReason::NoListener),
        (Port(22), FailReason::Refused),
    ] {
        let mut pair = Pair::new([1, 2]);
        pair.listen(1, Port(22), Some(1), true);
        let body = Body::Port {
            port,
            bytes: b"a",
            want_reply: false,
        };
        pair.send(0, body);
        pair.run_secs(3);
        assert_eq!(pair.take(0), [Seen::Ended(Outcome::Failed(why))]);
    }
}

/// The fifth gets `Busy` and uses up nothing, so its repeat is delivered once there is room.
#[test]
fn four_answers_at_once() {
    let mut pair = Pair::new([1, 2]);
    let question = |pair: &Pair, i| Request {
        want_reply: true,
        ..pair.request(T + i, b"a")
    };
    for i in 0..4 {
        let request = question(&pair, i);
        pair.forge_request(&request);
    }
    let got = pair.got();
    assert_eq!((got.len(), pair.statuses(1)), (4, vec![]));
    let fifth = question(&pair, 4);
    pair.forge_request(&fifth);
    assert_eq!((pair.got(), pair.statuses(1)), (vec![], vec![Status::Busy]));
    pair.reply(got[0].reply.unwrap(), b"b");
    let mut plain = fifth.encode().unwrap();
    set_attempt(&mut plain, 1);
    pair.forge(PayloadType::Req, plain.as_slice());
    assert_eq!(pair.got().len(), 1);
}

#[test]
fn other_version_is_answered() {
    let mut pair = Pair::new([1, 2]);
    let mut plain = pair.request(T, b"a").encode().unwrap();
    plain.as_mut_slice()[7] |= 1 << 5;
    pair.forge(PayloadType::Req, plain.as_slice());
    assert_eq!(pair.statuses(1), [Status::BadVersion]);
    // One of ours that comes back is not answered, or two nodes could go on for ever.
    plain.as_mut_slice()[7] ^= 1 << 4;
    pair.forge(PayloadType::Req, plain.as_slice());
    assert_eq!(pair.statuses(1), []);
    // Of an unknown type, nothing is said, like MeshCore.
    let mut plain = pair.request(T + 1, b"a").encode().unwrap();
    plain.as_mut_slice()[4] = 0xC1;
    pair.forge(PayloadType::Req, plain.as_slice());
    assert_eq!((pair.got(), pair.statuses(1)), (vec![], vec![]));
}

// ---- Packets that come back ----

/// Exchanges the two addresses. It still opens, because both directions share a secret.
fn reflected(frame: &[u8]) -> Vec<u8> {
    let mut payload = Packet::parse(frame).unwrap().payload.to_vec();
    payload.swap(0, 1);
    payload
}

/// What node 0 sends comes back to it. `reboot` takes away its memory of what it sent.
fn sent_back(body: Body<'_>, kind: PayloadType, reboot: bool) -> Vec<Seen> {
    let mut found = vec![];
    for n in [[1, 2], [2, 1]] {
        let mut pair = Pair::new(n);
        pair.lost = Box::new(|_, _| true);
        pair.give(0, Event::TextListeners(true));
        pair.send(0, body);
        pair.run(Duration::from_millis(500));
        let frame = pair.air[0].1.clone();
        pair.take(0);
        if reboot {
            pair.reboot(0);
            pair.give(0, Event::TextListeners(true));
        }
        pair.listen(0, PORT, Some(4), false);
        pair.air.clear();
        pair.hear_payload(0, kind, &reflected(&frame));
        assert_eq!(pair.answers(0), []);
        found.extend(pair.take(0));
    }
    found
}

#[test]
fn reflected_request_dropped() {
    assert_eq!(sent_back(data(b"a"), PayloadType::Req, false), []);
}

#[test]
fn reflected_after_reboot_dropped() {
    assert_eq!(sent_back(data(b"a"), PayloadType::Req, true), []);
}

#[test]
fn reflected_text_dropped() {
    assert_eq!(sent_back(Body::Text(b"hi"), PayloadType::TxtMsg, false), []);
}

/// The type of a packet is not protected by its check.
#[test]
fn reflected_as_other_type_dropped() {
    for kind in [
        PayloadType::Response,
        PayloadType::TxtMsg,
        PayloadType::Path,
    ] {
        assert_eq!(sent_back(data(b"a"), kind, false), [], "{kind:?}");
    }
    assert_eq!(sent_back(Body::Text(b"hi"), PayloadType::Req, false), []);
}

// ---- Texts ----

#[test]
fn text_is_confirmed_if_somebody_reads_it() {
    for listens in [true, false] {
        let mut pair = Pair::new([1, 2]);
        pair.give(1, Event::TextListeners(listens));
        pair.send(0, Body::Text(b"hi"));
        pair.run_secs(60);
        let outcome = match listens {
            true => Outcome::Delivered,
            false => Outcome::Failed(FailReason::NoAck),
        };
        assert_eq!(pair.take(0), [Seen::Ended(outcome)]);
        let got: Vec<_> = pair.got().into_iter().map(|got| got.bytes).collect();
        assert_eq!(got, vec![b"hi".to_vec(); usize::from(listens)]);
    }
}

fn rx<'a>(frame: &'a [u8]) -> Rx<'a> {
    Rx {
        from: RxOrigin::Air(Link::LORA),
        to: Some(ENDPOINT),
        hash: packet_hash(&hash_input::packet(&Packet::parse(frame).unwrap())),
        flood: false,
        path: PathRef::empty(PathHashSize::One),
        region: None,
        share: false,
        snr: Db(0),
        rssi: Dbm::from_whole(-80),
        frame,
    }
}

/// A frame that is never looked at.
const FRAME: &[u8] = &[0x0A, 0, 1, 2, 3, 4, 5, 6];

fn contact_peer(pair: &mut Pair) -> Peer {
    let key = *pair.keys[0].public();
    let find = |ctx: &mut Ctx<'_, '_>| ctx.contacts.find(&key);
    Peer {
        key,
        contact: pair.nodes[1].with(find).0,
        client: None,
        own: None,
    }
}

fn give_admin(pair: &mut Pair, allowed: bool) -> Peer {
    let mut peer = contact_peer(pair);
    peer.client = pair.nodes[1]
        .with(|ctx| {
            let id = ctx.clients.pin(ENDPOINT, &peer.key).unwrap().slot();
            ctx.clients.get_mut(id).unwrap().permissions = Permissions(3);
            id
        })
        .0
        .into();
    assert_eq!(pair.nodes[1].cfg().settings().access.stock_admin, allowed);
    peer
}

#[test]
fn text_of_a_room_is_from_anybody_in_it() {
    let mut pair = Pair::new([1, 2]);
    pair.give(1, Event::TextListeners(true));
    let allowed = pair.nodes[1].cfg().settings().access.stock_admin;
    let peer = give_admin(&mut pair, allowed);
    let text = Text::parse(&[5, 0, 0, 0, 0, b'h', b'i']).unwrap();
    let signed = Text::parse(&[5, 0, 0, 0, 2 << 2, 1, 2, 3, 4, b'h', b'i']).unwrap();
    let mut take = |text: &Text<'_>, node_type| {
        let node = &mut pair.nodes[1];
        node.with(|ctx| {
            ctx.contacts
                .get_mut(peer.contact.unwrap())
                .unwrap()
                .node_type = node_type;
        });
        let (result, actions) = node.with(|ctx| on_text(ctx, &rx(FRAME), &peer, text));
        assert_eq!(result, TextResult::Accepted);
        let [Action::Deliver(slot)] = actions[..] else {
            panic!("{actions:?}");
        };
        let delivery = node.core.delivery(slot);
        let author = match delivery.body {
            DeliveryBody::RoomText { author, text } => {
                assert_eq!(text, b"hi");
                Some(author)
            }
            _ => None,
        };
        (delivery.trust, delivery.admin_session, author)
    };
    let chat = take(&text, NodeType::CHAT);
    assert_eq!(chat, (Trust::Contact, allowed, None));
    let room = (Trust::ChannelMember, false, None);
    assert_eq!(take(&text, NodeType::ROOM), room);
    for node_type in [NodeType::CHAT, NodeType::ROOM] {
        let passed_on = (Trust::ChannelMember, false, Some([1, 2, 3, 4]));
        assert_eq!(take(&signed, node_type), passed_on);
    }
}

#[test]
fn full_inbox_refuses_texts() {
    let mut pair = Pair::new([1, 2]);
    pair.give(1, Event::TextListeners(true));
    let peer = contact_peer(&mut pair);
    let text = Text::parse(&[5, 0, 0, 0, 0, b'h', b'i']).unwrap();
    let (results, _) =
        pair.nodes[1].with(|ctx| [(); 3].map(|()| on_text(ctx, &rx(FRAME), &peer, &text)));
    use TextResult::{Accepted, Refused};
    assert_eq!(results, [Accepted, Accepted, Refused]);
}

// ---- Channels ----

fn group_data(node: &mut Node, data_type: u16, data: &[u8]) -> (Option<Port>, Vec<u8>, Trust) {
    let message = GroupMessage::Data(GroupData { data_type, data });
    let channel = ChannelId(1);
    let (_, actions) = node.with(|ctx| on_group(ctx, &rx(FRAME), channel, &message));
    let [Action::Deliver(slot)] = actions[..] else {
        panic!("{actions:?}");
    };
    let delivery = node.core.delivery(slot);
    assert_eq!(delivery.addressing, Addressing::Channel(channel));
    let DeliveryBody::ChannelData { port, bytes, .. } = delivery.body else {
        panic!("{delivery:?}");
    };
    (port, bytes.to_vec(), delivery.trust)
}

fn channel_bytes(node: &mut Node, data_type: u16, port: Option<Port>, bytes: &[u8]) -> Vec<u8> {
    let request = SendRequest {
        token: SendToken(1),
        from: ENDPOINT,
        to: Destination::Channel(ChannelId(1)),
        body: Body::ChannelData {
            data_type,
            port,
            bytes,
        },
        options: SendOptions::default(),
    };
    let encoded = node.with(|ctx| encode(ctx, &request)).0.unwrap();
    assert_eq!(encoded.kind, PayloadType::GrpData);
    encoded.data.as_slice().to_vec()
}

#[test]
fn identical_channel_data_arrives_twice() {
    let mut pair = Pair::new([1, 2]);
    let mut send = |bytes| channel_bytes(&mut pair.nodes[0], PORT_DATA_TYPE, Some(PORT), bytes);
    let (first, second) = (send(b"21.5"), send(b"21.5"));
    assert_ne!(first, second, "relays would take it for a copy");
    for bytes in [first, second] {
        let data = GroupData::parse(&bytes).unwrap();
        let got = group_data(&mut pair.nodes[1], data.data_type, data.data);
        let expected = (Some(PORT), b"21.5".to_vec(), Trust::ChannelMember);
        assert_eq!(got, expected);
        pair.run(Duration::from_millis(1));
    }
}

/// A counter begins anywhere, so two nodes that measure the same do not make the same packet.
#[test]
fn two_senders_same_reading() {
    let mut nodes = [1, 2].map(|n| {
        Node::new({
            let mut state = boot();
            state.keys = [Some(keys(n)), None];
            state
        })
    });
    nodes[1].with(|ctx| ctx.rng.next_u32());
    let mut bytes = nodes
        .iter_mut()
        .map(|node| channel_bytes(node, PORT_DATA_TYPE, Some(PORT), b"21.5"));
    assert_ne!(bytes.next(), bytes.next());
}

#[test]
fn channel_data_of_other_programs_stays_as_it_is() {
    let mut pair = Pair::new([1, 2]);
    let node = &mut pair.nodes[1];
    let trust = Trust::ChannelMember;
    // The same bytes with another type, and bytes of our type that are no envelope.
    let ours = [0, 20, 0, 1, 2, 3, 4, b'x'];
    for (data_type, data) in [(0x1234, &ours[..]), (PORT_DATA_TYPE, &[9, 9])] {
        let got = group_data(node, data_type, data);
        assert_eq!(got, (None, data.to_vec(), trust));
        node.handle(Event::Tick);
    }
    let plain = channel_bytes(node, 0x1234, None, &[1; 165]);
    assert_eq!(GroupData::parse(&plain).unwrap().data, [1; 165]);
}

#[test]
fn sender_of_a_channel_text_is_a_claim() {
    let mut pair = Pair::new([1, 2]);
    let node = &mut pair.nodes[1];
    for (text, name, rest) in [
        (&b"Bob: hi"[..], Sender::Claimed(b"Bob"), &b"hi"[..]),
        (b"hi", Sender::Unknown, b"hi"),
    ] {
        let data = [&[1, 0, 0, 0, 0], text].concat();
        let message = GroupMessage::Text(GroupText::parse(&data).unwrap());
        let (_, actions) = node.with(|ctx| on_group(ctx, &rx(FRAME), ChannelId(0), &message));
        let [Action::Deliver(slot)] = actions[..] else {
            panic!("{actions:?}");
        };
        let delivery = node.core.delivery(slot);
        assert_eq!(
            (delivery.from, delivery.body),
            (name, DeliveryBody::Text(rest))
        );
        assert_eq!(delivery.trust, Trust::ChannelMember);
        assert_eq!(delivery.reply, None);
    }
}

// ---- Limits ----

#[test]
fn too_long_or_not_allowed_uses_up_nothing() {
    let mut pair = Pair::new([1, 2]);
    let contact = Destination::Contact(*pair.keys[1].public());
    let channel = Destination::Channel(ChannelId(0));
    let port = |port, bytes| Body::Port {
        port: Port(port),
        bytes,
        want_reply: false,
    };
    let signed = |port, bytes| Body::Signed {
        port: Port(port),
        bytes,
        want_reply: false,
    };
    let group = |data_type, port, bytes| Body::ChannelData {
        data_type,
        port,
        bytes,
    };
    use FailReason::{NotAllowed, Refused, TooLarge};
    let bytes = &[0; 170];
    let cases = [
        (contact, port(20, &bytes[..159]), TooLarge),
        (contact, signed(20, &bytes[..91]), TooLarge),
        (
            channel,
            group(PORT_DATA_TYPE, Some(PORT), &bytes[..159]),
            TooLarge,
        ),
        (channel, group(5, None, &bytes[..166]), TooLarge),
        (contact, port(15, b"a"), NotAllowed),
        (contact, signed(1, b"a"), NotAllowed),
        (contact, port(0, b"a"), Refused),
        (channel, group(5, Some(PORT), b"a"), NotAllowed),
    ];
    let mut encode = |to, body| {
        let request = SendRequest {
            token: SendToken(1),
            from: ENDPOINT,
            to,
            body,
            options: SendOptions::default(),
        };
        pair.nodes[0].with(|ctx| encode(ctx, &request)).0
    };
    let tag = |encoded: Encoded| encoded.data.as_slice()[..4].to_vec();
    let first = tag(encode(contact, port(20, &bytes[..158])).unwrap());
    for (to, body, why) in cases {
        assert_eq!(encode(to, body).err(), Some(why), "{body:?}");
    }
    let next = tag(encode(contact, signed(20, &bytes[..90])).unwrap());
    let number = |tag: Vec<u8>| u32::from_le_bytes(tag.try_into().unwrap());
    assert_eq!(number(next), number(first) + 1);
}

#[test]
fn state_is_small() {
    std::println!("app::State: {} bytes", size_of::<State>());
    std::println!("signer::State: {} bytes", size_of::<signer::State>());
    assert!(size_of::<State>() <= 1_600);
    assert!(size_of::<signer::State>() <= 1_600);
}

/// As after a restart.
pub(crate) fn forget_answers(ctx: &mut Ctx<'_, '_>) {
    ctx.m.app.answered = [const { None }; PENDING_REPLIES];
}

// ---- The way back ----

/// An answer can come long after its request. It still goes out in the region and with the path
/// that MeshCore would have chosen at once.
#[test]
fn late_answers_keep_their_region() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Sent {
        Allowed,
        Denied,
        Unknown,
        CodeZero,
        NoCode,
        Direct,
    }
    use Sent::*;
    for identity in IdentitySlot::ALL {
        for sent in [Allowed, Denied, Unknown, CodeZero, NoCode, Direct] {
            let mut pair = Pair::new([1, 2]);
            let node = &mut pair.nodes[1];
            let now = node.now;
            *node = Node::new(crate::core::tests::relaying());
            node.now = now;
            pair.listen(1, PORT, Some(4), false);
            let sender = keys(3);
            let node = &mut pair.nodes[1];
            let ours = *node.core.public_key(identity).unwrap();
            node.with(|ctx| {
                // A signer has such a row, with each of our identities.
                let id = ctx.clients.pin(identity, sender.public()).unwrap().slot();
                let secret = sender.exchange(&ours).unwrap();
                ctx.clients.get_mut(id).unwrap().secret = Some(secret);
                let parent = RegionId::WILDCARD;
                for name in ["home", "base"] {
                    crate::change::region(ctx, RegionEdit::Put { name, parent }).unwrap();
                }
            });
            let [home, base] = ["home", "base"].map(|name| node.core.region(name).unwrap());
            let (_, actions) = node.with(|ctx| {
                let base = Some(RegionChoice::Named(base));
                crate::change::save_regions(ctx, base, Origin::Usb).unwrap();
            });
            pair.follow(1, actions);
            let node = &mut pair.nodes[1];
            assert_eq!(node.core.regions().meta().default, Some(base));
            let request = Request {
                tag: T,
                port: PORT,
                want_reply: true,
                from_greater: is_greater(sender.public(), &ours),
                number: None,
                data: b"a",
            };
            let plain = request.encode().unwrap();
            let payload = sealed(&sender, &ours, plain.as_slice());
            let in_home = node
                .core
                .regions()
                .flood_route(RegionChoice::Named(home), PayloadType::Req, &payload)
                .unwrap();
            node.with(|ctx| {
                let edit = RegionEdit::AllowFloods(home, sent != Denied);
                crate::change::region(ctx, edit).unwrap();
            });
            let route = match sent {
                Allowed | Denied => in_home,
                Unknown => Route::TransportFlood([TransportCode([9, 9]), TransportCode([0; 2])]),
                CodeZero => Route::TransportFlood([TransportCode([0; 2]); 2]),
                NoCode => Route::Flood,
                Direct => Route::Direct,
            };
            let hops = [1, 2];
            let path = match sent {
                Direct => PathRef::empty(PathHashSize::One),
                _ => PathRef::parse(2, &hops).unwrap(),
            };
            let packet = Packet {
                route,
                payload_type: PayloadType::Req,
                path,
                payload: &payload,
            };
            let mut frame = [0; 255];
            let len = packet.write(&mut frame).unwrap();
            pair.hear(1, &frame[..len]);
            let got = pair.got();
            let what = (identity, sent);
            let to = got
                .first()
                .unwrap_or_else(|| panic!("{what:?}"))
                .reply
                .unwrap();
            let expected = match (identity, sent) {
                (IdentitySlot::Endpoint, _) => RegionChoice::Default,
                (IdentitySlot::Relay, Allowed) => RegionChoice::Named(home),
                (IdentitySlot::Relay, CodeZero | NoCode) => RegionChoice::None,
                (IdentitySlot::Relay, _) => RegionChoice::Default,
            };
            let row = pair.nodes[1]
                .with(|ctx| pending(ctx, to.row).cloned().unwrap())
                .0;
            assert_eq!(row.region, expected, "{what:?}");

            pair.run_secs(5);
            pair.air.clear();
            pair.reply(to, b"late");
            pair.run_secs(2);
            let answers: Vec<_> = pair.air.iter().filter(|(from, _)| *from == 1).collect();
            let [(_, frame)] = answers[..] else {
                panic!("{what:?}: {answers:?}");
            };
            let answer = Packet::parse(frame).unwrap();
            let regions = pair.nodes[1].core.regions();
            let route = regions.flood_route(expected, answer.payload_type, answer.payload);
            assert_eq!(Some(answer.route), route, "{what:?}");
            let secret = sender.exchange(&ours).unwrap();
            let data = opened(&secret, &answer);
            if sent == Direct {
                assert_eq!(answer.payload_type, PayloadType::Response, "{what:?}");
            } else {
                let data = PathReturn::parse(&data).unwrap();
                assert_eq!(data.path.as_bytes(), hops, "{what:?}");
            }
        }
    }
}
