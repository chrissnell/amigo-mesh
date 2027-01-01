//! Runs over long times. `make sim-long` runs them with 30 seeds.

use amigo_sim::app::{Event, key_of};
use amigo_sim::{
    App, Fault, FaultPlan, Flooder, NodeId, Stock, check_repeatable, millis, secs, seeds,
    stock_versions,
};

const DAY: u64 = 86_400;

/// 50 nodes spread over 15 km by 15 km, for a day, with a reboot now and then.
#[test]
fn a_day_of_fifty_nodes_repeats() {
    for seed in seeds() {
        check_repeatable(seed, |w| {
            let mut places = w.seed().stream("places");
            let plan = FaultPlan {
                every: secs(DAY / 2),
                faults: vec![
                    Fault::Reboot.into(),
                    Fault::PowerCut.into(),
                    Fault::RadioReset.into(),
                ],
            };
            let ids: Vec<NodeId> = (0..50)
                .map(|i| {
                    let place = (places.below(15_000) as i32, places.below(15_000) as i32);
                    let node = Flooder::new().every(secs(1800)).stop_at(secs(DAY));
                    w.add(&format!("N{i}"), place, node)
                })
                .collect();
            for id in &ids {
                w.plan_faults(*id, &plan, secs(DAY));
            }
            w.run_for(secs(DAY));
            let stats = w.stats();
            assert!(stats.frames > 10_000, "{stats:?}");
        });
    }
}

/// Alice - R1 - R2 - R3 - Bob for a day, with a text every ten minutes. The step is 10 ms.
#[test]
fn a_day_of_stock_nodes_repeats() {
    for version in stock_versions() {
        for seed in seeds() {
            check_repeatable(seed, |w| {
                let step = millis(10);
                let ids = [
                    w.add("Alice", (0, 0), Stock::companion(version).step(step)),
                    w.add("R1", (0, 0), Stock::repeater(version).step(step)),
                    w.add_later(secs(5), "R2", (0, 0), Stock::repeater(version).step(step)),
                    w.add_later(secs(10), "R3", (0, 0), Stock::repeater(version).step(step)),
                    w.add("Bob", (0, 0), Stock::companion(version).step(step)),
                ];
                let links: Vec<_> = ids.windows(2).map(|p| (p[0], p[1])).collect();
                w.only_links(&links);
                w.run_for(secs(60));
                let [alice, bob] = [ids[0], ids[4]].map(|i| App::open(w, i));
                for _ in 0..2 {
                    for app in [alice, bob] {
                        app.advert(w, true);
                        w.run_for(secs(30));
                    }
                }
                let to = key_of(w, ids[4]);
                bob.events(w);
                for n in 0..143 {
                    alice.text(w, &to, &format!("text {n}"));
                    w.run_for(secs(600));
                }
                let events = bob.events(w);
                let texts = events.iter();
                let texts = texts.filter(|(_, e)| matches!(e, Event::Text { .. }));
                let texts = texts.count();
                w.say(format!("{texts} texts arrived"));
                assert!(texts > 130, "{texts}");
            });
        }
    }
}
