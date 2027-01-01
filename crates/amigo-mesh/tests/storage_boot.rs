//! Starting a node: what is loaded, what is repaired, and what takes the place of what is lost.

mod storage_common;

use amigo_core::event::RecordKey;
use amigo_core::settings::*;
use amigo_core::*;
use amigo_flash_mock::{Fault, MockFlash, Operation};
use amigo_mesh::storage::decide::{Contents, Event, Kind, Read};
use amigo_mesh::storage::flash::FlashError;
use amigo_mesh::storage::reading::read_record;
use amigo_mesh::storage::record::*;
use amigo_mesh::storage::saver::{Report, ResetForm};
use amigo_mesh::storage::store::{Loaded, StoreError};
use amigo_proto::{PublicKey, SharedSecret};
use storage_common::node::*;
use storage_common::{Random, fail_reads_after, fail_some_reads, seeds};

const DAY: u32 = 24 * 60 * 60;
const BLOCK: u32 = 600;

// ---- Reading one record: one test for each row ----

const SETTINGS: Key = Key::Core(RecordKey::Settings);

fn read(
    loaded: Result<Loaded<'_>, StoreError<FlashError<()>>>,
    contents: Contents,
    format: Option<FormatRecord>,
) -> Read<u8> {
    read_record(SETTINGS, loaded, contents, format, |bytes| match bytes {
        [1, value] => Read::Found {
            value: *value,
            rev: 7,
        },
        [2, ..] => Read::Failed,
        _ => Read::Corrupt,
    })
}

fn knows(known: KnownKinds) -> Option<FormatRecord> {
    Some(FormatRecord { known })
}

#[test]
fn reading_row_driver_error_is_failed() {
    for contents in [Contents::Used, Contents::Blank, Contents::Failed] {
        let error = Err(StoreError::Flash(FlashError::Driver(())));
        assert_eq!(read(error, contents, None), Read::Failed);
    }
    // The probe could not read it.
    let missing = Ok(Loaded::NeverWritten);
    assert_eq!(read(missing, Contents::Failed, None), Read::Failed);
}

#[test]
fn reading_row_newer_too_long_or_library_error_is_failed() {
    let used = Contents::Used;
    assert_eq!(read(Ok(Loaded::Found(&[2, 0])), used, None), Read::Failed);
    let newer = Err(StoreError::Newer { needed: 5000 });
    assert_eq!(read(newer, used, None), Read::Failed);
    assert_eq!(read(Err(StoreError::Library), used, None), Read::Failed);
}

#[test]
fn reading_row_blank_store_is_empty() {
    let missing = Ok(Loaded::NeverWritten);
    assert_eq!(read(missing, Contents::Blank, None), Read::Empty);
}

#[test]
fn reading_row_good_value_is_found() {
    let good = Read::Found { value: 9, rev: 7 };
    // Without a format, and with one that does not know it.
    for format in [None, knows(KnownKinds::default())] {
        let loaded = Ok(Loaded::Found(&[1, 9]));
        assert_eq!(read(loaded, Contents::Used, format), good);
    }
}

#[test]
fn reading_row_wrong_value_is_corrupt() {
    let loaded = Ok(Loaded::Found(&[3]));
    assert_eq!(read(loaded, Contents::Used, None), Read::Corrupt);
}

#[test]
fn reading_row_kind_unknown_to_the_store_is_empty() {
    let format = knows(KnownKinds::default().with(Key::Core(RecordKey::Access)));
    let missing = Ok(Loaded::NeverWritten);
    assert_eq!(read(missing, Contents::Used, format), Read::Empty);
}

#[test]
fn reading_row_missing_value_is_corrupt() {
    let format = knows(KnownKinds::default().with(SETTINGS));
    for format in [None, format] {
        for loaded in [Loaded::NeverWritten, Loaded::Lost] {
            assert_eq!(read(Ok(loaded), Contents::Used, format), Read::Corrupt);
        }
    }
}

// ---- Ordinary starts ----

#[test]
fn a_new_node_gets_everything_and_keeps_it() {
    let mut flash = blank_chip();
    let first = start(&mut flash, &Start::default(), |node| {
        assert!(node.report.first_start && !node.report.safe_mode && !node.report.unsaved);
        assert!(node.report.lost.is_empty());
        assert!(node.boot.settings.access.stock_admin);
        assert_eq!(node.boot.clock_mark.time, BUILD_TIME);
        assert!(node.boot.random && !node.boot.signers_lost);
        node.state()
    });
    assert!(first.keys[0].is_some() && first.keys[1].is_none());
    let steps = flash.stats().steps;
    restart(&mut flash, |node| {
        assert_eq!(node.report, Report::default());
        assert_eq!(node.state(), first);
    });
    assert_eq!(flash.stats().steps, steps, "nothing to repair");
}

#[test]
fn everything_comes_back() {
    let mut flash = lived_in();
    let steps = flash.stats().steps;
    restart(&mut flash, |node| {
        let state = node.state();
        assert_eq!(node.report, Report::default());
        assert_eq!(state.clients[0].as_ref().unwrap().key, client(0x41, 3).key);
        assert_eq!(state.channels[1], Some(channel(0x51, "Example")));
        assert_eq!(state.region_meta.default, Some(RegionId(1)));
        assert_eq!(state.signers.rows[0], Some(signer(0x61, 5)));
        assert!(state.contacts[0].is_some());
        assert_eq!(node.name(0, &contact(0x31, 0).key).unwrap().0, b"Example");
        assert!(state.settings.access.passwords[0].admin.is_some());
    });
    assert_eq!(flash.stats().steps, steps);
}

#[test]
fn two_identities_start_with_different_bytes() {
    let with = Start {
        config: TWO_IDENTITIES,
        ..Start::default()
    };
    for _ in 0..40 {
        start(&mut blank_chip(), &with, |node| {
            let [Some(endpoint), Some(relay)] = &node.boot.keys else {
                panic!("an identity is missing");
            };
            let hashes = [endpoint, relay].map(|keys| keys.public().node_hash());
            assert_ne!(hashes[0], hashes[1]);
        });
    }
}

/// A relay that is turned on later gets its identity without an event.
#[test]
fn an_identity_that_was_never_needed_is_not_lost() {
    let mut flash = lived_in();
    let with = Start {
        config: NodeConfig {
            settings: &[],
            ..TWO_IDENTITIES
        },
        ..Start::default()
    };
    start(&mut flash, &with, |node| {
        assert!(node.report.lost.is_empty());
        assert!(node.boot.keys[0].is_some());
        node.set(SettingOf::Relay(RelayMode::On));
        node.save(RecordKey::Settings).unwrap();
    });
    start(&mut flash, &with, |node| {
        assert!(node.report.lost.is_empty());
        assert!(node.boot.keys[1].is_some());
    });
    start(&mut flash, &with, |node| {
        assert_eq!(node.report, Report::default());
        assert!(node.boot.keys[1].is_some());
    });
}

static CHANNELS: [amigo_core::config::CodeChannel; 1] = [amigo_core::config::CodeChannel {
    name: "Example",
    secret: SharedSecret([0x51; 32]),
    key_len: ChannelKeyLen::Bytes32,
}];

const COMPILED: NodeConfig = NodeConfig {
    settings: &[
        SettingOf::AdminPassword(IdentitySlot::Endpoint, "compiled"),
        SettingOf::Name(IdentitySlot::Endpoint, "Compiled"),
        // Not allowed: refused, and counted.
        SettingOf::FloodMax(1000),
    ],
    channels: &CHANNELS,
    ..CONFIG
};

#[test]
fn a_new_node_gets_what_is_in_the_code() {
    let mut flash = blank_chip();
    let with = Start {
        config: COMPILED,
        ..Start::default()
    };
    start(&mut flash, &with, |node| {
        assert_eq!(node.report.refused, 1);
        let state = node.state();
        assert_eq!(state.settings.identities[0].name.as_str(), "Compiled");
        assert!(state.settings.access.passwords[0].admin.is_some());
        assert_eq!(state.channels[0], Some(channel(0x51, "Example")));
        node.set(SettingOf::Name(IdentitySlot::Endpoint, "Mine"));
        node.save(RecordKey::Settings).unwrap();
    });
    start(&mut flash, &with, |node| {
        let state = node.state();
        assert_eq!(state.settings.identities[0].name.as_str(), "Mine");
        assert_eq!(state.channels[0], Some(channel(0x51, "Example")));
    });
}

#[test]
fn without_noise_no_identity_is_created() {
    let mut flash = blank_chip();
    let with = Start {
        noise: false,
        ..Start::default()
    };
    for _ in 0..2 {
        start(&mut flash, &with, |node| {
            assert!(!node.boot.random);
            assert_eq!(node.boot.keys, [None, None]);
        });
    }
    restart(&mut flash, |node| assert!(node.boot.keys[0].is_some()));
}

// ---- One copy is damaged ----

/// Changes one record, and returns what the node has then.
fn change(node: &mut Node<'_>, key: RecordKey) -> State {
    let now = EpochSecs(BUILD_TIME.0 + 500);
    match key {
        RecordKey::Identity(slot) => {
            let private = std::array::from_fn(|i| if i < 32 { 0x50 } else { 0x61 });
            node.boot.keys[slot as usize] = IdentityKeys::from_private(&private).ok();
        }
        RecordKey::Settings => node.set(SettingOf::Name(IdentitySlot::Endpoint, "Second")),
        RecordKey::Access => {
            node.set(SettingOf::AdminPassword(IdentitySlot::Endpoint, "new one"));
        }
        RecordKey::Regions => node.core.tables().region_meta.default = Some(RegionId(2)),
        RecordKey::Channels => node.core.tables().channels[1] = Some(channel(0x52, "Other")),
        RecordKey::Signers => node.core.tables().signers.rows[0] = Some(signer(0x61, 6)),
        RecordKey::ClockMark => node.boot.clock_mark.time = EpochSecs(BUILD_TIME.0 + 1200),
        RecordKey::Client(row) => node.put_client(row.0, None),
        RecordKey::Replay => {
            let mut one = client(0x41, 3);
            (one.last_command, one.last_request) = (now, now);
            node.put_client(0, Some(one));
        }
        _ => panic!("not in the core areas"),
    }
    node.save(key).unwrap();
    node.state()
}

/// Every kind of record.
fn kinds() -> Vec<RecordKey> {
    let mut kinds = ALL_SINGLE.to_vec();
    kinds.push(RecordKey::Client(ClientRow(1)));
    let found: Vec<Kind> = kinds
        .iter()
        .map(|key| Key::Core(*key).kind().unwrap())
        .collect();
    assert!(Kind::ALL.iter().all(|kind| found.contains(kind)));
    kinds
}

/// The identity changes the secrets, and an uncertain clock goes on by one block.
fn assert_same(mut found: State, expected: &State) {
    assert!(found.clock.time >= expected.clock.time);
    assert!(found.clock.time.0 <= expected.clock.time.0 + BLOCK);
    found.clock = expected.clock;
    assert_eq!(found, *expected);
}

fn damaged_newest_uses_other(area: std::ops::Range<u32>) {
    for key in kinds() {
        let mut flash = lived_in();
        let before = flash.clone();
        let new = restart(&mut flash, |node| change(node, key));
        damage_newest(&mut flash, &before, area.clone());
        let repaired = restart(&mut flash, |node| {
            assert!(!node.report.safe_mode && node.report.lost.is_empty());
            assert_same(node.state(), &new);
            node.state()
        });
        let steps = flash.stats().steps;
        restart(&mut flash, |node| {
            assert_eq!(node.report, Report::default());
            assert_eq!(node.state(), repaired);
        });
        assert_eq!(flash.stats().steps, steps, "{key:?} was not repaired");
    }
}

#[test]
fn damaged_newest_core_a_uses_core_b() {
    damaged_newest_uses_other(CORE_A);
}

#[test]
fn damaged_newest_core_b_uses_core_a() {
    damaged_newest_uses_other(CORE_B);
}

/// If the newest copies in both areas are damaged, and older ones are still there, nothing shows
/// that they are old. That takes two separate faults within one page.
#[test]
fn both_newest_damaged_is_documented_limit() {
    let mut flash = lived_in();
    let old = restart(&mut flash, |node| node.state());
    let before = flash.clone();
    restart(&mut flash, |node| change(node, RecordKey::Signers));
    damage_newest(&mut flash, &before, CORE_A);
    damage_newest(&mut flash, &before, CORE_B);
    restart(&mut flash, |node| assert_eq!(node.state(), old));
}

#[test]
fn erased_core_a_is_not_first_start() {
    for area in [CORE_A, CORE_B] {
        let mut flash = lived_in();
        let old = restart(&mut flash, |node| node.state());
        flash.blank(area.clone());
        let repaired = restart(&mut flash, |node| {
            assert!(!node.report.first_start && !node.report.safe_mode);
            assert!(node.report.lost.is_empty());
            let other = node.report.repaired[usize::from(area == CORE_A)];
            assert_eq!(other, 0);
            // All single records but the relay's identity, and two clients.
            let count = ALL_SINGLE.len() as u8 + 2;
            assert_eq!(node.report.repaired.iter().sum::<u8>(), count);
            assert_same(node.state(), &old);
            node.state()
        });
        let steps = flash.stats().steps;
        restart(&mut flash, |node| {
            assert_eq!(node.report, Report::default());
            assert_eq!(node.state(), repaired);
        });
        assert_eq!(flash.stats().steps, steps, "the format is there again");
    }
}

/// A format that names an identity by mistake is corrected. Otherwise each start would report it
/// as lost.
#[test]
fn a_wrong_format_is_corrected() {
    let mut flash = lived_in();
    let bytes = read_raw(&mut flash, CORE_B, Key::Format).unwrap();
    let Read::Found { value, rev } = read_format(&bytes) else {
        panic!("no format");
    };
    let known = value.known.with(Key::Core(RELAY));
    let mut buffer = [0; 64];
    let bytes = encode_format(&FormatRecord { known }, rev, &mut buffer).unwrap();
    with_store(&mut flash, CORE_B, |store| {
        let key = Key::Format.number();
        let _ = embassy_futures::block_on(store.save(key, bytes, &mut [0; 3100])).unwrap();
    });
    for _ in 0..2 {
        restart(&mut flash, |node| {
            assert_eq!(node.report, Report::default());
        });
    }
}

/// An older value must never win again, whenever it reappears.
#[test]
fn saves_get_a_higher_revision_than_any_copy() {
    let mut flash = lived_in();
    let far = 1000;
    let settings = Settings::new(Rules::new(&CONFIG, true));
    let mut buffer = [0; 1024];
    let bytes = encode_settings(&settings, far, &mut buffer).unwrap();
    write_raw(&mut flash, GOOD, RecordKey::Settings, bytes);
    restart(&mut flash, |node| {
        // The last known good copy is not used, but counts.
        assert_eq!(node.state().settings.identities[0].name.as_str(), "First");
        node.save(RecordKey::Settings).unwrap();
    });
    for area in [CORE_A, CORE_B] {
        let saved = read_raw(&mut flash, area, Key::Core(RecordKey::Settings)).unwrap();
        let Read::Found { rev, .. } = read_settings(&saved, Rules::new(&CONFIG, true)) else {
            panic!("not saved");
        };
        assert!(rev > far);
    }
}

// ---- Both copies are gone ----

const GARBAGE: [u8; 9] = [1, 9, 0, 0, 0, 1, 1, 7, 7];

/// Makes a record unreadable in both core areas.
fn lose(flash: &mut MockFlash, key: RecordKey) {
    for area in [CORE_A, CORE_B] {
        write_raw(flash, area, key, &GARBAGE);
    }
}

#[test]
fn erased_core_a_and_b_restores_from_lkg() {
    let mut flash = lived_in();
    let old = restart(&mut flash, |node| {
        for key in [RecordKey::Settings, RecordKey::Regions, RecordKey::Channels] {
            let now = node.time.now_for_test();
            node.saver.request_last_known_good(now, key).unwrap();
        }
        assert!(
            node.saver
                .request_last_known_good(node.time.now_for_test(), ENDPOINT)
                .is_err()
        );
        node.flush();
        node.state()
    });
    flash.blank(CORE_A);
    flash.blank(CORE_B);
    let after = restart(&mut flash, |node| {
        assert!(!node.report.first_start && !node.report.safe_mode);
        let used: Vec<_> = node
            .report
            .lost
            .iter()
            .filter(|(_, event)| *event == Event::LastKnownGoodUsed)
            .map(|(key, _)| *key)
            .collect();
        let expected = [
            RecordKey::Access,
            RecordKey::Settings,
            RecordKey::Regions,
            RecordKey::Channels,
        ];
        assert_eq!(used, expected);
        let state = node.state();
        assert_eq!(state.settings, old.settings);
        assert_eq!(state.regions, old.regions);
        assert_eq!(state.region_meta, old.region_meta);
        assert_eq!(state.channels, old.channels);
        // Nothing else has a third copy.
        assert!(state.keys[0].is_some() && state.keys != old.keys);
        assert!(state.clients.iter().all(Option::is_none));
        assert!(node.boot.signers_lost);
        state
    });
    let steps = flash.stats().steps;
    restart(&mut flash, |node| {
        assert_eq!(node.report, Report::default());
        assert_eq!(node.state(), after);
    });
    assert_eq!(flash.stats().steps, steps);
}

#[test]
fn lost_settings_without_a_third_copy_get_defaults() {
    for key in [RecordKey::Settings, RecordKey::Regions, RecordKey::Channels] {
        let mut flash = lived_in();
        let old = restart(&mut flash, |node| node.state());
        lose(&mut flash, key);
        restart(&mut flash, |node| {
            let kind = Key::Core(key).kind().unwrap();
            assert_eq!(node.report.lost.as_slice(), [(key, Event::Lost(kind))]);
            let state = node.state();
            assert_eq!(state.keys, old.keys);
            assert_eq!(state.clients, old.clients);
            match key {
                RecordKey::Settings => {
                    assert_eq!(state.settings.identities[0].name.as_str(), "");
                    assert_eq!(state.settings.access, old.settings.access);
                }
                RecordKey::Regions => assert!(state.regions.iter().all(Option::is_none)),
                _ => assert!(state.channels.iter().all(Option::is_none)),
            }
        });
        restart(&mut flash, |node| assert!(node.report.lost.is_empty()));
    }
}

#[test]
fn lost_passwords_turn_remote_login_off_unless_compiled_in() {
    for (config, login) in [(CONFIG, false), (COMPILED, true)] {
        let mut flash = lived_in();
        lose(&mut flash, RecordKey::Access);
        write_raw(&mut flash, GOOD, RecordKey::Access, &GARBAGE);
        let with = Start {
            config,
            ..Start::default()
        };
        for _ in 0..2 {
            start(&mut flash, &with, |node| {
                let access = &node.boot.settings.access;
                assert_eq!(access.stock_admin, login);
                assert_eq!(access.passwords[0].admin.is_some(), login);
            });
        }
    }
}

/// An old password must not come back from the last known good settings.
#[test]
fn passwords_reach_the_third_copy_at_once() {
    let mut flash = lived_in();
    let new = restart(&mut flash, |node| change(node, RecordKey::Access));
    lose(&mut flash, RecordKey::Access);
    restart(&mut flash, |node| {
        assert_eq!(node.boot.settings.access, new.settings.access);
    });
    // Also if it was not written there before.
    flash.blank(GOOD);
    restart(&mut flash, |_| {});
    lose(&mut flash, RecordKey::Access);
    restart(&mut flash, |node| {
        assert_eq!(node.boot.settings.access, new.settings.access);
    });
}

/// Secrets made with the old key must not stay, and the revision of the new one must not be one
/// that a saved client names.
#[test]
fn a_lost_identity_is_replaced_and_old_secrets_are_dropped() {
    let mut flash = lived_in();
    let old = restart(&mut flash, |node| {
        let mut one = client(0x41, 3);
        one.secret = Some(SharedSecret([0x77; 32]));
        node.put_client(0, Some(one));
        node.save(RecordKey::Client(ClientRow(0))).unwrap();
        node.state()
    });
    restart(&mut flash, |node| assert_eq!(node.state(), old));
    // Nothing tells the revision of the old one any more.
    for area in [CORE_A, CORE_B] {
        write_raw(&mut flash, area, ENDPOINT, &[1]);
    }
    let new = restart(&mut flash, |node| {
        let lost = [(ENDPOINT, Event::Lost(Kind::Identity))];
        assert_eq!(node.report.lost.as_slice(), lost);
        assert!(node.boot.keys[0].is_some() && node.boot.keys != old.keys);
        assert_eq!(node.boot.settings, old.settings);
        let client = node.state().clients[0].clone().unwrap();
        assert_eq!(client.permissions, Permissions(3));
        assert_eq!(client.secret, None);
        node.state()
    });
    restart(&mut flash, |node| assert_eq!(node.state(), new));
}

/// The client is the only one that still knows the revision, which is the lowest there is.
#[test]
fn a_new_identity_avoids_the_revision_that_clients_name() {
    let mut flash = blank_chip();
    restart(&mut flash, |node| {
        let mut one = client(0x41, 3);
        one.secret = Some(SharedSecret([0x77; 32]));
        node.put_client(0, Some(one));
        node.save(RecordKey::Client(ClientRow(0))).unwrap();
    });
    for area in [CORE_A, CORE_B] {
        write_raw(&mut flash, area, ENDPOINT, &[1]);
    }
    for _ in 0..2 {
        restart(&mut flash, |node| {
            assert!(node.boot.keys[0].is_some());
            assert_eq!(node.state().clients[0].as_ref().unwrap().secret, None);
        });
    }
}

#[test]
fn only_the_lost_identity_is_replaced() {
    let with = Start {
        config: TWO_IDENTITIES,
        ..Start::default()
    };
    let mut flash = blank_chip();
    let old = start(&mut flash, &with, |node| node.state());
    lose(&mut flash, RELAY);
    start(&mut flash, &with, |node| {
        assert_eq!(node.boot.keys[0], old.keys[0]);
        assert!(node.boot.keys[1].is_some());
        assert_ne!(node.boot.keys[1], old.keys[1]);
    });
}

/// A key that starts with `00` or `FF`, or that does not belong to its private key.
#[test]
fn a_damaged_identity_is_never_used() {
    let mut flash = lived_in();
    let old = restart(&mut flash, |node| node.state());
    let good = read_raw(&mut flash, CORE_A, Key::Core(ENDPOINT)).unwrap();
    for at in 7..good.len() - 8 {
        let mut bytes = good.clone();
        bytes[at] ^= 0x10;
        let mut flash = flash.clone();
        write_raw(&mut flash, CORE_A, ENDPOINT, &bytes);
        restart(&mut flash, |node| {
            let time_or_length = node.boot.keys[0].is_none();
            assert!(!time_or_length || node.report.safe_mode);
            // The second half of the private key does not show in the public one. Only the
            // checksum of the store protects it.
            if let Some(keys) = &node.boot.keys[0] {
                let old = old.keys[0].as_ref().unwrap();
                assert_eq!(keys.public(), old.public(), "byte {at}");
            }
        });
    }
}

/// Commands are refused up to the floor. Old ones have numbers up to the time at most.
#[test]
fn signers_lost_then_same_key_added_refuses_old_command() {
    let old_number = BUILD_TIME.0 + 600;
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        node.boot.clock_mark.time = EpochSecs(BUILD_TIME.0 + 1200);
        node.save(RecordKey::ClockMark).unwrap();
        node.core.tables().signers.rows[0] = Some(signer(0x61, old_number));
        node.save(RecordKey::Signers).unwrap();
    });
    lose(&mut flash, RecordKey::Signers);
    let floor = restart(&mut flash, |node| {
        assert!(node.boot.signers_lost);
        let signers = node.core.tables().signers;
        assert_eq!(signers.rows, SignerList::EMPTY.rows);
        assert!(signers.floor > old_number);
        // The operator adds the same key again. It starts from the floor.
        signers.rows[0] = Some(signer(0x61, signers.floor));
        let floor = signers.floor;
        node.save(RecordKey::Signers).unwrap();
        floor
    });
    restart(&mut flash, |node| {
        assert!(!node.boot.signers_lost);
        let signers = node.core.tables().signers;
        assert_eq!(signers.floor, floor);
        assert!(signers.rows[0].unwrap().last_number > old_number);
    });
}

#[test]
fn a_lost_clock_mark_is_estimated_above_everything_known() {
    let heard = BUILD_TIME.0 + 5000;
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        node.put_contact(1, Some(contact(0x32, heard)));
        node.save(RecordKey::Contact(ContactRow(1))).unwrap();
    });
    lose(&mut flash, RecordKey::ClockMark);
    let later = Start {
        time: Some(EpochSecs(heard + 100)),
        ..Start::default()
    };
    for (with, known) in [(Start::default(), heard), (later, heard + 100)] {
        let mut flash = flash.clone();
        start(&mut flash, &with, |node| {
            let lost = [(RecordKey::ClockMark, Event::Lost(Kind::ClockMark))];
            assert_eq!(node.report.lost.as_slice(), lost);
            assert_eq!(node.boot.clock_mark.time, EpochSecs(known + DAY));
        });
        restart(&mut flash, |node| {
            assert_eq!(node.boot.clock_mark.time, EpochSecs(known + DAY));
        });
    }
}

#[test]
fn lost_clients_are_absent_and_lost_times_are_zero() {
    let mut flash = lived_in();
    restart(&mut flash, |node| change(node, RecordKey::Replay));
    lose(&mut flash, RecordKey::Client(ClientRow(1)));
    lose(&mut flash, RecordKey::Replay);
    restart(&mut flash, |node| {
        let lost = [(RecordKey::Replay, Event::Lost(Kind::Replay))];
        assert_eq!(node.report.lost.as_slice(), lost);
        let clients = node.state().clients;
        assert_eq!(clients[0].as_ref().unwrap().last_command, EpochSecs(0));
        assert!(clients[1].is_none());
    });
}

/// The core finds contradictions that no single field shows.
#[test]
fn regions_that_the_core_refuses_are_damaged() {
    let mut flash = lived_in();
    let old = restart(&mut flash, |node| node.state());
    // Each is the parent of the other.
    let mut rows = [region(1, "north"), region(2, "south")];
    rows[0].parent = RegionId(2);
    rows[1].parent = RegionId(1);
    let mut buffer = [0; 256];
    let meta = RegionMeta {
        next_id: 3,
        ..RegionMeta::EMPTY
    };
    let bytes = encode_regions(&meta, &rows.map(Some), 50, &mut buffer).unwrap();
    assert!(matches!(read_regions(bytes), Read::Found { .. }));
    write_raw(&mut flash, CORE_A, RecordKey::Regions, bytes);
    restart(&mut flash, |node| {
        assert_eq!(node.report.repaired, [1, 0]);
        assert_eq!(node.state(), old);
    });
}

// ---- Something cannot be read ----

/// Nothing is written in the core areas and the last known good settings, and no identity is made.
fn assert_safe_mode(flash: &mut MockFlash, with: &Start, keys: Option<[Option<IdentityKeys>; 2]>) {
    let before = [CORE_A, CORE_B, GOOD].map(|range| part(flash, range).to_vec());
    start(flash, with, |node| {
        assert!(node.report.safe_mode);
        assert_eq!(node.boot.keys, keys.unwrap_or([None, None]));
        // Later too.
        for key in ALL_SINGLE {
            let refused = Err(amigo_core::event::PersistError::Refused);
            assert_eq!(node.save(key), refused);
        }
        assert!(node.saver.fault().is_some());
    });
    let after = [CORE_A, CORE_B, GOOD].map(|range| part(flash, range).to_vec());
    assert!(after == before, "written in safe mode");
}

#[test]
fn read_error_leads_to_safe_mode_and_no_write() {
    let flash = lived_in();
    let old = restart(&mut flash.clone(), |node| node.state());
    for area in [CORE_A, CORE_B] {
        for sector in area.step_by(4096) {
            let mut flash = flash.clone();
            fail(&mut flash, Operation::Read, sector..sector + 4096);
            assert_safe_mode(&mut flash, &Start::default(), Some(old.keys.clone()));
            // The other area has the best that there is.
            start(&mut flash, &Start::default(), |node| {
                assert_same(node.state(), &old);
            });
            // When it can be read again, nothing is missing.
            flash.clear_faults();
            restart(&mut flash, |node| {
                assert_eq!(node.report, Report::default());
                assert_eq!(node.state(), old);
            });
        }
    }
}

#[test]
fn no_identity_is_created_while_a_copy_cannot_be_read() {
    for failed in [CORE_A, CORE_B, GOOD] {
        // A blank chip.
        let mut flash = blank_chip();
        fail(&mut flash, Operation::Read, failed.clone());
        assert_safe_mode(&mut flash, &Start::default(), None);

        // The identity is damaged where it can be read.
        let mut flash = lived_in();
        for area in [CORE_A, CORE_B] {
            write_raw(&mut flash, area, ENDPOINT, &GARBAGE);
        }
        fail(&mut flash, Operation::Read, failed);
        assert_safe_mode(&mut flash, &Start::default(), None);
    }
}

#[test]
fn records_of_newer_firmware_are_not_overwritten() {
    let mut flash = lived_in();
    let old = restart(&mut flash, |node| node.state());
    for key in [ENDPOINT, RecordKey::Settings, RecordKey::Signers] {
        let mut flash = flash.clone();
        let mut newer = read_raw(&mut flash, CORE_A, Key::Core(key)).unwrap();
        newer[0] = 200;
        write_raw(&mut flash, CORE_A, key, &newer);
        assert_safe_mode(&mut flash, &Start::default(), Some(old.keys.clone()));
    }
}

/// Three tries with pauses, as at any other time.
#[test]
fn a_passing_read_error_changes_nothing() {
    let old = restart(&mut lived_in(), |node| node.state());
    for times in 1..=2 {
        for area in [CORE_A, CORE_B, GOOD, CONTACT, DIAGNOSTICS] {
            let mut flash = lived_in();
            flash.inject(Fault {
                operation: Operation::Read,
                range: area,
                times: Some(times),
            });
            restart(&mut flash, |node| {
                assert_eq!(node.report, Report::default());
                assert_eq!(node.state().contacts, old.contacts);
                assert_eq!(node.state().settings, old.settings);
            });
        }
    }
}

/// Whichever read it is.
#[test]
fn two_read_errors_in_a_row_change_nothing() {
    let flash = lived_in();
    let old = restart(&mut flash.clone(), |node| node.state());
    let reads = {
        let mut flash = flash.clone();
        let reads = flash.stats().reads;
        restart(&mut flash, |_| {});
        flash.stats().reads - reads
    };
    for good in 0..reads {
        let mut flash = flash.clone();
        fail_some_reads(good, 2, || {
            restart(&mut flash, |node| {
                assert_eq!(node.report, Report::default(), "read {good}");
                assert_eq!(node.state(), old, "read {good}");
            });
        });
    }
}

/// Then it could be that the node had one.
#[test]
fn a_needed_identity_waits_until_everything_can_be_read() {
    let with = Start {
        config: TWO_IDENTITIES,
        ..Start::default()
    };
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        node.boot.settings.relay = RelayMode::On;
        node.save(RecordKey::Settings).unwrap();
    });
    fail(&mut flash, Operation::Read, GOOD);
    start(&mut flash, &with, |node| {
        assert!(node.report.safe_mode);
        assert!(node.boot.keys[0].is_some() && node.boot.keys[1].is_none());
        assert!(node.save(RELAY).is_err());
    });
    flash.clear_faults();
    start(&mut flash, &with, |node| {
        assert!(!node.report.safe_mode && node.boot.keys[1].is_some());
    });
}

/// Most nodes never need the third copy.
#[test]
fn an_unreadable_third_copy_does_not_stop_the_node() {
    let mut flash = lived_in();
    fail(&mut flash, Operation::Read, GOOD);
    let before = part(&flash, GOOD).to_vec();
    restart(&mut flash, |node| {
        assert!(!node.report.safe_mode);
        change(node, RecordKey::Settings);
    });
    assert!(part(&flash, GOOD) == before);
}

#[test]
fn unreadable_contacts_are_left_alone() {
    let mut flash = lived_in();
    let old = restart(&mut flash, |node| node.state());
    fail(&mut flash, Operation::Read, CONTACT);
    let before = part(&flash, CONTACT).to_vec();
    restart(&mut flash, |node| {
        assert!(node.report.contacts_failed && !node.report.safe_mode);
        assert_eq!(node.state().settings, old.settings);
        let saved = node.save(RecordKey::Contact(ContactRow(0)));
        assert_eq!(saved, Err(amigo_core::event::PersistError::Refused));
        // The rest can be saved.
        node.save(RecordKey::Settings).unwrap();
    });
    assert!(part(&flash, CONTACT) == before);
}

/// What was read at first and cannot be read a moment later stops all writes too.
#[test]
fn a_copy_that_fails_while_starting_is_noticed() {
    let mut flash = lived_in();
    let keys = restart(&mut flash, |node| node.boot.keys.clone());
    // One copy has to be repaired, so that there is something to write.
    flash.blank(CORE_B);
    let reads = {
        let reads = flash.stats().reads;
        let mut flash = flash.clone();
        restart(&mut flash, |_| {});
        flash.stats().reads - reads
    };
    for from in (0..reads).step_by(7) {
        let mut flash = flash.clone();
        fail_reads_after(from, || {
            start(&mut flash, &Start::default(), |node| {
                let found = &node.boot.keys;
                assert!(*found == keys || *found == [None, None], "read {from}");
                assert!(node.report.safe_mode || *found == keys);
            });
        });
        restart(&mut flash, |node| {
            assert_eq!(node.boot.keys, keys, "read {from}");
        });
    }
}

// ---- Clients ----

#[test]
fn revoked_admin_stays_revoked() {
    let admin = PublicKey([0x41; 32]);
    let row = RecordKey::Client(ClientRow(0));
    let mut flash = lived_in();
    let before = flash.clone();
    restart(&mut flash, |node| {
        node.put_client(0, None);
        node.save(row).unwrap();
    });
    let is_gone = |flash: &mut MockFlash| {
        for _ in 0..2 {
            restart(flash, |node| {
                let clients = node.state().clients;
                assert!(clients.iter().flatten().all(|client| client.key != admin));
            });
        }
    };
    is_gone(&mut flash.clone());
    for area in [CORE_A, CORE_B] {
        let mut damaged = flash.clone();
        damage_newest(&mut damaged, &before, area.clone());
        is_gone(&mut damaged);
        let mut erased = flash.clone();
        erased.blank(area);
        is_gone(&mut erased);
    }
}

#[test]
fn a_client_in_two_rows_is_kept_once() {
    let mut flash = lived_in();
    let key = PublicKey([0x41; 32]);
    let replay = EpochSecs(BUILD_TIME.0 + 700);
    restart(&mut flash, |node| {
        // The old row has more rights, and has seen the newest command.
        let mut old = client(0x41, 3);
        old.last_command = replay;
        let mut new = client(0x41, 2);
        new.last_active = EpochSecs(BUILD_TIME.0 + 900);
        node.put_client(0, Some(old));
        node.put_client(3, Some(new));
        node.save(RecordKey::Client(ClientRow(3))).unwrap();
        node.save(RecordKey::Replay).unwrap();
    });
    restart(&mut flash, |node| {
        let clients = node.state().clients;
        assert!(clients[0].is_none());
        let kept = clients[3].as_ref().unwrap();
        assert_eq!((kept.key, kept.permissions), (key, Permissions(2)));
        assert_eq!(kept.last_command, replay);
        // The other row is empty in flash too, or the admin would come back now.
        node.put_client(3, None);
        node.save(RecordKey::Client(ClientRow(3))).unwrap();
    });
    restart(&mut flash, |node| {
        let clients = node.state().clients;
        assert!(clients.iter().flatten().all(|client| client.key != key));
    });
}

#[test]
fn clients_without_a_row_do_not_come_back_when_the_table_grows() {
    let mut flash = lived_in();
    let small = Start {
        clients: 1,
        ..Start::default()
    };
    start(&mut flash, &small, |node| {
        assert_eq!(node.report.without_row, 1);
        assert!(node.state().clients[0].is_some());
    });
    start(&mut flash, &small, |node| {
        assert_eq!(node.report, Report::default());
    });
    restart(&mut flash, |node| {
        assert!(node.state().clients[1].is_none());
    });
}

/// The core carries out a restart only after everything is saved.
#[test]
fn replayed_reboot_is_refused() {
    let mut flash = lived_in();
    let sent = EpochSecs(BUILD_TIME.0 + 42);
    restart(&mut flash, |node| {
        let mut admin = client(0x41, 3);
        admin.last_command = sent;
        node.put_client(0, Some(admin));
        let token = node.token();
        let now = node.time.now_for_test();
        let prompt = amigo_core::event::PersistClass::Prompt;
        node.saver
            .request(now, token, RecordKey::Replay, prompt, None)
            .unwrap();
        node.flush();
        assert_eq!(node.answer(token), Some(Ok(())));
    });
    restart(&mut flash, |node| {
        let clients = node.state().clients;
        // Not newer than this one, so it is not done again.
        assert!(sent <= clients[0].as_ref().unwrap().last_command);
        assert_eq!(clients[1].as_ref().unwrap().last_command, EpochSecs(0));
    });
}

// ---- Contacts ----

#[test]
fn a_contact_in_two_rows_is_kept_once() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        node.put_contact(5, Some(contact(0x31, 500)));
        node.save(RecordKey::Contact(ContactRow(5))).unwrap();
    });
    restart(&mut flash, |node| {
        let contacts = node.state().contacts;
        assert!(contacts[0].is_none());
        assert_eq!(contacts[5].as_ref().unwrap().last_heard, EpochSecs(500));
        node.put_contact(5, None);
        node.save(RecordKey::Contact(ContactRow(5))).unwrap();
    });
    restart(&mut flash, |node| {
        assert!(node.state().contacts.iter().all(Option::is_none));
    });
}

// ---- Clock ----

/// A node that takes its timestamps as the core does: below the saved mark, and after a start
/// without a clock only once the first new mark is saved.
#[test]
fn clock_never_repeats() {
    for seed in 0..seeds(40) {
        let mut random = Random(seed);
        let mut flash = lived_in();
        flash.reseed(seed);
        let mut last_sent = 0;
        let mut kept_clock = None;
        for _ in 0..25 {
            let with = Start {
                time: kept_clock.take(),
                ..Start::default()
            };
            flash.power_on();
            if random.below(3) == 0 {
                let at = random.below(300);
                flash.cut_power_at(amigo_flash_mock::Cut::Step(at));
            }
            let before = flash.clone();
            let minutes = random.below(60) as u32;
            let (sent, clock) = start(&mut flash, &with, |node| {
                let mut mark = node.boot.clock_mark.time.0;
                let cold = node.boot.time.is_none();
                let mut now = node.boot.time.map_or(mark, |(time, _)| time.0);
                let mut reserved = !cold;
                let mut sent = last_sent;
                for _ in 0..minutes {
                    if !reserved || mark < now + BLOCK {
                        node.boot.clock_mark.time = EpochSecs(now + 2 * BLOCK);
                        match node.save(RecordKey::ClockMark) {
                            Ok(()) => {
                                mark = now + 2 * BLOCK;
                                reserved = true;
                            }
                            Err(_) => node.boot.clock_mark.time = EpochSecs(mark),
                        }
                    }
                    if !node.flash.borrow().has_power() {
                        break;
                    }
                    if reserved && now < mark {
                        assert!(now > sent, "seed {seed}: {now} after {sent}");
                        sent = now;
                    }
                    now += 60;
                }
                (sent, now)
            });
            last_sent = sent;
            match random.below(4) {
                // A restart that keeps the clock.
                0 if flash.has_power() => kept_clock = Some(EpochSecs(clock)),
                1 if flash.has_power() => {
                    let area = [CORE_A, CORE_B][random.below(2) as usize].clone();
                    let is_changed = part(&flash, area.clone()) != part(&before, area.clone());
                    if is_changed {
                        damage_newest(&mut flash, &before, area);
                    }
                }
                _ => {}
            }
        }
        assert!(last_sent > BUILD_TIME.0);
    }
}

/// A save may be lost if the copies differ, or if there is only one.
#[test]
fn an_uncertain_clock_starts_one_block_later() {
    let flash = lived_in();
    let mark = EpochSecs(BUILD_TIME.0 + 3000);
    let clock = ClockMark {
        time: mark,
        source: TimeSource::Operator,
    };
    let mut buffer = [0; 64];
    let newer = encode_clock_mark(clock, 100, &mut buffer).unwrap();
    for other in [None, Some(&GARBAGE[..])] {
        for (area, twin) in [(CORE_A, CORE_B), (CORE_B, CORE_A)] {
            let mut flash = flash.clone();
            write_raw(&mut flash, area, RecordKey::ClockMark, newer);
            if let Some(bytes) = other {
                write_raw(&mut flash, twin, RecordKey::ClockMark, bytes);
            }
            // Once, and not again at the next start.
            for _ in 0..2 {
                restart(&mut flash, |node| {
                    let time = node.boot.clock_mark.time;
                    assert_eq!(time, EpochSecs(mark.0 + BLOCK));
                });
            }
        }
    }
}

#[test]
fn a_clock_that_was_set_back_stays_back() {
    let mut flash = lived_in();
    let back = EpochSecs(BUILD_TIME.0 - 1000);
    restart(&mut flash, |node| {
        node.boot.clock_mark.time = back;
        node.save(RecordKey::ClockMark).unwrap();
    });
    restart(&mut flash, |node| {
        assert_eq!(node.boot.clock_mark.time, back);
    });
}

// ---- Factory reset ----

#[test]
fn factory_reset_keeps_identities_or_erases_everything() {
    for form in [ResetForm::KeepIdentities, ResetForm::Everything] {
        let mut flash = lived_in();
        flash.overwrite(OTHER.start + 5000, b"of the application");
        let old = restart(&mut flash, |node| {
            let old = node.state();
            node.reset(form).unwrap();
            // Nothing that was in RAM may be saved now.
            for key in ALL_SINGLE {
                assert!(node.save(key).is_err());
            }
            assert!(node.save(RecordKey::Contact(ContactRow(0))).is_err());
            assert!(node.saver.fault().is_some());
            old
        });
        let empty = part(&flash, CONTACT).iter().chain(part(&flash, OTHER));
        assert!(empty.chain(part(&flash, GOOD)).all(|byte| *byte == 0xFF));
        let keep = form == ResetForm::KeepIdentities;
        let new = restart(&mut flash, |node| {
            assert_eq!(node.report.reset, Some(form));
            assert!(node.report.first_start && node.report.lost.is_empty());
            let state = node.state();
            assert_eq!(state.keys == old.keys, keep);
            assert!(state.keys[0].is_some());
            assert!(state.clients.iter().all(Option::is_none));
            assert!(state.contacts.iter().all(Option::is_none));
            assert!(state.regions.iter().all(Option::is_none));
            assert!(state.settings.access.stock_admin);
            assert_eq!(state.settings, Settings::new(Rules::new(&CONFIG, true)));
            assert!(!node.boot.signers_lost);
            if keep {
                assert!(state.clock.time >= old.clock.time);
                // Commands from before could be sent again.
                assert!(state.signers.floor >= old.clock.time.0);
            }
            node.save(RecordKey::Settings).unwrap();
            state
        });
        restart(&mut flash, |node| {
            assert_eq!(node.report, Report::default());
            assert_eq!(node.state(), new);
        });
    }
}

/// No part of a key or password is left in the chip.
#[test]
fn nothing_secret_is_left_after_erasing_everything() {
    let mut flash = lived_in();
    let keys = read_raw(&mut flash, CORE_A, Key::Core(ENDPOINT)).unwrap();
    let secrets: Vec<&[u8]> = vec![b"old one", &keys[20..40]];
    let has = |flash: &MockFlash| {
        let count = |secret: &[u8]| {
            let parts = flash.bytes().windows(secret.len());
            parts.filter(|part| *part == secret).count()
        };
        secrets.iter().map(|secret| count(secret)).sum::<usize>()
    };
    assert!(has(&flash) > 0);
    restart(&mut flash, |node| {
        node.reset(ResetForm::Everything).unwrap();
    });
    assert_eq!(has(&flash), 0);
}

#[test]
fn a_reset_that_would_lose_an_unreadable_identity_is_refused() {
    let mut flash = lived_in();
    fail(&mut flash, Operation::Read, CORE_A);
    let before = flash.bytes().to_vec();
    restart(&mut flash, |node| {
        assert!(node.reset(ResetForm::KeepIdentities).is_err());
    });
    assert!(flash.bytes() == before);
    // This one does not need to read anything.
    restart(&mut flash, |node| {
        node.reset(ResetForm::Everything).unwrap();
    });
    flash.clear_faults();
    restart(&mut flash, |node| {
        assert_eq!(node.report.reset, Some(ResetForm::Everything));
        assert!(node.boot.keys[0].is_some());
    });
}

/// The next starts go on with it, and nobody can log in before it is done.
#[test]
fn a_reset_that_fails_is_finished_later() {
    let mut flash = lived_in();
    fail(&mut flash, Operation::Erase, CORE_B);
    restart(&mut flash, |node| {
        assert!(node.reset(ResetForm::Everything).is_err());
        assert!(node.save(RecordKey::Settings).is_err());
    });
    for _ in 0..2 {
        restart(&mut flash, |node| {
            assert!(node.report.reset_failed);
            assert_eq!(node.boot.keys, [None, None]);
            assert!(node.save(RecordKey::Settings).is_err());
            assert!(node.saver.fault().is_some());
        });
    }
    flash.clear_faults();
    restart(&mut flash, |node| {
        assert_eq!(node.report.reset, Some(ResetForm::Everything));
        assert!(node.state().clients.iter().all(Option::is_none));
        node.save(RecordKey::Settings).unwrap();
    });
}

// ---- Diagnostics ----

#[test]
fn own_records_come_back_and_the_oldest_row_is_next() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        node.starts.crashes = 3;
        let now = node.time.now_for_test();
        let class = Key::Boot.own_class().unwrap();
        node.saver.request_own(now, Key::Boot, class).unwrap();
        node.flush();
    });
    let event = |row: u8, rev: u32, flash: &mut MockFlash| {
        let event = EventRecord {
            code: 1,
            time: EpochSecs(1),
            detail: 2,
        };
        let mut buffer = [0; 64];
        let bytes = encode_event(&event, rev, &mut buffer).unwrap().to_vec();
        with_store(flash, DIAGNOSTICS, |store| {
            let key = Key::Event(row).number();
            let _ = embassy_futures::block_on(store.save(key, &bytes, &mut [0; 3100])).unwrap();
        });
    };
    for row in 0..3 {
        event(row, 10 + u32::from(row), &mut flash);
    }
    restart(&mut flash, |node| {
        assert_eq!(node.report.starts.crashes, 3);
        assert_eq!(node.report.next_event, 3);
        assert_eq!(node.report.next_crash, 0);
    });
    for row in 3..DIAGNOSTIC_ROWS {
        event(row, 10 + u32::from(row), &mut flash);
    }
    event(0, 50, &mut flash);
    restart(&mut flash, |node| {
        assert_eq!(node.report.next_event, 1);
    });
}
