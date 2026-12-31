//! Each check of the simulator finds a node that is broken in the way it looks for, and no other check
//! does. The same nodes, unbroken, pass.

use amigo_sim::{
    Broken, Check, Fault, Flooder, NodeId, Violation, World, check_repeatable, repeats, secs,
};
use amigo_stock::Version;

fn line(broken: Option<Broken>, change: impl Fn(Flooder) -> Flooder) -> (World, [NodeId; 3]) {
    line_every(60, broken, change)
}

/// A - B - C in a line, where A and C do not hear each other. B is broken, if at all.
fn line_every(
    seconds: u64,
    broken: Option<Broken>,
    change: impl Fn(Flooder) -> Flooder,
) -> (World, [NodeId; 3]) {
    let mut w = World::new(1);
    let node = || change(Flooder::new().stop_at(secs(300)));
    let middle = match broken {
        Some(broken) => node().broken(broken),
        None => node(),
    };
    let nodes = [
        w.add("A", (0, 0), node().every(secs(seconds))),
        w.add("B", (1000, 0), middle.every(secs(seconds))),
        w.add("C", (2000, 0), node().every(secs(seconds))),
    ];
    w.only_links(&[(nodes[0], nodes[1]), (nodes[1], nodes[2])]);
    (w, nodes)
}

fn run(mut w: World) -> Vec<Violation> {
    w.run_for(secs(300));
    let found = w.end();
    assert!(w.stats().received > 20, "{:?}", w.stats());
    found
}

/// Only this check found something, and it was at node B or about the whole run.
fn only(check: Check, found: &[Violation]) {
    assert!(!found.is_empty(), "{check} found nothing");
    for violation in found {
        assert_eq!(violation.check, check, "{violation}");
        assert!(["B", ""].contains(&violation.node.as_str()), "{violation}");
    }
}

fn finds(check: Check, broken: Broken) {
    only(check, &run(line(Some(broken), |node| node).0));
}

#[test]
fn unbroken_nodes_pass() {
    assert_eq!(run(line(None, |node| node).0), []);
}

#[test]
fn k1_finds_a_result_that_is_dropped() {
    finds(Check::K1, Broken::DropsResults);
}

#[test]
fn k1_finds_a_result_that_comes_twice() {
    finds(Check::K1, Broken::RepeatsResults);
}

#[test]
fn k2_finds_a_packet_relayed_twice() {
    finds(Check::K2, Broken::RelaysAgain);
}

fn two_links(broken: Option<Broken>) -> Vec<Violation> {
    let (mut w, [a, b, _]) = line(broken, Flooder::on_wire);
    w.wire(a, b, secs(1), 0);
    run(w)
}

#[test]
fn k3_finds_a_message_delivered_by_each_link() {
    assert_eq!(two_links(None), []);
    only(Check::K3, &two_links(Some(Broken::DeliversPerLink)));
}

/// More packets than the table holds.
fn many_packets(broken: Option<Broken>) -> Vec<Violation> {
    let mut w = World::new(1);
    let node = || {
        Flooder::new()
            .stop_at(secs(4000))
            .hourly(secs(3600))
            .size(32)
    };
    let sender = w.add("A", (0, 0), node().every(secs(10)));
    let receiver = match broken {
        Some(broken) => node().broken(broken),
        None => node(),
    };
    let receiver = w.add("B", (10, 0), receiver);
    w.only_links(&[(sender, receiver)]);
    w.run_for(secs(4000));
    assert!(w.stats().received > 500);
    w.end()
}

#[test]
fn k4_finds_a_table_without_limit() {
    assert_eq!(many_packets(None), []);
    only(Check::K4, &many_packets(Some(Broken::NeverForgets)));
}

#[test]
fn k4_finds_a_packet_left_in_the_queue() {
    finds(Check::K4, Broken::LeaksPacket);
}

#[test]
fn k5_finds_an_effect_before_the_save() {
    finds(Check::K5, Broken::ActsBeforeSave);
}

fn failed_saves(broken: Option<Broken>) -> Vec<Violation> {
    let (mut w, [_, b, _]) = line(broken, |node| node);
    w.fault(b, Fault::SavesFail(true));
    run(w)
}

#[test]
fn k5_finds_an_effect_after_a_failed_save() {
    assert_eq!(failed_saves(None), []);
    only(Check::K5, &failed_saves(Some(Broken::IgnoresFailedSave)));
}

fn with_region(broken: Option<Broken>) -> Vec<Violation> {
    run(line(broken, |node| node.region("test")).0)
}

#[test]
fn k6_finds_a_flood_without_its_region() {
    assert_eq!(with_region(None), []);
    only(Check::K6, &with_region(Some(Broken::ForgetsRegion)));
}

/// B knows the region "here" only, but A and C send in "test".
fn other_region(broken: Option<Broken>) -> Vec<Violation> {
    let mut w = World::new(1);
    let node = || Flooder::new().stop_at(secs(300)).every(secs(30));
    let middle = node().region("here");
    let nodes = [
        w.add("A", (0, 0), node().region("test")),
        w.add(
            "B",
            (0, 0),
            match broken {
                Some(broken) => middle.broken(broken),
                None => middle,
            },
        ),
        w.add("C", (0, 0), node().region("test")),
    ];
    w.only_links(&[(nodes[0], nodes[1]), (nodes[1], nodes[2])]);
    w.run_for(secs(300));
    w.end()
}

#[test]
fn k6_finds_a_relay_of_a_region_that_is_not_allowed() {
    assert_eq!(other_region(None), []);
    only(Check::K6, &other_region(Some(Broken::RelaysAnyRegion)));
}

fn little_airtime(broken: Option<Broken>) -> Vec<Violation> {
    let mut w = line(broken, |node| node.hourly(secs(2))).0;
    w.run_for(secs(300));
    w.end()
}

#[test]
fn k7_finds_too_much_airtime() {
    let mut healthy = little_airtime(None);
    // Its queue is not empty in time, which is right for a node that must wait an hour.
    healthy.retain(|v| v.check != Check::K4 && v.check != Check::K10);
    assert_eq!(healthy, []);
    let mut found = little_airtime(Some(Broken::IgnoresLimit));
    found.retain(|v| v.node == "B");
    only(Check::K7, &found);
}

/// Its count goes on while it sleeps, and starts at zero after a reboot.
#[test]
fn k7_counts_from_the_last_reboot() {
    let run = |faults: [Fault; 2]| {
        let (mut w, [_, b, _]) = line_every(20, None, |node| node.hourly(secs(2)));
        w.fault_in(secs(100), b, faults[0]);
        w.fault_in(secs(110), b, faults[1]);
        w.run_for(secs(300));
        let found = w.end();
        assert!(!found.iter().any(|v| v.check == Check::K7), "{found:?}");
        w.stats().nodes[b.index()].airtime
    };
    assert!(run([Fault::Sleep, Fault::Wake]) <= secs(2));
    assert!(run([Fault::Reboot, Fault::Wake]) > secs(2));
}

#[test]
fn k8_finds_slow_work_in_a_handler() {
    finds(Check::K8, Broken::SignsInHandler);
}

#[test]
fn k8_finds_too_many_actions() {
    finds(Check::K8, Broken::OverflowsActions);
}

#[test]
fn k9_finds_a_timer_that_is_always_due() {
    let mut w = line(Some(Broken::TimerAlwaysDue), |node| node).0;
    w.run_for(secs(300));
    only(Check::K9, &w.end());
}

#[test]
fn k9_finds_work_that_never_ends() {
    let mut w = line(Some(Broken::NeverDone), |node| node).0;
    w.run_for(secs(300));
    only(Check::K9, &w.end());
}

fn failing_sends(broken: Option<Broken>) -> Vec<Violation> {
    let (mut w, [_, b, _]) = line(broken, |node| node);
    w.fault_in(secs(60), b, Fault::SendsFail);
    w.fault_in(secs(200), b, Fault::RadioWorks);
    run(w)
}

#[test]
fn k10_finds_a_message_without_an_outcome() {
    assert_eq!(failing_sends(None), []);
    only(Check::K10, &failing_sends(Some(Broken::ForgetsFailure)));
}

#[test]
fn k10_finds_a_second_outcome() {
    finds(Check::K10, Broken::RepeatsOutcome);
}

#[test]
fn k11_finds_traffic_that_never_ends() {
    let mut w = World::new(1);
    let node = || Flooder::new().hourly(secs(3600));
    let sender = node().no_relay().every(secs(30)).stop_at(secs(60));
    let nodes = [
        w.add("A", (0, 0), sender),
        w.add("B", (0, 0), node().broken(Broken::RelaysAgain)),
        w.add("C", (0, 0), node().broken(Broken::RelaysAgain)),
    ];
    w.only_links(&[(nodes[0], nodes[1]), (nodes[1], nodes[2])]);
    w.switch_off(
        Check::K2,
        "this test is about what follows from relaying twice",
    );
    w.run_for(secs(60));
    let found = w.end();
    let log = w.log().text();
    assert!(log.contains("K2 (no packet is relayed twice): switched off, because this test"));
    // Packets are on their way at any moment, so a queue can hold one at the end as well.
    assert!(found.iter().any(|v| v.check == Check::K11), "{found:?}");
    assert!(
        found
            .iter()
            .all(|v| matches!(v.check, Check::K11 | Check::K4)),
        "{found:?}"
    );
}

fn clock_scenario(broken: Option<Broken>) -> impl Fn(&mut World) {
    move |w| {
        let node = Flooder::new().every(secs(20)).stop_at(secs(100));
        w.add("A", (0, 0), node);
        let node = Flooder::new().every(secs(20)).stop_at(secs(100));
        let node = match broken {
            Some(broken) => node.broken(broken),
            None => node,
        };
        w.add("B", (100, 0), node);
        w.run_for(secs(100));
    }
}

#[test]
fn k12_finds_a_node_that_reads_the_real_clock() {
    check_repeatable(1, clock_scenario(None));
    // Each run by itself passes all other checks: `repeats` panics if not.
    let violation = repeats(1, clock_scenario(Some(Broken::ReadsRealClock))).unwrap_err();
    assert_eq!(violation.check, Check::K12);
    assert!(violation.what.contains("line "), "{violation}");
}

#[test]
fn radio_faults_leave_no_transmission_without_a_result() {
    let (mut w, [a, b, c]) = line_every(15, None, |node| node);
    w.fault_in(secs(20), a, Fault::SendsStuck);
    w.fault_in(secs(100), a, Fault::RadioWorks);
    w.fault_in(secs(110), a, Fault::RadioDead);
    w.fault_in(secs(200), a, Fault::RadioWorks);
    for n in 0..100 {
        w.fault_in(secs(20 + 2 * n), b, Fault::RadioReset);
    }
    w.fault_in(secs(50), c, Fault::BusyHeld(true));
    w.fault_in(secs(90), c, Fault::BusyHeld(false));
    let log = |w: &World, text: &str| assert!(w.log().text().contains(text), "no {text:?}");
    w.run_for(secs(300));
    w.finish();
    log(&w, "is cut off");
    log(&w, "A resets its radio");
    log(&w, "its radio has failed");
    log(&w, "C finds the channel busy");
}

#[test]
#[should_panic(expected = "say why")]
fn a_check_is_switched_off_only_with_a_reason() {
    let mut w = World::new(1);
    w.switch_off(Check::K2, " ");
}

/// The checks take MeshCore's functions from the libraries, so both versions must be there.
#[test]
fn both_versions_know_regions() {
    for version in Version::ALL {
        let mut w = World::new(1);
        let a = w.add("A", (0, 0), Flooder::new());
        w.rules(a).version = version;
        assert_eq!(w.region_key(a, "test"), w.region_key(a, "#test"));
        w.finish();
    }
}
