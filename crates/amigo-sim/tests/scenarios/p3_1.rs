//! Relaying: the same runs with MeshCore's repeaters, with ours, and with both.

use amigo_proto::{Packet, PayloadType};
use amigo_radio::{Access, Dbm, Duration, Hertz, Instant, LoraParams, RadioConfig};
use amigo_sim::app::{Event, console_expect, key_of, set_regions};
use amigo_sim::core_node::CoreNode;
use amigo_sim::node::{AirEvent, Boot, Link, NodeOut, SimNode, TxTag};
use amigo_sim::{
    AirtimeRule, App, Check, Fault, Flooder, NodeId, Region, Regions, Rules, Sent, Stock, World,
    millis, secs,
};
use amigo_stock::{Functions, PacketSpec, Version};

/// Which of the relays are ours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Relays {
    Stock,
    /// Every second one, from the first.
    Mixed,
    Ours,
}

const ALL: [Relays; 3] = [Relays::Stock, Relays::Mixed, Relays::Ours];

impl Relays {
    fn is_ours(self, i: usize) -> bool {
        match self {
            Relays::Stock => false,
            Relays::Mixed => i.is_multiple_of(2),
            Relays::Ours => true,
        }
    }

    /// A repeater that starts a few seconds after the one before, because each of MeshCore's sends an
    /// advert soon after its start.
    fn add(self, w: &mut World, i: usize) -> NodeId {
        self.add_ours(w, i, CoreNode::repeater())
    }

    /// The same. `ours` is used if this one is ours.
    fn add_ours(self, w: &mut World, i: usize, ours: CoreNode) -> NodeId {
        let (start, name) = (secs(5 * i as u64), format!("R{i}"));
        if self.is_ours(i) {
            w.add_later(start, &name, (0, 0), ours)
        } else {
            w.add_later(start, &name, (0, 0), Stock::repeater(Version::Current))
        }
    }
}

fn companion(w: &mut World, name: &str) -> NodeId {
    w.add(name, (0, 0), Stock::companion(Version::Current))
}

fn open_with_channel(w: &mut World, node: NodeId) -> App {
    let app = App::open(w, node);
    app.set_channel(w, 1, "test", &[7; 16]);
    app
}

fn channel_texts(w: &mut World, app: App) -> Vec<String> {
    let events = app.events(w).into_iter();
    let texts = events.filter_map(|(_, event)| match event {
        Event::ChannelText { text, .. } => Some(String::from_utf8(text).unwrap()),
        _ => None,
    });
    texts.collect()
}

fn is_of(kind: PayloadType, frame: &[u8]) -> bool {
    Packet::parse(frame).unwrap().payload_type == kind
}

/// How many packets of this type each node has sent since the last time.
fn sent_by(w: &mut World, kind: PayloadType, nodes: &[NodeId]) -> Vec<usize> {
    let sent = w.take_sent();
    let count = |node: &NodeId| {
        let of_node = sent.iter().filter(|sent| sent.node == *node);
        of_node.filter(|sent| is_of(kind, &sent.frame)).count()
    };
    nodes.iter().map(count).collect()
}

/// A group text from the middle of five repeaters in a line reaches both ends, and each relay sends it
/// once.
#[test]
fn line_of_five_flood() {
    for relays in ALL {
        let w = &mut World::new(1);
        let line: Vec<NodeId> = (0..5).map(|i| relays.add(w, i)).collect();
        let people = ["Alice", "Bob", "Carol"].map(|name| companion(w, name));
        let mut links: Vec<_> = line.windows(2).map(|pair| (pair[0], pair[1])).collect();
        links.extend(people.into_iter().zip([line[0], line[2], line[4]]));
        w.only_links(&links);
        w.run_for(secs(3));
        let apps = people.map(|node| open_with_channel(w, node));
        w.run_for(secs(60));
        w.take_sent();

        apps[1].channel_text(w, 1, "hello");
        w.run_for(secs(30));
        for app in [apps[0], apps[2]] {
            assert_eq!(channel_texts(w, app), ["Bob: hello"], "{relays:?}");
        }
        assert_eq!(sent_by(w, PayloadType::GrpTxt, &line), [1; 5], "{relays:?}");
        w.finish();
    }
}

/// Two companions write to each other over three relays: the first text is a flood, and the next ones take
/// the path that came back.
#[test]
fn direct_path_mixed() {
    for relays in ALL {
        let w = &mut World::new(2);
        let line: Vec<NodeId> = (0..3).map(|i| relays.add(w, i)).collect();
        let people = ["Alice", "Bob"].map(|name| companion(w, name));
        let [alice, bob] = people;
        w.only_links(&[
            (alice, line[0]),
            (line[0], line[1]),
            (line[1], line[2]),
            (line[2], bob),
        ]);
        w.run_for(secs(3));
        let apps = people.map(|node| App::open(w, node));
        w.run_for(secs(40));
        for app in apps {
            app.advert(w, true);
            w.run_for(secs(20));
        }
        let keys = people.map(|node| key_of(w, node));
        apps[0].text(w, &keys[1], "one");
        w.run_for(secs(30));
        for app in apps {
            app.events(w);
        }
        w.take_sent();

        for (from, to) in [(0, 1), (1, 0)] {
            apps[from].text(w, &keys[to], "two");
            w.run_for(secs(20));
            let heard = apps[to].events(w);
            let is_text =
                |event: &Event| matches!(event, Event::Text { text, .. } if text == b"two");
            assert!(
                heard.iter().any(|(_, e)| is_text(e)),
                "{relays:?} {heard:?}"
            );
            let told = apps[from].events(w);
            let confirmed = |event: &Event| matches!(event, Event::Confirmed(_));
            assert!(
                told.iter().any(|(_, e)| confirmed(e)),
                "{relays:?} {told:?}"
            );
            let sent = w.sent().iter();
            assert!(
                sent.clone()
                    .all(|sent| !Packet::parse(&sent.frame).unwrap().route.is_flood()),
                "{relays:?}"
            );
            assert_eq!(sent_by(w, PayloadType::TxtMsg, &line), [1; 3], "{relays:?}");
        }
        w.finish();
    }
}

/// Ten relays that all hear each other: each sends a text once, and it takes no more time on air than
/// with MeshCore's.
#[test]
fn dense_ten() {
    let airtime = ALL.map(|relays| {
        let w = &mut World::new(3);
        let all: Vec<NodeId> = (0..10).map(|i| relays.add(w, i)).collect();
        let people = ["Alice", "Bob"].map(|name| companion(w, name));
        w.run_for(secs(1));
        let apps = people.map(|node| open_with_channel(w, node));
        w.run_for(secs(90));
        w.take_sent();

        let mut airtime = Duration::ZERO;
        for n in 0..6 {
            apps[n % 2].channel_text(w, 1, &format!("text {n}"));
            w.run_for(secs(40));
            let texts = w.sent().iter();
            let texts = texts.filter(|sent| is_of(PayloadType::GrpTxt, &sent.frame));
            texts.for_each(|sent| airtime += sent.airtime);
            let sent = sent_by(w, PayloadType::GrpTxt, &all);
            assert_eq!(sent, [1; 10], "{relays:?}, text {n}");
        }
        for app in apps {
            assert_eq!(channel_texts(w, app).len(), 3, "{relays:?}");
        }
        w.finish();
        airtime
    });
    let [stock, mixed, ours] = airtime;
    assert!(mixed <= stock && ours <= stock, "{airtime:?}");
}

/// What a relay does with floods in the region "north", and without a region.
#[derive(Clone, Copy)]
enum Rule {
    Allow,
    Deny,
    DoesNotKnow,
    /// Allows "north", and no flood without a region.
    OnlyScoped,
}

impl Rule {
    fn regions(self) -> Regions {
        let north = Region {
            name: "north".to_owned(),
            floods: !matches!(self, Rule::Deny),
        };
        Regions {
            table: match self {
                Rule::DoesNotKnow => Vec::new(),
                _ => vec![north],
            },
            wildcard: !matches!(self, Rule::OnlyScoped),
            default: None,
        }
    }
}

/// Alice - R0 - R1, and behind that one relay for each rule, with another behind each.
#[test]
fn regions_mixed() {
    let rules = [
        Rule::Allow,
        Rule::Allow,
        Rule::Deny,
        Rule::DoesNotKnow,
        Rule::OnlyScoped,
        // Behind them, in this order.
        Rule::Allow,
        Rule::Allow,
        Rule::Allow,
        Rule::Deny,
    ];
    for relays in ALL {
        let w = &mut World::new(4);
        let mut all = Vec::new();
        for (i, rule) in rules.into_iter().enumerate() {
            let ours = CoreNode::repeater().regions(rule.regions());
            all.push(relays.add_ours(w, i, ours));
        }
        let alice = companion(w, "Alice");
        w.only_links(&[
            (alice, all[0]),
            (all[0], all[1]),
            (all[1], all[2]),
            (all[1], all[3]),
            (all[1], all[4]),
            (all[2], all[5]),
            (all[3], all[6]),
            (all[4], all[7]),
            (all[4], all[8]),
        ]);
        w.run_for(secs(1));
        let app = open_with_channel(w, alice);
        w.run_for(secs(60));
        for (i, rule) in rules.into_iter().enumerate() {
            if !relays.is_ours(i) {
                set_regions(w, all[i], &rule.regions());
            }
        }
        w.run_for(secs(60));
        w.take_sent();

        for (region, expected) in [
            (Some("north"), [1, 1, 0, 0, 1, 0, 0, 1, 0]),
            (Some("south"), [0; 9]),
            (None, [1, 1, 1, 1, 0, 1, 1, 0, 0]),
        ] {
            app.set_region(w, region);
            app.channel_text(w, 1, "hello");
            w.run_for(secs(40));
            let sent = sent_by(w, PayloadType::GrpTxt, &all);
            assert_eq!(sent, expected, "{relays:?}, {region:?}");
        }
        w.finish();
    }
}

/// Acknowledgements along three relays, with and without extra copies at the companions and at the
/// relays: each relay sends as many frames as one of MeshCore's.
#[test]
fn multi_ack_line() {
    for (at_relays, at_people) in [(0, false), (0, true), (1, false), (1, true)] {
        let counts = ALL.map(|relays| {
            let w = &mut World::new(5);
            let line: Vec<NodeId> = (0..3)
                .map(|i| {
                    let ours = CoreNode::repeater().settings(|settings| {
                        settings.multi_acks = at_relays;
                        settings.direct_tx_delay_factor = 0.0;
                    });
                    relays.add_ours(w, i, ours)
                })
                .collect();
            let people = ["Alice", "Bob"].map(|name| companion(w, name));
            let [alice, bob] = people;
            w.only_links(&[
                (alice, line[0]),
                (line[0], line[1]),
                (line[1], line[2]),
                (line[2], bob),
            ]);
            w.run_for(secs(1));
            let apps = people.map(|node| App::open(w, node));
            w.run_for(secs(40));
            for (i, relay) in line.iter().enumerate() {
                if !relays.is_ours(i) {
                    console_expect(w, *relay, &format!("set multi.acks {at_relays}"), "OK");
                    console_expect(w, *relay, "set direct.txdelay 0", "OK");
                    w.rules(*relay).multi_acks = at_relays;
                }
            }
            for app in apps {
                app.set_multi_acks(w, at_people);
                app.advert(w, true);
                w.run_for(secs(20));
            }
            let to = key_of(w, bob);
            apps[0].text(w, &to, "finds the path");
            w.run_for(secs(40));
            apps[0].events(w);
            w.take_sent();

            apps[0].text(w, &to, "takes the path");
            w.run_for(secs(40));
            let events = apps[0].events(w);
            let confirmed = events
                .iter()
                .any(|(_, event)| matches!(event, Event::Confirmed(_)));
            assert!(confirmed, "{relays:?} {at_relays} {at_people}");
            let sent = w.sent().to_vec();
            w.take_sent();
            let count = |node: &NodeId, kind| {
                let of_node = sent.iter().filter(|sent| sent.node == *node);
                of_node.filter(|sent| is_of(kind, &sent.frame)).count()
            };
            let count = |node| [PayloadType::Ack, PayloadType::Multipart].map(|k| count(node, k));
            let counts: Vec<[usize; 2]> = line.iter().map(count).collect();
            w.finish();
            counts
        });
        let [stock, mixed, ours] = &counts;
        assert!(
            stock == mixed && stock == ours,
            "{at_relays} {at_people}: {counts:?}"
        );
        assert_eq!(stock[2][1] > 0, at_relays > 0);
    }
}

/// The radios of two relays report for a minute that a frame is arriving. They send all the same, each time
/// after they have waited for four seconds, and count it.
#[test]
fn stuck_channel() {
    for relays in ALL {
        let w = &mut World::new(6);
        let line = [0, 1].map(|i| relays.add(w, i));
        let people = ["Alice", "Bob"].map(|name| companion(w, name));
        w.only_links(&[
            (people[0], line[0]),
            (line[0], line[1]),
            (line[1], people[1]),
        ]);
        w.run_for(secs(1));
        let apps = people.map(|node| open_with_channel(w, node));
        w.run_for(secs(60));
        w.take_sent();

        // When each relay has sent the next text, from the time that it has heard it.
        let waits = |w: &mut World, text: &str| {
            let mut heard = w.now();
            apps[0].channel_text(w, 1, text);
            w.run_for(secs(20));
            let sent = w.take_sent();
            line.map(|relay| {
                let is_it =
                    |sent: &&Sent| sent.node == relay && is_of(PayloadType::GrpTxt, &sent.frame);
                let of_relay: Vec<_> = sent.iter().filter(is_it).collect();
                let [sent] = of_relay[..] else {
                    panic!("{relays:?}: {} frames", of_relay.len());
                };
                let waited = sent.at.since(heard);
                heard = sent.at;
                waited
            })
        };
        for relay in line {
            w.fault(relay, Fault::BusyHeld(true));
        }
        for text in ["one", "two", "three"] {
            for waited in waits(w, text) {
                let expected = secs(4)..secs(9);
                assert!(expected.contains(&waited), "{relays:?} {waited:?}");
            }
        }
        for relay in line {
            w.fault(relay, Fault::BusyHeld(false));
        }
        for (i, relay) in line.into_iter().enumerate() {
            if relays.is_ours(i) {
                let status = w.node::<CoreNode>(relay).core().status();
                assert_eq!(status.counters.forced, 3);
            } else {
                let errors = w.node::<Stock>(relay).inner().queue().errors;
                assert_eq!(errors & 2, 2);
            }
        }

        // As fast as ever after it.
        for waited in waits(w, "four") {
            assert!(waited < secs(4), "{relays:?} {waited:?}");
        }
        assert_eq!(channel_texts(w, apps[1]).len(), 4, "{relays:?}");
        w.finish();
    }
}

/// Sends frames at a steady rate, except when it hears somebody else.
struct Storm {
    frames: Vec<Vec<u8>>,
    every: Duration,
    from: Duration,
    lora: LoraParams,
    sent: usize,
}

impl SimNode for Storm {
    fn boot(&mut self, _: Instant, _: &Boot<'_>, out: &mut NodeOut) {
        out.configure(RadioConfig {
            frequency: Hertz(869_618_000),
            lora: self.lora,
            power: Dbm::from_whole(22),
            cad: false,
            int_thresh: 0,
            rx_boosted: false,
            fem_rx_gain: false,
            recalibrate_every: None,
        });
        out.rules(Rules {
            airtime: AirtimeRule {
                factor: None,
                hourly: None,
            },
            ..Rules::default()
        });
    }

    fn on_radio(&mut self, _: Instant, _: Link, _: AirEvent<'_>, _: &mut NodeOut) {}

    fn run(&mut self, _: Instant, out: &mut NodeOut) {
        let frame = self.frames[self.sent].clone();
        self.sent += 1;
        out.transmit(Link::Radio, TxTag(self.sent as u64), frame, Access::IfClear);
    }

    fn next_wake(&self) -> Option<Instant> {
        let due = self.every * self.sent as u32;
        (self.sent < self.frames.len()).then(|| Instant::from_micros(0) + self.from + due)
    }

    fn cannot_report(&self) -> &'static [Check] {
        &[Check::K1, Check::K4, Check::K8, Check::K10]
    }
}

/// Adverts of nodes that nobody has heard of. Every second one has a wrong signature.
fn invented_adverts(count: u32) -> Vec<Vec<u8>> {
    let functions = Functions::open(Version::Current).unwrap();
    let advert = |n: u32| {
        let mut seed = [0; 32];
        seed[..4].copy_from_slice(&n.to_le_bytes());
        let sender = functions.key_pair(&seed).private;
        let spec = PacketSpec {
            kind: 4,
            route: 1,
            hash_size: 1,
            sender: Some(&sender),
            plain: b"\x81Nobody",
            time: 1_800_000_000,
            ..PacketSpec::default()
        };
        let mut frame = functions.packet(&spec).unwrap();
        *frame.last_mut().unwrap() ^= (n % 2) as u8;
        frame
    };
    (0..count).map(advert).collect()
}

/// How often an app has to ask until it gets what it waits for, 10 seconds each time. At most 10 times.
fn tries(
    w: &mut World,
    app: App,
    mut ask: impl FnMut(&mut World),
    is_it: impl Fn(&Event) -> bool,
) -> usize {
    let mut tries = 0;
    loop {
        tries += 1;
        ask(w);
        w.run_for(secs(10));
        if tries == 10 || app.events(w).iter().any(|(_, event)| is_it(event)) {
            return tries;
        }
    }
}

/// Every relay hears 200 invented adverts a minute. An administrator still gets to a repeater behind them,
/// and a text arrives.
#[test]
fn advert_storm() {
    const LORA: LoraParams = LoraParams {
        bandwidth: Hertz(250_000),
        sf: 5,
        cr: 5,
    };
    for relays in ALL {
        let w = &mut World::new(7);
        let line: Vec<NodeId> = (0..2)
            .map(|i| {
                let ours = CoreNode::repeater().settings(|settings| settings.radio.lora = LORA);
                relays.add_ours(w, i, ours)
            })
            .collect();
        let server = w.add_later(
            secs(10),
            "Server",
            (0, 0),
            Stock::repeater(Version::Current),
        );
        let people = ["Alice", "Bob"].map(|name| companion(w, name));
        let storm = Storm {
            frames: invented_adverts(1200),
            every: millis(300),
            from: secs(120),
            lora: LORA,
            sent: 0,
        };
        let storm = w.add("Storm", (0, 0), storm);
        w.only_links(&[
            (people[0], line[0]),
            (line[0], line[1]),
            (line[1], people[1]),
            (line[1], server),
            (storm, line[0]),
            (storm, line[1]),
        ]);
        w.run_for(secs(1));
        let apps = people.map(|node| App::open(w, node));
        for app in apps {
            let frequency = 869_618_u32.to_le_bytes();
            let bandwidth = 250_000_u32.to_le_bytes();
            app.send(w, &[&[11], &frequency[..], &bandwidth, &[5, 5]].concat());
        }
        w.run_for(secs(40));
        let stock = (0..2).filter(|i| !relays.is_ours(*i)).map(|i| line[i]);
        for node in stock.chain([server]) {
            console_expect(w, node, "set radio 869.618,250,5,5", "OK");
            w.fault(node, Fault::Reboot);
        }
        w.run_for(secs(30));
        for app in apps {
            app.advert(w, true);
            w.run_for(secs(10));
        }
        console_expect(w, server, "advert", "OK");
        w.run_until(Instant::from_micros(0) + secs(130));
        let heard = w.stats().nodes[line[0].index()].received;
        let start = w.now();

        // Packets get lost in such traffic, so an app tries again.
        let (server, bob) = (key_of(w, server), key_of(w, people[1]));
        for _ in 0..3 {
            let logins = tries(
                w,
                apps[0],
                |w| apps[0].log_in(w, &server, "password"),
                |event| matches!(event, Event::LoggedIn(_)),
            );
            let texts = tries(
                w,
                apps[0],
                |w| apps[0].text(w, &bob, "hello"),
                |event| matches!(event, Event::Confirmed(_)),
            );
            w.say(format!("{relays:?}: {logins} logins, {texts} texts"));
            assert!(logins <= 5 && texts <= 5, "{relays:?}: {logins} {texts}");
        }
        // The storm went on all the time.
        let minutes = w.now().since(start).as_micros() / 60_000_000;
        let heard = w.stats().nodes[line[0].index()].received - heard;
        assert!(heard > minutes * 150, "{heard}");
        w.run_for(secs(60));
        w.finish();
    }
}

/// A node with two links floods over both. Our relay, which has both too, hears each packet twice and sends
/// it on once, where it came from first. MeshCore's relay only has the radio.
#[test]
fn two_links() {
    for with_stock in [false, true] {
        let w = &mut World::new(8);
        let flooder = || Flooder::new().on_wire().no_relay();
        let from = flooder().every(secs(20)).stop_at(secs(300));
        let from = w.add("From", (0, 0), from);
        let relay = w.add("Relay", (0, 0), CoreNode::repeater());
        let to = w.add("To", (0, 0), flooder());
        let mut links = vec![(from, relay), (relay, to)];
        let stock = with_stock.then(|| {
            let stock = w.add("Stock", (0, 0), Stock::repeater(Version::Current));
            links.push((relay, stock));
            stock
        });
        w.only_links(&links);
        w.wire(from, relay, millis(5), 300_000);
        w.wire(relay, to, millis(5), 0);
        w.run_for(secs(400));

        let sent = w.take_sent();
        let of = |node: NodeId, link: Link| {
            let sent = sent.iter();
            sent.filter(move |sent| {
                (sent.node, sent.link) == (node, link) && is_of(PayloadType::GrpTxt, &sent.frame)
            })
            .count()
        };
        let messages = of(from, Link::Wire);
        assert!(messages >= 8, "{messages}");
        let [radio, wire] = [Link::Radio, Link::Wire].map(|link| of(relay, link));
        assert_eq!(radio + wire, messages);
        assert!(radio > 0 && wire > 0, "{radio} {wire}");
        assert_eq!(w.node::<Flooder>(to).delivered(), messages);
        if let Some(stock) = stock {
            assert_eq!(of(stock, Link::Radio), radio);
        }
        let core = w.node::<CoreNode>(relay).core().status();
        let copies = core.counters.dropped[amigo_core::DropReason::DuplicateFlood as usize];
        assert!(copies as usize >= messages / 2, "{copies}");
        w.finish();
    }
}
