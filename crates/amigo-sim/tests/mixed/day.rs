//! Forty nodes at random places, and a day of normal traffic.
//!
//! Places, traffic, and which nodes are ours follow from the seed alone, so they are the same in every
//! arrangement. With a quarter of ours, these are also among the half.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use amigo_core::Event as CoreEvent;
use amigo_core::event::{Body, Destination, RouteChoice, SendOptions, SendRequest};
use amigo_core::types::{
    ChannelId, ChannelKeyLen, ChannelRow, ContactEntry, EpochSecs, IdentityKeys, IdentitySlot,
    SendToken, ShortStr,
};
use amigo_proto::{ChannelHash, NodeType, PublicKey, SharedSecret};
use amigo_radio::{Duration, Instant};
use amigo_sim::app::{Event, key_of};
use amigo_sim::compare::{Comparison, Outcome};
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::{App, NodeId, Stock, World, check_repeatable, millis, secs, stock_versions};
use amigo_stock::Version;
use sha2::{Digest, Sha256};

use crate::mesh::{POWER, Relay};
use crate::people::add_contact;
use crate::seeds;

const RELAYS: usize = 28;
const PEOPLE: usize = 12;
const NODES: usize = RELAYS + PEOPLE;

/// How far apart the nodes are, and what is sent.
#[derive(Clone, Copy, Debug)]
struct Traffic {
    /// Each node is at most this far from one of the relays before it, in metres.
    reach: u64,
    hours: u64,
    /// In each hour, by all people together.
    channel_texts: u64,
    texts: u64,
}

/// Each person also sends one advert a day.
#[derive(Clone, Copy, Debug)]
enum Act {
    ToChannel,
    To(usize),
    Advert,
}

/// When, by whom, and what, in the order of time.
type Plan = Vec<(Duration, usize, Act)>;

fn plan(w: &World, traffic: &Traffic) -> Plan {
    let mut stream = w.seed().stream("traffic");
    let time = traffic.hours * 3_600_000;
    let mut plan = Vec::new();
    for _ in 0..traffic.channel_texts * traffic.hours {
        let from = stream.below(PEOPLE as u64) as usize;
        plan.push((millis(stream.below(time)), from, Act::ToChannel));
    }
    for _ in 0..traffic.texts * traffic.hours {
        let from = stream.below(PEOPLE as u64) as usize;
        let to = (from + 1 + stream.below(PEOPLE as u64 - 1) as usize) % PEOPLE;
        plan.push((millis(stream.below(time)), from, Act::To(to)));
    }
    for from in 0..PEOPLE {
        plan.push((millis(stream.below(time)), from, Act::Advert));
    }
    plan.sort_by_key(|(at, ..)| *at);
    plan
}

/// The relays first, and each node in reach of one of them.
fn places(w: &World, reach: u64) -> Vec<(i32, i32)> {
    const CLOSEST: i64 = 200;
    let mut stream = w.seed().stream("places");
    let mut places: Vec<(i32, i32)> = vec![(0, 0)];
    while places.len() < NODES {
        let near = stream.below(places.len().min(RELAYS) as u64) as usize;
        let mut offset = || (stream.below(2 * reach + 1) as i64 - reach as i64) as i32;
        let place = (places[near].0 + offset(), places[near].1 + offset());
        let square = |other: &(i32, i32)| {
            let [x, y] = [place.0 - other.0, place.1 - other.1].map(i64::from);
            x * x + y * y
        };
        let all_far = places
            .iter()
            .all(|other| square(other) >= CLOSEST * CLOSEST);
        if all_far && square(&places[near]) <= (reach * reach) as i64 {
            places.push(place);
        }
    }
    places
}

/// Which nodes are ours, if there are so many.
fn ours(w: &World, count: usize) -> [bool; NODES] {
    let mut stream = w.seed().stream("ours");
    let mut order: Vec<usize> = (0..NODES).collect();
    for i in (1..NODES).rev() {
        order.swap(i, stream.below(i as u64 + 1) as usize);
    }
    let mut ours = [false; NODES];
    for i in &order[..count] {
        ours[*i] = true;
    }
    ours
}

/// One way to fill the places.
#[derive(Clone, Debug)]
struct Arrangement {
    name: String,
    /// How many nodes are ours.
    ours: usize,
    /// How often the programs of MeshCore's nodes run.
    step: Duration,
    /// Our repeaters relay a flood that they have refused, if a better copy of it comes.
    later_copy: bool,
}

impl Arrangement {
    fn of(ours: usize) -> Arrangement {
        Arrangement {
            name: format!("{} % ours", ours * 100 / NODES),
            ours,
            step: millis(10),
            later_copy: false,
        }
    }
}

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
    /// `None`: to the channel.
    to: Option<usize>,
    text: String,
    time: u32,
    written: Instant,
    /// Who has read it, and when first.
    read: BTreeMap<usize, Instant>,
    // For a phone with MeshCore's companion, which has to try again itself.
    attempts: u8,
    most: u8,
    acks: Vec<[u8; 4]>,
    due: Option<Instant>,
}

struct Town {
    people: Vec<Person>,
    letters: Vec<Letter>,
}

const SECRET: [u8; 16] = [7; 16];

/// A companion of ours that knows the others and the channel.
fn our_companion(i: usize, own: IdentityKeys, keys: &[PublicKey]) -> CoreNode {
    let mut secret = [0; 32];
    secret[..16].copy_from_slice(&SECRET);
    let mut node = CoreNode::companion()
        .settings(|s| {
            s.tx_power = POWER;
            s.identities[0].name = ShortStr::new(&format!("P{i}")).unwrap();
        })
        .key(IdentitySlot::Endpoint, own)
        .channel(ChannelRow {
            secret: SharedSecret(secret),
            key_len: ChannelKeyLen::Bytes16,
            hash: ChannelHash([Sha256::digest(SECRET)[0]]),
            name: ShortStr::new("test").unwrap(),
        });
    for key in keys
        .iter()
        .enumerate()
        .filter(|(j, _)| *j != i)
        .map(|(_, key)| key)
    {
        node = node.contact(ContactEntry::new(*key, NodeType::CHAT, EpochSecs(0)));
    }
    node
}

fn our_keys(i: usize) -> IdentityKeys {
    let mut private = [0x40; 64];
    private[2] = i as u8;
    IdentityKeys::from_private(&private).unwrap()
}

impl Town {
    fn new(
        w: &mut World,
        places: &[(i32, i32)],
        ours: &[bool],
        version: Version,
        step: Duration,
    ) -> Town {
        let mut nodes = [None; PEOPLE];
        let mut keys: Vec<_> = (0..PEOPLE).map(|i| *our_keys(i).public()).collect();
        // MeshCore's first, because ours has to know their keys when it starts.
        for i in (0..PEOPLE).filter(|i| !ours[*i]) {
            let node = w.add(
                &format!("P{i}"),
                places[i],
                Stock::companion(version).step(step),
            );
            (nodes[i], keys[i]) = (Some(node), key_of(w, node));
        }
        let people = (0..PEOPLE).map(|i| Person {
            node: nodes[i].unwrap_or_else(|| {
                let node = our_companion(i, our_keys(i), &keys);
                w.add(&format!("P{i}"), places[i], node)
            }),
            key: keys[i],
            app: None,
            last: 0,
        });
        let mut people: Vec<_> = people.collect();
        w.run_for(secs(1));
        for i in (0..PEOPLE).filter(|i| !ours[*i]) {
            let app = App::open(w, people[i].node);
            app.set_channel(w, 1, "test", &SECRET);
            for key in keys
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, key)| key)
            {
                add_contact(w, app, key, NodeType::CHAT);
            }
            people[i].app = Some(app);
        }
        Town {
            people,
            letters: Vec::new(),
        }
    }

    fn act(&mut self, w: &mut World, from: usize, act: Act) {
        let to = match act {
            Act::ToChannel => None,
            Act::To(to) => Some(to),
            Act::Advert => {
                match self.people[from].app {
                    Some(app) => app.advert(w, true),
                    None => {
                        let options = SendOptions {
                            route: RouteChoice::Flood,
                            ..SendOptions::default()
                        };
                        self.give(
                            w,
                            from,
                            usize::MAX,
                            Destination::Neighbours,
                            Body::Advert,
                            options,
                        );
                    }
                }
                return;
            }
        };
        let id = self.letters.len();
        // 20 to 69 bytes.
        let length = w.seed().stream(&format!("length {id}")).below(50) as usize;
        let text = format!(
            "#{id:05} {}",
            "a line of text, ".repeat(5).split_at(13 + length).0
        );
        self.letters.push(Letter {
            from,
            to,
            text: text.clone(),
            time: w.unix_time(),
            written: w.now(),
            read: BTreeMap::new(),
            attempts: 0,
            most: 0,
            acks: Vec::new(),
            due: None,
        });
        let person = &self.people[from];
        match (person.app, to) {
            (Some(app), None) => app.channel_text(w, 1, &text),
            (Some(_), Some(_)) => self.attempt(w, id),
            (None, _) => {
                let to = match to {
                    Some(to) => Destination::Contact(self.people[to].key),
                    None => Destination::Channel(ChannelId(0)),
                };
                let body = Body::Text(text.as_bytes());
                self.give(w, from, id, to, body, SendOptions::default());
            }
        }
    }

    fn give(
        &self,
        w: &mut World,
        from: usize,
        id: usize,
        to: Destination,
        body: Body<'_>,
        options: SendOptions<'_>,
    ) {
        let request = SendRequest {
            token: SendToken(id as u32),
            from: IdentitySlot::Endpoint,
            to,
            body,
            options,
        };
        CoreNode::give(w, self.people[from].node, CoreEvent::Send(request));
    }

    /// The phone asks MeshCore's companion to send a letter, for the first time or again. As ours does by
    /// itself: three times along the path and then as a flood, or three floods if there is no path.
    fn attempt(&mut self, w: &mut World, id: usize) {
        let letter = &mut self.letters[id];
        let to = self.people[letter.to.expect("one person")].key;
        let person = &mut self.people[letter.from];
        let app = person.app.expect("a companion of MeshCore");
        letter.due = None;
        if letter.attempts == 3 {
            app.reset_path(w, &to);
        }
        let head = [
            &[2, 0, letter.attempts],
            &letter.time.to_le_bytes()[..],
            &to.0[..6],
        ]
        .concat();
        letter.attempts += 1;
        person.last = id;
        app.send(w, &[&head, letter.text.as_bytes()].concat());
        // Until the companion has said how long to wait.
        w.run_for(millis(30));
        self.listen(w);
    }

    fn listen(&mut self, w: &mut World) {
        for i in 0..PEOPLE {
            let node = self.people[i].node;
            if self.people[i].app.is_none() {
                for (at, said) in CoreNode::said(w, node) {
                    if let Said::Delivered { text, .. } = said {
                        self.reads(i, at, &text);
                    }
                }
                continue;
            }
            for frame in w.take_app(node) {
                self.hear(i, frame.at, &frame.bytes);
            }
        }
    }

    /// A frame from MeshCore's companion to the phone.
    fn hear(&mut self, i: usize, at: Instant, frame: &[u8]) {
        if let [6, flood, a, b, c, d, t0, t1, t2, t3] = *frame {
            let letter = &mut self.letters[self.people[i].last];
            letter.acks.push([a, b, c, d]);
            let wait = u32::from_le_bytes([t0, t1, t2, t3]);
            letter.due = Some(at + millis(wait.into()));
            if letter.attempts == 1 {
                letter.most = if flood == 1 { 3 } else { 4 };
            }
            return;
        }
        match Event::parse(frame) {
            Event::Confirmed(ack) => {
                let mut own = self
                    .letters
                    .iter_mut()
                    .rev()
                    .filter(|letter| letter.from == i);
                if let Some(letter) = own.find(|letter| letter.acks.contains(&ack)) {
                    letter.due = None;
                }
            }
            Event::Text { text, .. } | Event::ChannelText { text, .. } => self.reads(i, at, &text),
            _ => {}
        }
    }

    fn reads(&mut self, i: usize, at: Instant, text: &[u8]) {
        let text = String::from_utf8_lossy(text);
        // "P3: #00012 a line of text", or without the name.
        let Some((_, rest)) = text.split_once('#') else {
            return;
        };
        let letter = &mut self.letters[rest[..5].parse::<usize>().unwrap()];
        assert!(text.ends_with(&letter.text) && letter.from != i);
        assert!(letter.to.is_none_or(|to| to == i));
        letter.read.entry(i).or_insert(at);
    }

    fn run_until(&mut self, w: &mut World, end: Instant) {
        while w.now() < end {
            w.run_until(end.min(w.now() + millis(500)));
            w.take_sent();
            self.listen(w);
            for id in 0..self.letters.len() {
                let letter = &mut self.letters[id];
                if letter.due.is_none_or(|due| due > w.now()) {
                    continue;
                }
                if letter.attempts < letter.most {
                    self.attempt(w, id);
                } else {
                    letter.due = None;
                }
            }
        }
    }
}

/// What came of the texts to the channel, and of those to one person. Both have the airtime of all nodes.
fn day(
    w: &mut World,
    traffic: &Traffic,
    arrangement: &Arrangement,
    version: Version,
) -> [Outcome; 2] {
    let Arrangement {
        step, later_copy, ..
    } = *arrangement;
    let places = places(w, traffic.reach);
    let ours = ours(w, arrangement.ours);
    let plan = plan(w, traffic);
    w.say(format!("{arrangement:?}, {version:?}, {traffic:?}"));
    let mut stream = w.seed().stream("starts");
    let relays: Vec<Relay> = (0..RELAYS)
        .map(|i| {
            let start = millis(stream.below(120_000));
            let name = format!("R{i}");
            let (node, ours) = if ours[i] {
                let node = CoreNode::repeater().settings(|s| {
                    s.tx_power = POWER;
                    s.relay_later_copy = later_copy;
                });
                let slot = Some(IdentitySlot::Relay);
                (w.add_later(start, &name, places[i], node), slot)
            } else {
                let node = Stock::repeater(version).step(step);
                (w.add_later(start, &name, places[i], node), None)
            };
            Relay { node, ours }
        })
        .collect();
    let mut town = Town::new(w, &places[RELAYS..], &ours[RELAYS..], version, step);
    w.run_until(Instant::from_micros(0) + secs(180));
    for relay in relays {
        w.run_for(millis(stream.below(10_000)));
        relay.expect(w, "set advert.interval 240", "OK");
        // Every 12 hours both are due. From MeshCore's repeater, two adverts of the same second are the same
        // packet, and the neighbours drop the flood as one that they have seen. Ours never uses a timestamp
        // twice. With the gap, both floods are relayed.
        w.run_for(secs(5));
        relay.expect(w, "set flood.advert.interval 12", "OK");
    }
    let start = Instant::from_micros(0) + secs(900);
    town.run_until(w, start);
    let (airtime, frames) = (w.stats().airtime, w.stats().frames);
    for (at, from, act) in plan {
        town.run_until(w, start + at);
        town.act(w, from, act);
    }
    town.run_until(w, start + secs(traffic.hours * 3600 + 300));
    w.finish();

    let stats = w.stats();
    let airtime = Duration::from_micros(stats.airtime.as_micros() - airtime.as_micros());
    let frames = stats.frames - frames;
    [true, false].map(|to_channel| {
        let letters = || town.letters.iter().filter(|l| l.to.is_none() == to_channel);
        let receivers = if to_channel { PEOPLE - 1 } else { 1 };
        Outcome {
            expected: (letters().count() * receivers) as u32,
            delays: letters()
                .flat_map(|letter| letter.read.values().map(|at| at.since(letter.written)))
                .collect(),
            airtime,
            frames,
        }
    })
}

/// Runs the jobs on half of the processors, and returns the results in their order.
fn in_parallel<J: Sync, T: Send>(jobs: &[J], run: impl Fn(&J) -> T + Sync) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let results: Vec<_> = jobs.iter().map(|_| Mutex::new(None)).collect();
    let workers = thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2));
    thread::scope(|scope| {
        for _ in 0..workers.min(jobs.len()) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(i) else { break };
                    *results[i].lock().unwrap() = Some(run(job));
                }
            });
        }
    });
    results
        .into_iter()
        .map(|result| result.into_inner().unwrap().unwrap())
        .collect()
}

/// Runs all arrangements with all seeds and prints the numbers. Returns the texts to the channel and those to
/// one person, each against the first arrangement.
fn compare(traffic: &Traffic, arrangements: &[Arrangement], version: Version) -> [Comparison; 2] {
    let seeds = seeds();
    let jobs: Vec<(&Arrangement, u64)> = arrangements
        .iter()
        .flat_map(|arrangement| seeds.iter().map(move |seed| (arrangement, *seed)))
        .collect();
    let results = in_parallel(&jobs, |(arrangement, seed)| {
        let result = Mutex::new(None);
        let scenario = |w: &mut World| {
            *result.lock().unwrap() = Some(day(w, traffic, arrangement, version));
        };
        if *seed == seeds[0] {
            check_repeatable(*seed, scenario);
        } else {
            scenario(&mut World::new(*seed));
        }
        result.into_inner().unwrap().unwrap()
    });
    [(0, "to the channel"), (1, "to one person")].map(|(kind, name)| {
        let mut comparison = Comparison::default();
        for (arrangement, runs) in arrangements.iter().zip(results.chunks(seeds.len())) {
            let numbers: Vec<u64> = (0..runs.len() as u64).collect();
            comparison.add(&arrangement.name, &numbers, |i| {
                runs[i as usize][kind].clone()
            });
        }
        println!("\nTexts {name}, {version:?}: {comparison}");
        println!("seed: delivered in %, airtime in s, for each of them");
        for (i, seed) in seeds.iter().enumerate() {
            let all = comparison.runs.iter().map(|runs| {
                let outcome = &runs.outcomes[i];
                let airtime = outcome.airtime.as_micros() as f64 / 1e6;
                format!("{:5.1} {airtime:7.0}", outcome.delivery() * 100.0)
            });
            println!("{seed:4}: {}", all.collect::<Vec<_>>().join(" | "));
        }
        comparison
    })
}

/// One seed alone cannot be judged, and runs for two hours only.
fn normal_traffic() -> Traffic {
    Traffic {
        reach: 3200,
        hours: if seeds().len() > 1 { 24 } else { 2 },
        channel_texts: 12,
        texts: 12,
    }
}

/// Ten, twenty and forty nodes of ours against none, by the rule in [`amigo_sim::compare`]. The texts to the
/// channel and those to one person are judged apart.
#[test]
fn forty_nodes_for_a_day() {
    let arrangements = [0, NODES / 4, NODES / 2, NODES].map(Arrangement::of);
    let comparisons: Vec<_> = stock_versions()
        .into_iter()
        .flat_map(|version| compare(&normal_traffic(), &arrangements, version))
        .collect();
    for comparison in comparisons {
        comparison.check();
    }
}

/// What the setting `relay_later_copy` does in the same mesh, with half of the nodes ours. This only prints
/// numbers, so it runs only when asked for:
///
/// ```text
/// AMIGO_SEEDS=30 AMIGO_STOCK=current,previous cargo test --release -p amigo-sim --all-features \
///     --test mixed -- --ignored --exact --nocapture day::report_on_later_copies
/// ```
#[test]
#[ignore = "a report, which passes whatever comes of it"]
fn report_on_later_copies() {
    let half = Arrangement::of(NODES / 2);
    let with = Arrangement {
        name: "50 %, later copies".to_owned(),
        later_copy: true,
        ..half.clone()
    };
    for version in stock_versions() {
        let arrangements = [Arrangement::of(0), half.clone(), with.clone()];
        for comparison in compare(&normal_traffic(), &arrangements, version) {
            let runs = comparison.runs[1..].to_vec();
            println!("\nThe setting alone: {}", Comparison { runs });
        }
    }
}

/// MeshCore's nodes run every 10 ms here, to save time. This compares them with nodes that run every
/// millisecond, in two hours of the same traffic. Nothing of ours is in it, so it runs only when asked for:
///
/// ```text
/// AMIGO_SEEDS=10 AMIGO_STOCK=current,previous cargo test --release -p amigo-sim --all-features \
///     --test mixed -- --ignored --exact --nocapture day::steps_of_ten_milliseconds_are_enough
/// ```
#[test]
#[ignore = "about the simulation, not about our nodes"]
fn steps_of_ten_milliseconds_are_enough() {
    let traffic = Traffic {
        hours: 2,
        ..normal_traffic()
    };
    let arrangements = [1, 10].map(|ms| Arrangement {
        name: format!("every {ms} ms"),
        step: millis(ms),
        ..Arrangement::of(0)
    });
    let comparisons: Vec<_> = stock_versions()
        .into_iter()
        .flat_map(|version| compare(&traffic, &arrangements, version))
        .collect();
    for comparison in comparisons {
        comparison.check();
    }
}
