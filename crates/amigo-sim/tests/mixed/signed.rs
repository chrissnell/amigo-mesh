//! Signed commands and data of our applications, which MeshCore's repeaters cannot read.

use amigo_core::Event as CoreEvent;
use amigo_core::event::{Body, Destination, SendOptions, SendRequest};
use amigo_core::types::{
    ContactEntry, EpochSecs, IdentityKeys, IdentitySlot, Port, SendToken, Trust,
};
use amigo_proto::{NodeType, Packet, PublicKey};
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::{NodeId, World, secs};

use crate::mesh::{Mix, POWER, Relay, line, mixes_of_versions, run_all, swaps};

const PORT: Port = Port(20);

/// Two companions of ours that know each other. The second takes commands from the first.
fn companions(w: &mut World) -> [(NodeId, PublicKey); 2] {
    let keys = [1, 2].map(|n| {
        let mut private = [0x40; 64];
        private[2] = n;
        IdentityKeys::from_private(&private).unwrap()
    });
    let public = [0, 1].map(|i: usize| *keys[i].public());
    [0, 1].map(|i| {
        let other = ContactEntry::new(public[1 - i], NodeType::CHAT, EpochSecs(0));
        let node = CoreNode::companion()
            .settings(|s| s.tx_power = POWER)
            .key(IdentitySlot::Endpoint, keys[i].clone())
            .contact(other);
        let node = if i == 1 { node.signer(public[0]) } else { node };
        (w.add(["Sender", "Receiver"][i], (0, 0), node), public[i])
    })
}

/// Sender - R0 - R1 - Receiver, on links that lose one frame in twenty.
fn over_relays(w: &mut World, mix: &Mix) {
    let relays: [Relay; 2] = mix.repeaters(w);
    let [(sender, _), (receiver, key)] = companions(w);
    let nodes = [sender, relays[0].node, relays[1].node, receiver];
    line(w, &nodes);
    for pair in nodes.windows(2) {
        w.losses(pair[0], pair[1], 50_000);
    }
    w.run_for(secs(40));
    for relay in relays {
        relay.quiet(w);
    }
    let listen = CoreEvent::PortRoom {
        port: PORT,
        room: Some(8),
        signed_only: false,
    };
    CoreNode::give(w, receiver, listen);
    w.run_for(secs(5));

    let mut arrived = 0;
    for n in 0..10_u8 {
        let bytes = [&[n; 40][..], b"data"].concat();
        let signed = n % 2 == 0;
        let (port, bytes, want_reply) = (PORT, &bytes[..], false);
        let body = if signed {
            Body::Signed {
                port,
                bytes,
                want_reply,
            }
        } else {
            Body::Port {
                port,
                bytes,
                want_reply,
            }
        };
        let request = SendRequest {
            token: SendToken(n.into()),
            from: IdentitySlot::Endpoint,
            to: Destination::Contact(key),
            body,
            options: SendOptions::default(),
        };
        w.take_sent();
        CoreNode::give(w, sender, CoreEvent::Send(request));
        w.run_for(secs(90));

        let said = CoreNode::said(w, receiver).into_iter();
        let delivered: Vec<_> = said
            .filter_map(|(_, said)| match said {
                Said::Delivered { text, trust, .. } => Some((text, trust)),
                _ => None,
            })
            .collect();
        let trust = if signed {
            Trust::Signed
        } else {
            Trust::Contact
        };
        assert!(
            delivered.is_empty() || delivered == [(bytes.to_vec(), trust)],
            "{delivered:?}"
        );
        arrived += delivered.len();
        let said = CoreNode::said(w, sender).into_iter();
        let ends = said.filter_map(|(_, said)| match said {
            Said::Ended { outcome, .. } => Some(outcome),
            _ => None,
        });
        let ends: Vec<_> = ends.collect();
        assert_eq!(ends.len(), 1, "{ends:?}");
        assert!(ends[0] != "Delivered" || delivered.len() == 1);

        // What a relay sends on, one of the two ends has made.
        let sent = w.take_sent();
        let payload = |frame: &[u8]| {
            let packet = Packet::parse(frame).unwrap();
            (packet.payload_type, packet.payload.to_vec())
        };
        let of_ends = sent.iter().filter(|s| [sender, receiver].contains(&s.node));
        let made: Vec<_> = of_ends.map(|sent| payload(&sent.frame)).collect();
        for sent in sent
            .iter()
            .filter(|s| relays.iter().any(|relay| relay.node == s.node))
        {
            assert!(
                made.contains(&payload(&sent.frame)),
                "a relay has altered it"
            );
        }
    }
    assert!(arrived >= 9, "{arrived} of 10");
    w.finish();
}

#[test]
fn relays_carry_what_they_cannot_read() {
    run_all(mixes_of_versions(&swaps(2)), over_relays, |_, _| {});
}
