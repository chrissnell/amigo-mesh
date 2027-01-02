//! The mesh side without a loop, for what a whole node cannot be made to do at will.

extern crate std;

use core::task::Poll;
use std::boxed::Box;
use std::vec::Vec;

use amigo_core::config::{BoardLimits, CodeContact, Profile};
use amigo_core::event::{FailReason as CoreFailReason, RecordValue, Sender};
use amigo_core::settings::{Rules, Settings};
use amigo_core::{
    BootState, ClockMark, ContactEntry, ContactFlags, CoreResources, EpochSecs, IdentityKeys,
    NodeConfig, Slot,
};
use amigo_proto::NodeType;
use amigo_radio::{Dbm, Hertz, RadioState};
use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::{Rng, SeedableRng};

use super::*;
use crate::handle::{Filter, Outgoing, Ticket};
use crate::send::FailReason;

const NOW: Instant = Instant::from_micros(1_000_000);
const PORT: Port = Port(0xC000);

const fn key(number: u8) -> PublicKey {
    PublicKey([number; 32])
}

/// A core with these contacts, each in the row with its place, and these in its code.
fn core(contacts: &[PublicKey], code: &'static [CodeContact]) -> Core<'static> {
    let config = NodeConfig {
        profile: Profile::Companion,
        relay_allowed: false,
        sleeps: false,
        board: BoardLimits {
            min_frequency: Hertz(863_000_000),
            max_frequency: Hertz(928_000_000),
            min_power: Dbm::from_whole(-9),
            max_power: Dbm::from_whole(27),
            default_power: Dbm::from_whole(20),
            fem_rx_gain: false,
            fem_tx_gain: false,
            adc_multiplier: false,
        },
        settings: &[],
        channels: &[],
        signers: &[],
        contacts: code,
        version: "",
        board_name: "",
        build_date: "",
        build_time: EpochSecs(1_800_000_000),
    };
    let boot = BootState {
        config,
        settings: Settings::new(Rules::new(&config, true)),
        keys: [IdentityKeys::from_private(&[0x40; 64]).ok(), None],
        keys_created: [EpochSecs(0); 2],
        clock_mark: ClockMark::default(),
        time: None,
        airtime: None,
        radio: RadioState::Starting,
        start: StartKind::PowerOn,
        sleep: None,
        signers_lost: false,
        random: true,
    };
    type Tables = CoreResources<4, 1, 1, 1, 1, 1, 1, 1, 1, 1>;
    let tables: &'static mut Tables = Box::leak(Box::new(Tables::new()));
    for (row, key) in (0..).map(ContactRow).zip(contacts) {
        let entry = ContactEntry::new(*key, NodeType::CHAT, EpochSecs(1));
        tables.restore(RecordValue::Contact(row, &entry)).unwrap();
    }
    Core::new(tables, boot, ChaCha20Rng::seed_from_u64(1), NOW)
}

fn sides<const SENDS: usize>() -> (Mesh, MeshSide) {
    let resources: &'static AppResources<8, 4, SENDS, 4> = Box::leak(Box::default());
    let board: &'static BoardCell = Box::leak(Box::default());
    let (applications, side) = resources.split(StartKind::PowerOn, board);
    let (_, [mesh]) = applications.split();
    (mesh, side)
}

fn look(side: &mut MeshSide, core: &Core<'_>) {
    side.look(NOW, core, &Facts::default());
}

// ---- Names ----

#[test]
fn contact_that_went_while_its_name_was_read_is_asked_for_again() {
    let (mesh, mut side) = sides::<1>();
    let (first, second) = (core(&[key(1)], &[]), core(&[key(2)], &[]));
    let mut contacts = mesh.contacts();
    let mut next = Box::pin(contacts.next());
    assert!(embassy_futures::poll_once(&mut next).is_pending());
    look(&mut side, &first);
    assert_eq!(side.wanted_name(), Some((ContactRow(0), key(1))));
    side.name(Some(b"First"));
    // The row belongs to another now, and must not get this name.
    look(&mut side, &second);
    assert!(embassy_futures::poll_once(&mut next).is_pending());
    assert_eq!(side.wanted_name(), Some((ContactRow(0), key(2))));
    side.name(Some(b"Second"));
    look(&mut side, &second);
    let Poll::Ready(Some(contact)) = embassy_futures::poll_once(&mut next) else {
        panic!("no answer");
    };
    assert_eq!(contact.key, key(2));
    assert_eq!(contact.name.as_str(), "Second");

    // The same for a contact that nobody has any more.
    let mut gone = Box::pin(mesh.contact(key(1)));
    assert!(embassy_futures::poll_once(&mut gone).is_pending());
    look(&mut side, &first);
    side.name(Some(b"First"));
    look(&mut side, &second);
    assert_eq!(embassy_futures::poll_once(&mut gone), Poll::Ready(None));
    assert_eq!(side.wanted_name(), None);
}

#[test]
fn a_name_from_an_advert_wins_over_the_one_in_the_code() {
    let code = CodeContact::new("Base", key(1), NodeType::SENSOR, ContactFlags::default());
    let core = core(&[], Box::leak(Box::new([code])));
    let (mesh, mut side) = sides::<1>();
    for (saved, name) in [(None, "Base"), (Some(b"Hill".as_slice()), "Hill")] {
        let mut asked = Box::pin(mesh.contact(key(1)));
        assert!(embassy_futures::poll_once(&mut asked).is_pending());
        look(&mut side, &core);
        side.name(saved);
        assert_eq!(side.wanted_name(), None);
        look(&mut side, &core);
        let Poll::Ready(Some(contact)) = embassy_futures::poll_once(&mut asked) else {
            panic!("no answer");
        };
        assert_eq!(contact.name.as_str(), name);
    }
}

#[test]
fn a_question_that_nobody_waits_for_does_not_block_the_next() {
    let core = core(&[key(1), key(2)], &[]);
    let (mesh, mut side) = sides::<1>();
    let mut dropped = Box::pin(mesh.contact(key(1)));
    assert!(embassy_futures::poll_once(&mut dropped).is_pending());
    look(&mut side, &core);
    drop(dropped);
    let mut asked = Box::pin(mesh.contact(key(2)));
    assert!(embassy_futures::poll_once(&mut asked).is_pending());
    look(&mut side, &core);
    side.name(Some(b"One"));
    look(&mut side, &core);
    assert!(embassy_futures::poll_once(&mut asked).is_pending());
    assert_eq!(side.wanted_name(), Some((ContactRow(1), key(2))));
    side.name(Some(b"Two"));
    look(&mut side, &core);
    let Poll::Ready(Some(contact)) = embassy_futures::poll_once(&mut asked) else {
        panic!("no answer");
    };
    assert_eq!(contact.name.as_str(), "Two");
}

#[test]
fn names_are_always_text() {
    for (bytes, text) in [
        (b"Plain".as_slice(), "Plain"),
        ("J\u{fc}rgen".as_bytes(), "J\u{fc}rgen"),
        (b"a\xFF\xFEb", "a??b"),
        // Cut in the middle of a character.
        (b"Caf\xC3", "Caf?"),
        (b"", ""),
        (&[0xFF; 31], "???????????????????????????????"),
    ] {
        assert_eq!(readable(bytes).as_str(), text);
    }
}

// ---- Listeners ----

/// What the core is told, until nothing is left.
fn reports(side: &mut MeshSide) -> Vec<(u16, Option<u8>, bool)> {
    let mut reports = Vec::new();
    while let Some(event) = side.next() {
        if let Event::PortRoom {
            port,
            room,
            signed_only,
        } = event
        {
            reports.push((port.0, room, signed_only));
        }
    }
    reports
}

#[test]
fn listeners_come_before_everything_else() {
    let (mesh, mut side) = sides::<1>();
    let _ticket = mesh.send(Outgoing::text(key(1), "hello")).unwrap();
    let _texts = mesh.subscribe(Filter::text()).unwrap();
    let _data = mesh.subscribe(Filter::port(PORT)).unwrap();
    assert!(matches!(
        side.next(),
        Some(Event::PortRoom {
            port: PORT,
            room: None,
            signed_only: false
        })
    ));
    assert!(matches!(side.next(), Some(Event::TextListeners(true))));
    assert!(matches!(side.next(), Some(Event::Send(_))));
    assert!(side.next().is_none());
}

#[test]
fn ports_that_are_gone_make_room_first() {
    let (mesh, mut side) = sides::<1>();
    let listen = |port| mesh.subscribe(Filter::port(Port(port))).unwrap();
    let all: Vec<_> = (0xC000..0xC008).map(listen).collect();
    assert_eq!(reports(&mut side).len(), PORTS);
    assert_eq!(reports(&mut side), []);
    drop(all);
    let _others: Vec<_> = (0xC010..0xC018).map(listen).collect();
    let reports = reports(&mut side);
    let (gone, new) = reports.split_at(PORTS);
    assert!(
        gone.iter()
            .all(|report| (report.1, report.2) == (None, true))
    );
    assert!(
        new.iter()
            .all(|report| (report.1, report.2) == (None, false))
    );
}

fn command() -> Delivery<'static> {
    Delivery {
        trust: Trust::Signed,
        from: Sender::Contact(Slot::new(0, 0), key(1)),
        body: DeliveryBody::Port {
            port: PORT,
            bytes: b"on",
        },
        ..Delivery::EMPTY
    }
}

/// The core counts down by itself. If an application reads each command at once, the room always
/// looks the same from here, and the core would believe for ever that there is none.
#[test]
fn room_is_told_again_after_each_command() {
    let (mesh, mut side) = sides::<1>();
    let mut commands = mesh.subscribe(Filter::port(PORT).from_admin()).unwrap();
    assert_eq!(reports(&mut side), [(PORT.0, Some(4), true)]);
    for _ in 0..3 {
        side.deliver(command());
        assert!(commands.try_next().is_some());
        assert_eq!(reports(&mut side), [(PORT.0, Some(4), true)]);
    }
    side.deliver(command());
    assert_eq!(reports(&mut side), [(PORT.0, Some(3), true)]);
    assert!(commands.try_next().is_some());
    assert_eq!(reports(&mut side), [(PORT.0, Some(4), true)]);
}

// ---- Sends ----

#[test]
fn closing_ends_every_send() {
    let core = core(&[], &[]);
    let (mesh, mut side) = sides::<4>();
    let send = || mesh.send(Outgoing::text(key(1), "hello")).unwrap();
    let down = Some(Outcome::Failed(FailReason::ShuttingDown));
    let taken = send();
    let Some(Event::Send(request)) = side.next() else {
        panic!("no send");
    };
    let token = request.token;
    let waiting = send();
    side.closing();
    assert_eq!(taken.try_outcome(), down);
    assert_eq!(waiting.try_outcome(), down);
    // What the core says afterwards changes nothing.
    side.outcome(token, CoreOutcome::Delivered, None);
    assert_eq!(taken.try_outcome(), down);
    let late = send();
    assert!(side.next().is_none());
    look(&mut side, &core);
    assert_eq!(late.try_outcome(), down);
}

#[test]
fn each_outcome_reaches_the_ticket() {
    use CoreFailReason as Why;

    let (mesh, mut side) = sides::<1>();
    let answer = |more| Delivery {
        body: DeliveryBody::Response {
            tag: 1,
            bytes: b"yes",
            more,
        },
        ..Delivery::EMPTY
    };
    let replied = CoreOutcome::Replied(Slot::new(0, 0));
    let reply = |cut| Outcome::Replied(Reply::new(b"yes", cut).unwrap());
    let failed = |why: FailReason| Outcome::Failed(why);
    let mut check = |outcome, delivery, expected: Outcome| {
        let mut ticket = mesh.send(Outgoing::text(key(1), "hello")).unwrap();
        let Some(Event::Send(request)) = side.next() else {
            panic!("no send");
        };
        let token = request.token;
        assert_eq!(ticket.try_outcome(), None);
        side.outcome(token, outcome, delivery);
        assert_eq!(ticket.try_outcome(), Some(expected.clone()), "{outcome:?}");
        // Asked again, it is the same.
        let mut asked = Box::pin(ticket.outcome());
        assert_eq!(
            embassy_futures::poll_once(&mut asked),
            Poll::Ready(expected)
        );
    };
    check(CoreOutcome::Delivered, None, Outcome::Delivered);
    check(CoreOutcome::Relayed, None, Outcome::Relayed);
    check(CoreOutcome::Sent, None, Outcome::Sent);
    check(replied, Some(answer(false)), reply(false));
    check(replied, Some(answer(true)), reply(true));
    for (why, expected) in [
        (Why::NoAck, FailReason::NoAck),
        (Why::NoReply, FailReason::NoReply),
        (Why::QueueFull, FailReason::QueueFull),
        (Why::AirtimeLimit, FailReason::AirtimeLimit),
        (Why::NoKey, FailReason::UnknownContact),
        (Why::UnknownContact, FailReason::UnknownContact),
        (Why::UnknownChannel, FailReason::UnknownChannel),
        (Why::UnknownRegion, FailReason::NotAllowed),
        (Why::NoPath, FailReason::NotAllowed),
        (Why::TooLarge, FailReason::TooLarge),
        (Why::RadioFailed, FailReason::RadioFailed),
        (Why::NoFrequency, FailReason::NotSetUp),
        (Why::TimeUnknown, FailReason::NotReady),
        (Why::NotAllowed, FailReason::NotAllowed),
        (Why::Duplicate, FailReason::NotAllowed),
        (Why::Cancelled, FailReason::Cancelled),
        (Why::Expired, FailReason::Expired),
        (Why::LowPower, FailReason::LowPower),
        (Why::ShuttingDown, FailReason::ShuttingDown),
        (Why::Stale { last: 7 }, FailReason::Stale),
        (Why::NoListener, FailReason::NoListener),
        (Why::Refused, FailReason::Refused),
        (Why::Busy, FailReason::Busy),
        (Why::NoRandom, FailReason::NotSetUp),
        (Why::BadVersion, FailReason::BadVersion),
    ] {
        check(CoreOutcome::Failed(why), None, failed(expected));
    }
}

/// Random sends, drops, cancels and outcomes, also late ones and ones that come twice. Each ticket
/// gets exactly the outcome of its own message.
#[test]
fn reused_slot_never_gets_old_outcome() {
    struct Sent {
        number: u16,
        ticket: Option<Ticket>,
        token: Option<SendToken>,
        expected: Option<Outcome>,
    }

    /// Every message has an answer of its own, so that a wrong one is seen.
    fn end(side: &mut MeshSide, number: u16, token: SendToken) -> Outcome {
        let bytes = number.to_le_bytes();
        let delivery = Delivery {
            body: DeliveryBody::Response {
                tag: 0,
                bytes: &bytes,
                more: false,
            },
            ..Delivery::EMPTY
        };
        let outcome = CoreOutcome::Replied(Slot::new(0, 0));
        side.outcome(token, outcome, Some(delivery));
        Outcome::Replied(Reply::new(&bytes, false).unwrap())
    }

    let mut random = ChaCha20Rng::seed_from_u64(3);
    let (mesh, mut side) = sides::<4>();
    let mut sent: Vec<Sent> = Vec::new();
    let mut old: Vec<(u16, SendToken)> = Vec::new();
    let (mut sends, mut ended) = (0_u32, 0_u32);
    while sends < 100_000 {
        let pick = random.next_u32();
        let place = usize::try_from(pick >> 8).unwrap() % sent.len().max(1);
        match pick % 8 {
            0..3 => {
                let number = u16::try_from(sends % 65_536).unwrap();
                let bytes = number.to_le_bytes();
                match mesh.send(Outgoing::data(key(1), PORT, &bytes).want_reply()) {
                    Ok(ticket) => {
                        sends += 1;
                        sent.push(Sent {
                            number,
                            ticket: Some(ticket),
                            token: None,
                            expected: None,
                        });
                    }
                    Err(reason) => {
                        assert_eq!(reason, FailReason::QueueFull);
                        assert_eq!(sent.len(), 4, "a place is lost");
                        // Otherwise nothing would ever be free.
                        sent[place].ticket = None;
                    }
                }
            }
            3 => match side.next() {
                Some(Event::Send(request)) => {
                    let amigo_core::event::Body::Port { bytes, .. } = request.body else {
                        panic!("another message");
                    };
                    let number = u16::from_le_bytes(bytes.try_into().unwrap());
                    let mut all = sent.iter_mut();
                    let message = all.find(|message| message.number == number).unwrap();
                    assert_eq!(message.token, None, "taken twice");
                    message.token = Some(request.token);
                }
                Some(Event::Cancel(token)) => {
                    assert!(sent.iter().any(|message| message.token == Some(token)));
                }
                None => {}
                Some(_) => panic!("another event"),
            },
            4 if !sent.is_empty() => sent[place].ticket = None,
            5 if !sent.is_empty() => {
                if let Some(ticket) = &sent[place].ticket {
                    ticket.cancel();
                }
            }
            6 if !sent.is_empty() => {
                let message = &mut sent[place];
                if let (Some(token), None) = (message.token, &message.expected) {
                    message.expected = Some(end(&mut side, message.number, token));
                    ended += 1;
                    old.push((message.number, token));
                }
            }
            _ if !old.is_empty() => {
                // Of any message that has ended, whoever has its place now.
                let (number, token) = old[usize::try_from(pick >> 8).unwrap() % old.len()];
                let _ = end(&mut side, number.wrapping_add(1), token);
                if old.len() > 64 {
                    old.remove(0);
                }
            }
            _ => {}
        }
        for message in &sent {
            if let Some(ticket) = &message.ticket {
                assert_eq!(ticket.try_outcome(), message.expected);
            }
        }
        // A place is free once there is an outcome and no ticket.
        sent.retain(|message| message.ticket.is_some() || message.expected.is_none());
    }
    assert!(ended > 10_000, "only {ended} have ended");
}

// ---- Settings ----

#[test]
fn a_setting_has_one_answer_and_a_limit() {
    let core = core(&[], &[]);
    let (mesh, mut side) = sides::<1>();
    let mut setting = mesh.telemetry().setting("rate", 5).unwrap();
    while side.next().is_some() {}
    assert!(!side.set_sensor(QuestionId(1), "other 1"));
    assert!(!side.set_sensor(QuestionId(1), "rate"));
    for (number, accept) in [(2, true), (3, false)] {
        assert!(side.set_sensor(QuestionId(number), "rate 9"));
        assert!(!side.set_sensor(QuestionId(9), "rate 8"), "one at a time");
        let mut asked = Box::pin(setting.next());
        let Poll::Ready(request) = embassy_futures::poll_once(&mut asked) else {
            panic!("no request");
        };
        if accept {
            request.accept().unwrap();
        } else {
            drop(request);
        }
        drop(asked);
        let expected = Event::Answer {
            question: QuestionId(number),
            text: if accept { Ok("ok") } else { Err(()) },
        };
        let mut events = Vec::new();
        while let Some(event) = side.next() {
            if matches!(event, Event::Answer { .. }) {
                assert_eq!(event, expected);
                events.push(());
            }
        }
        assert_eq!(events.len(), 1);
    }

    // Nobody answers this one.
    assert!(side.set_sensor(QuestionId(4), "rate 7"));
    let at = |time| NOW + time;
    side.look(at(Duration::ZERO), &core, &Facts::default());
    let mut asked = Box::pin(setting.next());
    let Poll::Ready(request) = embassy_futures::poll_once(&mut asked) else {
        panic!("no request");
    };
    side.look(at(ANSWER_TIME), &core, &Facts::default());
    assert!(request.accept().is_err());
    drop(asked);
    while let Some(event) = side.next() {
        assert!(!matches!(event, Event::Answer { .. }));
    }
    assert!(
        side.set_sensor(QuestionId(5), "rate 6"),
        "the place is lost"
    );
}
