//! Relaying: the same runs with MeshCore's repeaters, with ours, and with both.

use amigo_proto::{Packet, PayloadType};
use amigo_sim::app::{Event, key_of};
use amigo_sim::core_node::CoreNode;
use amigo_sim::{App, NodeId, Stock, World, secs};
use amigo_stock::Version;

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
        let (start, name) = (secs(5 * i as u64), format!("R{i}"));
        if self.is_ours(i) {
            w.add_later(start, &name, (0, 0), CoreNode::repeater())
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

/// How many packets of this type each node has sent since the last time.
fn sent_by(w: &mut World, kind: PayloadType, nodes: &[NodeId]) -> Vec<usize> {
    let sent = w.take_sent();
    let is_it = |frame: &[u8]| Packet::parse(frame).unwrap().payload_type == kind;
    let count = |node: &NodeId| {
        let of_node = sent.iter().filter(|sent| sent.node == *node);
        of_node.filter(|sent| is_it(&sent.frame)).count()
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
