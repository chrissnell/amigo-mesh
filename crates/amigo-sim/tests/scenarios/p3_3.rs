//! Application messages and signed commands.

use std::collections::BTreeMap;

use amigo_core::envelope::{APP_REQUEST_TYPE, Request};
use amigo_core::event::{Body, Destination, ReplyRequest, SendOptions, SendRequest};
use amigo_core::types::{
    ContactEntry, EpochSecs, IdentityKeys, IdentitySlot, Port, SendToken, Trust,
};
use amigo_proto::{NodeType, Packet, PayloadType, PublicKey};
use amigo_radio::{Access, Dbm, Hertz, Instant, LoraParams, RadioConfig};
use amigo_sim::app::key_of;
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::{
    AirEvent, App, Boot, Check, Fault, Link, NodeId, NodeOut, SimNode, Stock, TxTag, World, secs,
};
use amigo_stock::{Functions, PacketSpec, Version};

const V: Version = Version::Current;
const PORT: Port = Port(20);

fn our_keys(i: u8) -> IdentityKeys {
    let mut private = [0x40; 64];
    private[2] = i;
    IdentityKeys::from_private(&private).unwrap()
}

/// Two companions that know each other. The first may give the second commands.
fn two(w: &mut World) -> [(NodeId, PublicKey); 2] {
    let keys = [1, 2].map(our_keys);
    let public = [0, 1].map(|i: usize| *keys[i].public());
    let add = |w: &mut World, name, i: usize| {
        let contact = ContactEntry::new(public[1 - i], NodeType::CHAT, EpochSecs(0));
        let mut node = CoreNode::companion()
            .key(IdentitySlot::Endpoint, keys[i].clone())
            .contact(contact);
        if i == 1 {
            node = node.signer(public[0]);
        }
        (w.add(name, (0, 0), node), public[i])
    };
    [add(w, "Sender", 0), add(w, "Receiver", 1)]
}

/// An application on the node takes data and commands for the port. It has to say so again after
/// each start.
fn listen(w: &mut World, node: NodeId) {
    let event = amigo_core::Event::PortRoom {
        port: PORT,
        room: Some(8),
        signed_only: false,
    };
    CoreNode::give(w, node, event);
}

fn send(w: &mut World, from: NodeId, to: PublicKey, token: u32, body: Body<'_>) {
    let request = SendRequest {
        token: SendToken(token),
        from: IdentitySlot::Endpoint,
        to: Destination::Contact(to),
        body,
        options: SendOptions::default(),
    };
    CoreNode::give(w, from, amigo_core::Event::Send(request));
}

/// Every question is delivered once and gets its answer, over two MeshCore repeaters on links that
/// lose packets.
#[test]
fn answers_over_stock_repeaters() {
    let w = &mut World::new(1);
    let [(sender, _), (receiver, key)] = two(w);
    let first = w.add("R1", (0, 0), Stock::repeater(V));
    let second = w.add("R2", (0, 0), Stock::repeater(V));
    w.only_links(&[(sender, first), (first, second), (second, receiver)]);
    w.losses(first, second, 100_000);
    w.run_for(secs(60));
    listen(w, receiver);

    let mut delivered = BTreeMap::new();
    let mut answered = 0;
    let mut ended = BTreeMap::new();
    for i in 0..20 {
        let bytes = [i; 3];
        let body = Body::Port {
            port: PORT,
            bytes: &bytes,
            want_reply: true,
        };
        send(w, sender, key, i.into(), body);
        for _ in 0..60 {
            w.run_for(secs(1));
            for (_, said) in CoreNode::said(w, receiver) {
                let Said::Delivered {
                    text, trust, reply, ..
                } = said
                else {
                    continue;
                };
                assert_eq!(trust, Trust::Contact);
                *delivered.entry(text.clone()).or_insert(0) += 1;
                let bytes = [&b"re "[..], &text].concat();
                let to = reply.expect("it wants an answer");
                let reply = ReplyRequest { to, bytes: &bytes };
                CoreNode::give(w, receiver, amigo_core::Event::Reply(reply));
            }
            for (_, said) in CoreNode::said(w, sender) {
                match said {
                    Said::Delivered { text, .. } => {
                        assert_eq!(text, [&b"re "[..], &bytes].concat());
                        answered += 1;
                    }
                    Said::Ended { token, outcome } => {
                        assert_eq!(ended.insert(token.0, outcome), None, "two outcomes");
                    }
                    _ => {}
                }
            }
        }
    }
    assert_eq!(ended.len(), 20);
    assert!(delivered.values().all(|times| *times == 1), "{delivered:?}");
    let replied = ended.values().filter(|outcome| *outcome == "Replied");
    let replied = replied.count();
    assert_eq!(answered, replied);
    assert!(replied >= 18, "{ended:?}");
    w.finish();
}

/// Commands while the receiver loses power, restarts, and cannot save. Somebody has recorded them
/// all, and sends them again and again. K5 looks at every command that is carried out: its number
/// was saved before.
#[test]
fn signed_commands_happen_once() {
    for seed in 1..=8 {
        let w = &mut World::new(seed);
        let [(sender, _), (receiver, key)] = two(w);
        let attacker = w.add("Attacker", (0, 0), Raw(0));
        w.only_links(&[(sender, receiver), (attacker, receiver)]);
        w.run_for(secs(60));
        w.take_sent();

        let mut carried_out = BTreeMap::new();
        let mut recorded = Vec::new();
        let mut ended = Vec::new();
        for i in 0..30_u8 {
            listen(w, receiver);
            let bytes = [i; 3];
            let body = Body::Signed {
                port: PORT,
                bytes: &bytes,
                want_reply: false,
            };
            send(w, sender, key, i.into(), body);
            // Somewhere between the first packet and the end of the save.
            w.run_for(amigo_sim::millis(150 * u64::from(i % 10) + 100 * seed));
            match i % 4 {
                0 => w.fault(receiver, Fault::PowerCut),
                1 => w.fault(receiver, Fault::Reboot),
                2 => w.fault(receiver, Fault::SavesFail(true)),
                _ => w,
            };
            w.run_for(secs(2));
            listen(w, receiver);
            w.fault(receiver, Fault::SavesFail(false));
            w.run_for(secs(30));
            let sent = w.take_sent();
            let frames = sent.iter().filter(|sent| sent.node == sender);
            recorded.extend(frames.map(|sent| sent.frame.clone()));
            for frame in recorded.iter().rev().take(4).chain(recorded.first()) {
                w.input(attacker, frame);
                w.run_for(secs(3));
            }
            for (_, said) in CoreNode::said(w, receiver) {
                if let Said::Delivered { text, trust, .. } = said {
                    assert_eq!(trust, Trust::Signed);
                    *carried_out.entry(text).or_insert(0) += 1;
                }
            }
            for (_, said) in CoreNode::said(w, sender) {
                if let Said::Ended { outcome, .. } = said {
                    ended.push(outcome);
                }
            }
        }
        assert!(
            carried_out.values().all(|times| *times == 1),
            "{carried_out:?}"
        );
        assert!(carried_out.len() >= 20, "{} {ended:?}", carried_out.len());
        w.finish();
    }
}

/// Nobody can command a node by being its contact.
#[test]
fn unlisted_signer_is_refused() {
    let w = &mut World::new(1);
    let [(sender, back), (receiver, _)] = two(w);
    w.run_for(secs(60));
    listen(w, sender);
    let body = Body::Signed {
        port: PORT,
        bytes: b"on",
        want_reply: false,
    };
    send(w, receiver, back, 1, body);
    w.run_for(secs(30));
    let said: Vec<_> = CoreNode::said(w, receiver)
        .into_iter()
        .map(|(_, said)| said)
        .collect();
    let refused = Said::Ended {
        token: SendToken(1),
        outcome: "Failed(Refused)".to_owned(),
    };
    assert_eq!(said, [refused]);
    assert_eq!(CoreNode::said(w, sender), []);
    w.finish();
}

/// Sends the bytes that it is given.
struct Raw(u64);

impl SimNode for Raw {
    fn boot(&mut self, _: Instant, _: &Boot<'_>, out: &mut NodeOut) {
        out.configure(RadioConfig {
            frequency: Hertz(869_618_000),
            lora: LoraParams {
                bandwidth: Hertz(62_500),
                sf: 8,
                cr: 5,
            },
            power: Dbm::from_whole(10),
            cad: false,
            int_thresh: 0,
            rx_boosted: true,
            fem_rx_gain: true,
            recalibrate_every: None,
        });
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

/// MeshCore's programs say nothing to our request type, and do not take its time either: an
/// earlier request still gets its answer after it.
#[test]
fn unknown_type_stock_silent() {
    const LOGIN: u8 = 7;
    const REQUEST: u8 = 0;
    const TELEMETRY: u8 = 3;
    let programs: [(&str, fn(Version) -> Stock); 3] = [
        ("Repeater", Stock::repeater),
        ("Sensor", Stock::sensor),
        ("Companion", Stock::companion),
    ];
    let functions = Functions::open(V).unwrap();
    let ours = functions.key_pair(&[9; 32]);
    for (name, program) in programs {
        let w = &mut World::new(1);
        let stock = w.add(name, (0, 0), program(V));
        let us = w.add("Ours", (0, 0), Raw(0));
        let key = key_of(w, stock);
        w.run_for(secs(60));
        let time = w.unix_time();
        let ask = |w: &mut World, kind, plain: &[u8]| {
            let spec = PacketSpec {
                kind,
                route: 1,
                hash_size: 1,
                path_len: 0,
                path: &[],
                sender: Some(&ours.private),
                peer: Some(&key.0),
                channel: None,
                region_key: None,
                plain,
                returned_path_len: 0,
                returned_path: &[],
                extra_type: 0,
                remaining: 0,
                time: 0,
                tag: 0,
                auth: 0,
                flags: 0,
                random: 0,
            };
            w.take_sent();
            w.input(us, &functions.packet(&spec).unwrap());
            w.run_for(secs(20));
            let sent = w.take_sent().into_iter().filter(|sent| sent.node == stock);
            let kinds = sent.map(|sent| Packet::parse(&sent.frame).unwrap().payload_type);
            let answers =
                kinds.filter(|kind| matches!(kind, PayloadType::Response | PayloadType::Path));
            answers.count()
        };
        if name == "Companion" {
            let app = App::open(w, stock);
            let none = [0xFF_u8];
            let contact = [&[9], &ours.public[..], &[1, 0], &none, &[0; 64 + 32 + 4]].concat();
            app.send(w, &contact);
            // Everybody may ask for its telemetry.
            app.send(w, &[38, 0, 2]);
        } else {
            let login = [&time.to_le_bytes()[..], b"password\0"].concat();
            assert_eq!(ask(w, LOGIN, &login), 1, "{name}");
        }
        let request = Request {
            tag: time + 1000,
            port: PORT,
            want_reply: false,
            from_greater: ours.public > key.0,
            number: None,
            data: b"21.5",
        };
        let request = request.encode().unwrap();
        assert_eq!(request.as_slice()[4], APP_REQUEST_TYPE);
        assert_eq!(ask(w, REQUEST, request.as_slice()), 0, "{name}");
        let earlier = (time + 500).to_le_bytes();
        let telemetry = [&earlier[..], &[TELEMETRY], &[0; 8]].concat();
        assert_eq!(ask(w, REQUEST, &telemetry), 1, "{name}");
        w.finish();
    }
}
