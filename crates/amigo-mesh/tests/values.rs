//! Saved values of applications on a whole node.

mod apps_common;
mod node_common;
mod storage_common;

use amigo_flash_mock::{Cut, Fault, MockFlash, Operation};
use amigo_mesh::handle::{Kv, KvError};
use amigo_mesh::radio_task::Time;
use amigo_mesh::storage::saver::ResetForm;
use amigo_radio::Clock;
use apps_common::*;
use node_common::*;
use storage_common::node::{blank_chip, restart};

type Damage<'a> = &'a dyn Fn(&mut MockFlash);

/// A node on this flash, and the values of its applications.
fn node<const N: usize>(flash: MockFlash, names: [&'static str; N]) -> (World, [Kv; N]) {
    let mut world = World::new();
    let device = world.add(flash, named("node"));
    let applications = world.devices[device].applications.as_ref();
    let values = names.map(|name| applications.expect("no safe mode").kv(name));
    (world, values)
}

async fn read(kv: Kv, key: &str) -> Result<Option<Vec<u8>>, KvError> {
    let mut buffer = [0; Kv::MAX_VALUE];
    let value = kv.get(key, &mut buffer).await?;
    Ok(value.map(<[u8]>::to_vec))
}

fn flash(world: &World) -> MockFlash {
    world.devices[0].flash.borrow().clone()
}

/// Everything but the values.
fn of_the_node(flash: &MockFlash) -> Vec<u8> {
    let mut flash = flash.clone();
    flash.blank(KEY_VALUE);
    flash.bytes().to_vec()
}

fn identity(flash: &MockFlash) -> Option<[u8; 32]> {
    restart(&mut flash.clone(), |node| {
        node.boot.keys[0].as_ref().map(|keys| keys.public().0)
    })
}

#[test]
fn values_outlast_a_restart_and_belong_to_one_application() {
    let (mut world, [one, two]) = node(blank_chip(), ["one", "two"]);
    world.finish(secs(5), async move {
        one.set("key", b"1").await.unwrap();
        two.set("key", b"four").await.unwrap();
        one.set("gone", b"x").await.unwrap();
        one.remove("gone").await.unwrap();
    });
    let (mut world, [one, two]) = node(flash(&world), ["one", "two"]);
    world.finish(secs(5), async move {
        assert_eq!(read(one, "key").await, Ok(Some(b"1".to_vec())));
        assert_eq!(read(two, "key").await, Ok(Some(b"four".to_vec())));
        assert_eq!(read(one, "gone").await, Ok(None));
        let mut buffer = [0; 3];
        let needed = Err(KvError::BufferTooSmall { needed: 4 });
        assert_eq!(two.get("key", &mut buffer).await, needed);
        let long = [0; Kv::MAX_VALUE + 1];
        assert_eq!(one.set("key", &long).await, Err(KvError::TooLong));
        assert_eq!(one.set("", b"1").await, Err(KvError::TooLong));
    });
}

/// Several tasks that write without pause all get their turn, and the last value counts.
#[test]
fn several_tasks_at_the_same_time() {
    let (mut world, [one, two]) = node(blank_chip(), ["one", "two"]);
    let ends = [(one, "a"), (one, "b"), (two, "a")].map(|(kv, key)| {
        world.spawn(async move {
            for n in 0..50_u8 {
                kv.set(key, &[n; 40]).await.unwrap();
                assert_eq!(read(kv, key).await, Ok(Some(vec![n; 40])));
            }
        })
    });
    world.advance(secs(20));
    assert!(ends.iter().all(|end| end.borrow().is_some()));
}

/// Until `Full`, and then on and on.
#[test]
fn filling_the_store_never_affects_the_stores_of_the_node() {
    let (mut world, [kv]) = node(blank_chip(), ["app"]);
    world.advance(secs(70));
    let before = flash(&world);
    let count = world.finish(secs(60), async move {
        let mut count = 0_u32;
        while kv.set(&count.to_string(), &[1; 200]).await.is_ok() {
            count += 1;
        }
        for n in 0..300 {
            let key = (n % count).to_string();
            kv.set(&key, &[n as u8; 200]).await.unwrap();
        }
        assert_eq!(kv.set("more", &[1; 200]).await, Err(KvError::Full));
        count
    });
    assert!(count > 10, "{count}");
    let after = flash(&world);
    let changed = of_the_node(&before)
        .iter()
        .zip(of_the_node(&after))
        .filter(|(before, after)| *before != after)
        .count();
    assert_eq!(changed, 0);
    assert!(identity(&after).is_some());
    assert_eq!(identity(&after), identity(&before));
}

#[test]
fn damaged_kv_leaves_core_untouched() {
    let (mut world, [kv]) = node(blank_chip(), ["app"]);
    world.finish(secs(5), async move { kv.set("key", b"1").await.unwrap() });
    let good = flash(&world);
    let owner = identity(&good);
    let noise = |flash: &mut MockFlash| {
        let bytes: Vec<u8> = KEY_VALUE
            .map(|n| (n.wrapping_mul(0x9E37_79B1) >> 24) as u8)
            .collect();
        flash.overwrite(KEY_VALUE.start, &bytes);
    };
    let zeros = |flash: &mut MockFlash| flash.overwrite(KEY_VALUE.start, &[0; 5000]);
    let fails = |operation| {
        move |flash: &mut MockFlash| {
            flash.inject(Fault {
                operation,
                range: KEY_VALUE,
                times: None,
            });
        }
    };
    let damages: [(Damage, bool); 5] = [
        (&noise, true),
        (&zeros, true),
        (&fails(Operation::Read), false),
        (&fails(Operation::Write), false),
        (&fails(Operation::Erase), true),
    ];
    for (number, (damage, works)) in damages.into_iter().enumerate() {
        let mut damaged = good.clone();
        damage(&mut damaged);
        let (mut world, [kv]) = node(damaged, ["app"]);
        let result = world.finish(secs(10), async move {
            let first = read(kv, "key").await;
            assert!(matches!(first, Ok(_) | Err(KvError::Flash)));
            kv.set("key", b"2").await?;
            read(kv, "key").await
        });
        if works {
            assert_eq!(result, Ok(Some(b"2".to_vec())), "damage {number}");
        } else {
            assert_eq!(result, Err(KvError::Flash), "damage {number}");
        }
        // The node runs and saves its own things as ever.
        world.advance(secs(30));
        assert!(world.devices[0].chip.restarted().is_none());
        let mut after = flash(&world);
        after.clear_faults();
        assert_eq!(identity(&after), owner);
        assert!(of_the_node(&after) != of_the_node(&good));
    }
}

/// Dropped after each number of turns: the store goes on, and the value is the old or the new one.
#[test]
fn a_call_can_be_dropped_at_any_time() {
    let (mut world, [kv]) = node(blank_chip(), ["app"]);
    let counts = world.spawn(async move {
        let value = |n: u8| vec![n; 250];
        kv.set("key", &value(0)).await.unwrap();
        let (mut last, mut saved) = (0, 0);
        for n in 1..=200_u8 {
            {
                let new = value(n);
                let mut set = Box::pin(kv.set("key", &new));
                for _ in 0..n % 40 {
                    if embassy_futures::poll_once(&mut set).is_ready() {
                        break;
                    }
                    embassy_futures::yield_now().await;
                }
            }
            let found = read(kv, "key").await.unwrap().unwrap();
            assert!(found == value(n) || found == value(last), "{n}");
            if found[0] == n {
                last = n;
                saved += 1;
            }
        }
        saved
    });
    // Each task gets one turn at a time.
    for _ in 0..50_000 {
        world.executor.poll_all_once();
        world.executor.time.clock.advance(ms(1));
    }
    let saved = counts.borrow().expect("it has ended");
    assert!(0 < saved && saved < 200, "{saved}");
}

/// The power fails before the reset has come to the values. The next start must know where they are.
#[test]
fn a_start_that_finishes_a_factory_reset_erases_all_values() {
    let (mut world, [kv]) = node(blank_chip(), ["app"]);
    world.finish(secs(5), async move { kv.set("key", b"1").await.unwrap() });
    let before = flash(&world);
    let values = KEY_VALUE.start as usize..KEY_VALUE.end as usize;
    let mut finished = 0;
    for step in 0..40 {
        let mut cut = before.clone();
        restart(&mut cut, |node| {
            node.flash.borrow_mut().cut_power_at(Cut::Step(step));
            assert!(node.reset(ResetForm::Everything).is_err());
        });
        cut.power_on();
        if cut.bytes()[values.clone()] != before.bytes()[values.clone()] {
            break;
        }
        // The second node in a world has another seed, and so another identity if it is new.
        let (mut world, _) = node(blank_chip(), ["app"]);
        let device = world.add(cut, named("node"));
        let kv = world.devices[device]
            .applications
            .as_ref()
            .unwrap()
            .kv("app");
        let value = world.finish(secs(5), read(kv, "key"));
        let after = world.devices[device].flash.borrow().clone();
        let is_new = identity(&after) != identity(&before);
        assert_eq!(value.unwrap().is_none(), is_new, "step {step}");
        finished += u32::from(is_new);
    }
    assert!(finished > 0);
}

#[test]
fn a_factory_reset_erases_all_values() {
    let (mut world, [kv]) = node(blank_chip(), ["app"]);
    world.finish(secs(5), async move { kv.set("key", b"1").await.unwrap() });
    // It saves all the time, also while everything is erased. Without the delay, the clock of this
    // test would stand still.
    let time = world.executor.time.clone();
    let end = world.spawn(async move {
        for n in 0_u32.. {
            if kv.set("other", &n.to_le_bytes()).await.is_err() {
                return n;
            }
            time.wait_until(time.now() + ms(1)).await;
        }
        0
    });
    world.advance(ms(200));
    world.command(0, "erase confirm");
    world.advance(secs(20));
    assert!(world.devices[0].chip.restarted().is_some());
    let flash = flash(&world);
    let part = &flash.bytes()[KEY_VALUE.start as usize..KEY_VALUE.end as usize];
    assert!(part.iter().all(|byte| *byte == 0xFF));
    assert!(end.borrow().is_some_and(|saves| saves > 0));
}
