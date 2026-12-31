use amigo_radio::airtime::time_on_air;
use amigo_radio::{Access, Hertz, RadioConfig};
use amigo_sim::app::{Event, console_expect, key_of, set_regions};
use amigo_sim::{
    AirEvent, App, Boot, Check, Fault, Flooder, Link, NodeId, NodeOut, Region, Regions, Scope,
    SimNode, Stock, TxTag, World, check_repeatable, millis, secs,
};
use amigo_sim::{Duration, Instant};
use amigo_stock::Version;

const V: Version = Version::Current;

fn at(w: &World, node: NodeId) -> usize {
    w.sent().iter().filter(|s| s.node == node).count()
}

/// The run stops if MeshCore's own figure for a frame differs from ours, so every run tests this.
#[test]
fn airtime_is_that_of_stock_with_any_settings() {
    for (bandwidth, sf, cr) in [
        ("62.5", 7, 5),
        ("62.5", 8, 8),
        ("62.5", 12, 5),
        ("125", 9, 6),
        ("250", 5, 7),
        ("250", 10, 5),
        ("250", 11, 5),
        ("500", 6, 5),
        ("41.7", 8, 5),
    ] {
        let mut w = World::new(1);
        let a = w.add("A", (0, 0), Stock::repeater(V));
        let b = w.add("B", (10, 0), Stock::repeater(V));
        for i in [a, b] {
            let line = format!("set radio 915.8,{bandwidth},{sf},{cr}");
            console_expect(&mut w, i, &line, "OK");
            w.fault(i, Fault::Reboot);
        }
        console_expect(&mut w, a, "advert", "OK");
        w.run_for(secs(60));
        let frame = w.sent().iter().rfind(|s| s.node == a).unwrap();
        let config = frame.config.unwrap();
        assert_eq!((config.lora.sf, config.lora.cr), (sf, cr));
        assert_eq!(frame.airtime, time_on_air(&config.lora, frame.frame.len()));
        assert!(w.stats().nodes[1].received > 0, "SF{sf}");
        w.finish();
    }
}

/// Sends the bytes it is given.
struct Raw(u64);

impl SimNode for Raw {
    fn boot(&mut self, _: Instant, _: &Boot<'_>, out: &mut NodeOut) {
        out.configure(config());
    }
    fn on_radio(&mut self, _: Instant, _: Link, event: AirEvent<'_>, out: &mut NodeOut) {
        if let AirEvent::TxDone(tag) = event {
            out.tx_result(tag, amigo_sim::node::TxResult::Sent);
        }
    }
    fn run(&mut self, _: Instant, _: &mut NodeOut) {}
    fn next_wake(&self) -> Option<Instant> {
        None
    }
    fn on_app(&mut self, _: Instant, bytes: &[u8], out: &mut NodeOut) {
        self.0 += 1;
        out.transmit(Link::Radio, TxTag(self.0), bytes.to_vec(), Access::Force);
    }
    fn cannot_report(&self) -> &'static [Check] {
        &[Check::K4, Check::K8]
    }
}

fn config() -> RadioConfig {
    RadioConfig {
        frequency: Hertz(869_618_000),
        lora: amigo_radio::LoraParams {
            bandwidth: Hertz(62_500),
            sf: 8,
            cr: 5,
        },
        power: amigo_sim::Dbm::from_whole(10),
        cad: false,
        int_thresh: 0,
        rx_boosted: true,
        fem_rx_gain: true,
        recalibrate_every: None,
    }
}

#[test]
fn stock_gets_only_frames_that_are_whole() {
    let mut w = World::new(1);
    let a = w.add("A", (0, 0), Raw(0));
    let b = w.add("B", (10, 0), Stock::repeater(V));
    w.run_for(secs(30)); // it sends an advert after 16 s
    let whole = [&[0x15, 0, 0xF1, 0, 0][..], &[5; 16]].concat();
    let frames = [
        vec![0x0D, 0, 1, 2],                 // too short for an acknowledgement
        vec![0xFF; 40],                      // another version
        [&[0x11, 0][..], &[7; 20]].concat(), // too short for an advert
        whole,
    ];
    for frame in &frames {
        w.input(a, frame);
        w.run_for(secs(5));
    }
    let log = w.log().text();
    let missed = log.matches("B missed it: amigo-proto does not accept it");
    assert_eq!(missed.count(), 3);
    assert_eq!(w.stats().nodes[b.index()].received, 1);
    assert_eq!(at(&w, b), 2, "it relays the last one");
    w.finish();
}

/// Alice - R1 - R2 - Bob, and a server at R2.
struct Line {
    alice: App,
    bob: App,
    relays: [NodeId; 2],
    server: NodeId,
}

fn line(w: &mut World, server: Stock) -> Line {
    let alice = w.add("Alice", (0, 0), Stock::companion(V));
    let r1 = w.add("R1", (0, 0), Stock::repeater(V));
    let r2 = w.add_later(secs(5), "R2", (0, 0), Stock::repeater(V));
    let server = w.add_later(secs(10), "Server", (0, 0), server);
    let bob = w.add("Bob", (0, 0), Stock::companion(V));
    w.only_links(&[(alice, r1), (r1, r2), (r2, bob), (r2, server)]);
    w.run_for(secs(50));
    let [alice, bob] = [alice, bob].map(|i| App::open(w, i));
    for app in [alice, bob] {
        app.advert(w, true);
        w.run_for(secs(15));
    }
    console_expect(w, server, "advert", "OK");
    w.run_for(secs(15));
    Line {
        alice,
        bob,
        relays: [r1, r2],
        server,
    }
}

fn texts(w: &mut World, line: &Line, count: usize) -> usize {
    let to = key_of(w, line.bob.node());
    line.bob.events(w);
    for n in 0..count {
        line.alice.text(w, &to, &format!("text {n}"));
        w.run_for(secs(20));
    }
    let events = line.bob.events(w);
    let texts = events.iter();
    texts
        .filter(|(_, e)| matches!(e, Event::Text { .. }))
        .count()
}

fn only(check: Check, w: &mut World) {
    let found = w.end();
    assert!(!found.is_empty(), "{check} found nothing");
    assert!(found.iter().all(|v| v.check == check), "{found:?}");
}

/// The extra copies of acknowledgements are right when the setting is on, and wrong when it is off.
#[test]
fn k2_counts_extra_acknowledgements_of_stock() {
    let run = |tell: bool| {
        let mut w = World::new(1);
        let line = line(&mut w, Stock::sensor(V));
        for i in line.relays {
            console_expect(&mut w, i, "set multi.acks 1", "OK");
            w.rules(i).multi_acks = tell.into();
        }
        line.bob.set_multi_acks(&mut w, true);
        assert!(texts(&mut w, &line, 4) >= 3);
        w
    };
    run(true).finish();
    only(Check::K2, &mut run(false));
}

fn regions(wildcard: bool, default: Option<&str>) -> Regions {
    let region = |name: &str| Region {
        name: name.to_owned(),
        floods: true,
    };
    Regions {
        table: vec![region("north"), region("south")],
        wildcard,
        default: default.map(str::to_owned),
    }
}

/// Servers and relays with regions, and an app that asks in one region, in another, and in none.
#[test]
fn k6_knows_the_regions_of_stock() {
    for server in [Stock::sensor(V), Stock::repeater(V), Stock::room(V)] {
        let mut w = World::new(1);
        let line = line(&mut w, server);
        let [r1, r2] = line.relays;
        set_regions(&mut w, r1, &regions(true, None));
        set_regions(&mut w, r2, &regions(true, Some("north")));
        set_regions(&mut w, line.server, &regions(true, Some("south")));
        let key = key_of(&mut w, line.server);
        let mut answers = 0;
        for region in [None, Some("north"), Some("south")] {
            line.alice.set_region(&mut w, region);
            for _ in 0..3 {
                line.alice.reset_path(&mut w, &key);
                line.alice.log_in(&mut w, &key, "password");
                w.run_for(secs(20));
                line.alice.reset_path(&mut w, &key);
                line.alice.ask_telemetry(&mut w, &key);
                w.run_for(secs(20));
                line.alice.command(&mut w, &key, "ver");
                w.run_for(secs(20));
            }
            let events = line.alice.events(&mut w);
            let answer = |e: &Event| matches!(e, Event::LoggedIn(_));
            answers += events.iter().filter(|(_, e)| answer(e)).count();
        }
        assert!(answers >= 6, "{answers}");
        for node in [r2, line.server] {
            console_expect(&mut w, node, "advert", "OK");
            w.run_for(secs(15));
        }
        line.alice.set_default_region(&mut w, "north");
        line.alice.advert(&mut w, true);
        w.run_for(secs(15));
        w.finish();
    }
}

/// Told that a region applies which the node does not know of, the check fails.
#[test]
fn k6_finds_a_stock_node_with_the_wrong_region() {
    let mut w = World::new(1);
    let line = line(&mut w, Stock::sensor(V));
    let key = w.region_key(line.alice.node(), "north");
    w.rules(line.alice.node()).chat_region = Some(Scope::Region(key));
    texts(&mut w, &line, 1);
    only(Check::K6, &mut w);
}

/// Traffic beyond what a repeater may send, which it then holds back.
fn busy_relay(rule: u32) -> World {
    let mut w = World::new(1);
    let sender = || {
        Flooder::new()
            .no_relay()
            .every(secs(8))
            .stop_at(secs(1500))
            .hourly(secs(3600))
            .size(160)
    };
    let a = w.add("A", (0, 0), sender());
    let relay = w.add("Relay", (0, 0), Stock::repeater(V));
    let b = w.add("B", (0, 0), sender());
    w.only_links(&[(a, relay), (relay, b), (a, b)]);
    w.run_for(secs(1));
    console_expect(&mut w, relay, "set af 9", "OK");
    w.rules(relay).airtime.factor = Some(rule);
    w.run_for(secs(1500));
    w
}

#[test]
fn k7_knows_the_airtime_budget_of_stock() {
    let mut right = busy_relay(9000);
    let budget = secs(360 + 150);
    let sent = right.stats().nodes[1].airtime;
    // It started with half an hour, so only the refill is small.
    assert!(sent > secs(100) && sent < budget, "{sent:?}");
    right.finish();
    // With a rule of a tenth of that, the same run breaks it.
    let mut wrong = busy_relay(99_000);
    only(Check::K7, &mut wrong);
}

#[test]
fn scripted_and_stock_nodes_relay_for_each_other() {
    check_repeatable(1, |w| {
        let node = || Flooder::new().every(secs(30)).stop_at(secs(400));
        let ids = [
            w.add("A", (0, 0), node()),
            w.add("R1", (0, 0), Stock::repeater(V).step(millis(10))),
            w.add("B", (0, 0), node()),
            w.add_later(secs(7), "R2", (0, 0), Stock::repeater(Version::Previous)),
            w.add("C", (0, 0), node()),
        ];
        let links: Vec<_> = ids.windows(2).map(|p| (p[0], p[1])).collect();
        w.only_links(&links);
        w.run_for(secs(400));
        for i in [ids[0], ids[2], ids[4]] {
            let got = w.node::<Flooder>(i).delivered();
            assert!(got > 15, "{got}");
        }
        assert!(at(w, ids[1]) > 20 && at(w, ids[3]) > 20);
    });
}

#[test]
fn stock_plays_its_faults() {
    check_repeatable(1, |w| {
        let a = w.add(
            "A",
            (0, 0),
            Flooder::new().every(secs(15)).stop_at(secs(500)),
        );
        let r = w.add("R", (10, 0), Stock::repeater(V));
        let sent_in = |w: &mut World, time: Duration| {
            let before = at(w, r);
            w.run_for(time);
            at(w, r) - before
        };
        assert!(sent_in(w, secs(60)) > 0);
        w.fault(r, Fault::Sleep);
        assert_eq!(sent_in(w, secs(60)), 0);
        w.fault(r, Fault::Wake);
        assert!(sent_in(w, secs(60)) > 0);
        // Its frames still go out, and it gives up waiting for their end.
        w.fault(r, Fault::SendsStuck);
        assert!(sent_in(w, secs(60)) > 0);
        w.fault(r, Fault::RadioWorks);
        w.fault(r, Fault::SendsFail);
        assert_eq!(sent_in(w, secs(60)), 0);
        w.fault(r, Fault::RadioWorks);
        assert!(sent_in(w, secs(60)) > 0);
        w.fault(r, Fault::RadioDead);
        assert_eq!(sent_in(w, secs(60)), 0);
        w.fault(r, Fault::RadioWorks);
        assert!(sent_in(w, secs(60)) > 0);
        w.fault(r, Fault::BusyHeld(true));
        w.run_for(secs(30));
        w.fault(r, Fault::BusyHeld(false));

        console_expect(w, r, "clock", "2027");
        w.fault(r, Fault::ClockStep(400 * 86400));
        console_expect(w, r, "clock", "2028");
        w.fault(r, Fault::Battery(3300));
        assert_eq!(w.node::<Stock>(r).inner().reboots(), 0);
        w.fault(r, Fault::Reboot);
        assert_eq!(w.node::<Stock>(r).inner().reboots(), 1);
        console_expect(w, r, "clock", "2027");
        assert!(at(w, a) > 20);
    });
}

#[test]
#[should_panic(expected = "cannot play SavesFail(true)")]
fn a_fault_that_stock_cannot_play_stops_the_run() {
    let mut w = World::new(1);
    let r = w.add("R", (0, 0), Stock::repeater(V));
    w.fault(r, Fault::SavesFail(true));
}
