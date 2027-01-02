//! The parts of the firmware for the Heltec V4 that do not need the chip, on a node with a mock
//! radio. They belong to the firmware, which cannot run tests on a computer.

mod apps_common;
mod node_common;
mod storage_common;

#[path = "../../../apps/heltec-v4/src/answers.rs"]
mod answers;
#[path = "../../../apps/heltec-v4/src/config.rs"]
mod config;
#[path = "../../../apps/heltec-v4/src/trial.rs"]
mod trial;

use std::cell::RefCell;
use std::rc::Rc;

use amigo_core::config::CodeContact;
use amigo_core::event::{BoardState, RebootReason};
use amigo_core::settings::SettingOf;
use amigo_core::{ContactFlags, EpochSecs, NodeConfig};
use amigo_flash_mock::MockFlash;
use amigo_mesh::handle::{
    AppResources, FailReason, Filter, NodeType, Outcome, Outgoing, PublicKey, Radio,
};
use amigo_mesh::rng::ChaCha20Rng;
use amigo_mesh::start::{Boot, ResetCause, Resources, Setup, start};
use amigo_mesh::storage::driver::FlashDriver;
use amigo_mesh::storage::saver::SeedableRng;
use amigo_radio::Hertz;
use amigo_radio::Verdict as Health;
use amigo_radio::mock::{Call, Cure, MockRadio};
use apps_common::*;
use config::Build;
use node_common::*;
use storage_common::node::{ALL, CONTACTS, blank_chip};
use trial::{Acceptance, NodeFlash, RadioBefore, Trial, Verdict};

const NEW: NodeConfig = config::node(Build {
    version: "1",
    board: "test",
    date: "today",
    time: EpochSecs(1_800_000_000),
});

// ---- A new node ----

#[test]
fn nothing_touches_the_radio_before_somebody_sets_a_frequency() {
    let friend = PublicKey(*b"a key of somebody, 32 bytes long");
    let contact = CodeContact::new("Ann", friend, NodeType::CHAT, ContactFlags::default());
    let config = NodeConfig {
        contacts: vec![contact].leak(),
        ..NEW
    };
    // `World::advance` takes the calls of the radio away, so this moves only the clock.
    let mut world = World::new();
    world.add(blank_chip(), config);
    let mesh = world.mesh(0);
    world.executor.spawn(answers::run(mesh));
    world.executor.advance(secs(2));

    let outcome = world.spawn(async move {
        let message = Outgoing::text(friend, "hello");
        mesh.send_and_wait(message).await
    });
    world.executor.advance(secs(1));
    let outcome = outcome.borrow_mut().take();
    assert_eq!(outcome, Some(Outcome::Failed(FailReason::NotSetUp)));

    // Everything else that a new node is given, and everything that asks for a packet.
    for line in [
        "set name Hilltop",
        "password a-long-password",
        "set guest.password another-one",
        "set lat 45.5",
        "set tx 22",
        "set radio.rxgain on",
        "relay enable",
        "set repeat on",
        "set advert.interval 60",
        "set flood.advert.interval 3",
        "advert",
        "advert.zerohop",
        "discover.neighbors",
        "region def home",
        "region default home",
        "use relay",
        "set name Hilltop Repeater",
        "password yet-another",
        "advert",
        "advert.zerohop",
        "use endpoint",
    ] {
        world.command(0, line);
        world.executor.advance(secs(1));
        let reply = world.reply(0).unwrap_or_default();
        println!("{line}: {reply}");
        if line.starts_with("advert") || line.starts_with("discover") {
            assert_eq!(reply, "Error, no frequency", "{line}");
        }
    }
    // Longer than the longest interval of an advert that was set.
    world.executor.advance(secs(4 * 3600));
    assert_eq!(mesh.status().radio, Radio::Starting);
    assert_eq!(world.devices[0].radio.calls(), []);

    // A frequency is only used after a restart, as in MeshCore.
    world.command(0, "set radio 869.618,62.5,8,5");
    world.executor.advance(secs(2));
    assert_eq!(world.reply(0).unwrap(), "OK - reboot to apply");
    world.executor.advance(secs(4 * 3600));
    assert_eq!(world.devices[0].radio.calls(), []);

    // So that the silence above means something: now it sends.
    let flash = world.devices[0].flash.borrow().clone();
    world.add(flash, config);
    world.advance(secs(60));
    let calls = || world.air.iter().filter(|(_, device, _)| *device == 1);
    assert!(calls().count() > 0);
}

#[test]
fn starts_with_the_power_of_meshcore_and_no_password() {
    let config = NodeConfig {
        settings: &[SettingOf::Radio(RADIO.frequency, LORA)],
        ..NEW
    };
    let mut world = World::new();
    world.add(blank_chip(), config);
    world.executor.advance(ms(500));
    let powers: Vec<_> = (world.devices[0].radio.calls().iter())
        .filter_map(|(_, call)| match call {
            Call::Configure(config) => Some(config.power),
            _ => None,
        })
        .collect();
    assert_eq!(powers, [NEW.board.default_power]);

    // The password of an admin cannot be asked for.
    assert!(NEW.settings.is_empty());
    world.add(blank_chip(), NEW);
    world.advance(ms(500));

    for (line, wanted) in [
        ("get tx", "> 22"),
        ("get guest.password", "> "),
        ("get ro.password", "> "),
    ] {
        world.command(1, line);
        world.advance(ms(100));
        assert_eq!(world.reply(1).unwrap(), wanted);
    }
}

#[test]
fn takes_only_frequencies_of_the_board() {
    let mut world = World::new();
    world.add(blank_chip(), NEW);
    world.advance(secs(1));
    for (line, is_taken) in [
        ("set radio 433.0,62.5,8,5", false),
        ("set radio 862.9,62.5,8,5", false),
        ("set radio 863.0,62.5,8,5", true),
        ("set radio 928.0,62.5,8,5", true),
        ("set radio 928.1,62.5,8,5", false),
    ] {
        world.command(0, line);
        world.advance(secs(1));
        let reply = world.reply(0).unwrap();
        assert_eq!(reply.starts_with("OK"), is_taken, "{line}: {reply}");
    }
}

// ---- The small application ----

#[test]
fn answers_ping_and_battery_and_nothing_else() {
    let config = |_, config: NodeConfig| NodeConfig {
        settings: config.settings,
        contacts: config.contacts,
        ..NEW
    };
    let (mut world, keys) = acquainted_with(["Ann", "Node"], config);
    let (ann, node) = (world.mesh(0), world.mesh(1));
    world.executor.spawn(answers::run(node));
    let answers = Rc::new(RefCell::new(Vec::new()));
    let to = Rc::clone(&answers);
    world.executor.spawn(async move {
        let mut texts = ann.subscribe(Filter::text().direct()).unwrap();
        loop {
            let text = texts.next().await.text().to_owned();
            to.borrow_mut().push(text);
        }
    });
    world.advance(secs(3));

    let mut ask = |text: &'static str, millivolts| {
        world.devices[1].board.set_state(BoardState {
            battery_millivolts: millivolts,
            ..BoardState::default()
        });
        world.advance(secs(2));
        let sent = async move { ann.send_and_wait(Outgoing::text(keys[1], text)).await };
        assert_eq!(world.finish(secs(60), sent), Outcome::Delivered);
        world.advance(secs(20));
        std::mem::take(&mut *answers.borrow_mut())
    };
    assert_eq!(ask("battery", None), ["unknown"]);
    assert_eq!(ask(" Battery\n", Some(4_098)), ["4.09 V"]);
    assert_eq!(ask("battery", Some(3_007)), ["3.00 V"]);
    assert_eq!(ask("PING", None), ["pong"]);
    // Its own answers, or two nodes would never stop.
    for text in ["pong", "4.09 V", "unknown", "hello", ""] {
        assert_eq!(ask(text, None), [""; 0], "{text}");
    }
}

// ---- The trial of an update ----

const OTA_DATA: u32 = ALL.end;
const SECTOR: u32 = 4096;
const NEW_IMAGE: u32 = 0;
const PENDING: u32 = 1;
const VALID: u32 = 2;
const ABORTED: u32 = 4;

/// The checks are those of ESP-IDF for these numbers.
fn entry(sequence: u32, state: u32) -> [u8; 32] {
    let check: u32 = match sequence {
        1 => 0x4743_989A,
        2 => 0x55F6_3774,
        _ => panic!("unknown"),
    };
    let mut bytes = [0xFF; 32];
    bytes[..4].copy_from_slice(&sequence.to_le_bytes());
    bytes[24..28].copy_from_slice(&state.to_le_bytes());
    bytes[28..].copy_from_slice(&check.to_le_bytes());
    bytes
}

/// A flash with these entries.
fn flash_with(entries: [Option<(u32, u32)>; 2]) -> MockFlash {
    let mut flash = MockFlash::new((OTA_DATA + 2 * SECTOR) as usize, 1);
    for (address, known) in [OTA_DATA, OTA_DATA + SECTOR].into_iter().zip(entries) {
        if let Some((sequence, state)) = known {
            flash.overwrite(address, &entry(sequence, state));
        }
    }
    flash
}

fn states(flash: &MockFlash) -> [u32; 2] {
    [OTA_DATA, OTA_DATA + SECTOR].map(|address| {
        let state = &flash.bytes()[address as usize + 24..][..4];
        u32::from_le_bytes(state.try_into().unwrap())
    })
}

fn is_on_trial(flash: MockFlash, booted: u32) -> bool {
    let (_, mut driver) = share(flash);
    let found = Trial::find(&mut driver, OTA_DATA, booted);
    found.unwrap().is_some()
}

#[test]
fn only_the_image_that_runs_and_was_just_started_is_on_trial() {
    // The first image was good, and the second is new.
    let update = |state| [Some((1, VALID)), Some((2, state))];
    assert!(is_on_trial(flash_with(update(PENDING)), 1));
    // The bootloader changes the first state to the second. This one cannot undo anything.
    assert!(!is_on_trial(flash_with(update(NEW_IMAGE)), 1));
    assert!(!is_on_trial(flash_with(update(VALID)), 1));
    // The second was undone, and the first runs again.
    assert!(!is_on_trial(flash_with(update(ABORTED)), 0));
    // The second was damaged, so that the bootloader has started the first.
    assert!(!is_on_trial(flash_with(update(PENDING)), 0));
    // The entries the other way round.
    let swapped = [Some((2, PENDING)), Some((1, VALID))];
    assert!(is_on_trial(flash_with(swapped), 1));
    // Never updated, or flashed over USB.
    assert!(!is_on_trial(flash_with([None, None]), 0));
    assert!(!is_on_trial(flash_with([Some((1, VALID)), None]), 0));
    assert!(is_on_trial(flash_with([Some((1, PENDING)), None]), 0));
    // An entry with a wrong check does not count.
    let mut damaged = flash_with(update(PENDING));
    damaged.overwrite(OTA_DATA + SECTOR + 28, &[0; 4]);
    assert!(!is_on_trial(damaged, 1));
}

type Memory =
    Resources<NodeFlash<Driver>, CONTACTS, { 2 * CONTACTS }, 6, 64, 16, 8, 4, 2, 8, 4, 16>;

struct Update {
    executor: Executor,
    flash: FlashCell,
    chip: TestChip,
    radio: amigo_radio::mock::MockControl,
    verdict: Rc<RefCell<Option<Verdict>>>,
}

/// Starts an image on trial, as the main program does.
fn update(config: NodeConfig, flash: MockFlash, dead_radio: bool, safe: bool) -> Update {
    update_after(RadioBefore::Worked, config, flash, dead_radio, safe)
}

fn update_after(
    before: RadioBefore,
    config: NodeConfig,
    flash: MockFlash,
    dead_radio: bool,
    safe: bool,
) -> Update {
    let time = TestTime::new();
    let (radio, control) = MockRadio::new(&time.clock);
    if dead_radio {
        control.dead_until_reset(u32::MAX);
    }
    // A radio that fails does not restart the chip once more.
    let kept = kept(3, None);
    let (flash, mut driver) = share(flash);
    let trial = Trial::find(&mut driver, OTA_DATA, 1).unwrap();
    assert!(trial.is_some());
    let acceptance: &'static Acceptance = Box::leak(Box::new(Acceptance::new()));
    let chip = TestChip::new(&time, ResetCause::Software, kept);
    let apps: &'static AppResources<2, 4, 2> = Box::leak(Box::default());
    let memory: &'static mut Memory = Box::leak(Box::default());
    let setup = Setup {
        radio: TestRadio(radio),
        calibrated: false,
        flash: NodeFlash::new(driver, trial, acceptance),
        stores: stores(),
        key_value: KEY_VALUE,
        rng: Ok(ChaCha20Rng::seed_from_u64(1)),
        time: time.clone(),
        platform: chip.clone(),
        interface: apps,
        image_confirmed: false,
        config,
    };
    let Ok(Boot::Normal(node)) = start(memory, setup) else {
        panic!("it did not start normally");
    };
    assert_eq!(RadioBefore::of(node.report()), RadioBefore::HadFailed);
    let board = node.board();
    let beat = node.add_beat().unwrap();
    let (applications, _, radio, mesh) = node.split();
    let saved = applications.kv("firmware");
    let (_, [watching]) = applications.split();
    let mut executor = Executor::new(&time);
    executor.spawn(async move { match radio.run().await {} });
    executor.spawn(async move { match mesh.run().await {} });
    let verdict = Rc::new(RefCell::new(None));
    let to = Rc::clone(&verdict);
    let node = (!safe).then_some((watching, saved, beat));
    executor.spawn(async move {
        let verdict = trial::run(acceptance, node, before, time).await;
        *to.borrow_mut() = Some(verdict);
        if verdict == Verdict::Undo {
            board.refuse_image();
        }
        std::future::pending::<()>().await;
    });
    Update {
        executor,
        flash,
        chip,
        radio: control,
        verdict,
    }
}

fn on_trial() -> MockFlash {
    flash_with([Some((1, VALID)), Some((2, PENDING))])
}

const WITH_RADIO: NodeConfig = NodeConfig {
    settings: &[SettingOf::Radio(Hertz(869_618_000), LORA)],
    ..NEW
};

#[test]
fn good_update_is_marked_after_ten_minutes() {
    // Without a frequency there is no radio that could prove itself.
    for config in [WITH_RADIO, NEW] {
        let mut update = update(config, on_trial(), false, false);
        update.executor.advance(secs(595));
        assert_eq!(states(&update.flash.borrow()), [VALID, PENDING]);
        assert_eq!(*update.verdict.borrow(), None);
        update.executor.advance(secs(20));
        assert_eq!(*update.verdict.borrow(), Some(Verdict::Good));
        assert_eq!(states(&update.flash.borrow()), [VALID, VALID]);
        // Nothing but the state has changed.
        let flash = update.flash.borrow();
        let bytes = &flash.bytes()[(OTA_DATA + SECTOR) as usize..][..32];
        assert_eq!(bytes, entry(2, VALID));
        assert!(!update.chip.watchdog_bites());
    }
}

#[test]
fn update_without_a_working_radio_or_in_safe_mode_is_undone() {
    for (dead_radio, safe) in [(true, false), (false, true)] {
        let mut update = update(WITH_RADIO, on_trial(), dead_radio, safe);
        update.executor.advance(secs(1795));
        assert_eq!(*update.verdict.borrow(), None);
        update.executor.advance(secs(10));
        assert_eq!(*update.verdict.borrow(), Some(Verdict::Undo));
        assert_eq!(states(&update.flash.borrow()), [VALID, PENDING]);
        // The bootloader goes back at the next start, which is no crash.
        assert!(update.chip.restarted().is_some());
        let kept = update.chip.kept_now();
        assert_eq!(kept.planned, Some(RebootReason::ImageCheck));
    }
}

/// The update is not to blame for a radio that was broken before.
#[test]
fn good_update_is_marked_if_the_radio_had_failed_before() {
    let before = RadioBefore::HadFailed;
    let mut update = update_after(before, WITH_RADIO, on_trial(), true, false);
    update.executor.advance(secs(595));
    assert_eq!(*update.verdict.borrow(), None);
    update.executor.advance(secs(20));
    assert_eq!(*update.verdict.borrow(), Some(Verdict::Good));
    assert_eq!(states(&update.flash.borrow()), [VALID, VALID]);
}

#[test]
fn ten_minutes_start_again_after_a_fault() {
    let mut update = update(WITH_RADIO, on_trial(), false, false);
    update.executor.advance(secs(400));
    // The repairs fail, and only the try 10 minutes later succeeds.
    update.radio.dead_until_reset(3);
    update.executor.advance(secs(1000));
    assert_eq!(*update.verdict.borrow(), None);
    update.executor.advance(secs(350));
    assert_eq!(*update.verdict.borrow(), Some(Verdict::Good));
}

#[test]
fn short_repair_of_the_radio_starts_the_ten_minutes_again() {
    let mut update = update(WITH_RADIO, on_trial(), false, false);
    update.executor.advance(secs(400));
    // Found by the next check, and over a moment later.
    update.radio.fault(Health::NotReceiving, Cure::Configure);
    update.executor.advance(secs(595));
    assert_eq!(*update.verdict.borrow(), None);
    update.executor.advance(secs(80));
    assert_eq!(*update.verdict.borrow(), Some(Verdict::Good));
}

#[test]
fn nothing_is_marked_before_it_is_asked_for() {
    let (cell, mut driver) = share(on_trial());
    let trial = Trial::find(&mut driver, OTA_DATA, 1).unwrap();
    let acceptance: &'static Acceptance = Box::leak(Box::new(Acceptance::new()));
    let mut flash = NodeFlash::new(driver, trial, acceptance);
    flash.write(0, &[1]).unwrap();
    flash.erase_sector(0).unwrap();
    assert_eq!(states(&cell.borrow()), [VALID, PENDING]);
}
