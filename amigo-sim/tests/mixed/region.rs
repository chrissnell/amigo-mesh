use amigo_proto::{Packet, PayloadType, Route};
use amigo_sim::app::{Event, key_of, set_regions};
use amigo_sim::{App, NodeId, Region, Regions, Stock, World, secs};

use crate::people::text;
use crate::{Versions, every_mix};

/// Alice - R1 - R2 - Bob, with two bytes of path for each hop. The repeaters relay only the region "test".
fn region(w: &mut World, versions: Versions) {
    let Versions { relay, rest } = versions;
    let alice = w.add("Alice", (0, 0), Stock::companion(rest));
    let r1 = w.add("R1", (0, 0), Stock::repeater(relay));
    let r2 = w.add("R2", (0, 0), Stock::repeater(rest));
    let bob = w.add("Bob", (0, 0), Stock::companion(rest));
    w.only_links(&[(alice, r1), (r1, r2), (r2, bob)]);
    w.run_for(secs(3));
    let [a, b] = [alice, bob].map(|i| {
        let app = App::open(w, i);
        app.set_path_hash_size(w, 2);
        app
    });
    w.run_for(secs(30));
    for _ in 0..2 {
        for app in [a, b] {
            app.advert(w, true);
            w.run_for(secs(15));
        }
    }
    let regions = Regions {
        table: vec![Region {
            name: "test".to_owned(),
            floods: true,
        }],
        wildcard: false,
        default: None,
    };
    for i in [r1, r2] {
        set_regions(w, i, &regions);
    }
    let to = key_of(w, bob);
    b.events(w);

    a.text(w, &to, "no region");
    w.run_for(secs(20));
    let got = |events: &[(_, Event)]| events.iter().any(|(_, e)| matches!(e, Event::Text { .. }));
    assert!(!got(&b.events(w)), "relayed without a region");

    let first = w.sent().len();
    for app in [a, b] {
        app.set_region(w, Some("test"));
    }
    text(w, a, b, &to, "in the region");
    let relayed = |by: NodeId, hops: usize| {
        w.sent()[first..].iter().any(|s| {
            let packet = Packet::parse(&s.frame).unwrap();
            s.node == by
                && packet.payload_type == PayloadType::TxtMsg
                && matches!(packet.route, Route::TransportFlood(_))
                && packet.path.hash_size().len() == 2
                && packet.path.count() == hops
        })
    };
    assert!(relayed(r1, 1) && relayed(r2, 2));
}

#[test]
fn texts_in_a_region() {
    every_mix(region);
}
