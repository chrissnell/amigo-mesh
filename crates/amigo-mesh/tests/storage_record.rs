//! Every record comes back as it was saved, and nothing wrong is taken for a good value.

use amigo_core::config::{BoardLimits, EndpointKind, Profile};
use amigo_core::event::{ContactMeta, IdentityRecord, RecordKey, StoredRegion};
use amigo_core::settings::*;
use amigo_core::*;
use amigo_mesh::storage::decide::{Kind, Read};
use amigo_mesh::storage::record::*;
use amigo_proto::*;
use amigo_radio::{Dbm, Duration, Hertz, LoraParams, RadioState};
use proptest::option;
use proptest::prelude::*;

const BOARD: BoardLimits = BoardLimits {
    min_frequency: Hertz(863_000_000),
    max_frequency: Hertz(928_000_000),
    min_power: Dbm::from_whole(-9),
    max_power: Dbm::from_whole(27),
    default_power: Dbm::from_whole(20),
    fem_rx_gain: true,
    fem_tx_gain: true,
    adc_multiplier: true,
};
const RULES: Rules = Rules {
    profile: Profile::Combined(EndpointKind::Sensor),
    relay_allowed: true,
    sleeps: false,
    board: BOARD,
    image_confirmed: true,
};

fn found<T: std::fmt::Debug>(read: Read<T>, rev: u32) -> T {
    match read {
        Read::Found { value, rev: found } if found == rev => value,
        other => panic!("{other:?}"),
    }
}

/// A record written by hand, as other firmware might.
fn by_hand(write: impl FnOnce(&mut Encoder<'_>) -> Result<(), EncodeError>) -> Vec<u8> {
    let mut buffer = [0; MAX_RECORD_SIZE];
    let mut encoder = Encoder::new(&mut buffer, 1, 7).unwrap();
    write(&mut encoder).unwrap();
    encoder.finish().to_vec()
}

fn load(bytes: &[u8], rules: Rules) -> LoadedSettings {
    found(read_settings(bytes, rules), 7)
}

// ---- Settings ----

fn slot() -> impl Strategy<Value = IdentitySlot> {
    prop::sample::select(&IdentitySlot::ALL[..])
}

fn lora() -> impl Strategy<Value = LoraParams> {
    let bandwidth = prop::sample::select(&LoraParams::BANDWIDTHS[..]);
    (bandwidth, 5..=12_u8, 5..=8_u8).prop_map(|(bandwidth, sf, cr)| LoraParams {
        bandwidth,
        sf,
        cr,
    })
}

fn frequency() -> impl Strategy<Value = Hertz> {
    (BOARD.min_frequency.0..=BOARD.max_frequency.0).prop_map(Hertz)
}

fn power() -> impl Strategy<Value = Dbm> {
    (BOARD.min_power.0..=BOARD.max_power.0).prop_map(Dbm)
}

/// A value that is allowed. A new setting does not compile until it is added here.
fn setting(key: SettingKey) -> BoxedStrategy<SettingOf<String>> {
    use SettingKey as K;
    use SettingOf as S;
    let hops = || 0..=64_i32;
    match key {
        K::Frequency => frequency().prop_map(S::Frequency).boxed(),
        K::Radio => (frequency(), lora())
            .prop_map(|(f, l)| S::Radio(f, l))
            .boxed(),
        K::TxPower => power().prop_map(S::TxPower).boxed(),
        K::AirtimeFactor => (0.0..=99.0_f32).prop_map(S::AirtimeFactor).boxed(),
        K::RxDelayBase => (0.0..=20.0_f32).prop_map(S::RxDelayBase).boxed(),
        K::TxDelayFactor => (0.0..=2.0_f32).prop_map(S::TxDelayFactor).boxed(),
        K::DirectTxDelayFactor => (0.0..=2.0_f32).prop_map(S::DirectTxDelayFactor).boxed(),
        K::Cad => any::<bool>().prop_map(S::Cad).boxed(),
        K::InterferenceThreshold => (0..=255).prop_map(S::InterferenceThreshold).boxed(),
        K::AgcResetInterval => (0..=1020).prop_map(S::AgcResetInterval).boxed(),
        K::MultiAcks => (0..=1).prop_map(S::MultiAcks).boxed(),
        K::PathHashMode => (0..=2).prop_map(S::PathHashMode).boxed(),
        K::RxBoostedGain => any::<bool>().prop_map(S::RxBoostedGain).boxed(),
        K::FemRxGain => any::<bool>().prop_map(S::FemRxGain).boxed(),
        K::FemTxGain => any::<bool>().prop_map(S::FemTxGain).boxed(),
        K::Latitude => (-90.0..=90.0_f64).prop_map(S::Latitude).boxed(),
        K::Longitude => (-180.0..=180.0_f64).prop_map(S::Longitude).boxed(),
        K::AdvertPosition => prop::sample::select(vec![
            AdvertPosition::None,
            AdvertPosition::Share,
            AdvertPosition::Prefs,
        ])
        .prop_map(S::AdvertPosition)
        .boxed(),
        K::AdcMultiplier => (0.0..=10.0_f32).prop_map(S::AdcMultiplier).boxed(),
        K::DiscoveryModified => any::<u32>()
            .prop_map(|time| S::DiscoveryModified(EpochSecs(time)))
            .boxed(),
        K::Relay => {
            prop::sample::select(vec![RelayMode::Disabled, RelayMode::Paused, RelayMode::On])
                .prop_map(S::Relay)
                .boxed()
        }
        K::FloodMax => hops().prop_map(S::FloodMax).boxed(),
        K::FloodMaxUnscoped => hops().prop_map(S::FloodMaxUnscoped).boxed(),
        K::FloodMaxAdvert => hops().prop_map(S::FloodMaxAdvert).boxed(),
        K::LoopDetect => prop::sample::select(vec![
            LoopDetect::Off,
            LoopDetect::Minimal,
            LoopDetect::Moderate,
            LoopDetect::Strict,
        ])
        .prop_map(S::LoopDetect)
        .boxed(),
        K::AdvertInterval => (slot(), prop_oneof![Just(0), 60..=240])
            .prop_map(|(slot, minutes)| S::AdvertInterval(slot, minutes))
            .boxed(),
        K::FloodAdvertInterval => (slot(), prop_oneof![Just(0), 3..=168])
            .prop_map(|(slot, hours)| S::FloodAdvertInterval(slot, hours))
            .boxed(),
        K::LegalLimit => prop_oneof![
            Just(LegalLimit::Auto),
            Just(LegalLimit::Off),
            (1..=1000_u16).prop_map(LegalLimit::PerMille),
        ]
        .prop_map(S::LegalLimit)
        .boxed(),
        K::RelayLaterCopy => any::<bool>().prop_map(S::RelayLaterCopy).boxed(),
        K::AutoAdd => (any::<[bool; 4]>(), 0..=64_u8)
            .prop_map(|([chat, repeater, room, sensor], max_hops)| {
                S::AutoAdd(AutoAdd {
                    chat,
                    repeater,
                    room,
                    sensor,
                    max_hops,
                })
            })
            .boxed(),
        K::TextAttempts => (0..=3_u8, 1..=4_u8)
            .prop_map(|(direct, no_path)| {
                S::TextAttempts(TextAttempts {
                    direct,
                    flood: 4 - direct,
                    no_path,
                })
            })
            .boxed(),
        K::UsbLog => prop::sample::select(vec![UsbLog::Warnings, UsbLog::Info, UsbLog::Packets])
            .prop_map(S::UsbLog)
            .boxed(),
        K::KeyExport => any::<bool>().prop_map(S::KeyExport).boxed(),
        K::SafeMode => option::of((1_000_000..=u64::MAX, 1_000_000..=u64::MAX))
            .prop_map(|windows| {
                S::SafeMode(match windows {
                    None => SafeModePolicy::AlwaysAwake,
                    Some((awake, asleep)) => SafeModePolicy::Windows {
                        awake: Duration::from_micros(awake),
                        asleep: Duration::from_micros(asleep),
                    },
                })
            })
            .boxed(),
        K::StockAdmin => any::<bool>().prop_map(S::StockAdmin).boxed(),
        K::Name => (slot(), "[a-zA-Z é/|-]{0,15}")
            .prop_map(|(slot, text)| S::Name(slot, text))
            .boxed(),
        K::OwnerInfo => (slot(), "[a-zA-Z é:|\n]{0,59}")
            .prop_map(|(slot, text)| S::OwnerInfo(slot, text))
            .boxed(),
        K::AdminPassword => (slot(), "a[ -~]{0,14}")
            .prop_map(|(slot, text)| S::AdminPassword(slot, text))
            .boxed(),
        K::GuestPassword => (slot(), "(g[ -~]{0,14})?")
            .prop_map(|(slot, text)| S::GuestPassword(slot, text))
            .boxed(),
        K::ReadOnlyPassword => (slot(), "(r[ -~]{0,14})?")
            .prop_map(|(slot, text)| S::ReadOnlyPassword(slot, text))
            .boxed(),
    }
}

/// One value for each setting, and for those of an identity two.
fn all_settings() -> impl Strategy<Value = Vec<SettingOf<String>>> {
    let twice = SettingKey::ALL.iter().chain(SettingKey::ALL);
    twice.map(|key| setting(*key)).collect::<Vec<_>>()
}

fn radio_values() -> impl Strategy<Value = RadioValues> {
    (option::of(any::<u32>().prop_map(Hertz)), lora())
        .prop_map(|(frequency, lora)| RadioValues { frequency, lora })
}

fn trial<T: std::fmt::Debug>(
    value: impl Strategy<Value = T> + Clone,
) -> impl Strategy<Value = Option<Trial<T>>> {
    let phase = prop::sample::select(vec![TrialPhase::Armed, TrialPhase::Running]);
    option::of(
        (value.clone(), value, phase).prop_map(|(old, new, phase)| Trial { old, new, phase }),
    )
}

fn apply(settings: &mut Settings, change: &SettingOf<String>) {
    let change = change.map(String::as_str);
    let change = SettingsChange(std::slice::from_ref(&change));
    settings.apply(change, Origin::Application).unwrap();
}

proptest! {
    /// Each setting alone, so that one that is not saved cannot hide.
    #[test]
    fn roundtrip_each_setting(changes in all_settings(), rev: u32) {
        for change in &changes {
            let mut settings = Settings::new(RULES);
            apply(&mut settings, change);
            let mut buffer = [0; 1024];
            let read = if change.key().record() == RecordKey::Access {
                let bytes = encode_access(&settings.access, rev, &mut buffer).unwrap();
                let mut read = Settings::new(RULES);
                read.access = found(read_access(bytes, RULES), rev);
                read
            } else {
                let bytes = encode_settings(&settings, rev, &mut buffer).unwrap();
                let read = found(read_settings(bytes, RULES), rev);
                prop_assert_eq!(read.refused, 0);
                read.settings
            };
            prop_assert_eq!(read, settings);
        }
    }

    #[test]
    fn roundtrip_settings(
        changes in all_settings(),
        radio_trial in trial(radio_values().boxed()),
        power_trial in trial(any::<i16>().prop_map(Dbm).boxed()),
        rev: u32,
    ) {
        let mut settings = Settings::new(RULES);
        for change in changes.iter().filter(|c| c.key().record() == RecordKey::Settings) {
            apply(&mut settings, change);
        }
        settings.radio_trial = radio_trial;
        settings.power_trial = power_trial;
        let mut buffer = [0; 1024];
        let bytes = encode_settings(&settings, rev, &mut buffer).unwrap();
        let loaded = LoadedSettings { settings, refused: 0 };
        prop_assert_eq!(found(read_settings(bytes, RULES), rev), loaded);
    }

    #[test]
    fn roundtrip_access(changes in all_settings(), rev: u32) {
        let mut settings = Settings::new(RULES);
        for change in changes.iter().filter(|c| c.key().record() == RecordKey::Access) {
            apply(&mut settings, change);
        }
        let mut buffer = [0; 128];
        let bytes = encode_access(&settings.access, rev, &mut buffer).unwrap();
        prop_assert_eq!(found(read_access(bytes, RULES), rev), settings.access);
    }
}

#[test]
fn passwords_and_rules_are_not_among_the_settings() {
    let mut settings = Settings::new(RULES);
    apply(
        &mut settings,
        &SettingOf::AdminPassword(IdentitySlot::Relay, "open sesame".into()),
    );
    apply(&mut settings, &SettingOf::StockAdmin(false));
    let mut buffer = [0; 1024];
    let bytes = encode_settings(&settings, 7, &mut buffer).unwrap();
    assert!(!bytes.windows(4).any(|part| part == b"open"));
    let rules = Rules {
        image_confirmed: false,
        ..RULES
    };
    let read = load(bytes, rules).settings;
    assert_eq!(read.rules, rules);
    assert_eq!(read.access, Settings::new(rules).access);
}

/// A new default is for new nodes.
#[test]
fn saved_advert_position_stays() {
    for profile in [
        Profile::Companion,
        Profile::Sensor,
        Profile::Repeater,
        Profile::Combined(EndpointKind::Chat),
        Profile::Combined(EndpointKind::Sensor),
    ] {
        let rules = Rules { profile, ..RULES };
        for position in [AdvertPosition::None, AdvertPosition::Prefs] {
            let mut settings = Settings::new(rules);
            settings.advert_position = position;
            let mut buffer = [0; 1024];
            let bytes = encode_settings(&settings, 7, &mut buffer).unwrap();
            assert_eq!(load(bytes, rules).settings.advert_position, position);
        }
    }
}

#[test]
fn missing_settings_get_defaults() {
    for profile in [Profile::Companion, Profile::Sensor, Profile::Repeater] {
        let rules = Rules { profile, ..RULES };
        let read = load(&by_hand(|_| Ok(())), rules);
        assert_eq!(read.settings, Settings::new(rules));
        assert_eq!(read.refused, 0);
    }
}

/// Cut to a byte before the check, 300 would be 44 and 257 would be 1, and both are allowed.
#[test]
fn settings_out_of_range_keep_their_defaults() {
    let bytes = by_hand(|e| {
        e.put(21, 300_i32)?; // hops
        e.put(10, 257_i32)?; // extra acknowledgements
        e.put(2, i16::MAX)?; // power
        e.put(3, f32::NAN)?; // airtime factor
        e.put(24, 9_u8)?; // a way to detect loops that is not known here
        e.put(23, 12_i32) // a good one
    });
    let read = load(&bytes, RULES);
    let mut expected = Settings::new(RULES);
    expected.flood_max_advert = 12;
    assert_eq!(read.settings, expected);
    assert_eq!(read.refused, 5);
}

/// The application may forbid relaying later, or run on another board.
#[test]
fn saved_settings_obey_the_rules_of_now() {
    let mut settings = Settings::new(RULES);
    apply(&mut settings, &SettingOf::Relay(RelayMode::On));
    apply(&mut settings, &SettingOf::FemTxGain(true));
    let mut buffer = [0; 1024];
    let bytes = encode_settings(&settings, 7, &mut buffer).unwrap();
    let rules = Rules {
        relay_allowed: false,
        board: BoardLimits {
            fem_tx_gain: false,
            ..BOARD
        },
        ..RULES
    };
    let read = load(bytes, rules);
    assert_eq!(read.settings.relay, RelayMode::Disabled);
    assert!(!read.settings.fem_tx_gain);
    // Only relaying: the board has nothing to lose.
    assert_eq!(read.refused, 1);
}

#[test]
fn damaged_passwords_open_nothing() {
    let passwords = |stock_admin: Option<bool>, admin: &str, guest: &str| {
        let bytes = by_hand(|e| {
            for tag in [1, 2] {
                e.put_group(tag, |e| {
                    e.put(1, admin)?;
                    e.put(2, guest)
                })?;
            }
            stock_admin.map_or(Ok(()), |on| e.put(3, on))
        });
        read_access(&bytes, RULES)
    };
    let good = found(passwords(Some(false), "one", "two"), 7);
    assert!(!good.stock_admin);
    // The default would let admins in.
    assert_eq!(passwords(None, "one", "two"), Read::Corrupt);
    assert_eq!(passwords(Some(true), "one", "one"), Read::Corrupt);
    assert_eq!(passwords(Some(true), "", "two"), Read::Corrupt);
    assert_eq!(
        passwords(Some(true), "sixteen letters!", "two"),
        Read::Corrupt
    );
}

// ---- Regions and channels ----

fn region_row() -> impl Strategy<Value = RegionRow> {
    (any::<[u16; 2]>(), "[a-z#-]{1,30}", any::<bool>()).prop_map(
        |([id, parent], name, allow_floods)| RegionRow {
            id: RegionId(id),
            parent: RegionId(parent),
            key: RegionKey([9; 16]),
            name: ShortStr::new(&name).unwrap(),
            allow_floods,
        },
    )
}

fn channel_row() -> impl Strategy<Value = ChannelRow> {
    (any::<[u8; 32]>(), any::<bool>(), any::<u8>(), ".{0,8}").prop_map(
        |(mut secret, long, hash, name)| {
            if !long {
                secret[16..].fill(0);
            }
            ChannelRow {
                secret: SharedSecret(secret),
                key_len: if long {
                    ChannelKeyLen::Bytes32
                } else {
                    ChannelKeyLen::Bytes16
                },
                hash: ChannelHash([hash]),
                name: ShortStr::new(&name).unwrap(),
            }
        },
    )
}

/// The rows that are not empty, with their numbers.
fn numbered<T>(rows: &[Option<T>]) -> impl Iterator<Item = (u8, &T)> {
    (0..=u8::MAX)
        .zip(rows)
        .filter_map(|(number, row)| Some((number, row.as_ref()?)))
}

proptest! {
    #[test]
    fn roundtrip_regions(
        rows in prop::collection::vec(option::of(region_row()), 0..=MAX_REGIONS),
        (wildcard_floods, home, default, next_id) in any::<(bool, u16, Option<u16>, u16)>(),
        trial in trial(any::<Option<u16>>().prop_map(|id| id.map(RegionId)).boxed()),
        rev: u32,
    ) {
        let meta = RegionMeta {
            wildcard_floods,
            home: RegionId(home),
            default: default.map(RegionId),
            next_id,
            trial,
        };
        let mut buffer = [0; 2048];
        let bytes = encode_regions(&meta, &rows, rev, &mut buffer).unwrap();
        let read = found(read_regions(bytes), rev);
        prop_assert_eq!(read.meta, meta);
        let expected: Vec<_> = rows
            .iter()
            .flatten()
            .map(|row| StoredRegion {
                id: row.id,
                parent: row.parent,
                name: row.name.as_str(),
                allow_floods: row.allow_floods,
            })
            .collect();
        prop_assert_eq!(read.rows().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn roundtrip_channels(
        mut rows in prop::collection::vec(option::of(channel_row()), 1..=MAX_CHANNELS),
        index: prop::sample::Index,
        new in option::of(channel_row()),
        rev: u32,
    ) {
        let mut buffer = [0; MAX_RECORD_SIZE];
        let index = index.index(rows.len());
        let changed = Some((ChannelId(index as u8), new.as_ref()));
        for changed in [None, changed] {
            let bytes = encode_channels(&rows, changed, rev, &mut buffer).unwrap();
            if changed.is_some() {
                rows[index] = new.clone();
            }
            let read: Vec<_> = found(read_channels(bytes), rev).rows().collect();
            let expected: Vec<_> = numbered(&rows)
                .map(|(number, row)| (ChannelId(number), row.clone()))
                .collect();
            prop_assert_eq!(read, expected);
        }
    }
}

#[test]
fn a_change_of_a_missing_channel_is_an_error() {
    let change = Some((ChannelId(2), None));
    let mut buffer = [0; 64];
    let result = encode_channels(&[None, None], change, 1, &mut buffer);
    assert_eq!(result, Err(EncodeError::NoSuchRow));
}

#[test]
fn rows_that_cannot_be_are_damage() {
    let channel = |number: u8, key: usize, name: &'static str| {
        move |e: &mut Encoder<'_>| {
            e.put(1, number)?;
            e.put(2, &[1; 32][..key])?;
            e.put(3, [1_u8])?;
            e.put(4, name)
        }
    };
    let long = "a name that is 33 bytes long, yes";
    assert_eq!(long.len(), 33);
    let good = by_hand(|e| {
        e.put_group(1, channel(1, 16, "a"))?;
        e.put_group(1, channel(2, 32, "b"))
    });
    assert_eq!(found(read_channels(&good), 7).rows().count(), 2);
    for (number, key, name) in [(1, 16, "b"), (2, 17, "b"), (2, 16, long)] {
        let bytes = by_hand(|e| {
            e.put_group(1, channel(1, 16, "a"))?;
            e.put_group(1, channel(number, key, name))
        });
        assert_eq!(
            read_channels(&bytes),
            Read::Corrupt,
            "{number} {key} {name}"
        );
    }
    let regions = |count: u16, name: &str| {
        let bytes = by_hand(|e| {
            e.put(1, true)?;
            e.put(2, 0_u16)?;
            e.put(4, 1_u16)?;
            for id in 0..count {
                e.put_group(6, |e| {
                    e.put(1, id)?;
                    e.put(2, 0_u16)?;
                    e.put(3, true)?;
                    e.put(4, name)
                })?;
            }
            Ok(())
        });
        matches!(read_regions(&bytes), Read::Found { .. })
    };
    assert!(regions(32, "r"));
    assert!(!regions(33, "r"));
    assert!(!regions(1, &long[..31]));
}

// ---- Identities ----

/// Keys for any bytes. About 1 in 128 is reserved, and gives `None`.
fn keys(mut raw: [u8; 64]) -> Option<IdentityKeys> {
    raw[0] &= 0xF8;
    raw[31] = raw[31] & 0x3F | 0x40;
    IdentityKeys::from_private(&raw).ok()
}

/// The fields of an identity, written by hand.
fn identity(private: &[u8], public: [u8; 32]) -> Vec<u8> {
    by_hand(|e| {
        e.put(2, private)?;
        e.put(3, public)?;
        e.put(4, 5_u32)
    })
}

proptest! {
    #[test]
    fn roundtrip_identity(
        raw in prop::array::uniform32(any::<[u8; 2]>()), created: u32, rev: u32,
    ) {
        let keys = keys(std::array::from_fn(|i| raw[i / 2][i % 2]));
        prop_assume!(keys.is_some());
        let keys = keys.unwrap();
        let created = EpochSecs(created);
        let record = IdentityRecord { keys: &keys, created };
        let mut buffer = [0; 160];
        let bytes = encode_identity(Some(record), rev, &mut buffer).unwrap();
        let read = found(read_identity(bytes), rev);
        prop_assert_eq!(read, Some(StoredIdentity { keys, created }));
    }
}

#[test]
fn keys_that_do_not_belong_together_are_damage() {
    let good = keys([0x50; 64]).unwrap();
    let public = good.public().0;
    let private = *good.reveal_private();
    let read = found(read_identity(&identity(&private, public)), 7).unwrap();
    assert_eq!(read.keys, good);

    // One damaged bit in the half that the public key follows from, or in the public key.
    let mut other = private;
    other[5] ^= 1;
    assert_eq!(read_identity(&identity(&other, public)), Read::Corrupt);
    let mut wrong = public;
    wrong[31] ^= 1;
    assert_eq!(read_identity(&identity(&private, wrong)), Read::Corrupt);
    // Not a private key at all, and one that is too short.
    let mut other = private;
    other[0] |= 1;
    assert_eq!(read_identity(&identity(&other, public)), Read::Corrupt);
    assert_eq!(
        read_identity(&identity(&private[..63], public)),
        Read::Corrupt
    );
    assert_eq!(read_identity(&by_hand(|_| Ok(()))), Read::Corrupt);
}

/// Other nodes cannot use an address that starts like this.
#[test]
fn reserved_identity_is_damage() {
    let raw = (0..=u16::MAX)
        .map(|number| {
            let mut raw = [0x50; 64];
            raw[1..3].copy_from_slice(&number.to_le_bytes());
            raw
        })
        .find(|raw| IdentityKeys::from_private(raw) == Err(crypto::KeyError::Reserved))
        .unwrap();
    for first in [0x00, 0xFF] {
        let public = [first; 32];
        assert_eq!(read_identity(&identity(&raw, public)), Read::Corrupt);
    }
}

// ---- Signers, clients and contacts ----

fn signer_row() -> impl Strategy<Value = SignerRow> {
    any::<([u8; 32], bool, bool, u32, [u8; 4])>().prop_map(
        |(key, code, removed, last_number, last_signature)| SignerRow {
            key: PublicKey(key),
            source: if code {
                SignerSource::Code
            } else {
                SignerSource::Operator
            },
            removed,
            last_number,
            last_signature,
        },
    )
}

fn path() -> impl Strategy<Value = PathBuf> {
    (1..=3_u8, 0..=63_u8, any::<[u8; 32]>()).prop_map(|(size, count, bytes)| {
        let count = count.min(64 / size);
        let length = usize::from(size * count);
        let hashes: Vec<_> = bytes.into_iter().cycle().take(length).collect();
        PathRef::parse((size - 1) << 6 | count, &hashes)
            .unwrap()
            .into()
    })
}

fn client_entry() -> impl Strategy<Value = ClientEntry> {
    let keys = any::<([u8; 32], Option<[u8; 32]>)>();
    let numbers = any::<[u32; 4]>();
    let rest = (slot(), any::<[bool; 2]>(), 0..8_u8, any::<u8>());
    (keys, option::of(path()), numbers, rest).prop_map(
        |((key, secret), path, times, (identity, switches, permissions, failures))| ClientEntry {
            key: PublicKey(key),
            secret: secret.map(SharedSecret),
            path,
            identity,
            permissions: Permissions(permissions),
            shared_login: switches[0],
            pinned: switches[1],
            failures,
            failures_since: times[0],
            last_command: EpochSecs(times[1]),
            last_request: EpochSecs(times[2]),
            last_active: EpochSecs(times[3]),
        },
    )
}

fn is_kept(client: &ClientEntry) -> bool {
    client.permissions.0 != 0 && !client.shared_login
}

fn contact_entry() -> impl Strategy<Value = ContactEntry> {
    let numbers = any::<([u32; 3], [u8; 3], u8, u8)>();
    let keys = any::<([u8; 32], Option<[u8; 32]>)>();
    (keys, option::of(path()), numbers).prop_map(
        |((key, secret), path, (times, meta, node_type, flags))| ContactEntry {
            key: PublicKey(key),
            secret: secret.map(SharedSecret),
            path,
            node_type: NodeType::from_bits(node_type),
            flags: ContactFlags(flags),
            meta: MetaDigest(meta),
            last_advert: EpochSecs(times[0]),
            last_request: EpochSecs(times[1]),
            last_heard: EpochSecs(times[2]),
        },
    )
}

proptest! {
    #[test]
    fn roundtrip_signers(
        rows in prop::array::uniform8(option::of(signer_row())), floor: u32, rev: u32,
    ) {
        let signers = SignerList { rows, floor };
        let mut buffer = [0; 640];
        let bytes = encode_signers(&signers, rev, &mut buffer).unwrap();
        prop_assert_eq!(found(read_signers(bytes), rev), signers);
    }

    #[test]
    fn roundtrip_client(client in client_entry(), identity_rev: u32, rev: u32) {
        let mut buffer = [0; 192];
        let bytes = encode_client(Some(&client), identity_rev, rev, &mut buffer).unwrap();
        let read = found(read_client(bytes), rev);
        prop_assert_eq!(read.is_some(), is_kept(&client));
        if let Some(read) = read {
            prop_assert_eq!(read.identity(), client.identity);
            let expected = ClientEntry {
                failures: 0,
                failures_since: 0,
                last_command: EpochSecs(0),
                last_request: EpochSecs(0),
                ..client
            };
            prop_assert_eq!(&read.clone().into_entry(identity_rev), &expected);
            // The secret belongs to the identity it was made with.
            let other = ClientEntry { secret: None, ..expected };
            prop_assert_eq!(read.into_entry(identity_rev.wrapping_add(1)), other);
        }
    }

    #[test]
    fn roundtrip_replay(
        clients in prop::collection::vec(option::of(client_entry()), 0..=MAX_CLIENTS),
        rev: u32,
    ) {
        let mut buffer = [0; 640];
        let bytes = encode_replay(&clients, rev, &mut buffer).unwrap();
        let read = found(read_replay(bytes), rev);
        for (number, client) in numbered(&clients) {
            let times = (client.last_command, client.last_request);
            let expected = is_kept(client).then_some(times);
            prop_assert_eq!(read.times(ClientRow(number), &client.key), expected);
            // The row may have been given to another client since.
            let mut other = client.key;
            other.0[3] ^= 1;
            prop_assert_eq!(read.times(ClientRow(number), &other), None);
        }
    }

    #[test]
    fn roundtrip_contact(contact in contact_entry(), rev: u32) {
        let mut buffer = [0; 192];
        let bytes = encode_contact(Some(&contact), rev, &mut buffer).unwrap();
        let expected = ContactEntry { secret: None, ..contact };
        prop_assert_eq!(found(read_contact(bytes), rev), Some(expected));
    }

    #[test]
    fn roundtrip_contact_meta(
        key: [u8; 32],
        node_type: u8,
        name in prop::collection::vec(any::<u8>(), 0..=31),
        position: Option<[i32; 2]>,
        rev: u32,
    ) {
        let meta = ContactMeta {
            key: PublicKey(key),
            node_type: NodeType::from_bits(node_type),
            name: &name,
            position: position.map(|[latitude, longitude]| Position { latitude, longitude }),
        };
        let mut buffer = [0; 192];
        let bytes = encode_contact_meta(&meta, rev, &mut buffer).unwrap();
        let read = found(read_contact_meta(bytes), rev);
        prop_assert_eq!(read.of(&meta.key), Some(meta));
        let mut other = meta.key;
        other.0[7] ^= 1;
        prop_assert_eq!(read.of(&other), None);
    }
}

#[test]
fn vacant_rows_round_trip() {
    let mut buffer = [0; 192];
    let bytes = encode_client(None, 1, 9, &mut buffer).unwrap();
    assert_eq!(found(read_client(bytes), 9), None);
    let bytes = encode_contact(None, 9, &mut buffer).unwrap();
    assert_eq!(found(read_contact(bytes), 9), None);
    let bytes = encode_identity(None, 9, &mut buffer).unwrap();
    assert_eq!(found(read_identity(bytes), 9), None);
    // A row without anything is damaged, not vacant.
    assert_eq!(read_client(&by_hand(|_| Ok(()))), Read::Corrupt);
    assert_eq!(read_contact(&by_hand(|_| Ok(()))), Read::Corrupt);
}

/// Zero instead would let old commands run again.
#[test]
fn signers_without_their_numbers_are_damaged() {
    let signers = |floor, number, row: u8| {
        by_hand(|e| {
            if floor {
                e.put(1, 5_u32)?;
            }
            for row in [0, row] {
                e.put_group(2, |e| {
                    e.put(1, row)?;
                    e.put(2, [1_u8; 32])?;
                    e.put(3, 0_u8)?;
                    e.put(4, false)?;
                    if number {
                        e.put(5, 5_u32)?;
                    }
                    e.put(6, [1_u8; 4])
                })?;
            }
            Ok(())
        })
    };
    assert_eq!(found(read_signers(&signers(true, true, 7)), 7).floor, 5);
    for bytes in [
        signers(false, true, 7),
        signers(true, false, 7),
        signers(true, true, 8),
        signers(true, true, 0),
    ] {
        assert_eq!(read_signers(&bytes), Read::Corrupt);
    }
}

// ---- The runtime's own records ----

const KEYS: [Key; 19] = [
    Key::Format,
    Key::Core(RecordKey::Identity(IdentitySlot::Endpoint)),
    Key::Core(RecordKey::Identity(IdentitySlot::Relay)),
    Key::Core(RecordKey::Settings),
    Key::Core(RecordKey::Access),
    Key::Core(RecordKey::Regions),
    Key::Core(RecordKey::Channels),
    Key::Core(RecordKey::Signers),
    Key::Core(RecordKey::ClockMark),
    Key::Core(RecordKey::Replay),
    Key::Core(RecordKey::Client(ClientRow(0))),
    Key::Core(RecordKey::Client(ClientRow(255))),
    Key::Core(RecordKey::Contact(ContactRow(0))),
    Key::Core(RecordKey::ContactMeta(ContactRow(0))),
    Key::Core(RecordKey::ContactMeta(ContactRow(255))),
    Key::Boot,
    Key::Reset,
    Key::Crash(7),
    Key::Event(7),
];

proptest! {
    #[test]
    fn roundtrip_format(kinds: u32, rev: u32) {
        let known = KEYS
            .iter()
            .zip(0..)
            .filter(|(_, bit)| kinds >> bit & 1 != 0)
            .fold(KnownKinds::NONE, |known, (key, _)| known.with(*key));
        let mut buffer = [0; 32];
        let bytes = encode_format(&FormatRecord { known }, rev, &mut buffer).unwrap();
        prop_assert_eq!(found(read_format(bytes), rev), FormatRecord { known });
    }

    #[test]
    fn roundtrip_clock_mark(time: u32, rev: u32) {
        for source in [
            TimeSource::Unknown,
            TimeSource::Mesh,
            TimeSource::Operator,
            TimeSource::Network,
            TimeSource::Gps,
        ] {
            let mark = ClockMark { time: EpochSecs(time), source };
            let mut buffer = [0; 32];
            let bytes = encode_clock_mark(mark, rev, &mut buffer).unwrap();
            prop_assert_eq!(found(read_clock_mark(bytes), rev), mark);
        }
    }

    #[test]
    fn roundtrip_boot(
        (crashes, radio_reboots, safe_mode, image_confirmed, cleared) in any::<(u8, u8, bool, bool, u32)>(),
        rev: u32,
    ) {
        let boot = BootRecord { crashes, radio_reboots, safe_mode, image_confirmed, cleared };
        let mut buffer = [0; 64];
        let bytes = encode_boot(&boot, rev, &mut buffer).unwrap();
        prop_assert_eq!(found(read_boot(bytes), rev), boot);
    }

    #[test]
    fn roundtrip_crash(
        (kind, build_id, uptime, boots) in any::<(u8, [u8; 8], u32, u32)>(),
        texts in ("[a-z.0-9]{0,16}", "[a-z/.]{0,32}", "[a-z]{0,16}", "[a-zA-Z é]{0,32}"),
        (has_location, has_task, has_message) in any::<(bool, bool, bool)>(),
        line: u32,
        addresses in prop::collection::vec(any::<u32>(), 0..=MAX_ADDRESSES),
        radio in prop::sample::select(vec![
            None,
            Some(CrashRadio::Starting),
            Some(CrashRadio::Ready),
            Some(CrashRadio::Recovering),
            Some(CrashRadio::Failed),
        ]),
        rev: u32,
    ) {
        let (version, file, task, message) = &texts;
        let crash = CrashRecord {
            kind: CrashKind(kind),
            version,
            build_id,
            uptime,
            boots,
            location: has_location.then_some((file, line)),
            addresses: addresses.into_iter().collect(),
            task: has_task.then_some(task),
            radio,
            message: has_message.then_some(message),
        };
        let mut buffer = [0; 256];
        let bytes = encode_crash(&crash, rev, &mut buffer).unwrap();
        prop_assert_eq!(found(read_crash(bytes), rev), crash);
    }

    #[test]
    fn roundtrip_event((code, time, detail) in any::<(u16, u32, u32)>(), rev: u32) {
        let event = EventRecord { code, time: EpochSecs(time), detail };
        let mut buffer = [0; 64];
        let bytes = encode_event(&event, rev, &mut buffer).unwrap();
        prop_assert_eq!(found(read_event(bytes), rev), event);
    }
}

#[test]
fn newer_layout_is_failed() {
    let format = |layout: u8| {
        let bytes = by_hand(|e| {
            e.put(1, layout)?;
            e.put(2, 0_u32)
        });
        read_format(&bytes)
    };
    assert!(matches!(format(LAYOUT), Read::Found { .. }));
    assert_eq!(format(LAYOUT + 1), Read::Failed);
}

/// Otherwise, after a rollback, the older firmware would make the newer one believe that its
/// records were never written.
#[test]
fn kinds_of_newer_firmware_stay_known() {
    let kinds = 1_u32 << 31;
    let bytes = by_hand(|e| {
        e.put(1, LAYOUT)?;
        e.put(2, kinds)
    });
    let known = found(read_format(&bytes), 7).known.with(Key::Boot);
    let mut buffer = [0; 32];
    let saved = encode_format(&FormatRecord { known }, 7, &mut buffer).unwrap();
    let fields = Record::decode(saved, 1).unwrap().fields;
    assert_eq!(fields.get(2), Ok(Some(kinds | 1 << 13)));
}

#[test]
fn identities_are_known_apart() {
    let [endpoint, relay] = IdentitySlot::ALL.map(|slot| Key::Core(RecordKey::Identity(slot)));
    let known = KnownKinds::NONE.with(endpoint);
    assert!(known.contains(endpoint) && !known.contains(relay));
}

/// A crash that is cut is better than none.
#[test]
fn long_texts_of_a_crash_are_cut() {
    let crash = CrashRecord {
        kind: CrashKind::PANIC,
        version: "1.2.3-with-a-long-suffix",
        build_id: [0; 8],
        uptime: 1,
        boots: 2,
        location: Some(("/a/long/way/to/amigo-core/src/settings.rs", 42)),
        addresses: [1, 2].iter().copied().collect(),
        task: Some("a task, ending é"),
        radio: Some(RadioState::Failed.into()),
        message: None,
    };
    let mut buffer = [0; 256];
    let read = found(read_crash(encode_crash(&crash, 1, &mut buffer).unwrap()), 1);
    assert_eq!(read.version, "1.2.3-with-a-lon");
    assert_eq!(
        read.location,
        Some(("ay/to/amigo-core/src/settings.rs", 42))
    );
    // Not in the middle of a letter.
    assert_eq!(read.task, Some("a task, ending "));
}

// ---- Keys ----

#[test]
fn key_numbers_never_change() {
    let numbers: Vec<_> = KEYS.iter().map(|key| key.number()).collect();
    let expected = [
        1, 9, 10, 2, 3, 4, 5, 6, 7, 8, 0x100, 0x1FF, 0x1000, 0x1100, 0x11FF, 0x400, 0x401, 0x207,
        0x307,
    ];
    assert_eq!(numbers, expected);
}

#[test]
fn every_number_names_one_key() {
    let known = (0..=u16::MAX).filter(|number| {
        let Some(key) = Key::from_number(*number) else {
            return false;
        };
        assert_eq!(key.number(), *number, "{key:?}");
        true
    });
    assert_eq!(known.count(), 12 + 5 * 256);
    for key in KEYS {
        assert_eq!(Key::from_number(key.number()), Some(key));
    }
}

#[test]
fn stores_have_the_keys_of_their_records() {
    for number in 0..=u16::MAX {
        let key = Key::from_number(number);
        let kind = key.and_then(Key::kind);
        let format = key == Some(Key::Format);
        let good = kind.is_some_and(Kind::has_last_known_good);
        assert_eq!(LAST_KNOWN_GOOD_KEYS.contains(&number), good || format);
        let core = kind.is_some_and(|kind| kind != Kind::Client);
        assert_eq!(CORE_KEYS.contains(&number), core || format);
        let client = kind == Some(Kind::Client);
        assert_eq!(client_keys(256).contains(&number), client);
        let contact = matches!(key, Some(Key::Core(RecordKey::Contact(_))));
        assert_eq!(contact_keys(256).contains(&number), contact);
        let meta = matches!(key, Some(Key::Core(RecordKey::ContactMeta(_))));
        assert_eq!(contact_meta_keys(256).contains(&number), meta);
        let own = matches!(
            key,
            Some(Key::Boot | Key::Reset | Key::Crash(0..8) | Key::Event(0..8))
        );
        assert_eq!(
            DIAGNOSTIC_KEYS.iter().any(|keys| keys.contains(&number)),
            own
        );
    }
}

// ---- Secrets ----

#[test]
fn nothing_secret_is_printed() {
    let mut buffer = [0; MAX_RECORD_SIZE];
    let mut settings = Settings::new(RULES);
    apply(
        &mut settings,
        &SettingOf::AdminPassword(IdentitySlot::Relay, "WXYZ".into()),
    );
    let access = encode_access(&settings.access, 1, &mut buffer).unwrap();
    let mut texts = vec![
        format!("{:?}", read_access(access, RULES)),
        format!("{:?}", Record::decode(access, 1)),
    ];
    let secret = SharedSecret(std::array::from_fn(|i| b"WXYZ"[i % 4]));
    let channel = ChannelRow {
        secret: secret.clone(),
        key_len: ChannelKeyLen::Bytes32,
        hash: ChannelHash([0]),
        name: ShortStr::new("WXYZ").unwrap(),
    };
    let channels = encode_channels(&[Some(channel)], None, 1, &mut buffer).unwrap();
    let channels = found(read_channels(channels), 1);
    texts.push(format!("{channels:?} {:?}", channels.rows().next()));
    let meta = ContactMeta {
        key: PublicKey([0; 32]),
        node_type: NodeType::CHAT,
        name: b"WXYZ",
        position: None,
    };
    let meta = encode_contact_meta(&meta, 1, &mut buffer).unwrap();
    texts.push(format!("{:?}", read_contact_meta(meta)));
    let private: [u8; 64] = std::array::from_fn(|i| b"XXYZ"[i % 4]);
    let public = keys(private).unwrap().public().0;
    let identity = identity(&private, public);
    assert!(matches!(read_identity(&identity), Read::Found { .. }));
    texts.push(format!("{:?}", read_identity(&identity)).replace("XXYZ", "WXYZ"));
    texts.push(format!("{:?}", Record::decode(&identity, 1)));
    for text in texts {
        // As text, and as the decimal and hex numbers of a list of bytes.
        for part in ["WXYZ", "87, 88", "5758", "88, 88", "58585"] {
            assert!(!text.contains(part), "{text}");
        }
    }
}
