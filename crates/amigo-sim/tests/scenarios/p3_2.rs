//! Sending to contacts: MeshCore's companion and ours write to each other.
//!
//! MeshCore's companion leaves it to the phone to try again, so [`Mail`] does that for it, by the same rules
//! as our core: three times along a known path and then once by a flood, or else three times by a flood.

use std::collections::BTreeMap;

use amigo_core::config::{EndpointKind, Profile};
use amigo_core::event::{Body, Destination, SendOptions, SendRequest};
use amigo_core::settings::RelayMode;
use amigo_core::types::{ContactEntry, EpochSecs, IdentityKeys, IdentitySlot, SendToken};
use amigo_proto::{NodeType, Packet, PayloadType, PublicKey};
use amigo_radio::{Dbm, Duration, Instant};
use amigo_sim::app::{Event, console_expect, key_of};
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::{App, Check, NodeId, Stock, World, millis, secs};
use amigo_stock::Version;
use sha2::{Digest, Sha256};

const V: Version = Version::Current;

/// As MeshCore's programs have it here. With more, ours would win each collision.
const STOCK_POWER: Dbm = Dbm::from_whole(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Stock,
    Ours,
}

/// Who writes, and who receives.
///
/// Ours does not receive yet: it does not hand texts to applications so far, and it confirms only what it
/// has handed over.
const ENDS: &[[Kind; 2]] = &[[Kind::Stock, Kind::Stock], [Kind::Ours, Kind::Stock]];

struct Person {
    node: NodeId,
    key: PublicKey,
    /// Only MeshCore's has one.
    app: Option<App>,
    /// The letter that its app has sent last.
    last: usize,
}

struct Letter {
    from: usize,
    to: usize,
    text: String,
    time: u32,
    /// `None` until it is known.
    confirmed: Option<bool>,
    outcome: String,
    // For the app only.
    attempts: u8,
    most: u8,
    acks: Vec<[u8; 4]>,
    due: Option<Instant>,
}

/// Counts the frames by sender, type, and whether they are floods.
type Frames = BTreeMap<(String, String, bool), usize>;

/// Says which frames are lost.
type Lost = Box<dyn FnMut(&str, &Packet<'_>) -> bool>;

/// The people, and what they write.
struct Mail {
    people: Vec<Person>,
    links: Vec<(NodeId, NodeId)>,
    letters: Vec<Letter>,
    /// Who was told of which text.
    read: Vec<(usize, String)>,
    lost: Option<Lost>,
    frames: Frames,
}

fn our_keys(i: usize) -> IdentityKeys {
    let mut private = [0x40; 64];
    private[2] = i as u8;
    IdentityKeys::from_private(&private).unwrap()
}

fn companion(hash_size: u8) -> CoreNode {
    CoreNode::companion().settings(|s| {
        s.path_hash_mode = hash_size - 1;
        s.tx_power = STOCK_POWER;
    })
}

/// The frame of the companion protocol, without path and position
/// (`examples/companion_radio/MyMesh.cpp:194-218`).
fn add_contact(w: &mut World, app: App, key: &PublicKey, kind: NodeType) {
    const NO_PATH: u8 = 0xFF;
    let frame = [
        &[9],
        &key.0[..],
        &[kind.bits(), 0, NO_PATH],
        &[0; 64 + 32 + 4],
    ]
    .concat();
    app.send(w, &frame);
}

impl Mail {
    /// People who know each other's keys, but no paths. Their names are `P0`, `P1` and so on.
    fn new(w: &mut World, kinds: &[Kind], hash_size: u8) -> Mail {
        Mail::with(w, kinds, || companion(hash_size))
    }

    fn with(w: &mut World, kinds: &[Kind], ours: impl Fn() -> CoreNode) -> Mail {
        let name = |i: usize| format!("P{i}");
        // MeshCore's first, because ours has to know their keys when it starts.
        let mut nodes = vec![None; kinds.len()];
        let mut keys: Vec<_> = (0..kinds.len()).map(|i| *our_keys(i).public()).collect();
        for i in (0..kinds.len()).filter(|i| kinds[*i] == Kind::Stock) {
            let node = w.add(&name(i), (0, 0), Stock::companion(V));
            (nodes[i], keys[i]) = (Some(node), key_of(w, node));
        }
        let people = (0..kinds.len()).map(|i| {
            let node = nodes[i].unwrap_or_else(|| {
                let mut ours = ours().key(IdentitySlot::Endpoint, our_keys(i));
                for key in keys.iter().filter(|key| **key != keys[i]) {
                    ours = ours.contact(ContactEntry::new(*key, NodeType::CHAT, EpochSecs(0)));
                }
                w.add(&name(i), (0, 0), ours)
            });
            Person {
                node,
                key: keys[i],
                app: None,
                last: 0,
            }
        });
        Mail {
            people: people.collect(),
            links: Vec::new(),
            letters: Vec::new(),
            read: Vec::new(),
            lost: None,
            frames: Frames::new(),
        }
    }

    /// Joins the nodes, opens the apps, and waits until every node has started.
    fn open(&mut self, w: &mut World, links: &[(NodeId, NodeId)], hash_size: u8) {
        w.only_links(links);
        self.links = links.to_vec();
        w.run_for(secs(3));
        let keys: Vec<_> = self.people.iter().map(|person| person.key).collect();
        for (i, person) in self.people.iter_mut().enumerate() {
            if person.key == *our_keys(i).public() {
                continue;
            }
            let app = App::open(w, person.node);
            app.set_path_hash_size(w, hash_size);
            for key in keys.iter().filter(|key| **key != person.key) {
                add_contact(w, app, key, NodeType::CHAT);
            }
            person.app = Some(app);
        }
        // MeshCore's repeaters send an advert 16 s after their start.
        w.run_for(secs(60));
        w.take_sent();
        for person in &self.people {
            w.take_app(person.node);
        }
    }

    fn node(&self, i: usize) -> NodeId {
        self.people[i].node
    }

    /// Returns its number.
    fn write(&mut self, w: &mut World, from: usize, to: usize, text: &str) -> usize {
        let letter = self.letters.len();
        self.letters.push(Letter {
            from,
            to,
            text: text.to_owned(),
            time: w.unix_time(),
            confirmed: None,
            outcome: String::new(),
            attempts: 0,
            most: 0,
            acks: Vec::new(),
            due: None,
        });
        if self.people[from].app.is_some() {
            self.attempt(w, letter);
        } else {
            let request = SendRequest {
                token: SendToken(letter as u32),
                from: IdentitySlot::Endpoint,
                to: Destination::Contact(self.people[to].key),
                body: Body::Text(text.as_bytes()),
                options: SendOptions::default(),
            };
            CoreNode::give(w, self.node(from), amigo_core::Event::Send(request));
        }
        letter
    }

    /// The app sends a letter, once more or for the first time.
    fn attempt(&mut self, w: &mut World, id: usize) {
        let letter = &mut self.letters[id];
        letter.due = None;
        let to = self.people[letter.to].key;
        let person = &mut self.people[letter.from];
        let app = person.app.unwrap();
        if letter.attempts == 3 {
            app.reset_path(w, &to);
        }
        let (kind, time) = ([2, 0, letter.attempts], letter.time.to_le_bytes());
        let text = letter.text.as_bytes();
        let frame = [&kind, &time[..], &to.0[..6], text].concat();
        letter.attempts += 1;
        person.last = id;
        app.send(w, &frame);
        self.listen(w);
        assert!(self.letters[id].due.is_some(), "the companion refused it");
    }

    /// What the nodes have told their applications.
    fn listen(&mut self, w: &mut World) {
        for i in 0..self.people.len() {
            if self.people[i].app.is_none() {
                for (_, said) in CoreNode::said(w, self.node(i)) {
                    self.hear_ours(i, said);
                }
                continue;
            }
            for frame in w.take_app(self.node(i)) {
                self.hear_stock(i, frame.at, &frame.bytes);
            }
        }
    }

    fn hear_ours(&mut self, i: usize, said: Said) {
        match said {
            Said::Ended { token, outcome } => {
                let letter = &mut self.letters[token.0 as usize];
                assert_eq!(letter.confirmed, None, "two outcomes");
                letter.confirmed = Some(outcome == "Delivered");
                letter.outcome = outcome;
            }
            Said::Delivered { text, .. } => {
                self.read.push((i, String::from_utf8(text).unwrap()));
            }
            Said::Reply(text) => panic!("{text}"),
            Said::Edited { .. } => panic!("nothing was changed"),
        }
    }

    fn hear_stock(&mut self, i: usize, at: Instant, frame: &[u8]) {
        if let [6, flood, a, b, c, d, t0, t1, t2, t3] = *frame {
            let letter = &mut self.letters[self.people[i].last];
            let wait = u32::from_le_bytes([t0, t1, t2, t3]);
            letter.acks.push([a, b, c, d]);
            letter.due = Some(at + millis(wait.into()));
            if letter.attempts == 1 {
                letter.most = if flood == 1 { 3 } else { 4 };
            }
            return;
        }
        match Event::parse(frame) {
            Event::Confirmed(ack) => {
                let mut mine = self.letters.iter_mut().filter(|letter| letter.from == i);
                if let Some(letter) = mine.find(|letter| letter.acks.contains(&ack)) {
                    (letter.confirmed, letter.due) = (Some(true), None);
                }
            }
            Event::Text { kind, text, .. } => {
                let author = if kind == 2 { 4 } else { 0 };
                let text = String::from_utf8(text[author..].to_vec()).unwrap();
                // The phone shows a text only once.
                if !self.read.contains(&(i, text.clone())) {
                    self.read.push((i, text));
                }
            }
            _ => {}
        }
    }

    /// Lets time pass, and the apps try again.
    fn run(&mut self, w: &mut World, time: Duration) {
        let end = w.now() + time;
        while w.now() < end {
            w.run_for(millis(20));
            self.look_at_frames(w);
            self.listen(w);
            for id in 0..self.letters.len() {
                let letter = &mut self.letters[id];
                if letter.due.is_none_or(|due| due > w.now()) {
                    continue;
                }
                if letter.attempts < letter.most {
                    self.attempt(w, id);
                } else {
                    (letter.confirmed, letter.due) = (Some(false), None);
                }
            }
        }
    }

    /// Until all letters have ended, and what follows from them has too.
    fn finish(&mut self, w: &mut World) {
        while self.letters.iter().any(|letter| letter.confirmed.is_none()) {
            self.run(w, secs(1));
        }
        self.run(w, secs(10));
    }

    /// Counts the frames that began since the last time, and stops those that are to be lost.
    fn look_at_frames(&mut self, w: &mut World) {
        for sent in w.take_sent() {
            let packet = Packet::parse(&sent.frame).unwrap();
            let name = w.name(sent.node).to_owned();
            if self.lost.as_mut().is_some_and(|lost| lost(&name, &packet)) {
                for (a, b) in &self.links {
                    if [*a, *b].contains(&sent.node) {
                        let other = if *a == sent.node { *b } else { *a };
                        w.cut_one_way(sent.node, other);
                        w.restore(sent.node, other);
                    }
                }
            }
            let kind = format!("{:?}", packet.payload_type);
            let key = (name, kind, packet.route.is_flood());
            *self.frames.entry(key).or_default() += 1;
        }
    }

    fn take_frames(&mut self) -> Frames {
        std::mem::take(&mut self.frames)
    }

    /// Writes a letter, and waits until all is quiet. Returns the frames that it took.
    fn exchange(&mut self, w: &mut World, from: usize, to: usize, text: &str) -> Frames {
        self.take_frames();
        let letter = self.write(w, from, to, text);
        self.finish(w);
        assert_eq!(self.letters[letter].confirmed, Some(true), "{text}");
        self.assert_read_once(to, text);
        self.take_frames()
    }

    fn assert_read_once(&self, by: usize, text: &str) {
        let read = self
            .read
            .iter()
            .filter(|(i, read)| (*i, &read[..]) == (by, text));
        assert_eq!(read.count(), 1, "{text}: {:?}", self.read);
    }
}

fn count(frames: &Frames, by: &str, kind: PayloadType, flood: bool) -> usize {
    let key = (by.to_owned(), format!("{kind:?}"), flood);
    frames.get(&key).copied().unwrap_or(0)
}

fn repeaters<const N: usize>(w: &mut World) -> [NodeId; N] {
    std::array::from_fn(|i| {
        // Not all at once, because each sends an advert soon after its start.
        let start = secs(5 * i as u64);
        w.add_later(start, &format!("R{i}"), (0, 0), Stock::repeater(V))
    })
}

/// Two people with two repeaters between them.
fn line(w: &mut World, ends: [Kind; 2], hash_size: u8) -> Mail {
    let mut mail = Mail::new(w, &ends, hash_size);
    let [r0, r1] = repeaters(w);
    let links = [(mail.node(0), r0), (r0, r1), (r1, mail.node(1))];
    mail.open(w, &links, hash_size);
    mail
}

/// The first text is a flood, and both learn their path from it. The next one goes along the path. Both
/// take the same frames as between two of MeshCore's companions.
#[test]
fn first_flood_then_direct() {
    for hash_size in 1..=3 {
        let mut by_stock = None;
        for ends in ENDS {
            let w = &mut World::new(1);
            let mut mail = line(w, *ends, hash_size);
            let first = mail.exchange(w, 0, 1, "one");
            let second = mail.exchange(w, 0, 1, "two");
            for name in ["P0", "R0", "R1"] {
                assert_eq!(
                    count(&first, name, PayloadType::TxtMsg, true),
                    1,
                    "{first:?}"
                );
                assert_eq!(
                    count(&second, name, PayloadType::TxtMsg, false),
                    1,
                    "{second:?}"
                );
            }
            assert!(second.keys().all(|(.., flood)| !flood), "{second:?}");
            let frames = (first, second);
            assert_eq!(by_stock.get_or_insert(frames.clone()), &frames, "{ends:?}");
            w.finish();
        }
    }
}

/// The relay on the path dies, and another one is there. Three attempts take the path, and the fourth is a
/// flood that finds the other way.
#[test]
fn relay_dies() {
    for ends in ENDS {
        let w = &mut World::new(1);
        let mut mail = Mail::new(w, ends, 1);
        let [r0, r1] = repeaters(w);
        let [a, b] = [mail.node(0), mail.node(1)];
        mail.open(w, &[(a, r0), (r0, b), (a, r1), (r1, b)], 1);
        w.cut(a, r1).cut(r1, b);
        mail.exchange(w, 0, 1, "one");
        w.cut(a, r0).cut(r0, b).restore(a, r1).restore(r1, b);

        let frames = mail.exchange(w, 0, 1, "two");
        assert_eq!(
            count(&frames, "P0", PayloadType::TxtMsg, false),
            3,
            "{ends:?}"
        );
        assert_eq!(
            count(&frames, "P0", PayloadType::TxtMsg, true),
            1,
            "{ends:?}"
        );
        let frames = mail.exchange(w, 0, 1, "three");
        assert_eq!(
            count(&frames, "P0", PayloadType::TxtMsg, false),
            1,
            "{ends:?}"
        );
        assert_eq!(
            count(&frames, "R1", PayloadType::TxtMsg, false),
            1,
            "{ends:?}"
        );
        assert!(
            frames.keys().all(|(.., flood)| !flood),
            "{ends:?} {frames:?}"
        );
        w.finish();
    }
}

/// Every second acknowledgement is lost. Each copy of a text is confirmed again, and read once.
#[test]
fn lost_acks() {
    for ends in ENDS {
        let w = &mut World::new(1);
        let mut mail = Mail::new(w, ends, 1);
        mail.open(w, &[(mail.node(0), mail.node(1))], 1);
        mail.exchange(w, 0, 1, "first");
        let mut acks = 0;
        mail.lost = Some(Box::new(move |from, packet| {
            let is_ack = from == "P1" && packet.payload_type == PayloadType::Ack;
            acks += usize::from(is_ack);
            is_ack && acks % 2 == 1
        }));
        for n in 0..8 {
            let frames = mail.exchange(w, 0, 1, &format!("text {n}"));
            assert_eq!(
                count(&frames, "P0", PayloadType::TxtMsg, false),
                2,
                "{ends:?}"
            );
            assert_eq!(count(&frames, "P1", PayloadType::Ack, false), 2, "{ends:?}");
        }
        w.finish();
    }
}

/// The receiver does not learn the path, so it confirms by a flood each time, until it is told the path
/// again.
#[test]
fn lost_reciprocal() {
    for ends in ENDS {
        let w = &mut World::new(1);
        let mut mail = Mail::new(w, ends, 1);
        let [relay] = repeaters(w);
        mail.open(w, &[(mail.node(0), relay), (relay, mail.node(1))], 1);
        let is_path = |from: &str, packet: &Packet<'_>| {
            from == "P0" && packet.payload_type == PayloadType::Path
        };
        mail.lost = Some(Box::new(is_path));
        let frames = mail.exchange(w, 0, 1, "one");
        assert_eq!(
            count(&frames, "P0", PayloadType::Path, false),
            1,
            "{ends:?}"
        );
        let by_flood = |frames: &Frames| {
            assert_eq!(
                count(frames, "P0", PayloadType::TxtMsg, false),
                1,
                "{ends:?}"
            );
            assert_eq!(count(frames, "P1", PayloadType::Ack, true), 1, "{ends:?}");
            assert_eq!(count(frames, "P0", PayloadType::Path, false), 1, "{ends:?}");
        };
        by_flood(&mail.exchange(w, 0, 1, "two"));
        mail.lost = None;
        by_flood(&mail.exchange(w, 0, 1, "three"));
        let frames = mail.exchange(w, 0, 1, "four");
        assert_eq!(count(&frames, "P1", PayloadType::Ack, false), 1, "{ends:?}");
        assert!(
            frames.keys().all(|(.., flood)| !flood),
            "{ends:?} {frames:?}"
        );
        w.finish();
    }
}

/// A room server sends its posts as signed texts, and stops after three without an acknowledgement.
#[test]
fn stock_room_push() {
    for [_, reader] in ENDS {
        let w = &mut World::new(1);
        let room = w.add("Room", (0, 0), Stock::room(V));
        let room_key = key_of(w, room);
        let mut mail = Mail::with(w, &[*reader], || {
            companion(1).contact(ContactEntry::new(room_key, NodeType::ROOM, EpochSecs(0)))
        });
        let node = mail.node(0);
        mail.open(w, &[(room, node)], 1);
        if let Some(app) = mail.people[0].app {
            add_contact(w, app, &room_key, NodeType::ROOM);
            app.log_in(w, &room_key, "password");
        } else {
            log_in(w, node, room_key);
        }
        w.run_for(secs(20));
        w.take_app(node);
        for n in 0..5 {
            console_expect(w, room, &format!("room.post post {n}"), "OK");
            mail.run(w, secs(40));
        }
        let posts: Vec<_> = mail.read.iter().map(|(_, text)| &text[..]).collect();
        assert_eq!(posts.len(), 5, "{posts:?}");
        assert!(
            (0..5).all(|n| posts[n].ends_with(&format!("post {n}"))),
            "{posts:?}"
        );
        let frames = mail.take_frames();
        assert_eq!(
            count(&frames, "Room", PayloadType::TxtMsg, false),
            5,
            "{frames:?}"
        );
        assert_eq!(
            count(&frames, "P0", PayloadType::Ack, false),
            5,
            "{frames:?}"
        );
        w.finish();
    }
}

fn log_in(w: &mut World, node: NodeId, room: PublicKey) {
    let request = SendRequest {
        token: SendToken(1000),
        from: IdentitySlot::Endpoint,
        to: Destination::Contact(room),
        body: Body::Login {
            password: b"password",
        },
        options: SendOptions::default(),
    };
    CoreNode::give(w, node, amigo_core::Event::Send(request));
}

/// Our node logs in to a room server, first by a flood and then along the path.
#[test]
fn login_to_stock_room() {
    let w = &mut World::new(1);
    let room = w.add("Room", (0, 0), Stock::room(V));
    let room_key = key_of(w, room);
    let contact = ContactEntry::new(room_key, NodeType::ROOM, EpochSecs(0));
    let node = w.add("P0", (0, 0), companion(1).contact(contact));
    w.only_links(&[(room, node)]);
    w.switch_off(
        Check::K3,
        "what the node delivers has no contents yet, so two answers look the same",
    );
    w.run_for(secs(60));
    for flood in [true, false] {
        w.take_sent();
        log_in(w, node, room_key);
        w.run_for(secs(20));
        let said = CoreNode::said(w, node);
        let replied = said
            .iter()
            .any(|(_, said)| matches!(said, Said::Ended { outcome, .. } if outcome == "Replied"));
        assert!(replied, "{said:?}");
        let login = w.sent().iter().find(|sent| sent.node == node).unwrap();
        assert_eq!(Packet::parse(&login.frame).unwrap().route.is_flood(), flood);
    }
    w.finish();
}

/// Two people without a path write to each other at the same moment.
#[test]
fn both_send_at_once() {
    for ends in ENDS.iter().filter(|[a, b]| ENDS.contains(&[*b, *a])) {
        let w = &mut World::new(1);
        let mut mail = line(w, *ends, 1);
        let letters = [mail.write(w, 0, 1, "ping"), mail.write(w, 1, 0, "pong")];
        mail.finish(w);
        for letter in letters {
            assert_eq!(mail.letters[letter].confirmed, Some(true), "{ends:?}");
        }
        mail.assert_read_once(1, "ping");
        mail.assert_read_once(0, "pong");
        for (from, to) in [(0, 1), (1, 0)] {
            let frames = mail.exchange(w, from, to, &format!("again, {from}"));
            assert!(
                frames.keys().all(|(.., flood)| !flood),
                "{ends:?} {frames:?}"
            );
        }
        w.finish();
    }
}

/// An application sends more at once than our node has room for. Half of the table takes them, and the node
/// goes on relaying.
#[test]
fn twenty_sends() {
    let w = &mut World::new(1);
    let kinds = [Kind::Ours, Kind::Stock, Kind::Stock];
    let mut mail = Mail::with(w, &kinds, || {
        CoreNode::new(Profile::Combined(EndpointKind::Chat)).settings(|s| {
            s.relay = RelayMode::On;
            s.tx_power = STOCK_POWER;
        })
    });
    let [ours, a, b] = [0, 1, 2].map(|i| mail.node(i));
    mail.open(w, &[(ours, a), (ours, b)], 1);
    let sent: Vec<usize> = (0..20)
        .map(|n| mail.write(w, 0, 1, &format!("text {n}")))
        .collect();
    let relayed = mail.write(w, 2, 1, "through it");
    mail.finish(w);
    assert_eq!(mail.letters[relayed].confirmed, Some(true));
    mail.assert_read_once(1, "through it");
    let outcomes: Vec<_> = sent
        .iter()
        .map(|id| &mail.letters[*id].outcome[..])
        .collect();
    assert_eq!(outcomes[..8], ["Delivered"; 8]);
    assert_eq!(outcomes[8..], ["Failed(QueueFull)"; 12]);
    for n in 0..8 {
        mail.assert_read_once(1, &format!("text {n}"));
    }
    w.finish();
}

/// Loses this part of the frames, by sender, type and number, so that runs can be compared.
fn lose(percent: u32, seed: u32) -> Lost {
    let mut counts = BTreeMap::new();
    Box::new(move |from, packet| {
        let kind = format!("{from} {:?}", packet.payload_type);
        let n: &mut u32 = counts.entry(kind.clone()).or_default();
        *n += 1;
        let hash = Sha256::digest(format!("{seed} {kind} {n}"));
        u32::from(hash[0]) * 100 < percent * 256
    })
}

/// When the same frames are lost, a text takes no more frames from our node than from MeshCore's companion.
#[test]
fn frames_for_each_text() {
    for percent in [0, 15, 30] {
        for seed in 1..=2 {
            let mut by_stock = None;
            for ends in ENDS {
                let w = &mut World::new(seed.into());
                let mut mail = line(w, *ends, 1);
                // Else each sends an advert every two minutes, which other packets collide with.
                for name in ["R0", "R1"] {
                    let node = w.find(name).unwrap();
                    console_expect(w, node, "set advert.interval 0", "OK");
                }
                mail.lost = Some(lose(percent, seed));
                for n in 0..20 {
                    mail.write(w, 0, 1, &format!("text {n}"));
                    mail.finish(w);
                }
                w.finish();
                let frames: usize = mail.take_frames().values().sum();
                let read = mail.read.len();
                println!("{percent}% lost, seed {seed}, {ends:?}: {frames} frames, {read} read");
                let (stock_frames, stock_read) = *by_stock.get_or_insert((frames, read));
                assert!(
                    frames * stock_read <= stock_frames * read,
                    "{percent}% lost, seed {seed}, {ends:?}"
                );
            }
        }
    }
}
