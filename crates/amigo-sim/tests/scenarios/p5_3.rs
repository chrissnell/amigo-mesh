//! Changes that could cut off whoever made them, by a phone and by a signer. Whatever goes wrong,
//! the node can be reached again in the end.

use amigo_core::Event as CoreEvent;
use amigo_core::event::{Body, Destination, SendOptions, SendRequest};
use amigo_core::types::{
    ContactEntry, EpochSecs, IdentityKeys, IdentitySlot, Link, LocalOrigin, Port, SendToken,
};
use amigo_proto::{NodeType, PublicKey};
use amigo_radio::{Db, Dbm, Duration, Hertz};
use amigo_sim::app::{App, Event};
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::{Fault, NodeId, Stock, World, millis, secs};
use amigo_stock::Version;

const ADMIN: &str = "top secret";
/// In kHz. The first is that of all simulated nodes. With the second, the whole signal is in a band
/// where a node may send 1 % of the time. 868.0 MHz would be at the edge of it, and then a strict
/// limit ends these conversations.
const OLD: u32 = 869_618;
const NEW: u32 = 868_300;

const fn minutes(minutes: u64) -> Duration {
    secs(60 * minutes)
}

/// A line over USB to our node, and its reply.
fn type_line(w: &mut World, node: NodeId, line: &str) -> String {
    let from = LocalOrigin::Usb;
    CoreNode::said(w, node);
    CoreNode::give(w, node, CoreEvent::Command { from, line });
    w.run_for(secs(1));
    let said = CoreNode::said(w, node).into_iter();
    let mut replies = said.filter_map(|(_, said)| match said {
        Said::Reply(text) => Some(text),
        _ => None,
    });
    replies.next().unwrap_or_default()
}

/// Of an advert that our node sends now, in kHz.
fn frequency(w: &mut World, node: NodeId) -> u32 {
    let before = w.sent().len();
    type_line(w, node, "advert");
    w.run_for(secs(10));
    let sent = w.sent()[before..].iter().find(|sent| sent.node == node);
    let config = sent.expect("it sends an advert").config.unwrap();
    let Hertz(frequency) = config.frequency;
    frequency / 1000
}

/// A phone that is the admin of our repeater.
struct Mesh {
    w: World,
    phone: App,
    node: NodeId,
    key: PublicKey,
}

impl Mesh {
    fn new(seed: u64) -> Mesh {
        let mut w = World::new(seed);
        let phone = w.add("Phone", (0, 0), Stock::companion(Version::Current));
        let node = w.add_later(secs(5), "Ours", (0, 0), CoreNode::repeater());
        w.run_for(secs(3));
        let phone = App::open(&mut w, phone);
        w.run_for(secs(60));
        let password = format!("password {ADMIN}");
        type_line(&mut w, node, &password);
        type_line(&mut w, node, "advert");
        w.run_for(secs(10));
        let key = w.node::<CoreNode>(node).public_key(IdentitySlot::Relay);
        let mut mesh = Mesh {
            w,
            phone,
            node,
            key,
        };
        assert!(mesh.logs_in());
        mesh
    }

    fn logs_in(&mut self) -> bool {
        let Mesh { w, phone, key, .. } = self;
        phone.events(w);
        phone.log_in(w, key, ADMIN);
        w.run_for(secs(15));
        let events = phone.events(w);
        let events = events.iter();
        let mut logins = events.filter(|(_, event)| matches!(event, Event::LoggedIn(_)));
        logins.next().is_some()
    }

    fn asks(&mut self, line: &str) -> Option<String> {
        let Mesh { w, phone, key, .. } = self;
        phone.events(w);
        phone.command(w, key, line);
        w.run_for(secs(15));
        let mut events = phone.events(w).into_iter();
        events.find_map(|(_, event)| match event {
            Event::Text { kind: 1, text, .. } => Some(String::from_utf8(text).unwrap()),
            _ => None,
        })
    }

    /// `CMD_SET_RADIO_PARAMS` of the phone's own radio.
    fn tune(&mut self, khz: u32) {
        let values = [khz.to_le_bytes(), 62_500_u32.to_le_bytes()].concat();
        let frame = [&[11], &values[..], &[8, 5]].concat();
        self.phone.send(&mut self.w, &frame);
        self.w.run_for(secs(1));
    }

    /// The phone sets another frequency and restarts the node, which then uses it on trial. The
    /// phone stays where it is.
    fn begins_radio_trial(&mut self) {
        let line = format!("set radio {}.{},62.5,8,5", NEW / 1000, NEW % 1000);
        assert_eq!(self.asks(&line).as_deref(), Some("OK - reboot to apply"));
        assert_eq!(self.frequency(), OLD);
        self.asks("reboot");
        assert_eq!(self.frequency(), NEW);
        assert!(self.minutes_left().is_some());
    }

    fn frequency(&mut self) -> u32 {
        frequency(&mut self.w, self.node)
    }

    fn minutes_left(&mut self) -> Option<u64> {
        let status = self.w.node::<CoreNode>(self.node).core().status();
        let trial = status.trials.into_iter().flatten().next();
        trial.map(|trial| trial.left.as_secs().div_ceil(60))
    }

    /// The admin can do everything there, and not on the other frequency.
    fn is_only_on(&mut self, khz: u32) {
        assert_eq!(self.frequency(), khz);
        assert_eq!(self.minutes_left(), None);
        for phone in [OLD, NEW] {
            self.tune(phone);
            assert_eq!(self.logs_in(), phone == khz, "{phone}");
            assert_eq!(self.asks("get role").is_some(), phone == khz, "{phone}");
        }
    }
}

#[test]
fn admin_confirms_new_radio_settings() {
    let mut mesh = Mesh::new(1);
    mesh.begins_radio_trial();
    mesh.tune(NEW);
    // The session from before still works, and proves nothing.
    assert!(mesh.asks("get role").is_some());
    assert!(mesh.minutes_left().is_some());
    assert!(mesh.logs_in());
    assert!(mesh.minutes_left().is_some());
    assert!(mesh.asks("get role").is_some());
    assert_eq!(mesh.minutes_left(), None);
    mesh.w.run_for(minutes(20));
    mesh.w.fault(mesh.node, Fault::PowerCut);
    mesh.w.run_for(secs(10));
    mesh.is_only_on(NEW);
    mesh.w.finish();
}

/// Nobody can hear the node on the new frequency.
#[test]
fn unreachable_settings_are_undone() {
    for fault in [None, Some(Fault::Reboot), Some(Fault::SavesFail(true))] {
        let mut mesh = Mesh::new(2);
        mesh.begins_radio_trial();
        assert!(!mesh.logs_in());
        if let Some(fault) = fault {
            mesh.w.fault(mesh.node, fault);
        }
        mesh.w
            .run_for(minutes(if fault == Some(Fault::Reboot) { 1 } else { 15 }));
        assert_eq!(mesh.frequency(), OLD);
        mesh.w.fault(mesh.node, Fault::SavesFail(false));
        mesh.is_only_on(OLD);
        mesh.w.finish();
    }
}

/// The node hears the admin on the new settings, and the admin does not hear the node.
#[test]
fn lost_replies_do_not_confirm() {
    let mut mesh = Mesh::new(3);
    mesh.begins_radio_trial();
    mesh.tune(NEW);
    let phone = mesh.phone.node();
    mesh.w.cut_one_way(mesh.node, phone);
    for _ in 0..3 {
        assert!(!mesh.logs_in());
        mesh.w.run_for(minutes(2));
    }
    assert!(mesh.minutes_left().is_some());
    mesh.w.run_for(minutes(10));
    mesh.w.restore(mesh.node, phone);
    mesh.is_only_on(OLD);
    mesh.w.finish();
}

/// The node sleeps during the trial with its memory on, so its clock goes on.
#[test]
fn node_that_sleeps_during_a_trial_can_be_reached() {
    for (asleep, kept) in [(4, true), (30, false)] {
        let mut mesh = Mesh::new(4);
        mesh.begins_radio_trial();
        mesh.tune(NEW);
        assert!(mesh.logs_in());
        mesh.w.fault(mesh.node, Fault::Sleep);
        mesh.w.run_for(minutes(asleep));
        mesh.w.fault(mesh.node, Fault::Wake);
        mesh.w.run_for(secs(5));
        assert_eq!(mesh.asks("get role").is_some(), kept);
        mesh.w.run_for(minutes(16));
        mesh.is_only_on(if kept { NEW } else { OLD });
        mesh.w.finish();
    }
}

/// Everything that was on air before the restart is heard again during the trial: the admin's
/// login and commands, and what the node itself has sent. The restart has made the node forget
/// which packets it knows.
#[test]
fn reflected_or_replayed_login_does_not_confirm() {
    let mut mesh = Mesh::new(5);
    mesh.w.take_sent();
    assert!(mesh.logs_in());
    assert!(mesh.asks("get role").is_some());
    let old = mesh.w.take_sent();
    assert!(old.len() >= 4);
    mesh.begins_radio_trial();
    for _ in 0..2 {
        for sent in &old {
            let again = CoreEvent::Received {
                link: Link::LORA,
                bytes: &sent.frame,
                snr: Db::from_whole(8),
                rssi: Dbm::from_whole(-80),
                airtime: millis(500),
            };
            CoreNode::give(&mut mesh.w, mesh.node, again);
            mesh.w.run_for(secs(5));
        }
    }
    assert!(mesh.minutes_left().is_some());
    mesh.w.run_for(minutes(15));
    mesh.is_only_on(OLD);
    mesh.w.finish();
}

fn keys(n: u8) -> IdentityKeys {
    let mut private = [0x40; 64];
    private[2] = n;
    IdentityKeys::from_private(&private).unwrap()
}

/// A signed command from one node of ours to another. Returns whether the reply came.
fn sign(w: &mut World, from: NodeId, to: PublicKey, token: u32, line: &str) -> bool {
    let request = SendRequest {
        token: SendToken(token),
        from: IdentitySlot::Endpoint,
        to: Destination::Contact(to),
        body: Body::Signed {
            port: Port::ADMIN,
            bytes: line.as_bytes(),
            want_reply: true,
        },
        options: SendOptions::default(),
    };
    CoreNode::said(w, from);
    CoreNode::give(w, from, CoreEvent::Send(request));
    w.run_for(secs(40));
    let mut said = CoreNode::said(w, from).into_iter();
    said.any(|(_, said)| matches!(said, Said::Ended { outcome, .. } if outcome == "Replied"))
}

/// Without stock admin nobody can log in, so this is the only way over the mesh. The signer waits
/// for the reply to each command.
#[test]
fn signer_confirms_with_stock_admin_off() {
    for confirms in [true, false] {
        let w = &mut World::new(6);
        let [signer, ours] = [1, 2].map(keys);
        let contact =
            |keys: &IdentityKeys| ContactEntry::new(*keys.public(), NodeType::CHAT, EpochSecs(0));
        let to = *ours.public();
        let remote = CoreNode::companion()
            .key(IdentitySlot::Endpoint, signer.clone())
            .contact(contact(&ours));
        let node = CoreNode::companion()
            .key(IdentitySlot::Endpoint, ours)
            .contact(contact(&signer))
            .signer(*signer.public())
            .settings(|settings| settings.access.stock_admin = false);
        let remote = w.add("Signer", (0, 0), remote);
        let node = w.add("Ours", (0, 0), node);
        w.run_for(secs(60));

        let line = format!("set radio {}.{},62.5,8,5", NEW / 1000, NEW % 1000);
        assert!(sign(w, remote, to, 1, &line));
        sign(w, remote, to, 2, "reboot");
        w.run_for(secs(10));
        assert_eq!(frequency(w, node), NEW);
        // The signer follows, at his own node, where nothing is on trial.
        assert_eq!(type_line(w, remote, &line), "OK - reboot to apply");
        w.fault(remote, Fault::Reboot);
        w.run_for(secs(60));

        let is_on_trial = |w: &mut World| type_line(w, node, "trial") != "> none";
        assert!(is_on_trial(w));
        assert!(sign(w, remote, to, 3, "ver"));
        assert!(is_on_trial(w), "one is not enough");
        if confirms {
            assert!(sign(w, remote, to, 4, "ver"));
            assert!(!is_on_trial(w));
        }
        w.run_for(minutes(15));
        assert_eq!(frequency(w, node), if confirms { NEW } else { OLD });
        assert_eq!(sign(w, remote, to, 5, "ver"), confirms);
        w.finish();
    }
}
