extern crate std;

use amigo_proto::{PathHashSize, PathRef, PayloadType};

use super::*;
use crate::core::tests::{Node, relaying};
use crate::event::Event;
use crate::reply::{self, Sending, Way};

fn sending(owner: TxOwner) -> Sending<'static> {
    Sending {
        owner,
        way: Way::Direct(PathRef::empty(PathHashSize::One)),
        delay: Duration::ZERO,
        expects: TxExpects::Nothing,
        sign: false,
    }
}

/// The owner has given the packet up while it is on air. It is counted and freed all the same.
#[test]
fn result_of_a_send_that_has_ended_is_counted() {
    for (result, sent) in [(Event::TxDone as fn(TxToken) -> _, 1), (Event::TxFailed, 0)] {
        let mut node = Node::new(relaying());
        let (slot, _) = node.with(|ctx| {
            let sending = sending(TxOwner::Send(SendToken(1)));
            reply::plain(ctx, PayloadType::Ack, &[1, 2, 3, 4], &sending).unwrap()
        });
        let actions = node.handle(Event::Tick);
        let (token, _) = node.transmitted(&actions).unwrap();
        node.with(|ctx| ctx.tx.rows.get_mut(slot).unwrap().owner = TxOwner::Reply);

        node.pass(Duration::from_millis(300));
        let actions = node.handle(result(token));
        assert_eq!(actions, []);
        assert!(node.row(slot).is_none());
        let counters = node.core.status().counters;
        assert_eq!(counters.sent_direct, sent);
        assert_eq!(counters.tx_airtime > Duration::ZERO, sent == 1);
        assert_eq!(counters.late_tokens, 0);

        // The next one can go.
        node.with(|ctx| {
            reply::plain(ctx, PayloadType::Ack, &[5; 4], &sending(TxOwner::Reply)).unwrap()
        });
        node.pass(Duration::from_millis(1));
        let actions = node.handle(Event::Tick);
        assert!(node.transmitted(&actions).is_some());
    }
}
