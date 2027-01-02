//! What our repeater says about the packets that it relays.

use amigo_core::settings::UsbLog;
use amigo_sim::app::App;
use amigo_sim::core_node::CoreNode;
use amigo_sim::{NodeId, Stock, World, secs};
use amigo_stock::Version;

fn repeater(w: &mut World, name: &str) -> NodeId {
    w.add_later(secs(5), name, (0, 0), Stock::repeater(Version::Current))
}

fn relayed_and_came_back(w: &mut World, node: NodeId) -> (u32, u32) {
    let counters = w.node::<CoreNode>(node).core().status().counters;
    (counters.relayed_flood, counters.came_back)
}

/// Alice is heard by our repeater and by Near. Far hears only ours, if it is there.
fn run(with_far: bool) -> (u32, u32) {
    let w = &mut World::new(1);
    let ours = CoreNode::repeater().settings(|settings| settings.usb_log = UsbLog::Details);
    let ours = w.add("Ours", (0, 0), ours);
    let (near, far) = (repeater(w, "Near"), repeater(w, "Far"));
    let alice = w.add("Alice", (0, 0), Stock::companion(Version::Current));
    let mut links = vec![(alice, ours), (alice, near), (near, ours)];
    if with_far {
        links.push((ours, far));
    }
    w.only_links(&links);
    w.run_for(secs(3));
    let app = App::open(w, alice);
    app.set_channel(w, 1, "test", &[7; 16]);
    w.run_for(secs(120));

    let before = relayed_and_came_back(w, ours);
    for text in ["one", "two", "three"] {
        app.channel_text(w, 1, text);
        w.run_for(secs(40));
    }
    let after = relayed_and_came_back(w, ours);
    w.finish();
    (after.0 - before.0, after.1 - before.1)
}

#[test]
fn a_relayed_packet_that_another_node_repeats_came_back_through_us() {
    assert_eq!(run(true), (3, 3));
}

/// Near repeats the same packets, and ours hears that, but Near had them from Alice.
#[test]
fn a_copy_that_took_another_way_does_not_count() {
    assert_eq!(run(false), (3, 0));
}
