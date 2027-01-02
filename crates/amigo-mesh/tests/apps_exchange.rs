//! Applications on two real nodes that talk to each other.

mod apps_common;
mod node_common;
mod storage_common;

use std::cell::RefCell;
use std::rc::Rc;
use std::task::{Context, Waker};

use amigo_mesh::handle::*;
use amigo_radio::{Clock, Duration};
use amigo_stock::{Functions, PacketSpec, Version};
use apps_common::*;
use node_common::*;

const PORT: Port = Port(0xC000);
const MINUTE: Duration = secs(60);

/// Two nodes in the channel `sign`. Ann may give signed commands to Ben.
fn pair() -> (World, Mesh, Mesh, [PublicKey; 2]) {
    let (mut world, keys) = acquainted_with(["Ann", "Ben"], |_, config| in_channel("sign", config));
    let (ann, ben) = (world.mesh(0), world.mesh(1));
    world.advance(secs(3));
    (world, ann, ben, keys)
}

/// Keeps everything that comes.
fn collect(world: &mut World, mut from: Subscription) -> Rc<RefCell<Vec<Message>>> {
    let all = Rc::new(RefCell::new(Vec::new()));
    let to = Rc::clone(&all);
    world.spawn(async move {
        loop {
            let message = from.next().await;
            to.borrow_mut().push(message);
        }
    });
    all
}

fn outcome(world: &mut World, mesh: Mesh, message: Outgoing<'static>) -> Outcome {
    world.finish(MINUTE * 3, async move { mesh.send_and_wait(message).await })
}

const fn failed(reason: FailReason) -> Outcome {
    Outcome::Failed(reason)
}

// ---- Texts ----

#[test]
fn a_text_arrives_once_and_is_confirmed() {
    let (mut world, ann, ben, keys) = pair();
    // Nobody reads it, so its sender must not believe that.
    assert_eq!(
        outcome(&mut world, ann, Outgoing::text(keys[1], "first")),
        failed(FailReason::NoAck)
    );
    let texts = ben.subscribe(Filter::text().direct()).unwrap();
    let texts = collect(&mut world, texts);
    world.advance(ms(100));
    assert_eq!(
        outcome(&mut world, ann, Outgoing::text(keys[1], "second")),
        Outcome::Delivered
    );
    let texts = texts.borrow();
    assert_eq!(texts.len(), 1);
    assert_eq!(texts[0].text(), "second");
    assert!(texts[0].sender() == Sender::Node(keys[0]));
    assert_eq!(texts[0].trust(), Trust::Contact);
    let ann = world.finish(secs(1), async move { ben.contact(keys[0]).await });
    assert_eq!(ann.unwrap().name.as_str(), "Ann");
}

#[test]
fn a_channel_carries_texts_and_data() {
    let (mut world, ann, ben, _) = pair();
    let sign = world.finish(secs(1), async move { ann.channel_named("sign").await });
    let sign = sign.unwrap().id;
    let texts = ben.subscribe(Filter::text().channel(sign)).unwrap();
    let texts = collect(&mut world, texts);
    let data = ben.subscribe(Filter::port(PORT)).unwrap();
    let data = collect(&mut world, data);
    let plain = ben.subscribe(Filter::data(0x1234)).unwrap();
    let plain = collect(&mut world, plain);
    for message in [
        Outgoing::channel_text(sign, "hello"),
        Outgoing::channel_data(sign, PORT, &[1, 2, 3]),
        Outgoing::plain_channel_data(sign, 0x1234, &[4, 5]),
    ] {
        assert_eq!(outcome(&mut world, ann, message), Outcome::Sent);
    }
    let (texts, data, plain) = (texts.borrow(), data.borrow(), plain.borrow());
    assert_eq!((texts.len(), data.len(), plain.len()), (1, 1, 1));
    assert_eq!(texts[0].text(), "hello");
    assert!(texts[0].sender() == Sender::Claimed("Ann"));
    assert_eq!(texts[0].channel(), Some(sign));
    assert_eq!(data[0].bytes(), [1, 2, 3]);
    // Its padding stays, because nothing says where it ends.
    assert_eq!(plain[0].bytes()[..2], [4, 5]);
}

// ---- Data ----

#[test]
fn data_gets_its_answer() {
    let (mut world, ann, ben, keys) = pair();
    world.spawn(async move {
        let mut requests = ben.subscribe(Filter::port(PORT)).unwrap();
        loop {
            let request = requests.next().await;
            let limit = request.reply_limit().unwrap();
            let length = usize::from(request.bytes()[0]);
            let bytes = vec![9; if length == 255 { limit } else { length }];
            request.reply(&bytes).await.unwrap();
        }
    });
    world.advance(ms(100));
    for length in [0_u8, 1, 100, 255] {
        let message = Outgoing::data(keys[1], PORT, vec![length].leak()).want_reply();
        let Outcome::Replied(reply) = outcome(&mut world, ann, message) else {
            panic!("no answer of {length}");
        };
        assert!(!reply.was_cut());
        assert!(reply.bytes().iter().all(|byte| *byte == 9));
        if length < 255 {
            assert_eq!(reply.bytes().len(), usize::from(length));
        } else {
            assert!(reply.bytes().len() > 100);
        }
    }
}

#[test]
fn data_that_nobody_takes_says_why() {
    let (mut world, ann, ben, keys) = pair();
    let data = Outgoing::data(keys[1], PORT, b"on");
    assert_eq!(
        outcome(&mut world, ann, data),
        failed(FailReason::NoListener)
    );
    let commands = ben.subscribe(Filter::port(PORT).from_admin()).unwrap();
    world.advance(ms(100));
    assert_eq!(outcome(&mut world, ann, data), failed(FailReason::Refused));
    // Ann has not put Ben on her list.
    let _hers = ann.subscribe(Filter::port(PORT).from_admin()).unwrap();
    world.advance(ms(100));
    let command = Outgoing::command(keys[0], PORT, b"on");
    assert_eq!(
        outcome(&mut world, ben, command),
        failed(FailReason::Refused)
    );
    // The port is free again once nobody listens.
    drop(commands);
    world.advance(ms(100));
    assert_eq!(
        outcome(&mut world, ann, data),
        failed(FailReason::NoListener)
    );
}

#[test]
fn an_answer_that_comes_too_late_is_refused() {
    let (mut world, ann, ben, keys) = pair();
    let time = world.executor.time.clone();
    let mut requests = ben.subscribe(Filter::port(PORT)).unwrap();
    let late = world.spawn(async move {
        let request = requests.next().await;
        amigo_mesh::radio_task::Time::wait_until(&time, time.now() + secs(9)).await;
        request.reply(b"late").await
    });
    world.advance(ms(100));
    let message = Outgoing::data(keys[1], PORT, b"?").want_reply();
    // The other node has told that it has the message, and that there is no answer.
    assert_eq!(outcome(&mut world, ann, message), Outcome::Delivered);
    world.advance(secs(10));
    assert_eq!(*late.borrow(), Some(Err(ReplyError::TooLate)));
}

/// The longest data that stock's own functions put in this packet.
fn most_of_stock(stock: &Functions, spec: PacketSpec<'_>) -> usize {
    let longest = (0..=255).rev().find(|len| {
        let plain = vec![0; *len];
        let spec = PacketSpec {
            plain: &plain,
            ..spec
        };
        stock.packet(&spec).is_some()
    });
    longest.unwrap()
}

/// What an application may answer, for each path that a request can have come by, is as much as
/// stock could send the same way. And an answer of that length does go out.
#[test]
fn reply_limit_equals_stock() {
    // Tag, status and length.
    const HEADER: usize = 6;
    let stock = Functions::open(Version::Current).unwrap();
    let (mut world, ann, ben, keys) = pair();
    let mut requests = ben.subscribe(Filter::port(PORT)).unwrap();
    world.advance(ms(100));
    world.devices[0].is_away = true;
    world.devices[1].is_away = true;
    let (private, path) = ([0x40; 64], [0x77; 64]);
    let paths = (1..=3_u8).flat_map(|size| (0..=64 / size).map(move |hops| (size, hops)));
    for (size, hops) in paths.filter(|(_, hops)| *hops < 64) {
        let message = Outgoing::data(keys[1], PORT, b"?").want_reply();
        let ticket = ann.send(message).unwrap();
        world.air.clear();
        while world.air.is_empty() {
            world.advance(ms(100));
        }
        ticket.cancel();
        let frame = world.air[0].2.clone();
        assert_eq!(
            (frame[0] & 3, frame[1] & 63),
            (1, 0),
            "a flood without hops"
        );
        let packed = (size - 1) << 6 | hops;
        let came_by = &path[..usize::from(size * hops)];
        let frame = [&[frame[0], packed], came_by, &frame[2..]].concat();
        world.hear(1, &frame);
        world.advance(secs(1));
        let request = requests.try_next().unwrap();

        let limit = request.reply_limit().unwrap();
        let expected = most_of_stock(
            &stock,
            PacketSpec {
                kind: 8,
                route: 1,
                hash_size: size,
                sender: Some(&private),
                peer: Some(&keys[0].0),
                returned_path_len: packed,
                returned_path: came_by,
                extra_type: 1,
                ..PacketSpec::default()
            },
        );
        assert_eq!(limit + HEADER, expected, "{hops} hops of {size}");

        let answer = world.finish(secs(1), async move {
            let limit = request.reply_limit().unwrap();
            let longer = request.reply(&vec![1; limit + 1]).await;
            assert_eq!(longer, Err(ReplyError::TooLarge { limit }));
            request.reply(&vec![1; limit]).await
        });
        assert_eq!(answer, Ok(()), "{hops} hops of {size}");
        world.air.clear();
        world.advance(secs(40));
        assert!(world.air.iter().any(|(_, from, _)| *from == 1));
    }
}

// ---- Signed commands ----

#[test]
fn a_signed_command_arrives_once_and_is_answered() {
    let (mut world, ann, ben, keys) = pair();
    let commands = Rc::new(RefCell::new(0));
    let count = Rc::clone(&commands);
    world.spawn(async move {
        let mut commands = ben.subscribe(Filter::port(PORT).from_admin()).unwrap();
        loop {
            let command = commands.next().await;
            assert_eq!(command.trust(), Trust::Signed);
            *count.borrow_mut() += 1;
            let _ = command.reply(b"done").await;
        }
    });
    world.advance(ms(100));
    for number in 1..=8 {
        let message = Outgoing::command(keys[1], PORT, b"on").want_reply();
        let Outcome::Replied(reply) = outcome(&mut world, ann, message) else {
            panic!("no answer to {number}");
        };
        assert_eq!(reply.bytes(), b"done");
        assert_eq!(*commands.borrow(), number);
    }
}

/// The queue has four places. The fifth command is refused, and can be sent again once there is
/// room: its number was not used.
#[test]
fn admin_queue_full_does_not_use_number() {
    let (mut world, ann, ben, keys) = pair();
    let mut commands = ben.subscribe(Filter::port(PORT).from_admin()).unwrap();
    world.advance(ms(100));
    let command = Outgoing::command(keys[1], PORT, b"on");
    for _ in 0..4 {
        assert_eq!(outcome(&mut world, ann, command), Outcome::Delivered);
    }
    for _ in 0..3 {
        assert_eq!(outcome(&mut world, ann, command), failed(FailReason::Busy));
    }
    for _ in 0..4 {
        assert!(commands.try_next().is_some());
    }
    assert!(commands.try_next().is_none());
    world.advance(ms(100));
    assert_eq!(outcome(&mut world, ann, command), Outcome::Delivered);
    assert!(commands.try_next().is_some());
    assert!(commands.try_next().is_none());
}

// ---- Dropping ----

/// An answer that is dropped at any moment leaves the node as it was.
#[test]
fn an_answer_can_be_dropped_at_every_await() {
    let (mut world, ann, ben, keys) = pair();
    let mut requests = ben.subscribe(Filter::port(PORT)).unwrap();
    world.advance(ms(100));
    for polls in 0..8 {
        let message = Outgoing::data(keys[1], PORT, b"?").want_reply();
        let result = world.spawn(async move { ann.send_and_wait(message).await });
        let request = loop {
            world.advance(ms(20));
            if let Some(request) = requests.try_next() {
                break request;
            }
        };
        let mut reply = Box::pin(request.reply(b"yes"));
        for _ in 0..polls {
            let cx = &mut Context::from_waker(Waker::noop());
            if reply.as_mut().poll(cx).is_ready() {
                break;
            }
            world.executor.settle();
        }
        drop(reply);
        world.advance(secs(40));
        let result = result.borrow_mut().take().unwrap();
        // Whatever was handed over before the drop is still sent.
        assert!(result.arrived(), "{polls}: {result:?}");
        assert_eq!(matches!(result, Outcome::Replied(_)), polls > 0, "{polls}");
    }
}

// ---- The node itself ----

// WAITS FOR 3.6c (`sensor get`). Remove this line when it is there.
#[test]
fn a_setting_is_changed_from_the_console() {
    let (mut world, ann, ..) = pair();
    world.spawn(async move {
        let mut setting = ann.telemetry().setting("rate", 5).unwrap();
        loop {
            let request = setting.next().await;
            if request.value() == "9" {
                request.accept().unwrap();
            }
        }
    });
    world.advance(ms(100));
    for (line, reply) in [
        ("sensor get rate", "> 5"),
        ("sensor set rate 9", "ok"),
        ("sensor get rate", "> 9"),
        ("sensor set rate 8", "can't find custom var"),
        ("sensor get rate", "> 9"),
        ("sensor set other 1", "can't find custom var"),
    ] {
        world.command(0, line);
        world.advance(ms(100));
        assert_eq!(world.reply(0).as_deref(), Some(reply), "{line}");
    }
}

#[test]
fn the_time_is_there_once_the_node_knows_it() {
    let (mut world, ann, ..) = pair();
    assert_eq!(ann.time(), None);
    world.command(0, "time 1900000000");
    world.advance(secs(10));
    let time = ann.time().unwrap().0;
    assert!((1_900_000_009..=1_900_000_010).contains(&time), "{time}");
    assert_eq!(ann.status().time_source, TimeSource::Operator);
}

#[test]
fn a_restart_ends_every_ticket() {
    let (mut world, ann, _, keys) = pair();
    world.devices[1].is_away = true;
    let tickets: Vec<_> = (0..3)
        .map(|_| ann.send(Outgoing::text(keys[1], "hello")).unwrap())
        .collect();
    world.advance(secs(1));
    world.command(0, "reboot");
    world.advance(secs(6));
    assert!(world.devices[0].chip.restarted().is_some());
    for ticket in &tickets {
        assert_eq!(ticket.try_outcome(), Some(failed(FailReason::ShuttingDown)));
    }
}
