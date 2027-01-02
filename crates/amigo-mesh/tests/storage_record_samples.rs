//! Records that were saved once must load for ever.
//!
//! The files in `testdata/storage/` are never changed. If a record gains a field, its old sample
//! stays and must load with the default, and a new one is added. All names, keys and passwords
//! in them are made up.

use amigo_core::config::{BoardLimits, EndpointKind, Profile};
use amigo_core::event::{ContactMeta, IdentityRecord, RecordKey, StoredRegion};
use amigo_core::settings::*;
use amigo_core::*;
use amigo_mesh::storage::decide::Read;
use amigo_mesh::storage::record::*;
use amigo_proto::*;
use amigo_radio::{Dbm, Duration, Hertz, LoraParams};
use proptest::prelude::*;

const REV: u32 = 0x0102_0304;
const IDENTITY_REV: u32 = 77;

const RULES: Rules = Rules {
    profile: Profile::Combined(EndpointKind::Chat),
    relay_allowed: true,
    sleeps: false,
    board: BoardLimits {
        min_frequency: Hertz(863_000_000),
        max_frequency: Hertz(928_000_000),
        min_power: Dbm::from_whole(-9),
        max_power: Dbm::from_whole(27),
        default_power: Dbm::from_whole(20),
        fem_rx_gain: true,
        fem_tx_gain: true,
        adc_multiplier: true,
    },
    image_confirmed: true,
};

/// Hex, with lines that start with `#` as comments.
fn parse(text: &str) -> Vec<u8> {
    let digits: Vec<u32> = text
        .lines()
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::chars)
        .map(|digit| digit.to_digit(16).unwrap())
        .collect();
    let (pairs, []) = digits.as_chunks::<2>() else {
        panic!("odd number of digits");
    };
    pairs.iter().map(|[a, b]| (a << 4 | b) as u8).collect()
}

macro_rules! samples {
    ($($name:ident = $file:literal,)+) => {
        $(fn $name() -> Vec<u8> {
            parse(include_str!(concat!("../../../testdata/storage/", $file, ".hex")))
        })+

        fn all() -> Vec<(&'static str, Vec<u8>)> {
            vec![$(($file, $name()),)+]
        }
    };
}

samples! {
    identity_sample = "identity-v1",
    identity_vacant_sample = "identity-vacant-v1",
    settings_sample = "settings-v1",
    access_sample = "access-v1",
    regions_sample = "regions-v1",
    channels_sample = "channels-v1",
    signers_sample = "signers-v1",
    clock_mark_sample = "clock-mark-v1",
    client_sample = "client-v1",
    client_vacant_sample = "client-vacant-v1",
    replay_sample = "replay-v1",
    contact_sample = "contact-v1",
    contact_vacant_sample = "contact-vacant-v1",
    contact_meta_sample = "contact-meta-v1",
    format_sample = "format-v1",
    boot_sample = "boot-v1",
    crash_sample = "crash-v1",
    event_sample = "event-v1",
    reset_sample = "reset-v1",
}

fn found<T: std::fmt::Debug>(read: Read<T>) -> T {
    match read {
        Read::Found { value, rev: REV } => value,
        other => panic!("{other:?}"),
    }
}

/// What is written today is what was written then. This also stops two fields from changing
/// places, which a round trip does not show.
fn assert_writes(expected: &[u8], encode: impl FnOnce(&mut [u8]) -> Result<&[u8], EncodeError>) {
    let mut buffer = [0; MAX_RECORD_SIZE];
    let bytes = encode(&mut buffer).unwrap();
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    assert!(bytes == expected, "written now: {hex}");
}

fn short<const N: usize>(text: &str) -> ShortStr<N> {
    ShortStr::new(text).unwrap()
}

fn radio(frequency: u32, bandwidth: u32, sf: u8, cr: u8) -> RadioValues {
    RadioValues {
        frequency: Some(Hertz(frequency)),
        lora: LoraParams {
            bandwidth: Hertz(bandwidth),
            sf,
            cr,
        },
    }
}

/// No value is a default, and no two of the same type are equal if they can differ.
fn settings() -> Settings {
    let new = radio(868_000_000, 125_000, 9, 6);
    let old = radio(869_525_000, 250_000, 11, 7);
    Settings {
        radio: new,
        tx_power: Dbm::from_whole(14),
        airtime_factor: 9.0,
        rx_delay_base: 10.5,
        tx_delay_factor: 0.75,
        direct_tx_delay_factor: 0.25,
        cad: true,
        interference_threshold: 14,
        agc_reset_interval: 3,
        multi_acks: 1,
        path_hash_mode: 2,
        rx_boosted_gain: false,
        fem_rx_gain: false,
        fem_tx_gain: true,
        latitude: 12.345_678,
        longitude: -98.765_432,
        advert_position: AdvertPosition::Share,
        adc_multiplier: 1.5,
        discovery_modified: EpochSecs(1_800_000_000),
        relay: RelayMode::Paused,
        flood_max: 21,
        flood_max_unscoped: 22,
        flood_max_advert: 23,
        loop_detect: LoopDetect::Strict,
        identities: [
            IdentitySettings {
                name: short("Example Endpoint"),
                advert_interval: 60,
                flood_advert_interval: 12,
                owner_info: short("Example owner\nline two"),
            },
            IdentitySettings {
                name: short("Example Relay"),
                advert_interval: 120,
                flood_advert_interval: 24,
                owner_info: short("Another example"),
            },
        ],
        legal_limit: LegalLimit::PerMille(100),
        relay_later_copy: true,
        auto_add: AutoAdd {
            chat: true,
            repeater: false,
            room: true,
            sensor: false,
            max_hops: 5,
        },
        text_attempts: TextAttempts {
            direct: 1,
            flood: 2,
            no_path: 4,
        },
        usb_log: UsbLog::Packets,
        key_export: true,
        safe_mode: SafeModePolicy::Windows {
            awake: Duration::from_secs(60),
            asleep: Duration::from_secs(600),
        },
        radio_trial: Some(Trial {
            old,
            new,
            phase: TrialPhase::Running,
        }),
        power_trial: Some(Trial {
            old: Dbm::from_whole(20),
            new: Dbm::from_whole(14),
            phase: TrialPhase::Armed,
        }),
        access: Settings::new(RULES).access,
        rules: RULES,
    }
}

#[test]
fn loads_stored_sample_v1_identity() {
    let created = EpochSecs(1_800_000_010);
    let private = std::array::from_fn(|i| if i < 32 { 0x50 } else { 0x61 });
    let keys = IdentityKeys::from_private(&private).unwrap();
    let record = IdentityRecord {
        keys: &keys,
        created,
    };
    assert_writes(&identity_sample(), |b| {
        encode_identity(Some(record), REV, b)
    });
    let read = found(read_identity(&identity_sample()));
    assert_eq!(read, Some(StoredIdentity { keys, created }));
    assert_eq!(found(read_identity(&identity_vacant_sample())), None);
    assert_writes(&identity_vacant_sample(), |b| encode_identity(None, REV, b));
}

#[test]
fn loads_stored_sample_v1_settings() {
    let loaded = found(read_settings(&settings_sample(), RULES));
    let expected = LoadedSettings {
        settings: settings(),
        refused: 0,
    };
    assert_eq!(loaded, expected);
    assert_writes(&settings_sample(), |b| encode_settings(&settings(), REV, b));
}

#[test]
fn loads_stored_sample_v1_access() {
    let passwords = |admin, guest, read_only| Passwords {
        admin: StoredPassword::new(admin),
        guest: StoredPassword::new(guest),
        read_only: StoredPassword::new(read_only),
    };
    let access = AccessSettings {
        passwords: [
            passwords("example-admin", "", "example-ro"),
            passwords("relay-admin", "relay-guest", ""),
        ],
        stock_admin: false,
    };
    assert_eq!(found(read_access(&access_sample(), RULES)), access);
    assert_writes(&access_sample(), |b| encode_access(&access, REV, b));
}

#[test]
fn loads_stored_sample_v1_regions() {
    let meta = RegionMeta {
        wildcard_floods: false,
        home: RegionId(2),
        default: Some(RegionId(3)),
        next_id: 300,
        trial: Some(Trial {
            old: None,
            new: Some(RegionId(3)),
            phase: TrialPhase::Running,
        }),
    };
    let row = |id, parent, name, allow_floods| StoredRegion {
        id: RegionId(id),
        parent: RegionId(parent),
        name,
        allow_floods,
    };
    let rows = [
        row(2, 0, "example", true),
        row(3, 2, "example-north", false),
    ];
    let sample = regions_sample();
    let read = found(read_regions(&sample));
    assert_eq!(read.meta, meta);
    assert_eq!(read.rows().collect::<Vec<_>>(), rows);

    let table = rows.map(|row| {
        Some(RegionRow {
            id: row.id,
            parent: row.parent,
            key: RegionKey([0; 16]),
            name: short(row.name),
            allow_floods: row.allow_floods,
        })
    });
    assert_writes(&sample, |b| encode_regions(&meta, &table, REV, b));
}

#[test]
fn loads_stored_sample_v1_channels() {
    let mut half = [0; 32];
    half[..16].fill(0x21);
    let first = ChannelRow {
        secret: SharedSecret(half),
        key_len: ChannelKeyLen::Bytes16,
        hash: ChannelHash([0x22]),
        name: short("#example"),
    };
    let third = ChannelRow {
        secret: SharedSecret([0x23; 32]),
        key_len: ChannelKeyLen::Bytes32,
        hash: ChannelHash([0x24]),
        name: short("Example channel"),
    };
    let sample = channels_sample();
    let read: Vec<_> = found(read_channels(&sample)).rows().collect();
    let expected = [(ChannelId(0), first.clone()), (ChannelId(2), third.clone())];
    assert_eq!(read, expected);
    let rows = [Some(first), None, Some(third)];
    assert_writes(&sample, |b| encode_channels(&rows, None, REV, b));
}

#[test]
fn loads_stored_sample_v1_signers() {
    let mut signers = SignerList {
        floor: 1_700_000_000,
        ..SignerList::EMPTY
    };
    signers.rows[0] = Some(SignerRow {
        key: PublicKey([0x31; 32]),
        source: SignerSource::Code,
        removed: false,
        last_number: 1_800_000_001,
        last_signature: [1, 2, 3, 4],
    });
    signers.rows[5] = Some(SignerRow {
        key: PublicKey([0x32; 32]),
        source: SignerSource::Operator,
        removed: true,
        last_number: 1_800_000_002,
        last_signature: [5, 6, 7, 8],
    });
    assert_eq!(found(read_signers(&signers_sample())), signers);
    assert_writes(&signers_sample(), |b| encode_signers(&signers, REV, b));
}

#[test]
fn loads_stored_sample_v1_clock_mark() {
    let mark = ClockMark {
        time: EpochSecs(1_800_000_000),
        source: TimeSource::Network,
    };
    assert_eq!(found(read_clock_mark(&clock_mark_sample())), mark);
    assert_writes(&clock_mark_sample(), |b| encode_clock_mark(mark, REV, b));
}

fn client() -> ClientEntry {
    ClientEntry {
        key: PublicKey([0x41; 32]),
        secret: Some(SharedSecret([0x42; 32])),
        path: Some(PathRef::parse(0x42, &[1, 2, 3, 4]).unwrap().into()),
        identity: IdentitySlot::Relay,
        permissions: Permissions(3),
        shared_login: false,
        pinned: true,
        failures: 0,
        failures_since: 0,
        last_command: EpochSecs(0),
        last_request: EpochSecs(0),
        last_active: EpochSecs(1_800_000_003),
    }
}

#[test]
fn loads_stored_sample_v1_client() {
    let read = found(read_client(&client_sample())).unwrap();
    assert_eq!(read.into_entry(IDENTITY_REV), client());
    assert_writes(&client_sample(), |b| {
        encode_client(Some(&client()), IDENTITY_REV, REV, b)
    });
    assert_eq!(found(read_client(&client_vacant_sample())), None);
    assert_writes(&client_vacant_sample(), |b| {
        encode_client(None, IDENTITY_REV, REV, b)
    });
}

#[test]
fn loads_stored_sample_v1_replay() {
    let (command, request) = (EpochSecs(1_800_000_004), EpochSecs(1_800_000_005));
    let key = PublicKey([0x41; 32]);
    let sample = replay_sample();
    let read = found(read_replay(&sample));
    assert_eq!(read.times(ClientRow(2), &key), Some((command, request)));
    assert_eq!(read.times(ClientRow(1), &key), None);
    let clients = [
        None,
        None,
        Some(ClientEntry {
            last_command: command,
            last_request: request,
            ..client()
        }),
    ];
    assert_writes(&sample, |b| encode_replay(&clients, REV, b));
}

#[test]
fn loads_stored_sample_v1_contact() {
    let contact = ContactEntry {
        key: PublicKey([0x51; 32]),
        secret: None,
        path: Some(PathRef::parse(0x03, &[7, 8, 9]).unwrap().into()),
        node_type: NodeType::ROOM,
        flags: ContactFlags::FAVOURITE.with(ContactFlags::IN_USE),
        meta: MetaDigest([0x52, 0x53, 0x54]),
        last_advert: EpochSecs(1_800_000_006),
        last_request: EpochSecs(1_800_000_007),
        last_heard: EpochSecs(1_800_000_008),
    };
    let read = found(read_contact(&contact_sample()));
    assert_eq!(read.as_ref(), Some(&contact));
    assert_writes(&contact_sample(), |b| {
        encode_contact(Some(&contact), REV, b)
    });
    assert_eq!(found(read_contact(&contact_vacant_sample())), None);
    assert_writes(&contact_vacant_sample(), |b| encode_contact(None, REV, b));
}

#[test]
fn loads_stored_sample_v1_contact_meta() {
    let meta = ContactMeta {
        key: PublicKey([0x51; 32]),
        node_type: NodeType::ROOM,
        name: b"Example room \xFF",
        position: Some(Position {
            latitude: 12_345_678,
            longitude: -98_765_432,
        }),
    };
    let sample = contact_meta_sample();
    assert_eq!(found(read_contact_meta(&sample)).of(&meta.key), Some(meta));
    assert_writes(&sample, |b| encode_contact_meta(&meta, REV, b));
}

#[test]
fn loads_stored_sample_v1_format() {
    let format = FormatRecord {
        known: KnownKinds::NONE
            .with(Key::Format)
            .with(Key::Core(RecordKey::Settings))
            .with(Key::Core(RecordKey::Client(ClientRow(3)))),
    };
    assert_eq!(found(read_format(&format_sample())), format);
    assert_writes(&format_sample(), |b| encode_format(&format, REV, b));
}

#[test]
fn loads_stored_sample_v1_boot() {
    let boot = BootRecord {
        crashes: 3,
        radio_reboots: 2,
        safe_mode: true,
        image_confirmed: false,
        cleared: 0,
    };
    assert_eq!(found(read_boot(&boot_sample())), boot);
    assert_writes(&boot_sample(), |b| encode_boot(&boot, REV, b));
}

#[test]
fn loads_stored_sample_v1_crash() {
    let crash = CrashRecord {
        kind: CrashKind::WATCHDOG,
        version: "0.1.0",
        build_id: [1, 2, 3, 4, 5, 6, 7, 8],
        uptime: 3_600,
        boots: 12,
        location: Some(("src/example.rs", 42)),
        addresses: [0x4200_0010, 0x4200_0020].iter().copied().collect(),
        task: Some("mesh"),
        radio: Some(CrashRadio::Recovering),
        message: Some("example message"),
    };
    assert_eq!(found(read_crash(&crash_sample())), crash);
    assert_writes(&crash_sample(), |b| encode_crash(&crash, REV, b));
}

#[test]
fn loads_stored_sample_v1_event() {
    let event = EventRecord {
        code: 258,
        time: EpochSecs(1_800_000_009),
        detail: 99,
    };
    assert_eq!(found(read_event(&event_sample())), event);
    assert_writes(&event_sample(), |b| encode_event(&event, REV, b));
}

#[test]
fn loads_stored_sample_v1_reset() {
    let reset = ResetRecord {
        keep_identities: true,
        erased: false,
    };
    assert_eq!(found(read_reset(&reset_sample())), reset);
    assert_writes(&reset_sample(), |b| encode_reset(reset, REV, b));
}

// ---- All records ----

/// What reading gives, as text, by the name of the sample. The text has all that is not secret.
fn read(name: &str, bytes: &[u8]) -> String {
    let name = name.trim_end_matches("-v1").trim_end_matches("-vacant");
    match name {
        "identity" => format!("{:?}", read_identity(bytes)),
        "settings" => format!("{:?}", read_settings(bytes, RULES)),
        "access" => format!("{:?}", read_access(bytes, RULES)),
        "regions" => match read_regions(bytes) {
            Read::Found { value, .. } => format!("{:?} {:?}", value.meta, rows(value.rows())),
            other => format!("{other:?}"),
        },
        "channels" => match read_channels(bytes) {
            Read::Found { value, .. } => rows(value.rows()),
            other => format!("{other:?}"),
        },
        "signers" => format!("{:?}", read_signers(bytes)),
        "clock-mark" => format!("{:?}", read_clock_mark(bytes)),
        "client" => format!("{:?}", read_client(bytes)),
        "replay" => match read_replay(bytes) {
            Read::Found { value, .. } => {
                format!("{:?}", value.times(ClientRow(2), &client().key))
            }
            other => format!("{other:?}"),
        },
        "contact" => format!("{:?}", read_contact(bytes)),
        "contact-meta" => match read_contact_meta(bytes) {
            Read::Found { value, .. } => format!("{:?}", value.of(&PublicKey([0x51; 32]))),
            other => format!("{other:?}"),
        },
        "format" => format!("{:?}", read_format(bytes)),
        "boot" => format!("{:?}", read_boot(bytes)),
        "crash" => format!("{:?}", read_crash(bytes)),
        "event" => format!("{:?}", read_event(bytes)),
        "reset" => format!("{:?}", read_reset(bytes)),
        _ => panic!("{name} is not read here"),
    }
}

fn rows<T: std::fmt::Debug>(rows: impl Iterator<Item = T>) -> String {
    format!("{:?}", rows.collect::<Vec<_>>())
}

#[test]
fn newer_version_of_any_record_is_failed() {
    for (name, mut bytes) in all() {
        assert_ne!(read(name, &bytes), "Failed", "{name}");
        bytes[0] += 1;
        assert_eq!(read(name, &bytes), "Failed", "{name}");
    }
}

#[test]
fn damaged_structure_of_any_record_is_corrupt() {
    for (name, mut bytes) in all() {
        bytes.push(1);
        assert_eq!(read(name, &bytes), "Corrupt", "{name}");
        assert_eq!(read(name, &[]), "Corrupt", "{name}");
    }
}

/// A field that newer firmware may add to a record or to a row of a table.
const NEW_FIELD: [u8; 5] = [0xF0, 2, 0, 1, 2];

#[test]
fn new_field_in_any_record_is_skipped() {
    for (name, mut bytes) in all() {
        let before = read(name, &bytes);
        bytes.extend(NEW_FIELD);
        assert_eq!(read(name, &bytes), before, "{name}");
    }
}

#[test]
fn new_field_in_rows_is_skipped() {
    for (name, bytes, row) in [
        ("regions", regions_sample(), 6),
        ("channels", channels_sample(), 1),
        ("signers", signers_sample(), 2),
        ("replay", replay_sample(), 1),
        ("settings", settings_sample(), 25),
    ] {
        let mut longer = bytes[..HEADER_SIZE].to_vec();
        let record = Record::decode(&bytes, 1).unwrap();
        for (tag, value) in record.fields.iter() {
            let mut value = value.to_vec();
            if tag == row {
                value.extend(NEW_FIELD);
            }
            longer.push(tag);
            longer.extend((value.len() as u16).to_le_bytes());
            longer.extend(value);
        }
        assert!(longer.len() > bytes.len());
        assert_eq!(read(name, &longer), read(name, &bytes), "{name}");
    }
}

proptest! {
    #[test]
    fn damaged_records_never_panic(
        flips in prop::collection::vec((any::<prop::sample::Index>(), 0..8_u8), 1..6),
        cut: prop::sample::Index,
    ) {
        for (name, mut bytes) in all() {
            for (index, bit) in &flips {
                let index = index.index(bytes.len());
                bytes[index] ^= 1 << bit;
            }
            read(name, &bytes);
            read(name, &bytes[..cut.index(bytes.len())]);
        }
    }

    #[test]
    fn random_bytes_never_panic(bytes: Vec<u8>) {
        for (name, _) in all() {
            read(name, &bytes);
            // With a good header, more of the rest is looked at.
            read(name, &[&[1, 0, 0, 0, 0], &bytes[..]].concat());
        }
    }
}
