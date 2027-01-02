//! How a node starts after crashes and restarts, and what it says about them.

mod node_common;
mod storage_common;

use amigo_core::config::StartKind;
use amigo_core::crypto::{Opened, open, seal};
use amigo_core::event::{RebootReason, RecordKey};
use amigo_core::settings::SettingOf;
use amigo_core::{EpochSecs, IdentityKeys, IdentitySlot};
use amigo_flash_mock::{MockFlash, Operation, SECTOR_SIZE};
use amigo_mesh::boot::{
    HEALTHY_AFTER, Kept, LAST_KNOWN_GOOD_AT, LONGEST_WAIT, NO_CONTACTS_AT, Past, ResetCause,
    SAFE_MODE_AT, SAFE_MODE_TIME, decide, start_kind,
};
use amigo_mesh::crash::{Area, Late, Line, Trace, line};
use amigo_mesh::history::{EventLog, Happened};
use amigo_mesh::rng::ChaCha20Rng;
use amigo_mesh::start::{Boot, StartReport};
use amigo_mesh::storage::record::{CrashKind, CrashRadio, CrashRecord, Key};
use amigo_mesh::storage::saver::SeedableRng;
use amigo_proto::{
    Addressed, Anon, MAX_FRAME, Packet, PathHashSize, PathRef, PayloadType, PlainBuf, PublicKey,
    Route, Text, build,
};
use amigo_radio::mock::Arrival;
use amigo_radio::{Clock, Db, Dbm, Duration, Frame, Instant};
use node_common::*;
use storage_common::node::{
    self, CONTACT, CORE_A, CORE_B, DIAGNOSTICS, GOOD, blank_chip, fail, lived_in, part, read_raw,
    restart,
};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn report(started: &Started) -> &StartReport {
    match &started.boot {
        Boot::Normal(node) => node.report(),
        Boot::Safe(node) => node.report(),
    }
}

fn is_safe(started: &Started) -> bool {
    let is_safe = matches!(started.boot, Boot::Safe(_));
    assert_eq!(report(started).is_safe(), is_safe);
    is_safe
}

fn past(crashes: u8, safe_mode: bool) -> Past {
    Past {
        crashes,
        radio_reboots: 1,
        safe_mode,
    }
}

// ---- The decision ----

/// Counts as a crash, as a restart because of the radio, as another start, or as no start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Counts {
    Crash,
    Radio,
    Neither,
    Wake,
}

/// One number of the chip, with each mark that can be in memory.
fn row(code: u32, unmarked: Counts) {
    let cause = ResetCause::from_code(code);
    let marks = [
        (None, unmarked),
        (Some(RebootReason::Command), Counts::Neither),
        (Some(RebootReason::Settings), Counts::Neither),
        (Some(RebootReason::ImageCheck), Counts::Neither),
        (Some(RebootReason::Radio), Counts::Radio),
    ];
    for (planned, counts) in marks {
        // What was planned before a power cut or before sleep does not matter.
        let is_ignored = matches!(cause, ResetCause::PowerOn | ResetCause::DeepSleep);
        let counts = if is_ignored { unmarked } else { counts };
        let kept = Kept {
            planned,
            ..Kept::default()
        };
        let kind = start_kind(cause, Some(kept));
        let expected = match counts {
            Counts::Crash => &[StartKind::Crash][..],
            Counts::Radio => &[StartKind::RadioReboot],
            Counts::Neither => &[StartKind::Reboot, StartKind::PowerOn],
            Counts::Wake => &[StartKind::Wake],
        };
        assert!(expected.contains(&kind), "{planned:?}: {kind:?}");

        let after = decide(kind, planned.is_some(), past(1, false));
        let crashes = if counts == Counts::Crash { 2 } else { 1 };
        assert_eq!(after, past(crashes, false), "{planned:?}");
        // The memory can be lost with any of them.
        if planned.is_none() {
            assert_eq!(start_kind(cause, None), kind);
        }
        // A panic is a crash, whatever the chip says afterwards.
        assert_eq!(start_kind(cause, Some(kept.crashed())), StartKind::Crash);
    }
}

macro_rules! boot_table {
    ($($name:ident: $code:literal => $counts:ident,)*) => {
        $(
            #[test]
            fn $name() {
                row($code, Counts::$counts);
            }
        )*
    };
}

boot_table! {
    boot_table_chip_power_on: 0x01 => Neither,
    boot_table_core_sw: 0x03 => Crash,
    boot_table_core_deep_sleep: 0x05 => Wake,
    boot_table_core_mwdt0: 0x07 => Crash,
    boot_table_core_mwdt1: 0x08 => Crash,
    boot_table_core_rtc_wdt: 0x09 => Crash,
    boot_table_cpu_mwdt0: 0x0B => Crash,
    boot_table_cpu_sw: 0x0C => Crash,
    boot_table_cpu_rtc_wdt: 0x0D => Crash,
    boot_table_sys_brown_out: 0x0F => Neither,
    boot_table_sys_rtc_wdt: 0x10 => Crash,
    boot_table_cpu_mwdt1: 0x11 => Crash,
    boot_table_sys_super_wdt: 0x12 => Crash,
    boot_table_sys_clk_glitch: 0x13 => Neither,
    boot_table_core_efuse_crc: 0x14 => Neither,
    boot_table_core_usb_uart: 0x15 => Neither,
    boot_table_core_usb_jtag: 0x16 => Neither,
    boot_table_core_pwr_glitch: 0x17 => Neither,
    boot_table_unknown: 0xFF => Neither,
}

#[test]
fn crashes_in_a_row_lead_from_step_to_step() {
    let mut now = past(0, false);
    for crashes in 1..=u8::MAX {
        now = decide(StartKind::Crash, false, now);
        assert_eq!(now, past(crashes, crashes >= SAFE_MODE_AT));
        assert_eq!(now.skips_contacts(), crashes >= NO_CONTACTS_AT);
        assert_eq!(now.uses_last_known_good(), crashes >= LAST_KNOWN_GOOD_AT);
        let minutes = match crashes {
            0..7 => 0,
            7 => 1,
            8 => 2,
            9 => 4,
            10 => 8,
            _ => 10,
        };
        assert_eq!(now.wait(StartKind::Crash), secs(60 * minutes));
        for kind in [
            StartKind::Reboot,
            StartKind::PowerOn,
            StartKind::RadioReboot,
        ] {
            assert_eq!(now.wait(kind), Duration::ZERO);
        }
    }
    assert_eq!(decide(StartKind::Crash, false, now), now);
}

#[test]
fn only_a_planned_restart_ends_safe_mode() {
    for crashes in [SAFE_MODE_AT, NO_CONTACTS_AT, LAST_KNOWN_GOOD_AT, 50] {
        let safe = past(crashes, true);
        for kind in [
            StartKind::Reboot,
            StartKind::PowerOn,
            StartKind::RadioReboot,
            StartKind::Wake,
        ] {
            assert_eq!(decide(kind, false, safe), safe, "{kind:?}");
        }
        assert_eq!(decide(StartKind::RadioReboot, true, safe), safe);

        let normal = decide(StartKind::Reboot, true, safe);
        assert_eq!(normal, past(crashes, false));
        assert!(!normal.skips_contacts() && !normal.uses_last_known_good());
        // One crash is enough to go back, and says nothing new.
        assert_eq!(decide(StartKind::Crash, false, normal), safe);
    }
}

#[test]
fn radio_reboots_never_cause_safe_mode() {
    let mut now = Past::default();
    for reboots in 0..=u8::MAX {
        now.radio_reboots = reboots;
        now = decide(StartKind::RadioReboot, true, now);
        assert!(!now.safe_mode);
        assert_eq!((now.crashes, now.radio_reboots), (0, reboots));
    }

    // And with a whole node that has a bad radio, for a day.
    let mut next = Begin::on(blank_chip());
    let (mut left, mut restarts) = (DAY, 0);
    loop {
        next.dead_radio = true;
        let started = next.start();
        assert!(!is_safe(&started));
        let mut node = started.run();
        let chip = node.chip.clone();
        let from = node.executor.time.now();
        if !node
            .executor
            .advance_until(left, || chip.restarted().is_some())
        {
            break;
        }
        left = Duration::from_micros(
            left.as_micros() - node.executor.time.now().since(from).as_micros(),
        );
        restarts += 1;
        next = node.next(ResetCause::Software);
    }
    assert_eq!(restarts, 3);
}

/// The count is in flash too, so a power cut does not start it again.
#[test]
fn three_radio_reboots_then_normal_start() {
    let mut next = Begin::on(blank_chip());
    for _ in 0..3 {
        next.dead_radio = true;
        let mut node = next.start().run();
        let chip = node.chip.clone();
        assert!(
            node.executor
                .advance_until(secs(300), || chip.restarted().is_some())
        );
        next = node.next(ResetCause::Software);
        // The power fails during each restart.
        next.kept = [0x5A5A_5A5A; Kept::WORDS];
        next.cause = ResetCause::PowerOn;
    }
    next.dead_radio = true;
    let started = next.start();
    assert!(!is_safe(&started) && report(&started).radio_had_failed());
    let mut node = started.run();
    node.executor.advance(secs(900));
    assert!(node.chip.restarted().is_none());
    assert!(node.handle.is_some());
    assert!(node.ask("events").contains("ago: radio failed"));

    // It works again. That is saved as well.
    node.radio.heal();
    node.executor.advance(secs(700));
    assert!(node.ask("events").contains("ago: radio works"));
    node.executor.advance(secs(10));
    let next = Begin {
        kept: [0; Kept::WORDS],
        ..node.next(ResetCause::PowerOn)
    };
    assert!(!report(&next.start()).radio_had_failed());
}

// ---- Safe mode ----

/// Crashes until the node has crashed so many times in a row. Returns the next start.
fn crash_until(crashes: u8, mut next: Begin) -> Begin {
    for _ in 0..crashes {
        let mut node = next.start().run();
        node.executor.advance(secs(20));
        node.chip.panics("the same each time");
        next = node.next(ResetCause::Software);
    }
    next
}

/// The flash of a node in use that also has a frequency.
fn on_air() -> MockFlash {
    let mut node = Begin::on(lived_in()).start().run();
    assert!(node.ask("set radio 869.618,62.5,8,5").starts_with("OK"));
    node.executor.advance(secs(10));
    node.flash.borrow().clone()
}

/// What was saved by firmware that knew nothing about starts and crashes.
fn from_older_firmware() -> MockFlash {
    let text = include_str!("../../../testdata/storage/node-without-starts.hex");
    let mut flash = blank_chip();
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let (address, bytes) = line.split_once(' ').unwrap();
        let bytes: Vec<u8> = (0..bytes.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&bytes[at..at + 2], 16).unwrap())
            .collect();
        flash.overwrite(u32::from_str_radix(address, 16).unwrap(), &bytes);
    }
    flash
}

const AREAS: [std::ops::Range<u32>; 4] = [CORE_A, CORE_B, GOOD, CONTACT];

/// What a start finds. Only what every start writes is left out.
fn contents(flash: &MockFlash) -> node::State {
    let mut flash = flash.clone();
    // Here every start is a normal one.
    flash.blank(DIAGNOSTICS);
    restart(&mut flash, |node| {
        let mut state = node.state();
        state.clock = Default::default();
        state
    })
}

#[test]
fn an_update_keeps_what_older_firmware_has_saved() {
    let old = from_older_firmware();
    let before = contents(&old);
    assert_eq!(
        before.settings.identities[0].name.as_str(),
        "First",
        "the sample is a node in use"
    );
    assert!(before.contacts.iter().any(Option::is_some));
    assert!(part(&old, DIAGNOSTICS).iter().all(|byte| *byte == 0xFF));

    // The old firmware had written this to the memory that is kept.
    let started = Begin {
        cause: ResetCause::Usb,
        kept: kept(0, None),
        ..Begin::on(old)
    }
    .start();
    assert!(!is_safe(&started));
    let found = report(&started);
    assert!(!found.storage.first_start && found.storage.lost.is_empty());
    assert_eq!(found.storage.repaired, [0, 0]);
    assert_eq!(found.storage.crash, None);
    let mut node = started.run();
    assert_eq!(node.ask("crash"), "-none-");
    node.executor.advance(secs(1200));
    assert_eq!(contents(&node.flash.borrow()), before);

    // And after many crashes, in every form of safe mode.
    let mut next = node.next(ResetCause::Software);
    for crashes in 1..=LAST_KNOWN_GOOD_AT + 1 {
        next = crash_until(1, next);
        assert_eq!(contents(&next.flash), before, "after {crashes} crashes");
    }
}

#[test]
fn safe_mode_erases_nothing() {
    let old = lived_in();
    let before = contents(&old);
    for crashes in [SAFE_MODE_AT, NO_CONTACTS_AT, LAST_KNOWN_GOOD_AT] {
        let next = crash_until(crashes, Begin::on(old.clone()));
        let contacts = part(&next.flash, CONTACT).to_vec();
        let started = next.start();
        assert!(is_safe(&started));
        let storage = &report(&started).storage;
        assert_eq!(storage.contacts_skipped, crashes >= NO_CONTACTS_AT);
        assert!(!storage.safe_mode && !storage.first_start && storage.lost.is_empty());

        let mut node = started.run();
        assert!(node.handle.is_none());
        node.executor.advance(Duration::from_secs(5 * 60 * 60));
        assert!(node.chip.restarted().is_none());
        let flash = node.flash.borrow().clone();
        assert!(
            part(&flash, CONTACT) == contacts,
            "the contacts were written"
        );
        assert_eq!(contents(&flash), before);
    }
}

/// Also if the flash refuses every write, the node starts, and its records stay.
#[test]
fn safe_mode_starts_without_any_write() {
    let mut next = crash_until(LAST_KNOWN_GOOD_AT, Begin::on(lived_in()));
    let before = AREAS.map(|range| part(&next.flash, range).to_vec());
    fail(&mut next.flash, Operation::Write, node::ALL);
    fail(&mut next.flash, Operation::Erase, node::ALL);
    let started = next.start();
    assert!(is_safe(&started) && report(&started).storage.unsaved);
    let mut node = started.run();
    assert!(node.ask("crash").starts_with("panic after 21s"));
    assert_eq!(
        AREAS.map(|range| part(&node.flash.borrow(), range).to_vec()),
        before
    );
}

#[test]
fn seven_crashes_bring_back_the_last_known_good_settings() {
    let mut node = Begin::on(lived_in()).start().run();
    // These prove themselves.
    assert_eq!(node.ask("set name Good"), "OK");
    node.executor.advance(secs(700));
    let good = node.flash.borrow().clone();
    // These do not get the time to.
    assert_eq!(node.ask("set name Bad"), "OK");
    node.executor.advance(secs(30));
    node.chip.panics("because of the name");
    let mut next = crash_until(LAST_KNOWN_GOOD_AT - 1, node.next(ResetCause::Software));
    for (name, is_good) in [("Good", true), ("Bad", false)] {
        let started = next.start();
        assert_eq!(is_safe(&started), is_good);
        assert_eq!(report(&started).storage.last_known_good, is_good);
        let mut node = started.run();
        assert_eq!(node.ask("get name"), format!("> {name}"));
        node.executor.advance(secs(20));
        // Nothing was written over the newer ones.
        assert_eq!(
            contents(&node.flash.borrow()).settings.identities[0]
                .name
                .as_str(),
            "Bad"
        );
        // A normal try uses them.
        node.tell("reboot");
        let chip = node.chip.clone();
        assert!(
            node.executor
                .advance_until(secs(20), || chip.restarted().is_some())
        );
        next = node.next(ResetCause::Software);
    }
    // The passwords always are the newest.
    let key = Key::Core(RecordKey::Settings);
    assert!(read_raw(&mut good.clone(), GOOD, key).is_some());
}

/// The copies are written once, not at each start.
#[test]
fn good_settings_are_copied_only_after_a_change() {
    let mut node = Begin::on(lived_in()).start().run();
    node.executor.advance(secs(700));
    let first = part(&node.flash.borrow(), GOOD).to_vec();
    let started = node.next(ResetCause::PowerOn).start();
    let mut node = started.run();
    node.executor.advance(secs(1500));
    assert!(part(&node.flash.borrow(), GOOD) == first);
}

#[test]
fn healthy_minutes_count_only_in_normal_mode() {
    let next = crash_until(2, Begin::on(blank_chip()));
    let mut node = next.start().run();
    assert_eq!(node.chip.kept_now().past.crashes, 2);
    node.executor.advance(secs(595));
    assert_eq!(node.chip.kept_now().past.crashes, 2);
    node.executor.advance(secs(20));
    assert_eq!(node.chip.kept_now().past, Past::default());
    // Also after a power cut.
    let after = Begin {
        kept: [0; Kept::WORDS],
        ..node.next(ResetCause::PowerOn)
    };
    let after = after.start();
    assert_eq!(report(&after).storage.starts.past(), Past::default());

    let mut node = crash_until(3, Begin::on(blank_chip())).start().run();
    node.executor.advance(Duration::from_secs(5 * 60 * 60));
    assert_eq!(node.chip.kept_now().past.crashes, 3);
    // A power cut does not end safe mode either.
    let after = Begin {
        kept: [0; Kept::WORDS],
        ..node.next(ResetCause::PowerOn)
    };
    assert!(is_safe(&after.start()));
}

#[test]
fn safe_mode_ends_by_command_or_after_six_hours() {
    let safe = || crash_until(3, Begin::on(blank_chip())).start().run();
    let mut node = safe();
    node.tell("reboot");
    let chip = node.chip.clone();
    assert!(
        node.executor
            .advance_until(secs(20), || chip.restarted().is_some())
    );
    assert!(!is_safe(&node.next(ResetCause::Software).start()));

    let mut node = safe();
    let chip = node.chip.clone();
    let limit = SAFE_MODE_TIME + secs(10);
    assert!(
        node.executor
            .advance_until(limit, || chip.restarted().is_some())
    );
    assert!(chip.restarted().unwrap() >= Instant::from_micros(SAFE_MODE_TIME.as_micros()));
    let started = node.next(ResetCause::Software).start();
    assert!(!is_safe(&started));
    // One crash in the normal try leads back at once.
    let mut node = started.run();
    node.executor.advance(secs(30));
    node.chip.panics("again");
    let started = node.next(ResetCause::Software).start();
    assert!(is_safe(&started));
    assert_eq!(report(&started).storage.starts.crashes, 3);
}

/// A normal start would have to read it.
#[test]
fn unreadable_storage_has_no_end_by_time() {
    let mut flash = lived_in();
    fail(&mut flash, Operation::Read, CORE_A);
    let next = crash_until(3, Begin::on(flash));
    let started = next.start();
    assert!(is_safe(&started) && report(&started).storage.safe_mode);
    let mut node = started.run();
    node.executor.advance(SAFE_MODE_TIME + secs(600));
    assert!(node.chip.restarted().is_none());
}

/// The chip calls a panic `Software`. If its memory is damaged too, the flash still has the count.
#[test]
fn the_flash_has_the_count_if_memory_is_lost() {
    let node = crash_until(3, Begin::on(blank_chip())).start().run();
    let after = Begin {
        kept: [1; Kept::WORDS],
        ..node.next(ResetCause::Watchdog)
    }
    .start();
    let past = report(&after).storage.starts.past();
    assert_eq!((past.crashes, past.safe_mode), (4, true));
}

// ---- An admin far away ----

/// Logs in and sends commands by radio, as a phone does.
struct Admin {
    keys: IdentityKeys,
    of: PublicKey,
    time: u32,
}

impl Admin {
    fn new(flash: &MockFlash) -> Self {
        let keys = IdentityKeys::try_create(&mut ChaCha20Rng::seed_from_u64(77), None).unwrap();
        let of = restart(&mut flash.clone(), |node| {
            *node.boot.keys[0].as_ref().unwrap().public()
        });
        let time = 1_900_000_000;
        Self { keys, of, time }
    }

    fn send(&mut self, node: &mut Running, kind: PayloadType, plain: &PlainBuf) -> Vec<Vec<u8>> {
        let secret = self.keys.exchange(&self.of).unwrap();
        let mut buffer = PlainBuf::new();
        let sealed = seal(&secret, plain.as_slice(), &mut buffer).unwrap();
        let (to, from) = (self.of.node_hash(), self.keys.public());
        let payload = if kind == PayloadType::AnonReq {
            let from = *from;
            Anon { to, from, sealed }.to_payload()
        } else {
            let from = from.node_hash();
            Addressed { to, from, sealed }.to_payload()
        };
        let path = PathRef::empty(PathHashSize::One);
        let payload = payload.unwrap();
        let packet = Packet::new(Route::Flood, kind, path, payload.as_slice()).unwrap();
        let mut bytes = [0; MAX_FRAME];
        let len = packet.write(&mut bytes).unwrap();
        let frame = Frame::from_bytes(&bytes[..len], Db::from_whole(8), Dbm::from_whole(-90));
        let before = node.frames_sent().len();
        let at = node.executor.time.now() + ms(5);
        node.radio.play_at(at, Arrival::Frame(frame.unwrap()));
        node.executor.advance(secs(20));
        node.frames_sent().split_off(before)
    }

    fn logs_in(&mut self, node: &mut Running, password: &str) -> bool {
        self.time += 30;
        let plain = build::login(self.time, password.as_bytes()).unwrap();
        self.send(node, PayloadType::AnonReq, &plain);
        self.asks(node, "ver").is_some()
    }

    fn asks(&mut self, node: &mut Running, line: &str) -> Option<String> {
        self.time += 30;
        let plain = build::cli_command(self.time, 0, line.as_bytes()).unwrap();
        let sent = self.send(node, PayloadType::TxtMsg, &plain);
        let secret = self.keys.exchange(&self.of).unwrap();
        sent.iter().find_map(|frame| {
            let packet = Packet::parse(frame).ok()?;
            if packet.payload_type != PayloadType::TxtMsg {
                return None;
            }
            let addressed = Addressed::parse(packet.payload).ok()?;
            let mut buffer = PlainBuf::new();
            let Opened::Plain(plain) = open(&secret, &addressed.sealed, &mut buffer) else {
                return None;
            };
            Some(Text::parse(plain).ok()?.as_str()?.to_owned())
        })
    }
}

/// In each form of safe mode.
#[test]
fn a_node_in_safe_mode_is_administered_over_the_mesh() {
    for crashes in [SAFE_MODE_AT, NO_CONTACTS_AT, LAST_KNOWN_GOOD_AT] {
        let started = crash_until(crashes, Begin::on(on_air())).start();
        assert!(is_safe(&started));
        let mut admin = Admin::new(&started.flash.borrow());
        let mut node = started.run();
        node.executor.advance(secs(5 * 60 * 60));
        assert!(!admin.logs_in(&mut node, "wrong"));
        assert!(
            admin.logs_in(&mut node, "old one"),
            "after {crashes} crashes"
        );
        let crash = admin.asks(&mut node, "crash").unwrap();
        assert!(
            crash.contains("panic after 21s at src/app.rs:7 'the same"),
            "{crash}"
        );
        let events = admin.asks(&mut node, "events").unwrap();
        assert!(
            events.contains(&format!("ago: safe mode, {crashes} crashes")),
            "{events}"
        );

        // The operator installs something better, or only tries again.
        assert!(admin.asks(&mut node, "reboot").is_some() || node.chip.restarted().is_some());
        node.executor.advance(secs(10));
        assert!(node.chip.restarted().is_some());
        let started = node.next(ResetCause::Software).start();
        assert!(!is_safe(&started));
        let mut node = started.run();
        node.executor.advance(secs(5));
        assert!(admin.logs_in(&mut node, "old one"));
        assert!(
            admin
                .asks(&mut node, "crash")
                .unwrap()
                .contains("panic after 21s")
        );
    }
}

/// Whatever is on trial could cut the node off, and has not proved itself.
#[test]
fn values_on_trial_do_not_become_last_known_good() {
    let good = |node: &Running| {
        let key = Key::Core(RecordKey::Settings);
        read_raw(&mut node.flash.borrow_mut(), GOOD, key)
    };
    let flash = on_air();
    let mut admin = Admin::new(&flash);
    let mut node = Begin::on(flash).start().run();
    node.executor.advance(secs(700));
    let before = good(&node);
    assert!(before.is_some());

    assert!(admin.logs_in(&mut node, "old one"));
    assert!(admin.asks(&mut node, "set tx 2").is_some());
    node.executor.advance(secs(800));
    assert_ne!(node.ask("trial"), "> none");
    assert_eq!(good(&node), before);
    // It is undone, and the old values prove themselves again.
    node.executor.advance(secs(1000));
    assert_eq!(node.ask("trial"), "> none");
    assert_ne!(node.ask("get tx"), "> 2");
    assert_ne!(good(&node), before);
}

/// The 6 hours can end while a change is on trial, which a restart would undo.
#[test]
fn safe_mode_waits_for_the_end_of_a_trial() {
    let started = crash_until(SAFE_MODE_AT, Begin::on(on_air())).start();
    let mut admin = Admin::new(&started.flash.borrow());
    let mut node = started.run();
    let chip = node.chip.clone();
    let restarts = || chip.restarted().is_some();
    node.executor.advance(secs(6 * 60 * 60 - 600));
    assert!(admin.logs_in(&mut node, "old one"));
    assert!(admin.asks(&mut node, "set tx 2").is_some());
    assert!(!node.executor.advance_until(secs(800), restarts));
    assert!(node.executor.advance_until(secs(200), restarts));
}

// ---- Crash records ----

#[test]
fn a_crash_record_survives_and_damage_shows() {
    let long = "m".repeat(300);
    let crash = CrashRecord {
        kind: CrashKind::PANIC,
        version: &long,
        build_id: [0xAB; 8],
        uptime: u32::MAX,
        boots: u32::MAX,
        location: Some((&long, u32::MAX)),
        addresses: [u32::MAX; 16].into_iter().collect(),
        task: Some(&long),
        radio: Some(CrashRadio::Failed),
        message: Some(&long),
    };
    let area = Area::new(&crash);
    let mut buffer = [0; 256];
    let found = area.read(&mut buffer).unwrap();
    assert_eq!(found.message, Some(&long[..64]));
    assert_eq!(found.addresses, crash.addresses);
    for bit in 0..32 * Area::WORDS {
        let mut area = area.clone();
        area.0[bit / 32] ^= 1 << (bit % 32);
        assert!(area.read(&mut [0; 256]).is_none(), "bit {bit}");
    }
    assert!(Area::EMPTY.read(&mut [0; 256]).is_none());
    assert!(Area([u32::MAX; Area::WORDS]).read(&mut [0; 256]).is_none());

    let trace = Trace {
        uptime: 7,
        starts: 9,
        radio: Some(CrashRadio::Ready),
        late: Some(Late::Application),
    };
    assert_eq!(Trace::decode(trace.encode()), Some(trace));
    for bit in 0..32 * Trace::WORDS {
        let mut words = trace.encode();
        words[bit / 32] ^= 1 << (bit % 32);
        assert_eq!(Trace::decode(words), None, "bit {bit}");
    }
}

#[test]
fn a_crash_is_one_line_that_fits() {
    let mut crash = CrashRecord {
        kind: CrashKind::PANIC,
        version: "0.1.0",
        build_id: 0x6975_B3F0_u64.to_le_bytes(),
        uptime: 7300,
        boots: 4,
        location: Some(("src/app.rs", 42)),
        addresses: [0x4200_1234, 0x4200_5678].into_iter().collect(),
        task: None,
        radio: Some(CrashRadio::Ready),
        message: Some("two\nlines"),
    };
    assert_eq!(
        line(&crash),
        "panic after 2h at src/app.rs:42 'two lines' v0.1.0/6975b3f0 radio ok start 4 42001234 42005678"
    );
    let long = "é".repeat(32);
    crash.message = Some(&long);
    crash.addresses = [0x4200_1234; 16].into_iter().collect();
    let text = line(&crash);
    assert!(
        text.len() <= Line::new().capacity() && text.ends_with(" 42001234"),
        "{text}"
    );
    crash.kind = CrashKind(200);
    assert!(line(&crash).starts_with("kind 200 after 2h"));
}

#[test]
fn a_panic_can_be_read_and_cleared() {
    let mut node = crash_until(1, Begin::on(blank_chip())).start().run();
    let text =
        "panic after 21s at src/app.rs:7 'the same each time' v1/0 radio ok start 1 42001234";
    assert_eq!(node.ask("crash"), text);
    assert!(node.chip.has_logged("the same each time"));
    // It is still there after a power cut, and after a start that was no crash.
    let after = |node: &Running| Begin {
        kept: [0; Kept::WORDS],
        ..node.next(ResetCause::PowerOn)
    };
    let mut node = after(&node).start().run();
    assert_eq!(node.ask("crash"), text);
    assert_eq!(node.ask("crash clear"), "OK");
    assert_eq!(node.ask("crash"), "-none-");
    node.executor.advance(secs(10));
    let mut node = after(&node).start().run();
    assert_eq!(node.ask("crash"), "-none-");
    assert_eq!(node.ask("crash clear"), "OK");

    // The next one is shown again.
    node.executor.advance(secs(90));
    node.chip.panics("another");
    let mut node = node.next(ResetCause::Software).start().run();
    assert!(node.ask("crash").contains("'another'"));
}

#[test]
fn the_watchdog_leaves_a_record_too() {
    let mut node = Begin::on(blank_chip()).start().run();
    node.executor.advance(secs(90));
    let mut node = node.next(ResetCause::Watchdog).start().run();
    let text = node.ask("crash");
    assert!(
        text.starts_with("watchdog after 91s in mesh or radio v1/"),
        "{text}"
    );
    assert!(text.ends_with(" radio ok start 1"), "{text}");

    // The record of an earlier panic is not taken for the new one.
    node.chip.panics("before");
    let mut node = node.next(ResetCause::Software).start().run();
    assert!(node.ask("crash").starts_with("panic"));
    let mut node = node.next(ResetCause::Watchdog).start().run();
    assert!(node.ask("crash").starts_with("watchdog"));

    // One that left nothing at all.
    let next = Begin {
        trace: [0; Trace::WORDS],
        ..node.next(ResetCause::Software)
    };
    let text = next.start().run().ask("crash");
    assert!(text.starts_with("restart after 0s v1/"), "{text}");
}

#[test]
fn an_application_that_stops_is_named() {
    let started = Begin::on(blank_chip()).start();
    let Boot::Normal(node) = &started.boot else {
        panic!("it did not start normally");
    };
    let beat = node.add_beat().unwrap();
    let mut node = started.run();
    node.executor.advance(secs(25));
    assert!(!node.chip.watchdog_bites());
    node.executor.advance(secs(10));
    assert!(node.chip.watchdog_bites());
    let text = node.next(ResetCause::Watchdog).start().run().ask("crash");
    assert!(text.contains(" in application "), "{text}");
    drop(beat);
}

/// Everything that is secret is in the node, and none of it in what a crash leaves.
#[test]
fn no_secret_gets_into_a_crash_record_or_an_event() {
    const SECRETS: [&str; 2] = ["old one", "guest-secret"];
    let mut node = Begin {
        config: amigo_core::NodeConfig {
            settings: &[SettingOf::GuestPassword(IdentitySlot::Endpoint, SECRETS[1])],
            ..WITH_FREQUENCY
        },
        ..Begin::on(lived_in())
    }
    .start()
    .run();
    node.ask("password another-secret");
    node.executor.advance(secs(20));
    node.chip.panics("fixed");
    let node = node.next(ResetCause::Software).start().run();
    let keys: Vec<Vec<u8>> = restart(&mut node.flash.borrow().clone(), |node| {
        let keys = node.boot.keys.iter().flatten();
        keys.map(|keys| keys.public().0.to_vec()).collect()
    });
    let area = node.chip.state.borrow().crash.0;
    let in_memory: Vec<u8> = area.iter().flat_map(|word| word.to_le_bytes()).collect();
    let flash = node.flash.borrow();
    for place in [&in_memory[..], part(&flash, DIAGNOSTICS)] {
        let secrets = SECRETS.map(str::as_bytes).into_iter();
        let others = [&b"another-secret"[..]].into_iter();
        for secret in secrets.chain(others).chain(keys.iter().map(Vec::as_slice)) {
            assert!(!place.windows(secret.len()).any(|window| window == secret));
        }
    }
}

/// A power cut at each step of saving a crash. The next start finds all settings, and the older
/// crash or the newer one.
#[test]
fn a_power_cut_while_a_crash_is_saved_loses_no_settings() {
    let next = crash_until(1, Begin::on(lived_in()));
    let before = contents(&next.flash);
    let begin = |flash: MockFlash| Begin {
        kept: next.kept,
        crash: next.crash.clone(),
        trace: next.trace,
        cause: next.cause,
        ..Begin::on(flash)
    };
    let steps = {
        let started = begin(next.flash.clone()).start();
        started.flash.borrow().stats().steps - next.flash.stats().steps
    };
    assert!(steps > 10);
    for step in 0..steps {
        let mut flash = next.flash.clone();
        flash.cut_power_at(amigo_flash_mock::Cut::Step(step));
        let started = begin(flash).start();
        let mut flash = started.flash.borrow().clone();
        flash.power_on();
        assert_eq!(contents(&flash), before, "step {step}");
        let after = Begin::on(flash).start();
        assert!(!is_safe(&after) && !report(&after).storage.diagnostics_failed);
    }
}

// ---- Events ----

#[test]
fn events_keep_the_newest_and_whole_lines() {
    let mut log = EventLog::default();
    assert_eq!(log.text(EpochSecs(5)), "-none-");
    for second in 0..20 {
        let row = log.add(EpochSecs(1000 + second), Happened::SafeMode(second as u8));
        assert_eq!(u32::from(row), second % 8);
    }
    let text = log.text(EpochSecs(1020));
    assert!(text.starts_with("1s ago: safe mode, 19 crashes\n2s ago: safe mode, 18 crashes\n"));
    assert!(text.len() <= 159 && text.ends_with(" crashes"), "{text}");
}

#[test]
fn events_tell_of_starts_after_a_restart() {
    let mut node = Begin::on(blank_chip()).start().run();
    node.executor.advance(secs(10));
    let mut node = node.next(ResetCause::Usb).start().run();
    node.executor.advance(secs(10));
    let text = node.ask("events");
    let whats: Vec<_> = text
        .lines()
        .map(|line| line.split_once(": ").unwrap().1)
        .collect();
    assert_eq!(whats, ["restart", "power on"]);
}

// ---- A day with crashes ----

/// Of one day: starts, and what was written to the small store of crashes and to all stores.
#[derive(Debug, Default)]
struct Wear {
    starts: u32,
    in_safe_mode: Duration,
    waited: Duration,
    diagnostics_erased: u32,
    erased: u32,
    writes: u64,
    bytes: u64,
}

fn erased(flash: &MockFlash, range: &std::ops::Range<u32>) -> u32 {
    let sectors = range.start as usize / SECTOR_SIZE..range.end as usize / SECTOR_SIZE;
    flash.erase_counts()[sectors].iter().sum()
}

/// Crashes `after` so long in normal mode, and in safe mode only if `also_safe`.
fn a_day(after: Duration, also_safe: bool) -> Wear {
    let mut next = Begin::on(on_air());
    let first = next.flash.clone();
    let (mut wear, mut left) = (Wear::default(), DAY.as_micros());
    while left > 0 {
        let started = next.start();
        wear.starts += 1;
        let waited = started.time.now().since(Instant::from_micros(1_000_000));
        wear.waited += waited;
        left = left.saturating_sub(waited.as_micros());
        let is_safe = is_safe(&started);
        let mut node = started.run();
        // It can be administered whenever it does not crash at once.
        assert!(node.ask("ver").contains("1"));
        let chip = node.chip.clone();
        let from = node.executor.time.now();
        let run = if is_safe && !also_safe {
            Duration::from_micros(left)
        } else {
            Duration::from_micros(after.as_micros().min(left))
        };
        let restarts = node
            .executor
            .advance_until(run, || chip.restarted().is_some());
        let ran = node.executor.time.now().since(from);
        if is_safe {
            wear.in_safe_mode += ran;
        }
        left = left.saturating_sub(ran.as_micros());
        if !restarts {
            node.chip.panics("always");
        }
        next = node.next(ResetCause::Software);
    }
    let flash = &next.flash;
    wear.diagnostics_erased = erased(flash, &DIAGNOSTICS) - erased(&first, &DIAGNOSTICS);
    wear.erased = erased(flash, &node::ALL) - erased(&first, &node::ALL);
    wear.writes = flash.stats().writes - first.stats().writes;
    wear.bytes = flash.stats().bytes_written - first.stats().bytes_written;
    println!("crash after {after:?}, also in safe mode: {also_safe}: {wear:?}");
    assert_eq!(contents(flash), contents(&first));
    wear
}

#[test]
fn application_that_always_panics_leaves_the_node_reachable_for_a_day() {
    let wear = a_day(secs(1), false);
    // Three crashes lead to safe mode, and a normal try after 6, 12 and 18 hours leads back to it.
    assert_eq!(wear.starts, 4 + 3 * 2, "{wear:?}");
    assert!(
        wear.in_safe_mode >= Duration::from_secs(23 * 60 * 60),
        "{wear:?}"
    );
    assert_eq!(wear.waited, Duration::ZERO);
}

#[test]
fn node_that_always_crashes_waits_between_starts() {
    let wear = a_day(secs(1), true);
    assert!(wear.starts <= 160, "{wear:?}");
    assert!(wear.waited >= Duration::from_secs(23 * 60 * 60), "{wear:?}");
    assert!(LONGEST_WAIT <= HEALTHY_AFTER);
}

/// The worst for the flash: each crash comes just after the ones before were forgotten.
#[test]
fn crashes_all_day_wear_the_flash_very_little() {
    let wear = a_day(secs(11 * 60), true);
    assert_eq!(wear.in_safe_mode, Duration::ZERO);
    // A sector can be erased 100,000 times. This is for the whole store, which takes turns.
    assert!(wear.diagnostics_erased <= 10, "{wear:?}");
    assert!(wear.erased <= 20, "{wear:?}");
}
