//! Applications on real nodes, with the core and the loop that firmware has.

mod apps_common;
mod node_common;
mod storage_common;

use std::cell::RefCell;
use std::future::{Future, pending};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Waker};
use std::time::Duration as Time;

use amigo_core::config::{CodeContact, Profile};
use amigo_core::event::BoardState;
use amigo_core::limits::SENSOR_SETTINGS;
use amigo_core::settings::{RelayMode, SettingOf};
use amigo_core::{ContactFlags, NodeConfig};
use amigo_mesh::handle::*;
use amigo_mesh::start::{MAX_RADIO_REBOOTS, ResetCause};
use amigo_radio::airtime::time_on_air;
use amigo_radio::mock::Cure;
use amigo_radio::{Clock, Verdict};
use apps_common::*;
use node_common::*;
use storage_common::node::{CONFIG, blank_chip, contact, lived_in, meta, restart};

// ---- Status ----

#[test]
fn status_is_that_of_the_node() {
    let mut world = World::new();
    world.add(lived_in(), named("Other"));
    let mesh = world.mesh(0);
    assert_eq!(mesh.status().radio, Radio::Starting);
    world.advance(secs(2));
    let status = mesh.status();
    // The saved name, not the one of a new node.
    assert_eq!(status.name.as_str(), "First");
    assert!(status.key.is_some());
    assert_eq!(status.start, StartKind::PowerOn);
    assert_eq!(status.battery_millivolts, None);
    assert!(!status.storage_fault);
    // It has counted on from the last saved time, which is not the real one.
    assert_eq!(
        (status.time_source, mesh.time()),
        (TimeSource::Unknown, None)
    );
}

#[test]
fn a_crash_is_in_the_status() {
    let mut world = World::new();
    let resources: &'static AppMemory = Box::leak(Box::default());
    let crash = (ResetCause::Software, kept(0, None));
    world.add_with(blank_chip(), named("Ann"), crash, resources);
    let mesh = world.mesh(0);
    world.advance(secs(2));
    assert_eq!(mesh.status().start, StartKind::Crash);
    assert_eq!(mesh.status().radio, Radio::Ready);
}

/// Counts how often an application is woken for the status.
fn count_news(world: &mut World, mesh: Mesh) -> Rc<RefCell<u32>> {
    let count = Rc::new(RefCell::new(0));
    let news = Rc::clone(&count);
    world.spawn(async move {
        let mut changes = mesh.changes().unwrap();
        // Everything, the first time.
        changes.next().await;
        loop {
            *news.borrow_mut() += u32::from(changes.next().await.status);
        }
    });
    count
}

#[test]
fn battery_reaches_the_status_and_small_changes_wake_nobody() {
    let mut world = World::new();
    world.add(blank_chip(), named("Ann"));
    let mesh = world.mesh(0);
    world.advance(secs(2));
    let news = count_news(&mut world, mesh);
    world.advance(secs(2));
    *news.borrow_mut() = 0;
    let board = world.devices[0].board;
    for (millivolts, external_power, expected) in [
        (Some(4000), false, 1),
        (Some(4049), false, 0),
        (Some(3951), false, 0),
        // It counts from the last one that was told.
        (Some(3950), false, 1),
        (Some(3999), false, 0),
        (Some(3999), true, 1),
        (None, true, 1),
        (Some(3999), true, 1),
    ] {
        board.set_state(BoardState {
            battery_millivolts: millivolts,
            external_power,
            ..BoardState::default()
        });
        world.advance(secs(2));
        let status = mesh.status();
        assert_eq!(status.battery_millivolts, millivolts);
        assert_eq!(status.external_power, external_power);
        let told = std::mem::take(&mut *news.borrow_mut());
        assert_eq!(told, expected, "{millivolts:?} {external_power}");
    }
}

#[test]
fn short_repair_of_the_radio_is_counted_and_wakes_nobody() {
    let mut world = World::new();
    world.add(blank_chip(), named("Ann"));
    let mesh = world.mesh(0);
    world.advance(secs(2));
    assert_eq!(mesh.status().radio_repairs, 0);
    let news = count_news(&mut world, mesh);
    world.advance(secs(2));
    *news.borrow_mut() = 0;
    for repairs in 1..3 {
        world.devices[0]
            .radio
            .fault(Verdict::NotReceiving, Cure::Configure);
        world.advance(secs(62));
        let status = mesh.status();
        assert_eq!(
            (status.radio, status.radio_repairs),
            (Radio::Ready, repairs)
        );
    }
    assert_eq!(*news.borrow(), 0);
}

// ---- Contacts and channels ----

#[test]
fn contacts_come_once_each_with_its_name() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        for (row, key, name) in [(2, 0x32, "Hill"), (5, 0x35, "J\u{fc}rgen")] {
            node.put_contact(row, Some(contact(key, 100)));
            node.request_name(row, &meta(key, name, None)).unwrap();
        }
        // Nothing was saved about this one.
        node.put_contact(4, Some(contact(0x34, 100)));
        node.save_all();
        node.flush();
    });
    let mut world = World::new();
    world.add(flash, named("Ann"));
    let mesh = world.mesh(0);
    let all = world.finish(secs(5), async move {
        let mut contacts = mesh.contacts();
        let mut all = Vec::new();
        while let Some(contact) = contacts.next().await {
            all.push((contact.key.0[0], contact.name.as_str().to_owned()));
        }
        all
    });
    let expected = [
        (0x31, "Example"),
        (0x32, "Hill"),
        (0x34, ""),
        (0x35, "J\u{fc}rgen"),
    ];
    assert_eq!(all, expected.map(|(key, name)| (key, name.to_owned())));

    let (hill, nobody, channels, example) = world.finish(secs(5), async move {
        let mut channels = mesh.channels();
        let mut all = Vec::new();
        while let Some(channel) = channels.next().await {
            all.push(channel);
        }
        (
            mesh.contact(PublicKey([0x32; 32])).await,
            mesh.contact(PublicKey([0x99; 32])).await,
            all,
            mesh.channel_named("Example").await,
        )
    });
    assert_eq!(hill.unwrap().name.as_str(), "Hill");
    assert_eq!(nobody, None);
    assert_eq!(channels.len(), 1);
    assert_eq!(
        (channels[0].id, channels[0].name.as_str()),
        (ChannelId(1), "Example")
    );
    assert_eq!(example, Some(channels[0]));
}

// ---- Sending ----

/// What the node answers to a command with the signature of an admin.
fn ask_admin(world: &mut World, admin: Mesh, node: PublicKey, line: &'static str) -> String {
    let message = Outgoing::command(node, Port::ADMIN, line.as_bytes()).want_reply();
    let sent = async move { admin.send_and_wait(message).await };
    let Outcome::Replied(reply) = world.finish(secs(60), sent) else {
        panic!("no answer to {line}");
    };
    String::from_utf8(reply.bytes().to_vec()).unwrap()
}

#[test]
fn radio_can_be_changed_over_the_mesh_once_the_image_is_confirmed() {
    const CHANGE: &str = "set radio 869.618,62.5,7,5";
    let (mut world, keys) = acquainted(["Ann", "Node"]);
    let ann = world.mesh(0);

    // The second node again, after an update.
    let contact = CodeContact::new("Ann", keys[0], NodeType::CHAT, ContactFlags::default());
    let config = NodeConfig {
        contacts: vec![contact].leak(),
        signers: vec![keys[0]].leak(),
        ..named("Node")
    };
    let flash = world.devices[1].flash.borrow().clone();
    world.devices[1].is_away = true;
    world.image_confirmed = false;
    let node = world.add(flash, config);
    world.advance(secs(10));

    let refused = "Error, new firmware is not confirmed yet";
    assert_eq!(ask_admin(&mut world, ann, keys[1], CHANGE), refused);
    world.advance(secs(600));
    assert_eq!(ask_admin(&mut world, ann, keys[1], CHANGE), refused);

    world.devices[node].board.confirm_image();
    world.advance(secs(2));
    let accepted = ask_admin(&mut world, ann, keys[1], CHANGE);
    assert!(accepted.starts_with("OK"), "{accepted}");
    assert!(!world.devices[node].chip.watchdog_bites());
}

fn in_sign(_: usize, config: NodeConfig) -> NodeConfig {
    in_channel("sign", config)
}

#[test]
fn sends_end_as_they_should() {
    let (mut world, [_, ben]) = acquainted_with(["Ann", "Ben"], in_sign);
    let mesh = world.mesh(0);
    world.advance(secs(3));
    world.devices[1].is_away = true;
    let sign = world.finish(secs(1), async move { mesh.channel_named("sign").await });
    let sign = sign.unwrap().id;
    let failed = |reason| Outcome::Failed(reason);
    for (message, expected) in [
        (Outgoing::text(ben, "hello"), failed(FailReason::NoAck)),
        (
            Outgoing::text(PublicKey([9; 32]), "hello"),
            failed(FailReason::UnknownContact),
        ),
        (
            Outgoing::channel_text(ChannelId(7), "hello"),
            failed(FailReason::UnknownChannel),
        ),
        (Outgoing::channel_text(sign, "hello"), Outcome::Sent),
    ] {
        let outcome = world.finish(secs(120), async move { mesh.send_and_wait(message).await });
        assert_eq!(outcome, expected, "{message:?}");
    }
    let mut ticket = mesh.send(Outgoing::text(ben, "hello")).unwrap();
    ticket.cancel();
    let outcome = world.finish(secs(1), async move { ticket.outcome().await });
    assert_eq!(outcome, failed(FailReason::Cancelled));
}

#[test]
fn a_text_that_another_node_passes_on_ends_as_relayed() {
    let (mut world, _) = acquainted_with(["Ann", "Ridge"], |device, config| {
        in_sign(device, if device == 1 { relay(config) } else { config })
    });
    let mesh = world.mesh(0);
    world.advance(secs(3));
    let outcome = world.finish(secs(60), async move {
        let sign = mesh.channel_named("sign").await.unwrap().id;
        mesh.send_and_wait(Outgoing::channel_text(sign, "hello"))
            .await
    });
    assert_eq!(outcome, Outcome::Relayed);
}

#[test]
fn a_node_that_cannot_send_says_why() {
    let mut world = World::new();
    // No operator has given it a frequency.
    world.add(blank_chip(), in_channel("sign", CONFIG));
    // Restarts have not helped this one.
    let resources: &'static AppMemory = Box::leak(Box::default());
    let given_up = (ResetCause::Software, kept(MAX_RADIO_REBOOTS, None));
    world.add_with(blank_chip(), in_sign(1, named("Ann")), given_up, resources);
    world.devices[1].radio.dead_until_reset(u32::MAX);
    for (device, reason) in [(0, FailReason::NotSetUp), (1, FailReason::RadioFailed)] {
        let mesh = world.mesh(device);
        let outcome = world.finish(secs(600), async move {
            let sign = mesh.channel_named("sign").await.unwrap().id;
            mesh.send_and_wait(Outgoing::channel_text(sign, "hello"))
                .await
        });
        assert_eq!(outcome, Outcome::Failed(reason));
    }
}

// ---- Raw feed ----

#[test]
fn raw_feed_shows_the_frames_of_both_directions() {
    let (mut world, [_, ben]) = acquainted(["Ann", "Ben"]);
    let meshes = [world.mesh(0), world.mesh(1)];
    let feeds = meshes.map(|mesh| {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let all = Rc::clone(&seen);
        world.spawn(async move {
            let mut feed = mesh.raw_feed().unwrap();
            loop {
                let packet = feed.next().await;
                assert_eq!(feed.missed(), 0);
                all.borrow_mut().push(packet);
            }
        });
        seen
    });
    world.advance(secs(3));
    world.air.clear();
    feeds.iter().for_each(|feed| feed.borrow_mut().clear());
    let ticket = meshes[0].send(Outgoing::text(ben, "hello")).unwrap();
    // Until both send an advert at the same time, and do not hear each other.
    world.advance(secs(13));
    drop(ticket);
    assert!(world.air.len() >= 2, "no second attempt");
    for (device, feed) in feeds.iter().enumerate() {
        let feed = feed.borrow();

        for (packet, (at, from, bytes)) in feed.iter().zip(&world.air) {
            assert_eq!(packet.bytes(), bytes);
            assert_eq!(packet.direction == Direction::Sent, *from == device);
            let airtime = time_on_air(&LORA, bytes.len()).as_micros();
            assert_eq!(packet.airtime, Time::from_micros(airtime));
            let ends = at.as_micros() + airtime;
            assert!(packet.at.as_micros().abs_diff(ends.into()) < 20_000);
        }
    }
}

// ---- Sleep ----

#[test]
fn a_node_that_cannot_sleep_yet_says_so() {
    let mut world = World::new();
    world.add(blank_chip(), named("Ann"));
    let applications = world.devices[0].applications.take().unwrap();
    let (mut sleep, [mesh]) = applications.split();
    world.advance(secs(2));
    let time = world.executor.time.clone();
    let (first, second, at) = world.finish(secs(30), async move {
        let listen = Time::from_secs(1);
        let first = sleep.shutdown(listen, Some(Time::from_secs(5))).await;
        let at = time.now();
        mesh.can_sleep(None);
        let second = sleep.shutdown(listen, None).await;
        (first.map(drop), second.map(drop), at)
    });
    assert_eq!(first, Err(StayAwake::ApplicationBusy { place: 0 }));
    assert_eq!(second, Err(StayAwake::NotAllowed));
    // The limit was kept, as well as the loop looks at it.
    let waited = at.as_micros() - 3_000_000;
    assert!((5_000_000..=6_100_000).contains(&waited), "{waited}");
}

// ---- Applications that misbehave ----

type Case = fn(Mesh, PublicKey) -> Pin<Box<dyn Future<Output = ()>>>;

/// Everything that an application can wait for, dropped after the first poll, the second, and so
/// on. Afterwards every place is free again, and the node works as before.
#[test]
fn every_future_can_be_dropped_at_every_await() {
    let cases: &[(&str, Case)] = &[
        ("send", |mesh, ben| {
            Box::pin(async move { drop(mesh.send_and_wait(Outgoing::text(ben, "hello")).await) })
        }),
        ("outcome", |mesh, ben| {
            Box::pin(async move {
                let mut ticket = mesh.send(Outgoing::text(ben, "hello")).unwrap();
                drop(ticket.outcome().await);
            })
        }),
        ("contacts", |mesh, _| {
            Box::pin(async move {
                let mut contacts = mesh.contacts();
                while contacts.next().await.is_some() {}
            })
        }),
        ("contact", |mesh, ben| {
            Box::pin(async move {
                mesh.contact(ben).await;
            })
        }),
        ("channels", |mesh, _| {
            Box::pin(async move {
                let mut channels = mesh.channels();
                while channels.next().await.is_some() {}
                let id = mesh.channel_named("sign").await.unwrap().id;
                mesh.channel(id).await.unwrap();
            })
        }),
        ("messages", |mesh, _| {
            Box::pin(async move {
                let mut texts = mesh.subscribe(Filter::text()).unwrap();
                texts.next().await;
            })
        }),
        ("raw feed", |mesh, _| {
            Box::pin(async move {
                let mut feed = mesh.raw_feed().unwrap();
                feed.next().await;
            })
        }),
        ("changes", |mesh, _| {
            Box::pin(async move {
                let mut changes = mesh.changes().unwrap();
                loop {
                    changes.next().await;
                }
            })
        }),
        ("setting", |mesh, _| {
            Box::pin(async move {
                let mut setting = mesh.telemetry().setting("rate", 5).unwrap();
                drop(setting.next().await);
            })
        }),
    ];
    for (name, case) in cases {
        // A world of its own, because the many texts use up the time on air.
        let (mut world, [_, ben]) = acquainted_with(["Ann", "Ben"], in_sign);
        let mesh = world.mesh(0);
        world.advance(secs(3));
        for polls in 0..12 {
            let mut future = case(mesh, ben);
            let cx = &mut Context::from_waker(Waker::noop());
            for poll in 0..polls {
                if future.as_mut().poll(cx).is_ready() {
                    break;
                }
                // First each step of the loop, and then also the longer waits for the radio.
                if poll < 6 {
                    world.executor.settle();
                } else {
                    world.advance(secs(2));
                }
            }
            drop(future);
            world.advance(secs(60));
        }
        world.advance(secs(600));
        // All places are free again.
        let sent: Vec<_> = (0..8)
            .map(|_| mesh.send(Outgoing::text(PublicKey([9; 32]), "x")))
            .collect();
        assert!(sent.iter().all(Result::is_ok), "{name}: a send is lost");
        let listening: Vec<_> = (0..8).map(|_| mesh.subscribe(Filter::text())).collect();
        assert!(listening.iter().all(Result::is_ok), "{name}");
        let changes: Vec<_> = (0..4).map(|_| mesh.changes()).collect();
        assert!(changes.iter().all(Result::is_ok), "{name}");
        assert!(mesh.raw_feed().is_ok(), "{name}");
        let names = (0..SENSOR_SETTINGS).map(|number| format!("setting-{number}"));
        let names: Vec<_> = names.collect();
        let settings: Vec<_> = names
            .iter()
            .map(|name| mesh.telemetry().setting(name, 1))
            .collect();
        assert!(settings.iter().all(Result::is_ok), "{name}");
        let found = world.finish(secs(5), async move { mesh.contact(ben).await });
        assert!(found.is_some(), "{name}: no answers any more");
    }
}

fn relay(config: NodeConfig) -> NodeConfig {
    let mut settings = config.settings.to_vec();
    settings.push(SettingOf::Relay(RelayMode::On));
    NodeConfig {
        profile: Profile::Combined(amigo_core::config::EndpointKind::Chat),
        settings: settings.leak(),
        ..config
    }
}

/// When a node relays does not depend on its applications: here they use every place there is, and
/// read nothing.
#[test]
fn slow_subscriber_changes_no_relay_timing() {
    let run = |has_slow_application: bool| {
        let (mut world, [_, ridge, _]) =
            acquainted_with(["Ann", "Ridge", "Ben"], |device, config| {
                in_sign(device, if device == 1 { relay(config) } else { config })
            });
        let (ann, slow) = (world.mesh(0), world.mesh(1));
        world.advance(secs(3));
        if has_slow_application {
            world.spawn(async move {
                let texts: Vec<_> = (0..8).map(|_| slow.subscribe(Filter::text())).collect();
                let feed = slow.raw_feed().unwrap();
                let changes: Vec<_> = (0..4).map(|_| slow.changes()).collect();
                let unknown = PublicKey([9; 32]);
                let tickets: Vec<_> = (0..8)
                    .map(|_| slow.send(Outgoing::text(unknown, "x")))
                    .collect();
                let mut question = Box::pin(slow.contact(ridge));
                let _ = embassy_futures::poll_once(&mut question);
                pending::<()>().await;
                drop((texts, feed, changes, tickets, question));
            });
        }
        let sign = world.finish(secs(1), async move { ann.channel_named("sign").await });
        let sign = sign.unwrap().id;
        for number in 0..20 {
            let text = format!("number {number}");
            let _ticket = ann.send(Outgoing::channel_text(sign, &text)).unwrap();
            world.advance(secs(20));
        }
        assert!(!world.devices[1].chip.watchdog_bites());
        world.air
    };
    let (quiet, slow) = (run(false), run(true));
    assert!(quiet.iter().filter(|(_, from, _)| *from == 1).count() >= 20);
    assert_eq!(quiet, slow);
}

/// An application that asks without a pause still gets its answers, and the node goes on.
#[test]
fn an_application_that_always_asks_does_not_stop_the_node() {
    let (mut world, [_, ben]) = acquainted(["Ann", "Ben"]);
    let mesh = world.mesh(0);
    world.advance(secs(3));
    let time = world.executor.time.clone();
    let end = time.now() + secs(20);
    let asked = world.finish(secs(30), async move {
        let mut asked = 0_u32;
        while time.now() < end {
            assert!(mesh.contact(ben).await.is_some());
            asked += 1;
            if asked.is_multiple_of(100) {
                // The clock of this test moves only when everybody waits.
                amigo_mesh::radio_task::Time::wait_until(&time, time.now() + ms(50)).await;
            }
        }
        asked
    });
    assert!(asked > 1000, "only {asked}");
    assert!(!world.devices[0].chip.watchdog_bites());
}
