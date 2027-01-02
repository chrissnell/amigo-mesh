use std::collections::BTreeMap;

use amigo_sim::app::Event;
use amigo_sim::compare::{Comparison, Outcome};
use amigo_sim::{App, Instant, NodeId, Stock, World, secs, stock_versions};
use amigo_stock::Version;

use crate::seeds;

const TEXTS: usize = 20;

/// Five repeaters in a line, and a companion at the first, third and last. The companions take turns to
/// write to a channel. `version` is that of each repeater.
fn channel_texts(seed: u64, version: impl Fn(usize) -> Version) -> Outcome {
    let mut world = World::new(seed);
    let w = &mut world;
    let relays: Vec<NodeId> = (0..5)
        .map(|i| {
            // Not all at once, because each sends an advert soon after it starts.
            let start = secs(5 * i as u64);
            w.add_later(start, &format!("R{i}"), (0, 0), Stock::repeater(version(i)))
        })
        .collect();
    let people: Vec<NodeId> = ["Alice", "Bob", "Carol"]
        .iter()
        .map(|name| w.add(name, (0, 0), Stock::companion(Version::Current)))
        .collect();
    let mut links: Vec<_> = relays.windows(2).map(|p| (p[0], p[1])).collect();
    links.extend(
        people
            .iter()
            .copied()
            .zip([relays[0], relays[2], relays[4]]),
    );
    w.only_links(&links);
    w.run_for(secs(3));
    let apps: Vec<App> = people
        .iter()
        .map(|i| {
            let app = App::open(w, *i);
            app.set_channel(w, 1, "test", &[7; 16]);
            app
        })
        .collect();
    w.run_for(secs(60));
    for app in &apps {
        app.events(w);
    }

    let mut sent: BTreeMap<String, Instant> = BTreeMap::new();
    for n in 0..TEXTS {
        let text = format!("text {n:02}");
        sent.insert(text.clone(), w.now());
        apps[n % apps.len()].channel_text(w, 1, &text);
        w.run_for(secs(15));
    }
    let mut delays = Vec::new();
    for app in &apps {
        for (at, event) in app.events(w) {
            if let Event::ChannelText { text, .. } = event {
                // "Alice: text 01"
                let text = String::from_utf8(text).unwrap();
                let text = text.split_once(": ").unwrap().1;
                delays.push(at.since(sent[text]));
            }
        }
    }
    w.finish();
    Outcome {
        expected: (TEXTS * (apps.len() - 1)) as u32,
        delays,
        airtime: w.stats().airtime,
        frames: w.stats().frames,
    }
}

/// Repeaters of the previous version do not make a mesh of the current one worse.
#[test]
fn channel_texts_with_older_repeaters() {
    let mut comparison = Comparison::default();
    comparison.add("current", &seeds(), |seed| {
        channel_texts(seed, |_| Version::Current)
    });
    if stock_versions().contains(&Version::Previous) {
        comparison.add("every second one older", &seeds(), |seed| {
            channel_texts(seed, |i| {
                if i % 2 == 1 {
                    Version::Previous
                } else {
                    Version::Current
                }
            })
        });
        comparison.add("all older", &seeds(), |seed| {
            channel_texts(seed, |_| Version::Previous)
        });
    }
    comparison.check();
    let outcomes = &comparison.runs[0].outcomes;
    assert!(outcomes.iter().all(|o| o.delays.len() > TEXTS));
}
