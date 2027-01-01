use std::panic::{AssertUnwindSafe, catch_unwind};

use amigo_sim::replay::Recording;
use amigo_sim::{
    Broken, Check, Fault, FaultPlan, Flooder, Link, NodeId, World, check_repeatable, millis, secs,
};

fn node() -> Flooder {
    Flooder::new().every(secs(20)).stop_at(secs(300))
}

fn starts(w: &World, name: &str) -> usize {
    let line = format!(" {name} starts");
    w.log().text().lines().filter(|l| l.contains(&line)).count()
}

#[test]
fn messages_cross_a_line_of_nodes() {
    let mut w = World::new(1);
    let ids: Vec<NodeId> = (0..5)
        .map(|i| {
            let node = match i {
                0 => Flooder::new().every(secs(30)).stop_at(secs(300)),
                _ => Flooder::new(),
            };
            w.add(&format!("N{i}"), (i * 1000, 0), node)
        })
        .collect();
    let links: Vec<_> = ids.windows(2).map(|p| (p[0], p[1])).collect();
    w.only_links(&links);
    w.run_for(secs(300));
    let sent = w.sent().iter().filter(|s| s.node == ids[0]).count();
    assert!(sent > 5, "{sent}");
    assert_eq!(w.node::<Flooder>(ids[4]).delivered(), sent);
    w.finish();
}

/// Faults of all kinds at random times.
fn faulty(w: &mut World) {
    let ids: Vec<NodeId> = (0..6)
        .map(|i| w.add(&format!("N{i}"), (i * 300, 0), node()))
        .collect();
    let faults = [
        Fault::Reboot.into(),
        Fault::PowerCut.into(),
        Fault::RadioReset.into(),
        amigo_sim::Planned {
            fault: Fault::Sleep,
            then: Some((Fault::Wake, secs(30))),
        },
        amigo_sim::Planned {
            fault: Fault::SendsStuck,
            then: Some((Fault::RadioWorks, secs(30))),
        },
        amigo_sim::Planned {
            fault: Fault::RadioDead,
            then: Some((Fault::RadioWorks, secs(30))),
        },
        amigo_sim::Planned {
            fault: Fault::BusyHeld(true),
            then: Some((Fault::BusyHeld(false), secs(30))),
        },
        amigo_sim::Planned {
            fault: Fault::SavesFail(true),
            then: Some((Fault::SavesFail(false), secs(30))),
        },
    ];
    let plan = FaultPlan {
        every: secs(20),
        faults: faults.to_vec(),
    };
    for id in &ids {
        w.plan_faults(*id, &plan, secs(300));
    }
    w.losses(ids[0], ids[1], 100_000);
    w.wire(ids[0], ids[5], millis(300), 100_000);
    w.cut_in(secs(100), ids[2], ids[3]);
    w.restore_in(secs(200), ids[2], ids[3]);
    w.run_for(secs(300));
}

#[test]
fn faults_break_no_rule_and_repeat() {
    for seed in 1..=20 {
        check_repeatable(seed, faulty);
    }
}

#[test]
fn another_seed_gives_another_run() {
    let hash = |seed| {
        let mut w = World::new(seed);
        faulty(&mut w);
        w.finish();
        w.log().hash()
    };
    assert_ne!(hash(1), hash(2));
}

/// The first messages of A and B, which cannot hear anyone.
fn alone(more: bool) -> Vec<(u64, Vec<u8>)> {
    let mut w = World::new(7);
    let mut quiet = vec![w.add("A", (0, 0), node())];
    if more {
        w.add("X", (0, 0), node());
    }
    quiet.push(w.add("B", (0, 0), node()));
    if more {
        w.add("Y", (0, 0), node());
    }
    w.only_links(&[]);
    w.run_for(secs(300));
    w.finish();
    let own = w.sent().iter().filter(|s| quiet.contains(&s.node));
    own.map(|s| (s.at.as_micros(), s.frame.clone())).collect()
}

#[test]
fn adding_a_node_leaves_the_streams_of_others_unchanged() {
    assert!(alone(false).len() > 10);
    assert_eq!(alone(false), alone(true));
}

#[test]
fn saved_records_survive_and_memory_does_not() {
    let mut w = World::new(1);
    let a = w.add("A", (0, 0), node());
    let b = w.add("B", (10, 0), Flooder::new());
    w.run_for(secs(100));
    let before = w.node::<Flooder>(b).delivered();
    assert!(before > 1);
    w.fault(b, Fault::Reboot);
    assert_eq!(w.node::<Flooder>(b).delivered(), 0);
    // Its counter goes on, or its messages would count as repeated.
    w.fault(a, Fault::Reboot);
    w.run_for(secs(200));
    w.finish();
    let log = w.log().text();
    assert!(log.contains("A starts, saved records: 1"));
    assert_eq!((starts(&w, "A"), starts(&w, "B")), (2, 2));
}

#[test]
fn power_cut_during_a_save_keeps_the_old_record_or_the_new_one() {
    let mut kept = [0, 0];
    for seed in 1..=20 {
        let mut w = World::new(seed);
        w.save_time(secs(1));
        let a = w.add("A", (0, 0), node());
        // The first save has begun, and has not ended.
        while !w.log().text().contains("power") && w.now().as_micros() < 60_000_000 {
            w.run_for(millis(500));
            if w.is_saving(a) {
                w.say("cutting the power");
                w.fault(a, Fault::PowerCut);
            }
        }
        let records = w.log().text().contains("A starts, saved records: 1");
        kept[usize::from(records)] += 1;
        w.run_for(secs(300));
        w.finish();
    }
    assert!(kept[0] > 3 && kept[1] > 3, "{kept:?}");
}

#[test]
fn a_sleeping_node_hears_nothing_and_goes_on() {
    let mut w = World::new(1);
    let a = w.add("A", (0, 0), node());
    let b = w.add("B", (10, 0), Flooder::new());
    w.run_for(secs(100));
    w.fault(b, Fault::Sleep);
    let before = w.node::<Flooder>(b).delivered();
    w.run_for(secs(100));
    assert_eq!(w.node::<Flooder>(b).delivered(), before);
    w.fault(b, Fault::Wake);
    w.run_for(secs(100));
    assert!(before > 0 && w.node::<Flooder>(b).delivered() > before);
    assert!(w.sent().iter().any(|s| s.node == a));
    w.finish();
}

#[test]
fn cut_links_carry_nothing() {
    let mut w = World::new(1);
    let a = w.add("A", (0, 0), node());
    let b = w.add("B", (10, 0), Flooder::new());
    w.cut_one_way(a, b);
    w.run_for(secs(150));
    assert_eq!(w.node::<Flooder>(b).delivered(), 0);
    w.restore(a, b);
    w.run_for(secs(150));
    assert!(w.node::<Flooder>(b).delivered() > 0);
    w.finish();
}

#[test]
fn the_second_link_joins_two_meshes() {
    let mut w = World::new(1);
    let a = w.add("A", (0, 0), node());
    let b = w.add("B", (0, 0), Flooder::new().on_wire());
    let c = w.add("C", (0, 0), Flooder::new().on_wire());
    let d = w.add("D", (0, 0), Flooder::new());
    w.only_links(&[(a, b), (c, d)]);
    w.wire(b, c, millis(700), 0);
    w.run_for(secs(300));
    let sent = w.sent().iter().filter(|s| s.node == a).count();
    assert!(sent > 5);
    assert_eq!(w.node::<Flooder>(d).delivered(), sent);
    let wire = w.sent().iter().filter(|s| s.link == Link::Wire);
    assert!(wire.clone().count() >= sent);
    assert!(wire.clone().all(|s| s.airtime == secs(0)));
    w.finish();
}

#[test]
fn a_recording_repeats_what_a_node_did() {
    let mut w = World::new(3);
    w.record("B");
    let a = w.add("A", (0, 0), node());
    let b = w.add("B", (10, 0), node());
    w.fault_in(secs(100), b, Fault::RadioReset);
    w.fault_in(secs(150), b, Fault::Reboot);
    w.run_for(secs(300));
    w.finish();
    assert!(w.recording(a).is_none());
    let recording = w.recording(b).unwrap();
    assert!(recording.steps.len() > 50);

    let again = recording.replay(&mut node());
    assert_eq!(recording.first_difference(&again), None);
    // Also from a file.
    let path = w.log().path().with_extension("copy.jsonl");
    recording.write(&path).unwrap();
    assert_eq!(&Recording::read(&path).unwrap(), recording);
    // A node that does something else is told apart.
    let other = recording.replay(&mut node().broken(Broken::OverflowsActions));
    let difference = recording.first_difference(&other).unwrap();
    assert!(difference.contains("Boot"), "{difference}");
}

fn message(run: impl FnOnce()) -> String {
    let error = catch_unwind(AssertUnwindSafe(run)).unwrap_err();
    match error.downcast::<String>() {
        Ok(text) => *text,
        Err(error) => (*error.downcast::<&str>().unwrap()).to_owned(),
    }
}

#[test]
fn a_broken_rule_and_a_missing_end_make_a_test_fail() {
    let broken = message(|| {
        let mut w = World::new(1);
        w.add("A", (0, 0), node().broken(Broken::SignsInHandler));
        w.run_for(secs(10));
        w.finish();
    });
    assert_eq!(broken, "rules were broken");
    let unfinished = message(|| {
        let mut w = World::new(1);
        w.add("A", (0, 0), node());
        w.run_for(secs(10));
    });
    assert!(unfinished.contains("without `finish`"), "{unfinished}");
}

#[test]
fn a_switched_off_check_is_in_the_log() {
    let mut w = World::new(1);
    w.switch_off(Check::K8, "this node is broken on purpose");
    w.add("A", (0, 0), node().broken(Broken::SignsInHandler));
    w.run_for(secs(300));
    w.finish();
    let log = w.log().text();
    assert!(log.contains("K8") && log.contains("because this node is broken on purpose"));
}
