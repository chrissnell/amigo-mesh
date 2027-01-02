//! Starting a node and its restarts, with the real core.

mod node_common;
mod storage_common;

use std::ops::Range;

use amigo_core::config::StartKind;
use amigo_core::event::{Edit, RebootReason, RecordKey};
use amigo_core::settings::SettingOf;
use amigo_core::{EditToken, Event, NodeConfig, Setting, SettingsChange};
use amigo_flash_mock::{MockFlash, Operation};
use amigo_mesh::start::{
    Boot, Kept, MAX_RADIO_REBOOTS, Past, RADIO_HEALTHY_AFTER, RadioReboots, ResetCause, start_kind,
};
use amigo_mesh::storage::record::Key;
use amigo_proto::PublicKey;
use amigo_radio::mock::CallKind;
use amigo_radio::{Clock, Dbm, Instant, RadioState};
use node_common::*;
use storage_common::node::{
    self, CONFIG, CORE_A, CORE_B, DIAGNOSTICS, ENDPOINT, blank_chip, damage_newest, fail, lived_in,
    restart,
};

const CORES: [Range<u32>; 2] = [CORE_A, CORE_B];

fn is_normal(started: &Started) -> bool {
    matches!(started.boot, Boot::Normal(_))
}

fn report(started: &Started) -> &amigo_mesh::start::StartReport {
    match &started.boot {
        Boot::Normal(node) => node.report(),
        Boot::Safe(node) => node.report(),
    }
}

/// What a later start finds on this flash.
fn identity(flash: &MockFlash) -> Option<[u8; 32]> {
    restart(&mut flash.clone(), |node| {
        assert!(!node.report.first_start);
        node.boot.keys[0].as_ref().map(|keys| keys.public().0)
    })
}

// ---- Storage ----

#[test]
fn first_boot_completes_before_runners() {
    let started = Begin::on(blank_chip()).start();
    assert!(is_normal(&started));
    let report = report(&started);
    assert!(report.storage.first_start && !report.storage.unsaved);
    assert!(report.random && report.has_keys);
    assert_eq!(report.kind, StartKind::PowerOn);

    // Nothing has run yet, and both copies of everything are there.
    let flash = started.flash.borrow().clone();
    assert!(started.radio.calls().is_empty());
    let [endpoint, _] = report.public_keys;
    assert_eq!(endpoint.map(|key| key.0), identity(&flash));
    assert!(endpoint.is_some());
    for area in CORES {
        for key in [ENDPOINT, RecordKey::Settings] {
            let found = node::read_raw(&mut flash.clone(), area.clone(), Key::Core(key));
            assert!(found.is_some());
        }
    }
}

#[test]
fn repair_completes_before_runners() {
    let settings = Key::Core(RecordKey::Settings);
    let before = lived_in();
    let owner = identity(&before);
    let mut changed = before.clone();
    node::start(&mut changed, &node::Start::default(), |node| {
        node.set(SettingOf::TxPower(Dbm::from_whole(5)));
        node.save(RecordKey::Settings).unwrap();
    });
    // The newest copy is damaged, and the whole area is gone.
    let damages: [fn(&MockFlash, &mut MockFlash); 2] = [
        |before, flash| damage_newest(flash, before, CORE_A),
        |_, flash| flash.blank(CORE_A),
    ];
    for damage in damages {
        let mut flash = changed.clone();
        let good = node::read_raw(&mut flash, CORE_B, settings);
        damage(&before, &mut flash);
        assert_ne!(node::read_raw(&mut flash, CORE_A, settings), good);

        let started = Begin::on(flash).start();
        assert!(is_normal(&started));
        let storage = &report(&started).storage;
        assert!(!storage.unsaved && storage.lost.is_empty());
        assert!(started.radio.calls().is_empty());

        // Nothing has run yet, and both areas have the newest.
        let mut flash = started.flash.borrow().clone();
        let repaired = CORES.map(|area| node::read_raw(&mut flash, area, settings));
        assert!(repaired[0].is_some() && repaired[0] == repaired[1]);
        assert!(owner.is_some() && identity(&flash) == owner);
        restart(&mut flash, |node| {
            assert_eq!(node.boot.settings.tx_power, Dbm::from_whole(5));
        });
    }
}

/// The start goes on with retries that take time, and the watchdog gets its food.
#[test]
fn unreadable_storage_is_safe_mode() {
    let mut flash = lived_in();
    fail(&mut flash, Operation::Read, CORE_A);
    fail(&mut flash, Operation::Read, CORE_B);
    let before = flash.bytes().to_vec();
    let started = Begin::on(flash).start();
    assert!(!is_normal(&started));
    assert!(report(&started).storage.safe_mode);
    assert_eq!(report(&started).public_keys, [None; 2]);
    assert!(started.time.now() > Instant::from_micros(1_000_000));

    let mut node = started.run();
    assert!(node.handle.is_none());
    node.executor.advance(secs(120));
    // The applications do not run at all, and nothing is written over what may still be there.
    assert_eq!(node.apps.0.borrow().looks, 0);
    // Only the events are written down, in a store of their own.
    let after = node.flash.borrow().bytes().to_vec();
    let changed = (0..).zip(before.iter().zip(&after));
    let changed = changed.filter_map(|(at, (before, after))| (before != after).then_some(at));
    assert!(changed.into_iter().all(|at| DIAGNOSTICS.contains(&at)));
    assert!(node.frames_sent().is_empty());
    assert!(!node.chip.watchdog_bites());
}

#[test]
fn safe_mode_reports_the_public_keys_that_can_be_read() {
    let mut flash = lived_in();
    let keys = restart(&mut flash.clone(), |node| {
        let keys = node.boot.keys.each_ref();
        keys.map(|keys| keys.as_ref().map(|keys| *keys.public()))
    });
    assert!(keys[0].is_some());
    fail(&mut flash, Operation::Read, CORE_A);
    let started = Begin::on(flash).start();
    assert!(!is_normal(&started));
    assert_eq!(report(&started).public_keys, keys);
}

#[test]
fn signers_without_room_are_reported() {
    const KEYS: [PublicKey; 12] = {
        let mut keys = [PublicKey([0; 32]); 12];
        let mut i = 0;
        while i < keys.len() {
            keys[i] = PublicKey([i as u8 + 1; 32]);
            i += 1;
        }
        keys
    };
    let started = Begin {
        config: NodeConfig {
            signers: &KEYS,
            ..WITH_FREQUENCY
        },
        ..Begin::on(blank_chip())
    }
    .start();
    assert!(report(&started).left_out.signers > 0);
    assert!(started.chip.has_logged("signers: "));
}

// ---- Sending ----

#[test]
fn no_noise_no_keys_no_tx() {
    let started = Begin {
        noise: false,
        ..Begin::on(blank_chip())
    }
    .start();
    let report = report(&started);
    assert!(!report.random && !report.has_keys);
    assert_eq!(report.public_keys, [None; 2]);
    assert_eq!(identity_record(&started.flash.borrow()), None);

    let mut node = started.run();
    node.executor.advance(secs(60));
    assert!(node.has_configured(), "it can still listen");
    assert!(node.frames_sent().is_empty());
    assert!(!node.chip.watchdog_bites());
}

fn identity_record(flash: &MockFlash) -> Option<Vec<u8>> {
    node::read_raw(&mut flash.clone(), CORE_A, Key::Core(ENDPOINT))
}

#[test]
fn no_frequency_no_tx() {
    let started = Begin {
        config: CONFIG,
        ..Begin::on(blank_chip())
    }
    .start();
    assert!(is_normal(&started));
    let mut node = started.run();
    node.executor.advance(secs(700));
    assert!(
        node.radio.calls().is_empty(),
        "the radio must not be touched"
    );
    assert!(!node.chip.watchdog_bites());
    assert!(node.chip.restarted().is_none());
    assert!(node.apps.0.borrow().looks > 0);
}

#[test]
fn radio_is_configured_once_with_the_saved_settings() {
    let mut node = Begin::on(blank_chip()).start().run();
    node.executor.advance(secs(5));
    assert_eq!(node.count(CallKind::Configure), 1);
    assert!(!node.apps.take_seen().is_empty());
}

// ---- Restarts because of the radio ----

fn ready() -> RadioState {
    RadioState::Ready {
        power: Dbm::from_whole(10),
        chip_power: Dbm::from_whole(10),
        noise_floor: None,
        calibrated: false,
    }
}

#[test]
fn radio_reboots_three_times_then_failed() {
    let (mut flash, mut words) = (blank_chip(), [0; Kept::WORDS]);
    let mut cause = ResetCause::PowerOn;
    for reboot in 1..=MAX_RADIO_REBOOTS {
        let started = Begin {
            dead_radio: true,
            kept: words,
            cause,
            ..Begin::on(flash)
        }
        .start();
        assert!(is_normal(&started));
        (flash, words) = started
            .run()
            .until_restart(secs(120))
            .expect("the radio is broken, so it restarts");
        assert_eq!(words, kept(reboot, Some(RebootReason::Radio)));
        cause = ResetCause::Software;
    }

    let started = Begin {
        dead_radio: true,
        kept: words,
        cause,
        ..Begin::on(flash)
    }
    .start();
    assert!(is_normal(&started));
    assert_eq!(report(&started).kind, StartKind::RadioReboot);
    let mut node = started.run();
    node.executor.advance(secs(3600));
    assert!(node.chip.restarted().is_none());
    assert!(!node.chip.watchdog_bites());
    assert_eq!(node.chip.kept_now().past.radio_reboots, MAX_RADIO_REBOOTS);
    assert!(node.chip.has_logged("RadioGaveUp { reboot: false }"));
    let looks = node.apps.0.borrow().looks;
    assert!(looks > 3000, "the application side still runs");

    // The radio is tried every ten minutes. Once it works, the count starts again.
    node.radio.heal();
    node.executor.advance(secs(601));
    assert_eq!(node.chip.kept_now(), Kept::default());
    assert_eq!(node.apps.0.borrow().facts.radio_reboots, 0);
}

/// A radio that works for a while after each start must not restart the node for ever.
#[test]
fn radio_dies_after_first_check_is_bounded() {
    let (mut flash, mut words) = (blank_chip(), [0; Kept::WORDS]);
    let mut restarts = 0;
    for _ in 0..8 {
        let mut node = Begin {
            kept: words,
            cause: ResetCause::Software,
            ..Begin::on(flash)
        }
        .start()
        .run();
        node.executor.advance(secs(90));
        assert!(node.has_configured() && node.chip.restarted().is_none());
        node.radio.dead_until_reset(u32::MAX);
        node.executor.advance(secs(180));
        words = node.chip.state.borrow().kept;
        flash = node.flash.borrow().clone();
        if node.chip.restarted().is_none() {
            break;
        }
        restarts += 1;
    }
    assert_eq!(restarts, MAX_RADIO_REBOOTS);
}

#[test]
fn a_healthy_radio_clears_the_count() {
    let mut node = Begin {
        kept: kept(2, Some(RebootReason::Radio)),
        cause: ResetCause::Software,
        ..Begin::on(blank_chip())
    }
    .start()
    .run();
    // What was planned is used up at once. A crash from now on must be seen as one.
    assert_eq!(Kept::decode(kept(2, None)), Some(node.chip.kept_now()));
    node.executor.advance(secs(595));
    assert_eq!(node.chip.kept_now().past.radio_reboots, 2);
    node.executor.advance(secs(10));
    assert_eq!(node.chip.kept_now().past.radio_reboots, 0);
}

#[test]
fn a_repair_starts_the_healthy_time_again() {
    let at = |s| Instant::from_micros(s * 1_000_000);
    let limit = RADIO_HEALTHY_AFTER.as_micros() / 1_000_000;
    let mut reboots = RadioReboots::new(1);
    assert!(!reboots.repairs(at(5 * limit), 0), "it was never ready");
    assert!(!reboots.state(at(0), ready()));
    // Too short for the state to be seen.
    assert!(!reboots.repairs(at(300), 1));
    assert!(!reboots.repairs(at(limit + 299), 1));
    // The state says so.
    assert!(!reboots.state(at(limit + 299), RadioState::Recovering));
    assert!(!reboots.state(at(limit + 299), ready()));
    assert!(!reboots.repairs(at(2 * limit + 298), 1));
    assert!(reboots.repairs(at(2 * limit + 299), 1));
    assert_eq!(reboots.count(), 0);
}

#[test]
fn ram_garbage_is_zero() {
    for words in [
        [0; Kept::WORDS],
        [u32::MAX; Kept::WORDS],
        [0x1234_5678, 0x9ABC_DEF0, 0x0F0F_0F0F],
    ] {
        assert_eq!(Kept::decode(words), None);
    }
    // Each single bit counts.
    let good = kept(3, Some(RebootReason::Radio));
    for bit in 0..32 * Kept::WORDS {
        let mut words = good;
        words[bit / 32] ^= 1 << (bit % 32);
        assert_eq!(Kept::decode(words), None, "bit {bit}");
    }
    for reason in [
        RebootReason::Command,
        RebootReason::Radio,
        RebootReason::Settings,
        RebootReason::ImageCheck,
    ] {
        let past = Past {
            crashes: 200,
            radio_reboots: 2,
            safe_mode: true,
        };
        let value = Kept {
            past,
            planned: Some(reason),
            panicked: false,
        };
        assert_eq!(Kept::decode(value.encode()), Some(value));
        let crashed = value.crashed();
        assert_eq!(Kept::decode(crashed.encode()), Some(crashed));
    }

    // After a power cut it does not count, whatever it says.
    let started = Begin {
        kept: good,
        ..Begin::on(blank_chip())
    }
    .start();
    assert_eq!(report(&started).kind, StartKind::PowerOn);
    assert_eq!(started.chip.kept_now(), Kept::default());
}

/// The mark of a planned restart is there until the next start uses it up. An image that panics
/// before that must not look as if it had been told to restart each time.
#[test]
fn a_panic_before_the_start_is_a_crash() {
    for planned in [RebootReason::ImageCheck, RebootReason::Radio] {
        let words = kept(2, Some(planned));
        let after = Kept::decode(words).unwrap().crashed();
        assert_eq!(after.past.radio_reboots, 2);
        let started = Begin {
            cause: ResetCause::Software,
            kept: after.encode(),
            ..Begin::on(blank_chip())
        }
        .start();
        assert_eq!(report(&started).kind, StartKind::Crash);
        let past = Past {
            crashes: 1,
            ..after.past
        };
        let now = Kept {
            past,
            ..Kept::default()
        };
        assert_eq!(started.chip.kept_now(), now);
    }
}

#[test]
fn radio_reboot_is_not_a_crash() {
    use RebootReason as Reason;
    use ResetCause as Cause;
    use StartKind as Kind;
    for (cause, planned, kind) in [
        (Cause::Software, Some(Reason::Radio), Kind::RadioReboot),
        (Cause::Software, Some(Reason::Command), Kind::Reboot),
        (Cause::Software, None, Kind::Crash),
        (Cause::Watchdog, None, Kind::Crash),
        // It hung on its way to a planned restart.
        (Cause::Watchdog, Some(Reason::Radio), Kind::RadioReboot),
        (Cause::Usb, None, Kind::Reboot),
        (Cause::PowerOn, None, Kind::PowerOn),
        (Cause::PowerOn, Some(Reason::Radio), Kind::PowerOn),
        (Cause::DeepSleep, None, Kind::Wake),
    ] {
        let kept = Kept {
            planned,
            ..Kept::default()
        };
        let found = start_kind(cause, Some(kept));
        assert_eq!(found, kind, "{cause:?} {planned:?}");
        // The mark of a panic says more than the chip does.
        assert_eq!(start_kind(cause, Some(kept.crashed())), Kind::Crash);
    }
    let started = Begin {
        cause: Cause::Software,
        kept: kept(1, Some(Reason::Radio)),
        ..Begin::on(blank_chip())
    }
    .start();
    assert_eq!(report(&started).kind, Kind::RadioReboot);
}

#[test]
fn app_and_storage_run_without_radio() {
    let mut node = Begin {
        dead_radio: true,
        kept: kept(MAX_RADIO_REBOOTS, Some(RebootReason::Radio)),
        cause: ResetCause::Software,
        ..Begin::on(blank_chip())
    }
    .start()
    .run();
    node.executor.advance(secs(120));
    assert!(node.chip.restarted().is_none());
    let looks = node.apps.0.borrow().looks;
    let steps = node.flash.borrow().stats().steps;

    // The application changes a setting, and that is saved.
    static POWER: [Setting<'_>; 1] = [SettingOf::TxPower(Dbm::from_whole(5))];
    let edit = Event::Edit {
        token: EditToken(1),
        edit: Edit::Settings(SettingsChange(&POWER)),
    };
    node.handle.as_ref().unwrap().request(edit);
    node.executor.advance(secs(20));
    assert!(node.apps.take_seen().contains(&"edited true".into()));
    assert!(node.apps.0.borrow().looks > looks);
    assert!(node.flash.borrow().stats().steps > steps);
    let mut flash = node.flash.borrow().clone();
    restart(&mut flash, |node| {
        assert_eq!(node.boot.settings.tx_power, Dbm::from_whole(5));
    });
}

// ---- No handle in safe mode ----

#[test]
fn safe_has_no_handle() {
    trybuild::TestCases::new().compile_fail("tests/compile_fail/*.rs");
}
