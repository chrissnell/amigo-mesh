extern crate std;

use amigo_proto::{AckCode, PathHashSize, PathRef, PayloadType, Route};

use std::vec::Vec;

use super::*;
use crate::core::tests::{Node, relaying, take_calls};
use crate::event::Event;
use crate::reply::{self, Sending, Way};
use crate::settings::LegalLimit;
use crate::types::RegionChoice;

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

// ---- The legal limit ----

/// 3.6 s in an hour are allowed, and this much was used `age` ago.
fn limited(used: Duration, age: Duration) -> Node {
    let mut state = relaying();
    state.settings.legal_limit = LegalLimit::PerMille(1);
    let mut node = Node::without_adverts(state);
    let now = node.now;
    node.with(|ctx| ctx.tx.log.record(used, now));
    node.pass(age);
    // After that time, the clock mark is moved.
    node.handle(Event::Tick);
    node
}

fn queue_plain(node: &mut Node, token: u32, len: usize) -> TxSlot {
    let sending = sending(TxOwner::Send(SendToken(token)));
    let payload = [7; 180];
    let kind = PayloadType::RawCustom;
    let queued = node.with(|ctx| reply::plain(ctx, kind, &payload[..len], &sending).unwrap());
    queued.0
}

/// Goes from one deadline to the next, as the runtime does, until `until`.
fn run_to(node: &mut Node, until: Instant) -> Vec<Action> {
    let mut actions = Vec::new();
    for _ in 0..100 {
        match node.core.next_deadline() {
            Some(due) if due <= until => node.now = node.now.max(due),
            _ => {
                node.now = until;
                return actions;
            }
        }
        actions.extend(node.handle(Event::Tick));
    }
    panic!(
        "the deadline does not move: {:?}",
        node.core.next_deadline()
    );
}

/// The limit holds back a long packet for 20 s. After a short one was sent in between, nothing
/// else happens in the mesh.
#[test]
fn blocked_packet_goes_as_soon_as_the_limit_allows_it() {
    let hour = Duration::from_secs(61 * 60 - 20);
    let mut node = limited(Duration::from_millis(3_000), hour);
    let start = node.now;
    let long = queue_plain(&mut node, 1, 180);
    assert_eq!(node.handle(Event::Tick), []);
    let allowed = start + Duration::from_secs(20);
    assert_eq!(node.core.next_deadline(), Some(allowed));

    queue_plain(&mut node, 2, 4);
    let actions = node.handle(Event::Tick);
    let (token, _) = node.transmitted(&actions).unwrap();
    node.pass(Duration::from_millis(200));
    let actions = node.handle(Event::TxDone(token));
    assert_eq!(node.transmitted(&actions), None);

    let actions = run_to(&mut node, allowed);
    let (_, frame) = node.transmitted(&actions).expect("it is sent");
    assert_eq!(frame, node.core.frame(long));
    let ended = |action: &Action| matches!(action, Action::Outcome { .. });
    assert!(!actions.iter().any(ended), "{actions:?}");
}

/// The same when it waits for the budget, and not for the limit any more.
#[test]
fn packet_that_the_limit_allows_by_now_is_not_ended_for_it() {
    let hour = Duration::from_secs(61 * 60 - 20);
    let mut node = limited(Duration::from_millis(3_000), hour);
    let start = node.now;
    let slot = queue_plain(&mut node, 1, 180);
    node.handle(Event::Tick);
    // The budget is used up: 100 s until half of a frame is there again.
    let (wait, _) = node.with(|ctx| {
        let factor = ctx.cfg.settings().airtime_factor;
        ctx.tx.budget = Budget::resume(
            factor,
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO,
            ctx.now,
        );
        ctx.tx.links[0].next_tx = Some(ctx.now + Duration::from_secs(100));
        ctx.tx.links[0].next_tx
    });
    let before = wait.unwrap();
    take_calls();
    let actions = run_to(&mut node, before);
    assert_eq!(actions, []);
    assert!(!take_calls().contains(&"send::on_tx_result"));
    assert!(before.since(start) > Duration::from_secs(BLOCKED.into()));
    let end = before + Duration::from_secs(10);
    let actions = run_to(&mut node, end);
    let (_, frame) = node.transmitted(&actions).expect("it is sent");
    assert_eq!(frame, node.core.frame(slot));
}

/// What the sender of packet 1 is told.
fn over_limit() -> Action {
    Action::Outcome {
        token: SendToken(1),
        outcome: Outcome::Failed(FailReason::AirtimeLimit),
    }
}

#[test]
fn legal_limit_ends_our_packet_after_a_minute_and_a_relayed_one_at_once() {
    let mut node = limited(Duration::from_millis(3_500), Duration::ZERO);
    let start = node.now;
    queue_plain(&mut node, 1, 180);
    let relayed = add(&mut node, TxOwner::Relay, 0, 1).unwrap();
    take_calls();
    assert_eq!(node.handle(Event::Tick), []);
    assert!(node.row(relayed).is_none());
    assert_eq!(node.dropped(DropReason::Airtime), 1);
    assert!(!take_calls().contains(&"send::on_tx_result"));

    let end = start + Duration::from_secs(BLOCKED.into());
    assert_eq!(node.core.next_deadline(), Some(end));
    assert_eq!(run_to(&mut node, end), [over_limit()]);
    assert!(take_calls().contains(&"send::on_tx_result"));
    assert_eq!(node.core.status().queue, 0);
}

/// A frame that takes longer than all that is allowed in an hour.
#[test]
fn frame_that_the_limit_never_allows_ends_too() {
    let mut state = relaying();
    state.settings.legal_limit = LegalLimit::PerMille(0);
    let mut node = Node::without_adverts(state);
    queue_plain(&mut node, 1, 20);
    let end = node.now + Duration::from_secs(BLOCKED.into());
    assert_eq!(run_to(&mut node, end), [over_limit()]);
    assert_eq!(node.core.status().queue, 0);
    assert!(node.core.next_deadline().is_none_or(|due| due > end));
}

/// What was sent before the sleep is not known. Half of the limit may be used then.
#[test]
fn lost_airtime_log_counts_as_half_of_the_limit() {
    for (start, allowed) in [(StartKind::Wake, false), (StartKind::PowerOn, true)] {
        let mut state = relaying();
        state.settings.legal_limit = LegalLimit::PerMille(1);
        state.start = start;
        let mut node = Node::new(state);
        let (permits, _) = node.with(|ctx| {
            let [less, more] = [1_500, 2_500].map(Duration::from_millis);
            [less, more].map(|airtime| ctx.tx.log.check(1, airtime, ctx.now))
        });
        assert_eq!(permits[0], Permit::Now);
        assert_eq!(permits[1] == Permit::Now, allowed);
    }
}

// ---- The order ----

fn row(owner: TxOwner, priority: u8, tag: u8) -> TxRow {
    let path = PathRef::empty(PathHashSize::One);
    let payload = [tag; 4];
    let packet = Packet::new(Route::Direct, PayloadType::Ack, path, &payload).unwrap();
    TxRow {
        state: TxState::Waiting {
            not_before: Instant::from_micros(0),
            blocked_since: None,
        },
        owner,
        link: Link::LORA,
        priority,
        order: 0,
        peer: None,
        region: RegionChoice::None,
        attempt: 0,
        attempts_left: 0,
        auto_route: false,
        expects: TxExpects::Nothing,
        deadline: None,
        acks: [AckCode([0; 4]); 4],
        bytes: write(&packet).unwrap(),
    }
}

fn add(node: &mut Node, owner: TxOwner, priority: u8, tag: u8) -> Result<TxSlot, FailReason> {
    node.with(|ctx| queue(ctx, row(owner, priority, tag))).0
}

/// The last byte of a frame from [`row`] is its tag.
fn sent_tag(node: &Node, actions: &[Action]) -> Option<(TxToken, u8)> {
    let (token, frame) = node.transmitted(actions)?;
    Some((token, *frame.last().unwrap()))
}

/// Sends all that waits, each at once after the one before.
fn send_all(node: &mut Node) -> Vec<u8> {
    let mut tags = Vec::new();
    let mut actions = node.handle(Event::Tick);
    while let Some((token, tag)) = sent_tag(node, &actions) {
        tags.push(tag);
        node.handle(Event::TxDone(token));
        node.pass(Duration::from_millis(1));
        actions = node.handle(Event::Tick);
    }
    tags
}

#[test]
fn sched_tie_uses_insertion_order() {
    let mut node = Node::new(relaying());
    for (priority, tag) in [(2, 1), (1, 2), (2, 3), (1, 4)] {
        add(&mut node, TxOwner::Relay, priority, tag).unwrap();
    }
    assert_eq!(send_all(&mut node), [2, 4, 1, 3]);
    // Rows are used again, and the order does not come from their place.
    for tag in [5, 6] {
        add(&mut node, TxOwner::Relay, 1, tag).unwrap();
    }
    let actions = node.handle(Event::Tick);
    let (token, _) = sent_tag(&node, &actions).unwrap();
    node.handle(Event::TxDone(token));
    add(&mut node, TxOwner::Relay, 1, 7).unwrap();
    node.pass(Duration::from_millis(1));
    assert_eq!(send_all(&mut node), [6, 7]);
}

#[test]
fn sched_urgent_overtakes_while_busy() {
    let mut node = Node::new(relaying());
    add(&mut node, TxOwner::Relay, 3, 1).unwrap();
    let actions = node.handle(Event::Tick);
    let (token, tag) = sent_tag(&node, &actions).unwrap();
    assert_eq!(tag, 1);
    assert_eq!(node.handle(Event::ChannelBusy(token)), []);
    add(&mut node, TxOwner::Relay, 0, 2).unwrap();
    // 120, 240 or 360 ms.
    let retry = node.core.next_deadline().unwrap();
    let wait = retry.since(node.now).as_micros();
    assert!([120_001, 240_001, 360_001].contains(&wait), "{wait}");
    node.now = retry;
    assert_eq!(send_all(&mut node), [2, 1]);
}

// ---- A busy channel ----

#[test]
fn busy_forced_after_4s() {
    let mut node = Node::new(relaying());
    add(&mut node, TxOwner::Relay, 0, 1).unwrap();
    let mut first = None;
    loop {
        let actions = node.handle(Event::Tick);
        let access = actions.iter().find_map(|action| match action {
            Action::Transmit { token, access, .. } => Some((*token, *access)),
            _ => None,
        });
        let (token, access) = access.unwrap();
        let busy = first.map_or(Duration::ZERO, |first| node.now.since(first));
        if access == Access::Force {
            assert!(busy > BUSY_LIMIT && busy <= BUSY_LIMIT + Duration::from_millis(361));
            break;
        }
        assert!(busy <= BUSY_LIMIT, "{busy:?}");
        first.get_or_insert(node.now);
        node.handle(Event::ChannelBusy(token));
        node.now = node.core.next_deadline().unwrap();
    }
    let counters = node.core.status().counters;
    assert_eq!((counters.forced, counters.errors), (1, ERROR_BUSY));
}

/// A packet long after a busy channel does not inherit its time.
#[test]
fn busy_cleared_when_nothing_due() {
    let mut node = Node::new(relaying());
    let slot = add(&mut node, TxOwner::Relay, 0, 1).unwrap();
    let actions = node.handle(Event::Tick);
    let (token, _) = sent_tag(&node, &actions).unwrap();
    node.handle(Event::ChannelBusy(token));
    node.with(|ctx| ctx.tx.rows.take(slot));
    node.handle(Event::Tick);
    node.pass(Duration::from_secs(60));
    add(&mut node, TxOwner::Relay, 0, 2).unwrap();
    let actions = node.handle(Event::Tick);
    assert!(matches!(
        actions[..],
        [Action::Transmit {
            access: Access::IfClear,
            ..
        }]
    ));
}

// ---- The budget ----

#[test]
fn budget_wait_ends_by_itself() {
    let mut node = Node::new(relaying());
    add(&mut node, TxOwner::Relay, 0, 1).unwrap();
    let (factor, lora) = (
        node.cfg().settings().airtime_factor,
        node.cfg().radio().lora,
    );
    let half = Duration::from_millis(time_on_air(&lora, MAX_FRAME).as_millis() / 2);
    let less = Duration::from_millis(half.as_millis() - 100);
    let start = node.now;
    node.with(|ctx| {
        ctx.tx.budget = Budget::resume(factor, less, Duration::ZERO, Duration::ZERO, start);
    });
    assert_eq!(node.handle(Event::Tick), []);
    let due = node.core.next_deadline().unwrap();
    let actions = run_to(&mut node, start + Duration::from_secs(5));
    assert!(sent_tag(&node, &actions).is_some());
    // 100 ms come back in 200 ms with half of the time.
    assert!(
        (200_000..210_000).contains(&due.since(start).as_micros()),
        "{due:?}"
    );
}

#[test]
fn budget_reserve_100ms() {
    for (left, waits) in [(99, true), (100, false)] {
        let mut node = Node::new(relaying());
        add(&mut node, TxOwner::Relay, 0, 1).unwrap();
        let actions = node.handle(Event::Tick);
        let (token, _) = sent_tag(&node, &actions).unwrap();
        let factor = node.cfg().settings().airtime_factor;
        let now = node.now;
        node.with(|ctx| {
            let airtime = ctx.tx.links[0].on_air.unwrap().airtime;
            let left = Duration::from_millis(airtime.as_millis() + left);
            ctx.tx.budget = Budget::resume(factor, left, Duration::ZERO, Duration::ZERO, now);
        });
        node.handle(Event::TxDone(token));
        let (next, _) = node.with(|ctx| ctx.tx.links[0].next_tx.unwrap());
        assert_eq!(next > now, waits, "{left} ms");
    }
}

// ---- Results ----

#[test]
fn late_token_ignored() {
    let mut node = Node::new(relaying());
    let first = add(&mut node, TxOwner::Relay, 0, 1).unwrap();
    let actions = node.handle(Event::Tick);
    let (token, _) = sent_tag(&node, &actions).unwrap();
    let other = TxToken(token.0.wrapping_add(1000));
    for (count, event) in [
        Event::TxDone(other),
        Event::TxFailed(other),
        Event::ChannelBusy(other),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(node.handle(event), []);
        assert!(node.row(first).is_some());
        assert_eq!(node.core.status().counters.late_tokens as usize, count + 1);
    }
    node.handle(Event::TxDone(token));
    let sent = node.core.status().counters;
    // The same result again changes nothing.
    node.handle(Event::TxDone(token));
    let again = node.core.status().counters;
    assert_eq!((again.sent_direct, again.tx_airtime), (1, sent.tx_airtime));
    assert_eq!(again.late_tokens, 4);
}

#[test]
fn lost_result_backstop() {
    let mut node = Node::new(relaying());
    let slot = add(&mut node, TxOwner::Relay, 0, 1).unwrap();
    add(&mut node, TxOwner::Relay, 1, 2).unwrap();
    let actions = node.handle(Event::Tick);
    let (token, _) = sent_tag(&node, &actions).unwrap();
    let give_up = node.core.next_deadline().unwrap();
    assert!(give_up.since(node.now) > RESULT_TIME);
    node.now = give_up;
    let actions = node.handle(Event::Tick);
    assert!(node.row(slot).is_none());
    assert_eq!(node.core.status().counters.lost_results, 1);
    assert_eq!(node.dropped(DropReason::RadioFailed), 1);
    // The next one is not held up by it, and a result that still comes counts for nothing.
    assert_eq!(sent_tag(&node, &actions).unwrap().1, 2);
    node.handle(Event::TxDone(token));
    let counters = node.core.status().counters;
    assert_eq!((counters.late_tokens, counters.sent_direct), (1, 0));
}

// ---- A full table ----

#[test]
fn full_table_evicts_or_refuses() {
    let mut node = Node::new(relaying());
    for (owner, priority, tag) in [
        (TxOwner::Relay, 1, 1),
        (TxOwner::Send(SendToken(5)), 3, 2),
        (TxOwner::Relay, 3, 3),
        (TxOwner::Relay, 2, 4),
    ] {
        add(&mut node, owner, priority, tag).unwrap();
    }
    // Not for one that is just as urgent.
    for priority in [3, 9] {
        let refused = add(&mut node, TxOwner::Relay, priority, 5);
        assert_eq!(refused, Err(FailReason::QueueFull));
    }
    assert_eq!(node.core.status().counters.errors, ERROR_FULL);
    // Of two equal ones the last goes, and then the other, whose send gets its end.
    add(&mut node, TxOwner::Relay, 1, 6).unwrap();
    assert_eq!(node.dropped(DropReason::QueueFull), 1);
    add(&mut node, TxOwner::Relay, 1, 7).unwrap();
    assert_eq!(node.dropped(DropReason::QueueFull), 1);
    assert!(node.core.next_deadline() <= Some(node.now));
    let actions = node.handle(Event::Tick);
    let failed = Action::Outcome {
        token: SendToken(5),
        outcome: Outcome::Failed(FailReason::QueueFull),
    };
    assert_eq!(actions[0], failed);
    let (token, tag) = sent_tag(&node, &actions).unwrap();
    assert_eq!(tag, 1);
    // What is on air stays.
    add(&mut node, TxOwner::Relay, 0, 8).unwrap();
    assert_eq!(node.dropped(DropReason::QueueFull), 2);
    node.handle(Event::TxDone(token));
    node.pass(Duration::from_millis(1));
    assert_eq!(send_all(&mut node), [8, 6, 7]);
}

/// Otherwise packets that wait for an answer would stop the relaying.
#[test]
fn packets_that_stay_get_half_of_the_table() {
    let mut node = Node::new(relaying());
    let stays = |tag| TxRow {
        expects: TxExpects::Ack,
        ..row(TxOwner::Send(SendToken(tag)), 0, 1)
    };
    let (results, _) = node.with(|ctx| [1, 2, 3].map(|tag| queue(ctx, stays(tag)).is_ok()));
    assert_eq!(results, [true, true, false]);
    for tag in [1, 2] {
        add(&mut node, TxOwner::Relay, 9, tag).unwrap();
    }
}

// ---- When nothing may be sent ----

#[test]
fn packets_end_when_nothing_may_be_sent() {
    for power in [
        PowerState::NoTransmit,
        PowerState::PrepareSleep {
            wake_after: Duration::ZERO,
        },
    ] {
        let mut node = Node::new(relaying());
        node.handle(Event::Power(power));
        add(&mut node, TxOwner::Send(SendToken(1)), 0, 1).unwrap();
        take_calls();
        let now = node.now;
        let actions = run_to(&mut node, now);
        assert_eq!(node.transmitted(&actions), None);
        assert!(take_calls().contains(&"send::on_tx_result"));
        assert_eq!(node.core.status().queue, 0);
    }
    for change in [
        (|state: &mut BootState| state.random = false) as fn(&mut BootState),
        |state| state.settings.radio.frequency = None,
    ] {
        let mut state = relaying();
        change(&mut state);
        let mut node = Node::new(state);
        add(&mut node, TxOwner::Relay, 0, 1).unwrap();
        let now = node.now;
        let actions = run_to(&mut node, now);
        assert_eq!(node.transmitted(&actions), None);
        assert_eq!(node.core.status().queue, 0);
    }
}

// ---- Another link ----

#[test]
fn second_link_sends_beside_the_radio_and_uses_no_airtime() {
    let mut node = Node::new(relaying());
    let on_second = TxRow {
        link: Link(1),
        ..row(TxOwner::Relay, 5, 2)
    };
    add(&mut node, TxOwner::Relay, 0, 1).unwrap();
    node.with(|ctx| queue(ctx, on_second.clone()).unwrap());
    let actions = node.handle(Event::Tick);
    let tokens = [0, 1].map(|wanted| {
        let sent = actions.iter().find_map(|action| match action {
            Action::Transmit { link, token, .. } if *link == Link(wanted) => Some(*token),
            _ => None,
        });
        sent.unwrap()
    });
    // The radio is still busy when the other link goes on.
    node.handle(Event::TxDone(tokens[1]));
    let counters = node.core.status().counters;
    assert_eq!(
        (counters.sent_direct, counters.tx_airtime),
        (1, Duration::ZERO)
    );
    node.with(|ctx| queue(ctx, on_second.clone()).unwrap());
    let actions = node.handle(Event::Tick);
    assert!(matches!(
        actions[..],
        [Action::Transmit { link: Link(1), .. }]
    ));
    node.handle(Event::TxDone(tokens[0]));
    assert!(node.core.status().counters.tx_airtime > Duration::ZERO);

    let unknown = TxRow {
        link: Link(2),
        ..on_second
    };
    let (refused, _) = node.with(|ctx| queue(ctx, unknown));
    assert_eq!(refused, Err(FailReason::NotAllowed));
}
