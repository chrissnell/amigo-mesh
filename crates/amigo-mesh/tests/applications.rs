//! The interface for applications, against the fake mesh. Needs the feature `fake`.
#![cfg(feature = "fake")]

use std::cell::Cell;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use amigo_mesh::fake::{FakeDelay, FakeKv, FakeMesh, Incoming, SenderSees, SentId, SentTo, reply};
use amigo_mesh::handle::{
    AppResources, Changed, ChannelId, Db, Dbm, FailReason, Filter, KvError, Message, NodeType,
    Outcome, Outgoing, Port, PublicKey, Radio, Reading, ReadingKind, ReplyError, Sender,
    SettingError, ShortStr, Signal, Sleep, SleepPermit, Status, StayAwake, SubscribeError,
    Subscription, TelemetryError, Ticket, TooLate, Trust,
};

const ANN: PublicKey = PublicKey([0xA1; 32]);
const BOB: PublicKey = PublicKey([0xB2; 32]);
const ROOM: PublicKey = PublicKey([0xD4; 32]);
const PORT: Port = Port(0xC001);

fn fake() -> FakeMesh {
    let mut fake = FakeMesh::new();
    fake.add_contact(ANN, "Ann", NodeType::CHAT);
    fake.add_contact(BOB, "Bob", NodeType::CHAT);
    fake
}

/// Runs something that does not wait.
fn now<F: Future>(fake: &mut FakeMesh, future: F) -> F::Output {
    match fake.run(pin!(future)) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("it waits"),
    }
}

/// Sends, and lets the mesh take it.
fn send(fake: &mut FakeMesh, message: Outgoing<'_>) -> (Ticket, SentId) {
    let ticket = fake.mesh().send(message).unwrap();
    now(fake, async {});
    let sent = fake.take_sent();
    (ticket, sent[0].id)
}

// ---- Receiving ----

#[test]
fn overflow_drops_oldest_and_counts() {
    let mut fake = fake();
    let mut texts = fake.mesh().subscribe(Filter::text()).unwrap();
    for number in 0..6 {
        assert_eq!(
            fake.receive(Incoming::text(ANN, &number.to_string())),
            SenderSees::Delivered
        );
    }
    assert_eq!(texts.missed(), 2);
    assert_eq!(texts.missed(), 0);
    for number in 2..6 {
        assert_eq!(texts.try_next().unwrap().text(), number.to_string());
    }
    assert!(texts.try_next().is_none());
}

#[test]
fn full_queue_of_commands_loses_none_and_tells_the_sender() {
    let mut fake = fake();
    let mut commands = fake
        .mesh()
        .subscribe(Filter::port(PORT).from_admin())
        .unwrap();
    for number in 0..4 {
        let command = Incoming::command(ANN, PORT, &[number]);
        assert_eq!(fake.receive(command), SenderSees::Delivered);
    }
    let late = Incoming::command(ANN, PORT, &[4]);
    assert_eq!(fake.receive(late.clone()), SenderSees::Busy);
    assert_eq!(commands.try_next().unwrap().bytes(), [0]);
    assert_eq!(fake.receive(late), SenderSees::Delivered);
    for number in 1..5 {
        assert_eq!(commands.try_next().unwrap().bytes(), [number]);
    }
    assert_eq!(commands.missed(), 0);
}

#[test]
fn trust_in_a_signature_is_the_same_as_from_admin() {
    let mut fake = fake();
    let filter = Filter::port(PORT).trust(Trust::Signed);
    let _commands = fake.mesh().subscribe(filter).unwrap();
    let command = || Incoming::command(ANN, PORT, b"1");
    for _ in 0..4 {
        assert_eq!(fake.receive(command()), SenderSees::Delivered);
    }
    assert_eq!(fake.receive(command()), SenderSees::Busy);
}

#[test]
fn command_reaches_all_listeners_or_none() {
    let mut fake = fake();
    let mut first = fake
        .mesh()
        .subscribe(Filter::port(PORT).from_admin())
        .unwrap();
    for _ in 0..3 {
        assert_eq!(
            fake.receive(Incoming::command(ANN, PORT, b"early")),
            SenderSees::Delivered
        );
    }
    let mut second = fake
        .mesh()
        .subscribe(Filter::port(PORT).from_admin())
        .unwrap();
    let command = || Incoming::command(ANN, PORT, b"both");
    assert_eq!(fake.receive(command()), SenderSees::Delivered);
    assert_eq!(fake.receive(command()), SenderSees::Busy);
    assert_eq!(second.try_next().unwrap().bytes(), b"both");
    assert!(second.try_next().is_none());
    assert_eq!(std::iter::from_fn(|| first.try_next()).count(), 4);
}

#[test]
fn two_subscribers_one_message() {
    let mut fake = fake();
    let channel = fake.add_channel("sign");
    let mut all = fake.mesh().subscribe(Filter::text()).unwrap();
    let mut one = fake
        .mesh()
        .subscribe(Filter::text().channel(channel))
        .unwrap();
    let _ = fake.receive(Incoming::channel_text(channel, "Ann", "hello"));
    assert_eq!(
        fake.receive(Incoming::text(ANN, "only for you")),
        SenderSees::Delivered
    );
    for queue in [&mut all, &mut one] {
        let message = queue.try_next().unwrap();
        assert_eq!(message.text(), "hello");
        assert_eq!(message.sender(), Sender::Claimed("Ann"));
        assert_eq!(message.trust(), Trust::ChannelMember);
        assert_eq!(message.channel(), Some(channel));
    }
    let message = all.try_next().unwrap();
    assert_eq!(message.sender(), Sender::Node(ANN));
    assert!(one.try_next().is_none());
}

#[test]
fn unsigned_command_is_refused() {
    let mut fake = fake();
    let channel = fake.add_channel("any");
    let data = || Incoming::data(ANN, PORT, b"1");
    assert_eq!(fake.receive(data()), SenderSees::NoListener);
    let mut admin = fake
        .mesh()
        .subscribe(Filter::port(PORT).from_admin())
        .unwrap();
    assert_eq!(fake.receive(data()), SenderSees::Refused);
    let _ = fake.receive(Incoming::channel_data(channel, PORT, b"1"));

    // Another application takes what is not signed, and that changes nothing for the first.
    let mut anyone = fake.mesh().subscribe(Filter::port(PORT)).unwrap();
    assert_eq!(fake.receive(data()), SenderSees::Delivered);
    assert!(anyone.try_next().is_some());
    assert!(admin.try_next().is_none());
}

#[test]
fn each_part_of_a_filter_leaves_something_out() {
    let mut fake = fake();
    let (here, there) = (fake.add_channel("here"), fake.add_channel("there"));
    let heard = [
        Incoming::text(ANN, "0"),
        Incoming::text(BOB, "1"),
        Incoming::text(ANN, "2").from_admin_session(),
        Incoming::channel_text(here, "Ann", "3"),
        Incoming::channel_text(there, "Ann", "4"),
        Incoming::channel_data(here, PORT, b"5"),
        Incoming::data(ANN, PORT, b"6"),
        Incoming::command(ANN, PORT, b"7"),
        Incoming::plain_channel_data(here, 0x0123, b"8"),
    ];
    let text = Filter::text;
    let cases = [
        (text().contact(ANN), "02"),
        (text().direct(), "012"),
        (text().on_channel(), "34"),
        (text().channel(here), "3"),
        (text().trust(Trust::Contact), "012"),
        (text().from_admin_session(), "2"),
        (Filter::port(PORT), "56"),
        (Filter::port(PORT).direct(), "6"),
        (Filter::port(PORT).from_admin(), "7"),
        (Filter::port(PORT).trust(Trust::Signed), "7"),
        (Filter::data(0x0123), "8"),
        (Filter::data(0x0124), ""),
    ];
    for (filter, expected) in cases {
        let mut queue = fake.mesh().subscribe(filter).unwrap();
        let mut found = String::new();
        for message in &heard {
            let _ = fake.receive(message.clone());
            found.extend(queue.try_next().map(|message| message.text().to_owned()));
        }
        assert_eq!(found, expected);
    }
}

#[test]
fn filter_that_matches_nothing_is_an_error() {
    let mut fake = fake();
    let channel = fake.add_channel("sign");
    for filter in [
        Filter::text().from_admin(),
        Filter::text().trust(Trust::Signed),
        Filter::text().direct().channel(channel),
        Filter::text().contact(ANN).on_channel(),
        Filter::port(PORT).from_admin_session(),
        Filter::port(PORT).from_admin().channel(channel),
        Filter::data(1).direct(),
    ] {
        let result = fake.mesh().subscribe(filter);
        assert_eq!(result.unwrap_err(), SubscribeError::NothingMatches);
    }
    let result = fake.mesh().subscribe(Filter::port(Port(15)));
    assert_eq!(result.unwrap_err(), SubscribeError::ReservedPort);
}

#[test]
fn places_are_limited_and_come_back() {
    let fake = FakeMesh::with_resources(Box::leak(Box::new(AppResources::<12, 1>::new())));
    let mesh = fake.mesh();
    let port = |number: u16| mesh.subscribe(Filter::port(Port(0xC000 + number)));
    let mut ports: Vec<_> = (0..8).map(|number| port(number).unwrap()).collect();
    assert_eq!(port(8).unwrap_err(), SubscribeError::NoSlot);
    // The same port again takes only a place.
    ports.push(port(0).unwrap());
    let texts: Vec<_> = (0..3)
        .map(|_| mesh.subscribe(Filter::text()).unwrap())
        .collect();
    assert_eq!(
        mesh.subscribe(Filter::text()).unwrap_err(),
        SubscribeError::NoSlot
    );
    drop(texts);
    ports.clear();
    assert!(port(8).is_ok());
}

#[test]
fn new_subscription_does_not_get_what_an_old_one_left() {
    let mut fake = fake();
    let texts = fake.mesh().subscribe(Filter::text()).unwrap();
    for _ in 0..9 {
        assert_eq!(
            fake.receive(Incoming::text(ANN, "old")),
            SenderSees::Delivered
        );
    }
    drop(texts);
    let mut texts = fake.mesh().subscribe(Filter::text()).unwrap();
    assert_eq!(texts.missed(), 0);
    assert!(texts.try_next().is_none());
}

#[test]
fn matching_runs_only_in_the_task_of_the_application() {
    let mut fake = fake();
    let calls = Cell::new(0);
    let mesh = fake.mesh();
    let filter = Filter::text().matching(|message| {
        calls.set(calls.get() + 1);
        // It may use the mesh, so no lock is held here.
        assert_eq!(mesh.status().radio, Radio::Ready);
        message.text().starts_with('!')
    });
    let mut texts = fake.mesh().subscribe(filter).unwrap();
    for text in ["a", "b", "!c"] {
        assert_eq!(
            fake.receive(Incoming::text(ANN, text)),
            SenderSees::Delivered
        );
    }
    assert_eq!(calls.get(), 0);
    let message = now(&mut fake, texts.next());
    assert_eq!((message.text(), calls.get()), ("!c", 3));
}

#[test]
fn text_is_confirmed_only_if_somebody_reads_it() {
    let mut fake = fake();
    let channel = fake.add_channel("sign");
    let text = || Incoming::text(ANN, "hello");
    assert_eq!(fake.receive(text()), SenderSees::Nothing);
    let _only_channel = fake.mesh().subscribe(Filter::text().channel(channel));
    assert_eq!(fake.receive(text()), SenderSees::Nothing);
    let _texts = fake.mesh().subscribe(Filter::text()).unwrap();
    assert_eq!(fake.receive(text()), SenderSees::Delivered);
}

#[test]
fn text_from_a_room_names_the_room_and_its_author() {
    let mut fake = fake();
    let room = ROOM;
    fake.add_contact(room, "Room", NodeType::ROOM);
    let mut texts = fake.mesh().subscribe(Filter::text()).unwrap();
    let mut of_room = fake.mesh().subscribe(Filter::text().contact(room)).unwrap();
    let text = Incoming::room_text(room, ANN, "hello all");
    assert_eq!(fake.receive(text), SenderSees::Delivered);
    for queue in [&mut texts, &mut of_room] {
        let message = queue.try_next().unwrap();
        let author = [0xA1; 4];
        assert_eq!(message.sender(), Sender::Room { room, author });
        assert_eq!((message.text(), message.channel()), ("hello all", None));
    }
}

#[test]
fn bytes_that_are_no_text_do_no_harm() {
    let mut fake = fake();
    let mut all = fake.mesh().subscribe(Filter::port(PORT)).unwrap();
    assert_eq!(
        fake.receive(Incoming::data(ANN, PORT, b"caf\xC3")),
        SenderSees::Delivered
    );
    assert_eq!(
        fake.receive(Incoming::data(ANN, PORT, b"")),
        SenderSees::Delivered
    );
    assert_eq!(all.try_next().unwrap().text(), "caf");
    assert_eq!(all.try_next().unwrap().text(), "");
}

// ---- Answers ----

#[test]
fn reply_goes_out_once_and_within_its_limit() {
    let mut fake = fake();
    let mut all = fake.mesh().subscribe(Filter::port(PORT)).unwrap();
    assert_eq!(
        fake.receive(Incoming::data(ANN, PORT, b"?").wants_short_reply(91)),
        SenderSees::Delivered
    );
    let message = all.try_next().unwrap();
    assert_eq!(message.reply_limit(), Some(91));
    let long = now(&mut fake, message.reply(&[1; 92]));
    assert_eq!(long, Err(ReplyError::TooLarge { limit: 91 }));
    assert_eq!(now(&mut fake, message.reply(&[2; 91])), Ok(()));
    assert_eq!(
        now(&mut fake, message.reply(&[3])),
        Err(ReplyError::TooLate)
    );
    assert_eq!(fake.take_replies(), [vec![2; 91]]);
}

#[test]
fn reply_that_nobody_waits_for_is_an_error() {
    let mut fake = fake();
    let mut all = fake.mesh().subscribe(Filter::port(PORT)).unwrap();
    assert_eq!(
        fake.receive(Incoming::data(ANN, PORT, b"!")),
        SenderSees::Delivered
    );
    let message = all.try_next().unwrap();
    assert_eq!(message.reply_limit(), None);
    assert_eq!(
        now(&mut fake, message.reply(b"ok")),
        Err(ReplyError::NotAsked)
    );

    assert_eq!(
        fake.receive(Incoming::data(ANN, PORT, b"?").wants_reply()),
        SenderSees::Delivered
    );
    let message = all.try_next().unwrap();
    fake.end_reply_time();
    assert_eq!(
        now(&mut fake, message.reply(b"ok")),
        Err(ReplyError::TooLate)
    );
    assert!(fake.take_replies().is_empty());
}

#[test]
fn reply_dropped_early_is_not_sent() {
    let mut fake = fake();
    let mut all = fake.mesh().subscribe(Filter::port(PORT)).unwrap();
    assert_eq!(
        fake.receive(Incoming::data(ANN, PORT, b"?").wants_reply()),
        SenderSees::Delivered
    );
    let message = all.try_next().unwrap();
    {
        let mut answer = pin!(message.reply(b"no"));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(answer.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(now(&mut fake, message.reply(b"yes")), Ok(()));
    assert_eq!(fake.take_replies(), [b"yes"]);
}

#[test]
fn many_questions_at_once_are_all_answered() {
    let mut fake = fake();
    let mesh = fake.mesh();
    let mut questions: Vec<_> = (0..7)
        .map(|_| Box::pin(async move { mesh.contact(BOB).await.unwrap().name }))
        .collect();
    let mut cx = Context::from_waker(Waker::noop());
    for question in &mut questions {
        assert!(question.as_mut().poll(&mut cx).is_pending());
    }
    for question in &mut questions {
        let Poll::Ready(name) = fake.run(question.as_mut()) else {
            panic!("no answer");
        };
        assert_eq!(name.as_str(), "Bob");
    }
}

// ---- Sending ----

#[test]
fn what_is_sent_is_what_was_asked() {
    let mut fake = fake();
    let channel = fake.add_channel("sign");
    let hour = Duration::from_secs(3600);
    let mesh = fake.mesh();
    let tickets = [
        Outgoing::text(ANN, "hello").hold_until_heard(hour),
        Outgoing::data(ANN, PORT, &[1]).want_reply(),
        Outgoing::command(ANN, Port::ADMIN, b"ver"),
        Outgoing::channel_text(channel, "all"),
        Outgoing::channel_data(channel, PORT, &[2]),
        Outgoing::plain_channel_data(channel, 0xFF01, &[3]),
    ]
    .map(|message| mesh.send(message).unwrap());
    now(&mut fake, async {});
    let sent = fake.take_sent();
    let seen: Vec<_> = sent
        .iter()
        .map(|sent| (sent.port, sent.signed, sent.wants_reply, sent.held_for))
        .collect();
    assert_eq!(
        seen,
        [
            (None, false, false, Some(hour)),
            (Some(PORT), false, true, None),
            (Some(Port::ADMIN), true, false, None),
            (None, false, false, None),
            (Some(PORT), false, false, None),
            (None, false, false, None),
        ]
    );
    assert_eq!(sent[0].to, SentTo::Contact(ANN));
    assert_eq!(sent[3].to, SentTo::Channel(channel));
    drop(tickets);
}

#[test]
fn limits_are_those_of_a_packet() {
    let mut fake = fake();
    let channel = fake.add_channel("sign");
    let bytes = [b'x'; 200];
    let text = std::str::from_utf8(&bytes).unwrap();
    let send = |message| fake.mesh().send(message).map(drop);
    type Send<'a> = &'a dyn Fn(usize) -> Result<(), FailReason>;
    let cases: [(usize, Send<'_>); 5] = [
        (160, &|len| send(Outgoing::text(ANN, &text[..len]))),
        (158, &|len| send(Outgoing::data(ANN, PORT, &bytes[..len]))),
        (90, &|len| send(Outgoing::command(ANN, PORT, &bytes[..len]))),
        (158, &|len| {
            send(Outgoing::channel_data(channel, PORT, &bytes[..len]))
        }),
        (165, &|len| {
            send(Outgoing::plain_channel_data(channel, 1, &bytes[..len]))
        }),
    ];
    for (limit, send) in cases {
        assert_eq!(send(limit), Ok(()));
        assert_eq!(send(limit + 1), Err(FailReason::TooLarge));
    }
}

#[test]
fn impossible_messages_are_refused() {
    let mut fake = fake();
    let channel = fake.add_channel("sign");
    for message in [
        Outgoing::text(ANN, "?").want_reply(),
        Outgoing::channel_text(channel, "later").hold_until_heard(Duration::from_secs(1)),
        Outgoing::data(ANN, Port::ADMIN, b"ver"),
        Outgoing::command(ANN, Port(15), b""),
    ] {
        let result = fake.mesh().send(message);
        assert_eq!(result.unwrap_err(), FailReason::NotAllowed);
    }
}

#[test]
fn outcome_comes_once_and_stays() {
    let mut fake = fake();
    let (mut ticket, id) = send(&mut fake, Outgoing::data(ANN, PORT, b"?").want_reply());
    assert_eq!(ticket.try_outcome(), None);
    fake.end(id, reply(b"fine"));
    let Some(Outcome::Replied(answer)) = ticket.try_outcome() else {
        panic!("no answer");
    };
    assert_eq!(answer.bytes(), b"fine");
    assert_eq!(now(&mut fake, ticket.outcome()), Outcome::Replied(answer));
}

#[test]
#[should_panic(expected = "it has an outcome already")]
fn second_outcome_is_a_fault_of_the_test() {
    let mut fake = fake();
    let (_ticket, id) = send(&mut fake, Outgoing::text(ANN, "hello"));
    fake.end(id, Outcome::Delivered);
    fake.end(id, Outcome::Delivered);
}

#[test]
fn dropped_ticket_does_not_cancel() {
    let mut fake = fake();
    drop(fake.mesh().send(Outgoing::text(ANN, "before")).unwrap());
    now(&mut fake, async {});
    let sent = fake.take_sent();
    assert_eq!(sent[0].text(), "before");
    let (ticket, id) = send(&mut fake, Outgoing::text(ANN, "after"));
    drop(ticket);
    now(&mut fake, async {});
    assert!(fake.is_open(sent[0].id) && fake.is_open(id));
}

#[test]
fn cancel_ends_what_was_not_sent() {
    let mut fake = fake();
    // Before and after the mesh has taken it.
    let mut early = fake.mesh().send(Outgoing::text(ANN, "one")).unwrap();
    early.cancel();
    let cancelled = Outcome::Failed(FailReason::Cancelled);
    assert_eq!(now(&mut fake, early.outcome()), cancelled);
    fake.take_sent();
    let (mut late, _) = send(&mut fake, Outgoing::text(ANN, "two"));
    late.cancel();
    assert_eq!(now(&mut fake, late.outcome()), cancelled);
    // Too late.
    fake.take_sent();
    let (mut ended, id) = send(&mut fake, Outgoing::text(ANN, "three"));
    fake.end(id, Outcome::Delivered);
    ended.cancel();
    assert_eq!(now(&mut fake, ended.outcome()), Outcome::Delivered);
}

#[test]
fn no_room_for_another_send() {
    let mut fake = fake();
    let text = || Outgoing::text(ANN, "hello");
    let tickets: Vec<_> = (0..8).map(|_| fake.mesh().send(text()).unwrap()).collect();
    assert_eq!(fake.mesh().send(text()).unwrap_err(), FailReason::QueueFull);
    drop(tickets);
    now(&mut fake, async {});
    // The messages are still on their way.
    assert_eq!(fake.mesh().send(text()).unwrap_err(), FailReason::QueueFull);
    for sent in fake.take_sent() {
        fake.end(sent.id, Outcome::Delivered);
    }
    assert!(fake.mesh().send(text()).is_ok());
}

#[test]
fn failures_end_every_ticket() {
    let mut fake = fake();
    let text = || Outgoing::text(ANN, "hello");
    let failed = |reason| Outcome::Failed(reason);
    let (mut open, _) = send(&mut fake, text());
    fake.set_radio(Radio::Failed);
    let outcome = now(&mut fake, open.outcome());
    assert_eq!(outcome, failed(FailReason::RadioFailed));
    let mesh = fake.mesh();
    assert_eq!(now(&mut fake, mesh.send_and_wait(text())), outcome);
    fake.set_radio(Radio::Ready);

    let stranger = Outgoing::text(PublicKey([9; 32]), "hello");
    let outcome = now(&mut fake, mesh.send_and_wait(stranger));
    assert_eq!(outcome, failed(FailReason::UnknownContact));
    fake.set_queue_full(true);
    let outcome = now(&mut fake, mesh.send_and_wait(text()));
    assert_eq!(outcome, failed(FailReason::QueueFull));
}

/// Tickets are kept, dropped and cancelled in any order, and outcomes come in any order.
#[test]
fn reused_slot_never_gets_old_outcome() {
    let mut fake = fake();
    let mut seed = 1_u32;
    let mut random = move |below: usize| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 16) as usize % below
    };
    let mut tickets: Vec<(Ticket, u32)> = Vec::new();
    let mut open: Vec<(SentId, u32)> = Vec::new();
    let mut ended = 0;
    for number in 0..100_000_u32 {
        match random(4) {
            0 | 1 => {
                if let Ok(ticket) = fake
                    .mesh()
                    .send(Outgoing::data(ANN, PORT, &number.to_le_bytes()).want_reply())
                {
                    tickets.push((ticket, number));
                }
                now(&mut fake, async {});
                open.extend(fake.take_sent().iter().map(|sent| {
                    let bytes = sent.bytes.as_slice().try_into().unwrap();
                    (sent.id, u32::from_le_bytes(bytes))
                }));
            }
            2 if !open.is_empty() => {
                let (id, number) = open.swap_remove(random(open.len()));
                fake.end(id, reply(&number.to_le_bytes()));
            }
            3 if !tickets.is_empty() => {
                let (ticket, number) = tickets.swap_remove(random(tickets.len()));
                let known = ticket.try_outcome();
                assert_eq!(
                    known.is_none(),
                    open.iter().any(|(_, open)| *open == number)
                );
                if let Some(outcome) = known {
                    assert_eq!(outcome, reply(&number.to_le_bytes()));
                    ended += 1;
                }
            }
            _ => {}
        }
    }
    assert!(ended > 1_000, "{ended}");
}

// ---- Reading ----

#[test]
fn contacts_and_channels_come_one_by_one() {
    let mut fake = fake();
    let sign = fake.add_channel("sign");
    let mesh = fake.mesh();
    let mut contacts = mesh.contacts();
    let first = now(&mut fake, contacts.next()).unwrap();
    assert_eq!((first.key, first.name.as_str()), (ANN, "Ann"));
    let carol = PublicKey([0xC3; 32]);
    fake.add_contact(carol, "Carol", NodeType::SENSOR);
    assert_eq!(now(&mut fake, contacts.next()).unwrap().key, BOB);
    assert_eq!(now(&mut fake, contacts.next()).unwrap().key, carol);
    assert_eq!(now(&mut fake, contacts.next()), None);
    assert_eq!(now(&mut fake, mesh.contact(PublicKey([0; 32]))), None);

    let mut channels = mesh.channels();
    assert_eq!(now(&mut fake, channels.next()).unwrap().id, sign);
    assert_eq!(now(&mut fake, channels.next()), None);
    assert_eq!(now(&mut fake, mesh.channel_named("sign")).unwrap().id, sign);
    assert_eq!(now(&mut fake, mesh.channel_named("Sign")), None);
    let found = now(&mut fake, mesh.channel(sign)).unwrap();
    assert_eq!(found.name.as_str(), "sign");
    assert_eq!(now(&mut fake, mesh.channel(ChannelId(9))), None);
    assert_eq!(now(&mut fake, mesh.channel_named(&"x".repeat(33))), None);
}

#[test]
fn changes_merge_and_begin_with_everything() {
    let mut fake = fake();
    let mesh = fake.mesh();
    let mut changes = mesh.changes().unwrap();
    let all = now(&mut fake, changes.next());
    assert!(all.contacts && all.channels && all.status && all.sends);
    assert!(fake.run(pin!(changes.next())).is_pending());
    fake.set_radio(Radio::Recovering);
    fake.set_radio(Radio::Ready);
    fake.add_channel("sign");
    let changed = now(&mut fake, changes.next());
    assert!(changed.status && changed.channels && !changed.contacts && !changed.sends);
    let (_ticket, id) = send(&mut fake, Outgoing::text(ANN, "hello"));
    fake.end(id, Outcome::Delivered);
    let sends: Changed = now(&mut fake, changes.next());
    assert!(sends.sends && !sends.status);

    let more: Vec<_> = (0..3).map(|_| mesh.changes().unwrap()).collect();
    assert_eq!(mesh.changes().unwrap_err(), SubscribeError::NoSlot);
    drop(more);
    assert!(mesh.changes().is_ok());
}

#[test]
fn channel_text_has_less_room_by_the_name() {
    let mut fake = fake();
    fake.set_status(|status| status.name = amigo_mesh::handle::ShortStr::new("Porch").unwrap());
    assert_eq!(fake.mesh().status().channel_text_limit(), 153);
}

#[test]
fn raw_feed_is_for_one() {
    let mut fake = FakeMesh::new();
    let mut feed = fake.mesh().raw_feed().unwrap();
    assert!(fake.mesh().raw_feed().is_err());
    for number in 0..5 {
        fake.hear_raw(&[number]);
    }
    assert_eq!(feed.missed(), 1);
    assert_eq!(now(&mut fake, feed.next()).bytes(), [1]);
    drop(feed);
    assert!(fake.mesh().raw_feed().is_ok());

    let small = FakeMesh::with_resources(Box::leak(Box::new(AppResources::<1, 1, 1>::new())));
    assert!(small.mesh().raw_feed().is_err());
}

// ---- Telemetry ----

#[test]
fn full_telemetry_is_an_error_for_the_application() {
    let mut fake = fake();
    let telemetry = fake.mesh().telemetry();
    for channel in 2..18 {
        assert_eq!(telemetry.set(channel, Reading::Percentage(1), None), Ok(()));
    }
    let another = Reading::Temperature(20.0);
    assert_eq!(telemetry.set(2, another, None), Err(TelemetryError::Full));
    // Also after the mesh has taken them.
    now(&mut fake, async {});
    assert_eq!(telemetry.set(2, another, None), Err(TelemetryError::Full));
    assert_eq!(telemetry.set(3, Reading::Percentage(2), None), Ok(()));
    telemetry.clear(4, ReadingKind::Percentage);
    now(&mut fake, async {});
    assert_eq!(telemetry.set(2, another, None), Ok(()));
    now(&mut fake, async {});
    assert_eq!(
        fake.reading(3, ReadingKind::Percentage),
        Some(Reading::Percentage(2))
    );
    assert_eq!(fake.reading(4, ReadingKind::Percentage), None);
    assert_eq!(fake.reading(2, ReadingKind::Temperature), Some(another));
    assert_eq!(
        telemetry.set(1, another, None),
        Err(TelemetryError::BadChannel)
    );
}

#[test]
fn admin_changes_a_setting() {
    let mut fake = fake();
    let telemetry = fake.mesh().telemetry();
    assert!(!fake.request_setting("interval", "60"));
    let mut interval = telemetry.setting("interval", "900").unwrap();
    now(&mut fake, async {});
    assert_eq!(fake.setting("interval"), Some("900"));
    assert!(interval.try_next().is_none());

    assert!(fake.request_setting("interval", "60"));
    assert!(!fake.request_setting("interval", "70"));
    assert_eq!(fake.take_setting_answer("interval"), None);
    let request = now(&mut fake, interval.next());
    assert_eq!(request.value(), "60");
    request.accept().unwrap();
    now(&mut fake, async {});
    assert_eq!(fake.take_setting_answer("interval"), Some(true));
    assert_eq!(fake.setting("interval"), Some("60"));

    assert!(fake.request_setting("interval", "never"));
    interval.try_next().unwrap().refuse();
    assert_eq!(fake.take_setting_answer("interval"), Some(false));
    assert!(fake.request_setting("interval", "5"));
    drop(interval);
    assert_eq!(fake.take_setting_answer("interval"), Some(false));
    now(&mut fake, async {});
    assert_eq!(fake.setting("interval"), None);
}

#[test]
fn settings_are_checked() {
    let mut fake = fake();
    let telemetry = fake.mesh().telemetry();
    for name in ["", "two words", "sixteen-letters!"] {
        let result = telemetry.setting(name, "1");
        assert_eq!(result.unwrap_err(), SettingError::BadName);
    }
    for value in ["", &"x".repeat(48)] {
        let result = telemetry.setting("a", value);
        assert_eq!(result.unwrap_err(), SettingError::BadValue);
    }
    let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let settings = names.map(|name| telemetry.setting(name, "1").unwrap());
    let result = telemetry.setting("a", "1");
    assert_eq!(result.unwrap_err(), SettingError::NameInUse);
    let result = telemetry.setting("i", "1");
    assert_eq!(result.unwrap_err(), SettingError::NoSlot);
    drop(settings);
    now(&mut fake, async {});
    assert!(telemetry.setting("i", "1").is_ok());
}

// ---- Sleep ----

const MINUTE: Duration = Duration::from_secs(60);
const NIGHT: Duration = Duration::from_secs(8 * 3600);
const WINDOW: Duration = Duration::from_secs(30);

/// Asks for sleep, and gets the answer without a wait.
fn sleeps(fake: &mut FakeMesh, sleep: &mut Sleep) -> Result<SleepPermit, StayAwake> {
    now(fake, sleep.shutdown(WINDOW, None))
}

/// The node stays awake because of its applications.
fn stays_awake(fake: &mut FakeMesh, sleep: &mut Sleep) -> bool {
    fake.run(pin!(sleep.shutdown(WINDOW, None))).is_pending()
}

#[test]
fn node_sleeps_when_all_agree_until_the_first_must_wake() {
    let mut fake = fake();
    let (mut sleep, [one, two, three]) = fake.split();
    {
        let mut shutdown = pin!(sleep.shutdown(WINDOW, None));
        assert!(fake.run(shutdown.as_mut()).is_pending());
        one.can_sleep(Some(NIGHT));
        two.can_sleep(Some(MINUTE));
        // The third has said nothing.
        assert!(fake.run(shutdown.as_mut()).is_pending());
        three.can_sleep(None);
        fake.advance(Duration::from_secs(10));
        let Poll::Ready(Ok(permit)) = fake.run(shutdown.as_mut()) else {
            panic!("it stays awake");
        };
        // The time began when the mesh saw the report, before these 10 seconds.
        assert_eq!(permit.wake_after(), Some(MINUTE - Duration::from_secs(10)));
    }
    two.can_sleep(None);
    let permit = sleeps(&mut fake, &mut sleep).unwrap();
    assert_eq!(permit.wake_after(), Some(NIGHT - Duration::from_secs(10)));
    drop(permit);
    one.can_sleep(None);
    assert_eq!(sleeps(&mut fake, &mut sleep).unwrap().wake_after(), None);
}

#[test]
fn application_is_busy_again_when_its_time_has_come() {
    let mut fake = fake();
    let (mut sleep, [one, two]) = fake.split();
    one.can_sleep(Some(MINUTE));
    assert!(stays_awake(&mut fake, &mut sleep));
    fake.advance(MINUTE);
    two.can_sleep(None);
    assert!(stays_awake(&mut fake, &mut sleep));
    one.can_sleep(Some(MINUTE));
    assert!(sleeps(&mut fake, &mut sleep).is_ok());
}

#[test]
fn report_can_be_taken_back_at_the_last_moment() {
    let mut fake = fake();
    let (mut sleep, [one, two]) = fake.split();
    one.can_sleep(None);
    two.can_sleep(None);
    fake.keep_listening(true);
    let mut shutdown = pin!(sleep.shutdown(WINDOW, None));
    assert!(fake.run(shutdown.as_mut()).is_pending());
    two.busy();
    fake.keep_listening(false);
    assert!(fake.run(shutdown.as_mut()).is_pending());
    assert!(send_works(&mut fake));
    two.can_sleep(None);
    assert!(fake.run(shutdown).is_ready());
}

#[test]
fn one_that_hangs_is_reported_and_the_main_program_decides() {
    let mut fake = fake();
    let (mut sleep, [good, hangs]) = fake.split();
    let mut commands = hangs.subscribe(Filter::port(PORT).from_admin()).unwrap();
    let _setting = hangs.telemetry().setting("interval", 1).unwrap();
    good.can_sleep(Some(NIGHT));
    let limit = Some(MINUTE * 10);
    {
        let mut shutdown = pin!(sleep.shutdown(WINDOW, limit));
        assert!(fake.run(shutdown.as_mut()).is_pending());
        fake.advance(MINUTE * 9);
        assert!(fake.run(shutdown.as_mut()).is_pending());
        fake.advance(MINUTE);
        let Poll::Ready(result) = fake.run(shutdown) else {
            panic!("it waits for ever");
        };
        assert_eq!(result.unwrap_err(), StayAwake::ApplicationBusy { place: 1 });
    }
    // Nothing has changed.
    assert!(send_works(&mut fake));
    let command = || Incoming::command(ANN, PORT, b"1");
    assert_eq!(fake.receive(command()), SenderSees::Delivered);

    fake.keep_listening(true);
    let mut anyway = pin!(sleep.shutdown_anyway(WINDOW, MINUTE));
    assert!(fake.run(anyway.as_mut()).is_pending());
    // From here on, nothing is accepted that would be lost.
    assert_eq!(fake.receive(command()), SenderSees::Busy);
    assert!(!fake.request_setting("interval", "2"));
    fake.keep_listening(false);
    let Poll::Ready(permit) = fake.run(anyway) else {
        panic!("it asks the applications");
    };
    assert_eq!(permit.unwrap().wake_after(), Some(MINUTE));
    now(&mut fake, async {});
    assert!(commands.try_next().is_some());
    assert_eq!(fake.receive(command()), SenderSees::Delivered);
}

/// The limit is for one stretch, and not for the whole wait.
#[test]
fn limit_begins_again_after_all_have_agreed() {
    let mut fake = fake();
    let (mut sleep, [app]) = fake.split();
    fake.keep_listening(true);
    let mut shutdown = pin!(sleep.shutdown(WINDOW, Some(MINUTE)));
    for _ in 0..3 {
        assert!(fake.run(shutdown.as_mut()).is_pending());
        fake.advance(MINUTE / 2);
        app.can_sleep(None);
        assert!(fake.run(shutdown.as_mut()).is_pending());
        app.busy();
    }
}

#[test]
fn sleep_anyway_wakes_early_for_one_that_agreed() {
    let mut fake = fake();
    let (mut sleep, [app, _hangs]) = fake.split();
    app.can_sleep(Some(MINUTE));
    let permit = now(&mut fake, sleep.shutdown_anyway(WINDOW, NIGHT));
    assert_eq!(permit.unwrap().wake_after(), Some(MINUTE));
}

#[test]
fn sleep_ends_every_ticket() {
    let mut fake = fake();
    let (mut sleep, [mesh]) = fake.split();
    let ticket = mesh.send(Outgoing::text(ANN, "hello")).unwrap();
    mesh.can_sleep(Some(NIGHT));
    let _permit = sleeps(&mut fake, &mut sleep).unwrap();
    let failed = Outcome::Failed(FailReason::ShuttingDown);
    assert_eq!(ticket.try_outcome(), Some(failed.clone()));
    let late = mesh.send_and_wait(Outgoing::text(ANN, "late"));
    assert_eq!(now(&mut fake, late), failed);
}

/// Of every kind, from the arrival to the next report.
#[test]
fn what_arrives_keeps_the_node_awake() {
    for (filter, message) in [
        (Filter::text(), Incoming::text(ANN, "1")),
        (Filter::port(PORT), Incoming::data(ANN, PORT, b"1")),
        (
            Filter::port(PORT).from_admin(),
            Incoming::command(ANN, PORT, b"1"),
        ),
    ] {
        let mut fake = fake();
        let (mut sleep, [app, other]) = fake.split();
        let mut messages = app.subscribe(filter).unwrap();
        app.can_sleep(None);
        other.can_sleep(None);
        fake.keep_listening(true);
        let mut shutdown = pin!(sleep.shutdown(WINDOW, None));
        assert!(fake.run(shutdown.as_mut()).is_pending());
        assert_eq!(fake.receive(message), SenderSees::Delivered);
        fake.keep_listening(false);
        assert!(fake.run(shutdown.as_mut()).is_pending());
        // It has not been read, so a report does not help.
        app.can_sleep(None);
        assert!(fake.run(shutdown.as_mut()).is_pending());
        assert!(messages.try_next().is_some());
        assert!(fake.run(shutdown.as_mut()).is_pending());
        app.can_sleep(None);
        assert!(fake.run(shutdown).is_ready());
    }
}

#[test]
fn message_that_the_filter_rejects_changes_no_report() {
    let mut fake = fake();
    let (mut sleep, [app]) = fake.split();
    let filter = Filter::text().matching(|message| message.text() == "open");
    let mut texts = app.subscribe(filter).unwrap();
    app.can_sleep(None);
    assert_eq!(
        fake.receive(Incoming::text(ANN, "hello")),
        SenderSees::Delivered
    );
    assert!(stays_awake(&mut fake, &mut sleep));
    assert!(texts.try_next().is_none());
    assert!(sleeps(&mut fake, &mut sleep).is_ok());
}

#[test]
fn setting_without_an_answer_keeps_the_node_awake() {
    let mut fake = fake();
    let (mut sleep, [app]) = fake.split();
    let mut interval = app.telemetry().setting("interval", "900").unwrap();
    app.can_sleep(None);
    assert!(fake.request_setting("interval", "60"));
    assert!(stays_awake(&mut fake, &mut sleep));
    interval.try_next().unwrap().accept().unwrap();
    assert!(stays_awake(&mut fake, &mut sleep));
    app.can_sleep(None);
    assert!(sleeps(&mut fake, &mut sleep).is_ok());
}

#[test]
fn node_can_refuse_to_sleep() {
    let mut fake = fake();
    let (mut sleep, [app]) = fake.split();
    app.can_sleep(None);
    fake.refuse_sleep(Some(StayAwake::Relaying));
    let result = sleeps(&mut fake, &mut sleep);
    assert_eq!(result.unwrap_err(), StayAwake::Relaying);
    assert!(send_works(&mut fake));
}

// ---- Storage ----

#[test]
fn values_belong_to_one_application() {
    let mut fake = FakeMesh::new();
    let flash = FakeKv::new();
    let (one, two) = (flash.handle("one"), flash.handle("two"));
    let mut buffer = [0; 8];
    assert_eq!(now(&mut fake, one.set("key", b"1")), Ok(()));
    assert_eq!(now(&mut fake, two.get("key", &mut buffer)), Ok(None));
    assert_eq!(now(&mut fake, two.set("key", b"four")), Ok(()));
    assert_eq!(
        now(&mut fake, one.get("key", &mut buffer)),
        Ok(Some(&b"1"[..]))
    );
    assert_eq!(
        now(&mut fake, two.get("key", &mut buffer[..3])),
        Err(KvError::BufferTooSmall { needed: 4 })
    );
    assert_eq!(now(&mut fake, one.remove("key")), Ok(()));
    assert_eq!(now(&mut fake, one.get("key", &mut buffer)), Ok(None));
    assert_eq!(
        now(&mut fake, one.set(&"k".repeat(17), b"1")),
        Err(KvError::TooLong)
    );
    flash.set_fault(Some(KvError::Flash));
    assert_eq!(now(&mut fake, one.set("key", b"1")), Err(KvError::Flash));
}

// ---- Waiting ----

struct Count(AtomicU32);

impl Wake for Count {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// `FakeMesh::run` also continues an application that nobody woke, so this looks at the wakers.
#[test]
fn whoever_waits_is_woken() {
    let mut fake = fake();
    let count = Arc::new(Count(AtomicU32::new(0)));
    let waker = Waker::from(Arc::clone(&count));
    let mut cx = Context::from_waker(&waker);
    let woken = move |expected: u32| {
        assert_eq!(count.0.swap(0, Ordering::Relaxed), expected);
    };
    let mesh = fake.mesh();

    let mut texts = mesh.subscribe(Filter::text()).unwrap();
    assert!(pin!(texts.next()).poll(&mut cx).is_pending());
    woken(0);
    assert_eq!(
        fake.receive(Incoming::text(ANN, "hello")),
        SenderSees::Delivered
    );
    woken(1);
    assert!(pin!(texts.next()).poll(&mut cx).is_ready());

    let (mut ticket, id) = send(&mut fake, Outgoing::text(ANN, "hello"));
    assert!(pin!(ticket.outcome()).poll(&mut cx).is_pending());
    fake.end(id, Outcome::Delivered);
    woken(1);

    let mut changes = mesh.changes().unwrap();
    assert!(pin!(changes.next()).poll(&mut cx).is_ready());
    assert!(pin!(changes.next()).poll(&mut cx).is_pending());
    fake.add_channel("sign");
    woken(1);

    let mut question = pin!(mesh.contact(ANN));
    assert!(question.as_mut().poll(&mut cx).is_pending());
    now(&mut fake, async {});
    woken(1);
    assert!(question.poll(&mut cx).is_ready());

    let mut setting = mesh.telemetry().setting("interval", "900").unwrap();
    assert!(pin!(setting.next()).poll(&mut cx).is_pending());
    fake.request_setting("interval", "60");
    woken(1);

    let mut feed = mesh.raw_feed().unwrap();
    assert!(pin!(feed.next()).poll(&mut cx).is_pending());
    fake.hear_raw(b"packet");
    woken(1);

    let delay = FakeDelay::new();
    let mut waiting = delay.clone();
    let mut wait = pin!(amigo_radio::DelayNs::delay_ms(&mut waiting, 5));
    assert!(wait.as_mut().poll(&mut cx).is_pending());
    assert_eq!(delay.waiting(), Some(Duration::from_millis(5)));
    delay.elapse();
    woken(1);
    assert!(wait.poll(&mut cx).is_ready());
}

#[test]
#[should_panic(expected = "the application never waits")]
fn application_that_never_waits_is_noticed() {
    let busy = std::future::poll_fn(|cx| {
        cx.waker().wake_by_ref();
        Poll::<()>::Pending
    });
    let _ = FakeMesh::new().run(pin!(busy));
}

/// Applications run on executors of different priorities, so their futures must be able to move
/// there.
#[test]
fn futures_can_be_sent() {
    fn sendable<T: Send>(_: T) {}
    let (mut sleep, [mesh]) = FakeMesh::new().split();
    let mut texts = mesh.subscribe(Filter::text()).unwrap();
    sendable(texts.next());
    sendable(mesh.send_and_wait(Outgoing::text(ANN, "hello")));
    sendable(mesh.contact(ANN));
    sendable(mesh.changes());
    sendable(sleep.shutdown(WINDOW, None));
}

/// Every application pays for this, so a change must be noticed.
#[test]
fn sizes() {
    let all = size_of::<AppResources>();
    println!("AppResources: {all}, of these messages: {}", {
        all - size_of::<AppResources<8, 1>>()
    });
    assert!(all <= 15 * 1024, "{all}");
}

// ---- What a dropped permit, a full table or a second call does ----

fn send_works(fake: &mut FakeMesh) -> bool {
    let ticket = fake.mesh().send(Outgoing::text(ANN, "still here")).unwrap();
    now(fake, async {});
    let open = ticket.try_outcome().is_none();
    for sent in fake.take_sent() {
        fake.end(sent.id, Outcome::Delivered);
    }
    open
}

#[test]
fn node_goes_on_if_the_permit_is_dropped() {
    let mut fake = fake();
    let (mut sleep, [mesh]) = fake.split();
    let _texts = mesh.subscribe(Filter::text()).unwrap();
    mesh.can_sleep(None);
    let text = || Incoming::text(ANN, "hello");
    let permit = sleeps(&mut fake, &mut sleep).unwrap();
    assert!(!send_works(&mut fake));
    assert_eq!(fake.receive(text()), SenderSees::Nothing);
    drop(permit);
    assert!(send_works(&mut fake));
    assert!(sleeps(&mut fake, &mut sleep).is_ok());
    assert_eq!(fake.receive(text()), SenderSees::Delivered);
}

#[test]
fn node_goes_on_if_the_answer_is_not_fetched() {
    let mut fake = fake();
    let (mut sleep, [mesh]) = fake.split();
    mesh.can_sleep(None);
    {
        let mut shutdown = pin!(sleep.shutdown(WINDOW, None));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(shutdown.as_mut().poll(&mut cx).is_pending());
        // The mesh answers, and something else ends the wait before the next poll.
        now(&mut fake, async {});
        assert!(!send_works(&mut fake));
    }
    assert!(send_works(&mut fake));
}

#[test]
fn signed_commands_go_only_to_who_keeps_them() {
    for filter in [
        Filter::port(PORT),
        Filter::port(PORT).direct(),
        Filter::port(PORT).trust(Trust::Contact),
    ] {
        let mut fake = fake();
        let command = || Incoming::command(ANN, PORT, b"1");
        let mut all = fake.mesh().subscribe(filter).unwrap();
        assert_eq!(fake.receive(command()), SenderSees::NoListener);
        let mut commands = fake
            .mesh()
            .subscribe(Filter::port(PORT).from_admin())
            .unwrap();
        for _ in 0..4 {
            assert_eq!(fake.receive(command()), SenderSees::Delivered);
        }
        assert_eq!(fake.receive(command()), SenderSees::Busy);
        // A full queue of commands does not stop other data, and the other way round.
        for _ in 0..9 {
            let data = Incoming::data(ANN, PORT, b"2");
            assert_eq!(fake.receive(data), SenderSees::Delivered);
        }
        assert!(commands.try_next().is_some());
        assert_eq!(fake.receive(command()), SenderSees::Delivered);
        let got = std::iter::from_fn(|| all.try_next());
        assert!(
            got.map(|message| message.trust())
                .all(|trust| trust == Trust::Contact)
        );
    }
}

#[test]
fn listener_in_channels_is_none_for_data_to_this_node() {
    let mut fake = fake();
    let channel = fake.add_channel("sign");
    let mut all = fake
        .mesh()
        .subscribe(Filter::port(PORT).on_channel())
        .unwrap();
    for message in [
        Incoming::data(ANN, PORT, b"1"),
        Incoming::command(ANN, PORT, b"1"),
    ] {
        assert_eq!(fake.receive(message), SenderSees::NoListener);
    }
    let data = Incoming::channel_data(channel, PORT, b"1");
    assert_eq!(fake.receive(data), SenderSees::Nothing);
    assert!(all.try_next().is_some());
}

#[test]
fn commands_cannot_be_limited_to_one_signer() {
    let fake = fake();
    for filter in [
        Filter::port(PORT).from_admin().contact(ANN),
        Filter::port(PORT).contact(ANN).trust(Trust::Signed),
    ] {
        let result = fake.mesh().subscribe(filter);
        assert_eq!(result.unwrap_err(), SubscribeError::OneSigner);
    }
}

#[test]
fn filter_only_gets_narrower() {
    let mut fake = fake();
    let (one, two) = (fake.add_channel("one"), fake.add_channel("two"));
    for filter in [
        Filter::text().contact(ANN).contact(BOB),
        Filter::text().channel(one).channel(two),
        Filter::text().direct().on_channel(),
        Filter::text().on_channel().direct(),
        Filter::port(PORT).from_admin_session().from_admin(),
        Filter::text().from_admin().from_admin_session(),
    ] {
        let result = fake.mesh().subscribe(filter);
        assert_eq!(result.unwrap_err(), SubscribeError::NothingMatches);
    }
    let same = Filter::text().contact(ANN).contact(ANN).direct().direct();
    assert!(fake.mesh().subscribe(same).is_ok());

    let filter = Filter::port(PORT)
        .trust(Trust::Contact)
        .trust(Trust::ChannelMember);
    let mut contacts = fake.mesh().subscribe(filter).unwrap();
    let _ = fake.receive(Incoming::channel_data(one, PORT, b"1"));
    assert!(contacts.try_next().is_none());
    let _ = fake.receive(Incoming::data(ANN, PORT, b"1"));
    assert!(contacts.try_next().is_some());
}

#[test]
fn direct_and_trust_leave_out_rooms() {
    let mut fake = fake();
    fake.add_contact(ROOM, "Room", NodeType::ROOM);
    let mesh = fake.mesh();
    let mut direct = mesh.subscribe(Filter::text().direct()).unwrap();
    let mut trusted = mesh
        .subscribe(Filter::text().trust(Trust::Contact))
        .unwrap();
    let mut admin = mesh.subscribe(Filter::text().from_admin_session()).unwrap();
    let mut of_room = mesh.subscribe(Filter::text().contact(ROOM)).unwrap();
    let _ = fake.receive(Incoming::room_text(ROOM, BOB, "open").from_admin_session());
    assert!(direct.try_next().is_none());
    assert!(trusted.try_next().is_none());
    assert!(admin.try_next().is_none());
    assert_eq!(of_room.try_next().unwrap().trust(), Trust::ChannelMember);
}

#[test]
fn late_answer_does_not_reach_another_request() {
    let mut fake = fake();
    let telemetry = fake.mesh().telemetry();
    let mut first = telemetry.setting("a", 1).unwrap();
    let mut second = telemetry.setting("b", 1).unwrap();
    assert!(fake.request_setting("a", "2"));
    let slow = first.try_next().unwrap();
    fake.end_setting_time();
    assert!(fake.request_setting("b", "3"));
    assert_eq!(slow.accept(), Err(TooLate));
    now(&mut fake, async {});
    assert_eq!(fake.take_setting_answer("a"), None);
    assert_eq!(fake.take_setting_answer("b"), None);
    assert_eq!(fake.setting("a"), Some("1"));
    assert_eq!(second.try_next().unwrap().accept(), Ok(()));
    assert_eq!(fake.take_setting_answer("b"), Some(true));

    // The next request for the same setting, and one that was never seen.
    assert!(fake.request_setting("a", "4"));
    fake.end_setting_time();
    assert!(first.try_next().is_none());
    assert!(fake.request_setting("a", "5"));
    assert_eq!(first.try_next().unwrap().value(), "5");
}

#[test]
fn setting_can_be_offered_again() {
    let mut fake = fake();
    let telemetry = fake.mesh().telemetry();
    let first = telemetry.setting("x", 1).unwrap();
    let second = telemetry.setting("interval", 1).unwrap();
    now(&mut fake, async {});
    drop(first);
    now(&mut fake, async {});
    drop(second);
    let _again = telemetry.setting("interval", 2).unwrap();
    now(&mut fake, async {});
    assert_eq!(fake.setting("interval"), Some("2"));
}

#[test]
fn clear_makes_room_at_once() {
    let mut fake = fake();
    let telemetry = fake.mesh().telemetry();
    let percent = ReadingKind::Percentage;
    for channel in 2..18 {
        telemetry
            .set(channel, Reading::Percentage(1), None)
            .unwrap();
    }
    now(&mut fake, async {});
    // 17 takes the place of 30, which has taken the place of 2. The old 17 must not take it along.
    telemetry.clear(2, percent);
    assert_eq!(telemetry.set(30, Reading::Percentage(2), None), Ok(()));
    telemetry.clear(30, percent);
    telemetry.clear(17, percent);
    assert_eq!(telemetry.set(17, Reading::Percentage(3), None), Ok(()));
    now(&mut fake, async {});
    assert_eq!(fake.reading(2, percent), None);
    assert_eq!(fake.reading(30, percent), None);
    assert_eq!(fake.reading(17, percent), Some(Reading::Percentage(3)));
}

#[test]
fn question_without_a_place_waits_quietly() {
    let mut fake = fake();
    let mesh = fake.mesh();
    let mut cx = Context::from_waker(Waker::noop());
    let mut held: Vec<_> = (0..4).map(|_| Box::pin(mesh.contact(ANN))).collect();
    for question in &mut held {
        assert!(question.as_mut().poll(&mut cx).is_pending());
    }
    now(&mut fake, async {});
    // Nobody fetches these answers. The next question waits, and does not turn in circles.
    let mut fifth = pin!(mesh.contact(BOB));
    assert!(fake.run(fifth.as_mut()).is_pending());

    // An answer to a request has a place of its own.
    let mut all = mesh.subscribe(Filter::port(PORT)).unwrap();
    let _ = fake.receive(Incoming::data(ANN, PORT, b"?").wants_reply());
    let message = all.try_next().unwrap();
    assert_eq!(now(&mut fake, message.reply(b"fine")), Ok(()));

    let count = Arc::new(Count(AtomicU32::new(0)));
    let waker = Waker::from(Arc::clone(&count));
    assert!(
        fifth
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    held.pop();
    assert_eq!(count.0.load(Ordering::Relaxed), 1);
    assert!(fake.run(fifth).is_ready());
}

// ---- The fake mesh refuses what cannot happen ----

#[test]
#[should_panic(expected = "the sender is not a contact")]
fn stranger_is_a_fault_of_the_test() {
    let _ = fake().receive(Incoming::text(PublicKey([9; 32]), "hello"));
}

#[test]
#[should_panic(expected = "150 bytes do not fit")]
fn command_that_is_too_long_is_a_fault_of_the_test() {
    let _ = fake().receive(Incoming::command(ANN, PORT, &[0; 150]));
}

#[test]
#[should_panic(expected = "this message cannot end with")]
fn answer_to_a_text_is_a_fault_of_the_test() {
    let mut fake = fake();
    let (_ticket, id) = send(&mut fake, Outgoing::text(ANN, "hello"));
    fake.end(id, reply(b"x"));
}

#[test]
#[should_panic(expected = "this message cannot end with")]
fn confirmation_from_a_channel_is_a_fault_of_the_test() {
    let mut fake = fake();
    let channel = fake.add_channel("sign");
    let (_ticket, id) = send(&mut fake, Outgoing::channel_text(channel, "hello"));
    fake.end(id, Outcome::Delivered);
}

#[test]
fn restart_keeps_the_sizes() {
    let fake = FakeMesh::with_resources(Box::leak(Box::new(AppResources::<1, 1, 1>::new())));
    let fake = fake.restart();
    let _texts = fake.mesh().subscribe(Filter::text()).unwrap();
    assert!(fake.mesh().subscribe(Filter::text()).is_err());
}

#[test]
fn saving_can_take_time() {
    let mut fake = fake();
    let flash = FakeKv::new();
    let kv = flash.handle("one");
    let mut buffer = [0; 1];
    flash.hold();
    assert!(fake.run(pin!(kv.set("key", b"1"))).is_pending());
    let mut second = pin!(kv.set("key", b"2"));
    assert!(fake.run(second.as_mut()).is_pending());
    flash.release();
    // The first was dropped, so it has saved nothing.
    assert_eq!(now(&mut fake, kv.get("key", &mut buffer)), Ok(None));
    assert_eq!(fake.run(second), Poll::Ready(Ok(())));
    assert_eq!(
        now(&mut fake, kv.get("key", &mut buffer)),
        Ok(Some(&b"2"[..]))
    );
}

#[test]
#[should_panic(expected = "make one for each")]
fn two_waits_with_one_delay_are_a_fault_of_the_test() {
    let delay = FakeDelay::new();
    let (mut one, mut two) = (delay.clone(), delay);
    let mut cx = Context::from_waker(Waker::noop());
    let mut first = pin!(amigo_radio::DelayNs::delay_ms(&mut one, 5));
    assert!(first.as_mut().poll(&mut cx).is_pending());
    let _ = pin!(amigo_radio::DelayNs::delay_ms(&mut two, 5)).poll(&mut cx);
}

/// An application outside this crate can name every type of the interface.
#[test]
fn types_have_names() {
    fn snr(signal: Signal) -> (Db, Dbm) {
        (signal.snr, signal.rssi)
    }
    type Rule = fn(&Message) -> bool;
    struct App {
        _commands: Option<Subscription>,
        _few: Option<Subscription<Rule>>,
        _name: ShortStr<{ Status::NAME }>,
    }
    let mut fake = fake();
    let filter = Filter::text().matching((|_| true) as Rule);
    let mut app = App {
        _commands: None,
        _few: Some(fake.mesh().subscribe(filter).unwrap()),
        _name: fake.mesh().status().name,
    };
    let _ = fake.receive(Incoming::text(ANN, "hello"));
    let message = app._few.as_mut().unwrap().try_next().unwrap();
    assert_eq!(snr(message.signal().unwrap()).0, Db::from_whole(8));
    assert!(fake.mesh().status().key.is_some());
}
