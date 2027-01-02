//! Commands typed at a repeater of ours, and what they do to the mesh around it.

use amigo_core::Event;
use amigo_core::types::LocalOrigin;
use amigo_proto::{Packet, PayloadType};
use amigo_radio::Duration;
use amigo_sim::app::App;
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::{Fault, NodeId, Region, Regions, Stock, World, millis, secs};
use amigo_stock::Version;

fn give(w: &mut World, node: NodeId, line: &str) {
    let from = LocalOrigin::Usb;
    CoreNode::give(w, node, Event::Command { from, line });
}

fn replies(w: &mut World, node: NodeId) -> Vec<String> {
    let said = CoreNode::said(w, node).into_iter();
    let replies = said.filter_map(|(_, said)| match said {
        Said::Reply(text) => Some(text),
        _ => None,
    });
    replies.collect()
}

/// Types a line, and waits for its one reply.
#[track_caller]
fn expect(w: &mut World, node: NodeId, line: &str, reply: &str) {
    replies(w, node);
    give(w, node, line);
    w.run_for(secs(1));
    assert_eq!(replies(w, node), [reply], "{line:?}");
}

/// Alice and Bob with their applications, and a repeater of ours between them.
struct Mesh {
    w: World,
    alice: App,
    bob: App,
    relay: NodeId,
}

impl Mesh {
    fn new() -> Mesh {
        let mut w = World::new(1);
        let [alice, bob] =
            ["Alice", "Bob"].map(|name| w.add(name, (0, 0), Stock::companion(Version::Current)));
        let relay = w.add("R", (0, 0), CoreNode::repeater());
        w.only_links(&[(alice, relay), (relay, bob)]);
        w.run_for(secs(3));
        let [alice, bob] = [alice, bob].map(|node| {
            let app = App::open(&mut w, node);
            app.set_channel(&mut w, 1, "test", &[7; 16]);
            app
        });
        w.run_for(secs(60));
        let mut mesh = Mesh {
            w,
            alice,
            bob,
            relay,
        };
        assert!(mesh.text_arrives("at first"));
        mesh
    }

    /// Whether a channel text from Alice reaches Bob. The repeater must have relayed it then, and
    /// only then.
    fn text_arrives(&mut self, text: &str) -> bool {
        let w = &mut self.w;
        self.bob.events(w);
        w.take_sent();
        self.alice.channel_text(w, 1, text);
        w.run_for(secs(8));
        let arrived = self.bob.events(w).into_iter().any(|(_, event)| {
            matches!(event, amigo_sim::app::Event::ChannelText { text: got, .. }
                if got.ends_with(text.as_bytes()))
        });
        let is_text = |frame: &[u8]| {
            Packet::parse(frame).is_ok_and(|packet| packet.payload_type == PayloadType::GrpTxt)
        };
        let sent = w.take_sent().into_iter();
        let relayed = sent.filter(|sent| sent.node == self.relay && is_text(&sent.frame));
        assert_eq!(relayed.count(), usize::from(arrived), "{text}");
        arrived
    }
}

/// The repeater relays a region once `region load` has brought it, and none after it is gone.
#[test]
fn region_load_changes_what_is_relayed() {
    let mut mesh = Mesh::new();
    let relay = mesh.relay;
    mesh.alice.set_region(&mut mesh.w, Some("west"));
    assert!(!mesh.text_arrives("unknown region"));

    for (list, arrives, loaded) in [
        (&[" west F", "  hill F"][..], true, "OK - loaded 2 regions"),
        (&[" east F"][..], false, "OK - loaded 1 regions"),
        (&[" west"][..], false, "OK - loaded 1 regions"),
    ] {
        give(&mut mesh.w, relay, "region load");
        for line in list {
            give(&mut mesh.w, relay, line);
        }
        mesh.w.run_for(secs(1));
        assert_eq!(replies(&mut mesh.w, relay), [""; 0]);
        // For the simulator's checks.
        let table = list.iter().map(|line| Region {
            name: line.trim().trim_end_matches(" F").to_owned(),
            floods: line.ends_with(" F"),
        });
        mesh.w.rules(relay).regions = Regions {
            table: table.collect(),
            ..Regions::default()
        };
        expect(&mut mesh.w, relay, "", loaded);
        assert_eq!(mesh.text_arrives(loaded), arrives, "{list:?}");
    }
    mesh.w.finish();
}

/// On other radio settings the repeater hears nobody, and it comes back by itself.
#[test]
fn tempradio_ends_by_itself() {
    let mut mesh = Mesh::new();
    let relay = mesh.relay;
    let reply = "OK - temp params for 1 mins";
    expect(&mut mesh.w, relay, "tempradio 868.0,125,7,5,1", reply);
    mesh.w.run_for(secs(3));
    assert!(!mesh.text_arrives("nobody relays this"));
    expect(&mut mesh.w, relay, "get radio", "> 869.6179809,62.5,8,5");
    mesh.w.run_for(secs(55));
    assert!(mesh.text_arrives("back again"));
    mesh.w.finish();
}

/// A setting is in use when its command is answered, and not at all if it could not be saved.
#[test]
fn settings_count_once_they_are_saved() {
    let mut mesh = Mesh::new();
    let relay = mesh.relay;
    mesh.w.fault(relay, Fault::SavesFail(true));
    expect(&mut mesh.w, relay, "set repeat off", "Err - save failed");
    assert!(mesh.text_arrives("still relayed"));
    mesh.w.fault(relay, Fault::SavesFail(false));

    mesh.w.save_time(millis(500));
    give(&mut mesh.w, relay, "set repeat off");
    give(&mut mesh.w, relay, "1a|get repeat");
    mesh.w.run_for(Duration::from_millis(400));
    assert_eq!(replies(&mut mesh.w, relay), ["1a|Err - busy"]);
    mesh.w.run_for(secs(1));
    assert_eq!(replies(&mut mesh.w, relay), ["OK - repeat is now OFF"]);
    assert!(!mesh.text_arrives("not relayed"));

    // It is still so after a restart.
    mesh.w.fault(relay, Fault::Reboot);
    mesh.w.run_for(secs(30));
    assert!(!mesh.text_arrives("still not relayed"));
    expect(&mut mesh.w, relay, "set repeat on", "OK - repeat is now ON");
    assert!(mesh.text_arrives("relayed again"));
    mesh.w.finish();
}
