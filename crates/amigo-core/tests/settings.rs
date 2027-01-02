//! Defaults, ranges, and who may change what. References are to MeshCore at `0ec9083`.

use amigo_core::config::{BoardLimits, EndpointKind, Profile};
use amigo_core::event::RecordKey;
use amigo_core::settings::{
    AdvertPosition, Applied, AutoAdd, LegalLimit, LoopDetect, RadioValues, RelayMode, RelayRefusal,
    Rules, SafeModePolicy, SettingKey, SettingOf, SettingsError, TextAttempts, Trial, TrialPhase,
    UsbLog, may_handle_private_key,
};
use amigo_core::{
    EpochSecs, IdentitySlot, NodeConfig, Origin, Setting, Settings, SettingsChange, SignerId, Slot,
};
use amigo_radio::{Dbm, Duration, Hertz, LoraParams};
use proptest::prelude::*;

const ENDPOINT: IdentitySlot = IdentitySlot::Endpoint;
const RELAY: IdentitySlot = IdentitySlot::Relay;
const ADMIN: Origin = admin_of(RELAY);
const SIGNED: Origin = signed_to(RELAY);

const fn admin_of(identity: IdentitySlot) -> Origin {
    Origin::StockAdmin {
        client: Slot::new(0, 0),
        identity,
    }
}

const fn signed_to(identity: IdentitySlot) -> Origin {
    Origin::Signed {
        signer: SignerId(0),
        identity,
    }
}

const LORA: LoraParams = LoraParams {
    bandwidth: Hertz(62_500),
    sf: 8,
    cr: 5,
};
const FREQUENCY: Hertz = Hertz(869_618_000);

fn rules(profile: Profile) -> Rules {
    Rules {
        profile,
        relay_allowed: true,
        sleeps: false,
        board: BoardLimits {
            min_frequency: Hertz(863_000_000),
            max_frequency: Hertz(928_000_000),
            min_power: Dbm::from_whole(-20),
            max_power: Dbm::from_whole(28),
            default_power: Dbm::from_whole(22),
            fem_rx_gain: true,
            fem_tx_gain: true,
            adc_multiplier: true,
        },
        image_confirmed: true,
    }
}

fn repeater() -> Settings {
    Settings::new(rules(Profile::Repeater))
}

fn set(
    settings: &mut Settings,
    setting: Setting<'_>,
    origin: Origin,
) -> Result<Applied, SettingsError> {
    settings.apply(SettingsChange(&[setting]), origin)
}

#[test]
fn settings_defaults_match_stock() {
    let profiles = [
        // Profile, direct delay, flood advert, relay, contacts from adverts
        (Profile::Companion, 0.2, None, RelayMode::Disabled, true),
        (Profile::Sensor, 0.2, None, RelayMode::Disabled, false),
        (Profile::Repeater, 0.3, Some(47), RelayMode::On, false),
        (
            Profile::Combined(EndpointKind::Sensor),
            0.3,
            Some(47),
            RelayMode::Disabled,
            false,
        ),
        (
            Profile::Combined(EndpointKind::Chat),
            0.3,
            Some(47),
            RelayMode::Disabled,
            true,
        ),
    ];
    for (profile, direct, flood_advert, relay, auto_add) in profiles {
        let s = Settings::new(rules(profile));
        // platformio.ini. Our node has no default frequency.
        assert_eq!(s.radio.frequency, None);
        assert_eq!(s.radio.lora, LORA);
        assert_eq!(s.tx_power, Dbm::from_whole(22), "the board's");
        // examples/simple_repeater/MyMesh.cpp:1026, simple_sensor/SensorMesh.cpp:890,
        // companion_radio/MyMesh.cpp:903
        assert_eq!(s.airtime_factor, 1.0);
        assert_eq!(s.rx_delay_base, 0.0);
        assert_eq!(s.tx_delay_factor, 0.5);
        assert_eq!(s.direct_tx_delay_factor, direct, "{profile:?}");
        assert!(!s.cad);
        assert_eq!(s.interference_threshold, 0);
        assert_eq!(s.agc_reset_interval, 0);
        assert_eq!(s.multi_acks, 0);
        assert_eq!(s.path_hash_mode, 0);
        assert!(s.rx_boosted_gain);
        assert!(s.fem_rx_gain);
        assert!(!s.fem_tx_gain);
        assert_eq!((s.latitude, s.longitude), (0.0, 0.0));
        let position = match profile {
            Profile::Companion | Profile::Combined(EndpointKind::Chat) => AdvertPosition::None,
            Profile::Sensor | Profile::Repeater | Profile::Combined(EndpointKind::Sensor) => {
                AdvertPosition::Prefs
            }
        };
        assert_eq!(s.advert_position, position, "{profile:?}");
        assert_eq!(s.adc_multiplier, 0.0);
        assert_eq!(s.discovery_modified, EpochSecs(0));
        assert_eq!(s.relay, relay);
        assert_eq!(
            (s.flood_max, s.flood_max_unscoped, s.flood_max_advert),
            (64, 64, 8)
        );
        assert_eq!(s.loop_detect, LoopDetect::Minimal);
        assert_eq!(s.identity(ENDPOINT).flood_advert_interval, 0);
        if let Some(hours) = flood_advert {
            assert_eq!(s.identity(RELAY).flood_advert_interval, hours);
        }
        // Ours, and different on purpose: no advert every 2 minutes, and no default password.
        for slot in IdentitySlot::ALL {
            assert_eq!(s.identity(slot).advert_interval, 0);
            assert!(s.identity(slot).name.is_empty());
            assert!(s.identity(slot).owner_info.is_empty());
            let passwords = s.passwords(slot);
            assert_eq!(passwords.admin, None);
            assert_eq!(passwords.guest, None);
            assert_eq!(passwords.read_only, None);
        }
        // Ours only.
        assert!(s.access.stock_admin);
        assert_eq!(s.legal_limit, LegalLimit::Auto);
        assert!(!s.relay_later_copy);
        let expected = if auto_add {
            AutoAdd::ALL
        } else {
            AutoAdd::NONE
        };
        assert_eq!(s.auto_add, expected, "{profile:?}");
        assert_eq!(
            s.text_attempts,
            TextAttempts {
                direct: 3,
                flood: 1,
                no_path: 3
            }
        );
        assert_eq!(s.usb_log, UsbLog::Warnings);
        assert!(!s.key_export);
        assert_eq!(s.safe_mode, SafeModePolicy::AlwaysAwake);
        assert_eq!((s.radio_trial, s.power_trial), (None, None));
    }
}

/// The lowest and highest value of each setting that has a range, and the nearest ones outside.
fn edges(key: SettingKey) -> (Vec<Setting<'static>>, Vec<Setting<'static>>) {
    fn ints(
        make: fn(i32) -> Setting<'static>,
        good: &[i32],
        bad: &[i32],
    ) -> (Vec<Setting<'static>>, Vec<Setting<'static>>) {
        let all = |values: &[i32]| values.iter().map(|v| make(*v)).collect();
        (all(good), all(bad))
    }
    fn floats(
        make: fn(f32) -> Setting<'static>,
        max: f32,
    ) -> (Vec<Setting<'static>>, Vec<Setting<'static>>) {
        (
            vec![make(0.0), make(max)],
            vec![make(-0.01), make(max + 0.01), make(f32::INFINITY)],
        )
    }
    fn lora(khz: u32, sf: u8, cr: u8) -> Setting<'static> {
        SettingOf::Radio(
            FREQUENCY,
            LoraParams {
                bandwidth: Hertz(khz),
                sf,
                cr,
            },
        )
    }
    let dbm = |quarters| SettingOf::TxPower(Dbm(quarters));
    let attempts = |direct, flood, no_path| {
        SettingOf::TextAttempts(TextAttempts {
            direct,
            flood,
            no_path,
        })
    };
    let windows = |awake, asleep| {
        SettingOf::SafeMode(SafeModePolicy::Windows {
            awake: Duration::from_secs(awake),
            asleep: Duration::from_secs(asleep),
        })
    };
    let hops = |max_hops| {
        SettingOf::AutoAdd(AutoAdd {
            max_hops,
            ..AutoAdd::ALL
        })
    };
    match key {
        SettingKey::Frequency => (
            vec![
                SettingOf::Frequency(Hertz(863_000_000)),
                SettingOf::Frequency(Hertz(928_000_000)),
            ],
            vec![
                SettingOf::Frequency(Hertz(862_999_999)),
                SettingOf::Frequency(Hertz(928_000_001)),
            ],
        ),
        SettingKey::Radio => (
            vec![lora(7_800, 5, 5), lora(500_000, 12, 8)],
            vec![
                lora(62_501, 8, 5),
                lora(62_500, 4, 5),
                lora(62_500, 13, 5),
                lora(62_500, 8, 4),
                lora(62_500, 8, 9),
            ],
        ),
        SettingKey::TxPower => (vec![dbm(-36), dbm(112)], vec![dbm(-37), dbm(113)]),
        SettingKey::AirtimeFactor => floats(SettingOf::AirtimeFactor, 99.0),
        SettingKey::RxDelayBase => floats(SettingOf::RxDelayBase, 20.0),
        SettingKey::TxDelayFactor => floats(SettingOf::TxDelayFactor, 2.0),
        SettingKey::DirectTxDelayFactor => floats(SettingOf::DirectTxDelayFactor, 2.0),
        SettingKey::AdcMultiplier => floats(SettingOf::AdcMultiplier, 10.0),
        SettingKey::Latitude => (
            vec![SettingOf::Latitude(-90.0), SettingOf::Latitude(90.0)],
            vec![SettingOf::Latitude(-90.001), SettingOf::Latitude(90.001)],
        ),
        SettingKey::Longitude => (
            vec![SettingOf::Longitude(-180.0), SettingOf::Longitude(180.0)],
            vec![
                SettingOf::Longitude(-180.001),
                SettingOf::Longitude(180.001),
            ],
        ),
        SettingKey::InterferenceThreshold => {
            ints(SettingOf::InterferenceThreshold, &[0, 255], &[-1, 256])
        }
        SettingKey::AgcResetInterval => {
            ints(SettingOf::AgcResetInterval, &[0, 1020], &[-1, 1021, 1023])
        }
        SettingKey::MultiAcks => ints(SettingOf::MultiAcks, &[0, 1], &[-1, 2]),
        SettingKey::PathHashMode => ints(SettingOf::PathHashMode, &[0, 2], &[-1, 3]),
        // 256 is 0 in a byte, and 65,536 in two.
        SettingKey::FloodMax => ints(SettingOf::FloodMax, &[0, 64], &[-1, 65, 256, 65_536]),
        SettingKey::FloodMaxUnscoped => ints(SettingOf::FloodMaxUnscoped, &[0, 64], &[-1, 65, 256]),
        SettingKey::FloodMaxAdvert => ints(SettingOf::FloodMaxAdvert, &[0, 64], &[-1, 65, 256]),
        SettingKey::AdvertInterval => ints(
            |minutes| SettingOf::AdvertInterval(RELAY, minutes),
            &[0, 60, 240],
            &[-1, 1, 59, 241, 256],
        ),
        SettingKey::FloodAdvertInterval => ints(
            |hours| SettingOf::FloodAdvertInterval(RELAY, hours),
            &[0, 3, 168],
            &[-1, 1, 2, 169, 256],
        ),
        SettingKey::LegalLimit => (
            vec![
                SettingOf::LegalLimit(LegalLimit::Auto),
                SettingOf::LegalLimit(LegalLimit::Off),
                SettingOf::LegalLimit(LegalLimit::PerMille(1)),
                SettingOf::LegalLimit(LegalLimit::PerMille(1000)),
            ],
            vec![
                SettingOf::LegalLimit(LegalLimit::PerMille(0)),
                SettingOf::LegalLimit(LegalLimit::PerMille(1001)),
            ],
        ),
        SettingKey::AutoAdd => (vec![hops(0), hops(64)], vec![hops(65)]),
        SettingKey::TextAttempts => (
            vec![
                attempts(4, 0, 4),
                attempts(0, 4, 1),
                attempts(2, 2, 1),
                attempts(1, 0, 1),
                attempts(0, 1, 1),
            ],
            vec![
                attempts(0, 0, 1),
                attempts(5, 0, 1),
                attempts(0, 5, 1),
                attempts(3, 2, 1),
                attempts(1, 1, 0),
                attempts(1, 1, 5),
                // 1 in a byte.
                attempts(255, 2, 1),
            ],
        ),
        SettingKey::SafeMode => (
            vec![
                SettingOf::SafeMode(SafeModePolicy::AlwaysAwake),
                windows(1, 1),
            ],
            vec![windows(0, 1), windows(1, 0)],
        ),
        SettingKey::Cad => (vec![SettingOf::Cad(true)], vec![]),
        SettingKey::RxBoostedGain => (vec![SettingOf::RxBoostedGain(false)], vec![]),
        SettingKey::FemRxGain => (vec![SettingOf::FemRxGain(false)], vec![]),
        SettingKey::FemTxGain => (vec![SettingOf::FemTxGain(true)], vec![]),
        SettingKey::AdvertPosition => (
            vec![SettingOf::AdvertPosition(AdvertPosition::Share)],
            vec![],
        ),
        SettingKey::DiscoveryModified => (vec![SettingOf::DiscoveryModified(EpochSecs(1))], vec![]),
        SettingKey::Relay => (vec![SettingOf::Relay(RelayMode::Paused)], vec![]),
        SettingKey::LoopDetect => (vec![SettingOf::LoopDetect(LoopDetect::Strict)], vec![]),
        SettingKey::RelayLaterCopy => (vec![SettingOf::RelayLaterCopy(true)], vec![]),
        SettingKey::UsbLog => (vec![SettingOf::UsbLog(UsbLog::Packets)], vec![]),
        SettingKey::KeyExport => (vec![SettingOf::KeyExport(true)], vec![]),
        SettingKey::StockAdmin => (vec![SettingOf::StockAdmin(false)], vec![]),
        // Their errors differ, see `texts_are_checked`.
        SettingKey::Name => (vec![SettingOf::Name(RELAY, "a hill")], vec![]),
        SettingKey::OwnerInfo => (vec![SettingOf::OwnerInfo(RELAY, "me")], vec![]),
        SettingKey::AdminPassword => (vec![SettingOf::AdminPassword(RELAY, "a")], vec![]),
        SettingKey::GuestPassword => (vec![SettingOf::GuestPassword(RELAY, "g")], vec![]),
        SettingKey::ReadOnlyPassword => (vec![SettingOf::ReadOnlyPassword(RELAY, "r")], vec![]),
    }
}

#[test]
fn settings_out_of_range_named() {
    for key in SettingKey::ALL {
        let (good, bad) = edges(*key);
        assert!(!good.is_empty());
        for setting in good {
            assert_eq!(setting.key(), *key);
            let mut settings = repeater();
            let applied = set(&mut settings, setting, Origin::Application);
            assert!(applied.is_ok(), "{setting:?}: {applied:?}");
        }
        for setting in bad {
            assert_eq!(setting.key(), *key);
            let mut settings = repeater();
            assert_eq!(
                set(&mut settings, setting, Origin::Application),
                Err(SettingsError::OutOfRange(*key)),
                "{setting:?}"
            );
            assert_eq!(settings, repeater());
        }
    }
}

/// `set dutycycle 1` stores 99 (`CommonRadioPrefs.cpp:109`), and `set af` at most 9.
#[test]
fn airtime_factor_covers_every_duty_cycle() {
    for factor in [0.0, 9.0, 99.0] {
        let mut s = repeater();
        let setting = SettingOf::AirtimeFactor(factor);
        assert_eq!(set(&mut s, setting, ADMIN), Ok(Applied::Now));
        assert_eq!(s.airtime_factor, factor);
    }
    for percent in 1..=100_u8 {
        let setting = SettingOf::AirtimeFactor(100.0 / f32::from(percent) - 1.0);
        assert!(set(&mut repeater(), setting, ADMIN).is_ok(), "{percent} %");
    }
    let mut s = repeater();
    assert_eq!(
        set(&mut s, SettingOf::AirtimeFactor(100.0), ADMIN),
        Err(SettingsError::OutOfRange(SettingKey::AirtimeFactor))
    );
    assert_eq!(s, repeater());
}

/// Each setting changes something, so none is accepted and then forgotten.
#[test]
fn every_setting_is_stored() {
    for key in SettingKey::ALL {
        let changed = edges(*key).0.into_iter().any(|setting| {
            let mut settings = repeater();
            set(&mut settings, setting, Origin::Application).unwrap();
            settings != repeater()
        });
        assert!(changed, "{key:?}");
    }
}

#[test]
fn intervals_are_rounded_as_stored() {
    let mut s = repeater();
    set(&mut s, SettingOf::AdvertInterval(RELAY, 61), Origin::Usb).unwrap();
    assert_eq!(s.identity(RELAY).advert_interval, 60);
    set(&mut s, SettingOf::AgcResetInterval(1019), Origin::Usb).unwrap();
    assert_eq!(s.agc_reset_interval, 254);
}

#[test]
fn board_and_command_both_limit_power() {
    let mut rules = rules(Profile::Repeater);
    assert_eq!(
        Settings::new(rules).power_range(),
        (Dbm::from_whole(-9), Dbm::from_whole(28))
    );
    rules.board.min_power = Dbm::from_whole(2);
    rules.board.max_power = Dbm::from_whole(33);
    assert_eq!(
        Settings::new(rules).power_range(),
        (Dbm::from_whole(2), Dbm::from_whole(30))
    );
}

#[test]
fn board_without_a_switch_refuses_it() {
    let mut rules = rules(Profile::Repeater);
    rules.board.fem_rx_gain = false;
    rules.board.fem_tx_gain = false;
    rules.board.adc_multiplier = false;
    let mut s = Settings::new(rules);
    for setting in [
        SettingOf::FemRxGain(true),
        SettingOf::FemTxGain(true),
        SettingOf::AdcMultiplier(1.0),
    ] {
        assert_eq!(
            set(&mut s, setting, Origin::Usb),
            Err(SettingsError::Unsupported(setting.key()))
        );
    }
}

/// `CommonRadioPrefs.cpp:9` guards against this too.
#[test]
fn settings_nan_refused() {
    for setting in [
        SettingOf::AirtimeFactor(f32::NAN),
        SettingOf::RxDelayBase(f32::NAN),
        SettingOf::TxDelayFactor(f32::NAN),
        SettingOf::DirectTxDelayFactor(f32::NAN),
        SettingOf::AdcMultiplier(f32::NAN),
        SettingOf::Latitude(f64::NAN),
        SettingOf::Longitude(f64::NAN),
    ] {
        let mut s = repeater();
        assert_eq!(
            set(&mut s, setting, Origin::Usb),
            Err(SettingsError::NotANumber(setting.key()))
        );
        assert_eq!(s, repeater());
    }
}

#[test]
fn settings_group_is_atomic() {
    let mut s = repeater();
    let group = [
        SettingOf::Cad(true),
        SettingOf::FloodMax(3),
        SettingOf::FloodMaxAdvert(65),
    ];
    assert_eq!(
        s.apply(SettingsChange(&group), Origin::Usb),
        Err(SettingsError::OutOfRange(SettingKey::FloodMaxAdvert))
    );
    assert_eq!(s, repeater());

    s.apply(SettingsChange(&group[..2]), Origin::Usb).unwrap();
    assert!(s.cad);
    assert_eq!(s.flood_max, 3);

    // The whole group waits as long as the slowest of it.
    let group = [SettingOf::Radio(FREQUENCY, LORA), SettingOf::Cad(false)];
    assert_eq!(
        s.apply(SettingsChange(&group), Origin::Usb),
        Ok(Applied::AfterReboot)
    );
}

#[test]
fn group_needs_one_record() {
    let mut s = repeater();
    let group = [SettingOf::Cad(true), SettingOf::StockAdmin(false)];
    assert_eq!(
        s.apply(SettingsChange(&group), Origin::Usb),
        Err(SettingsError::TwoRecords)
    );
    assert_eq!(s, repeater());
    assert_eq!(SettingKey::Cad.record(), RecordKey::Settings);
    assert_eq!(SettingKey::GuestPassword.record(), RecordKey::Access);
}

#[test]
fn texts_are_checked() {
    let mut s = repeater();
    // `CommonCLI.cpp:22`
    for name in ["[", "]", "\\", ":", ",", "?", "*"] {
        assert_eq!(
            set(&mut s, SettingOf::Name(RELAY, name), Origin::Usb),
            Err(SettingsError::BadCharacters(SettingKey::Name))
        );
    }
    let long = "x".repeat(200);
    for (longest, make) in [
        (
            31,
            (|t| SettingOf::Name(RELAY, t)) as fn(&str) -> Setting<'_>,
        ),
        (119, |t| SettingOf::OwnerInfo(RELAY, t)),
        (15, |t| SettingOf::AdminPassword(RELAY, t)),
        (15, |t| SettingOf::GuestPassword(ENDPOINT, t)),
        (15, |t| SettingOf::ReadOnlyPassword(ENDPOINT, t)),
    ] {
        let setting = make(&long[..longest + 1]);
        assert_eq!(
            set(&mut s, setting, Origin::Usb),
            Err(SettingsError::TooLong(setting.key()))
        );
        if longest > 15 {
            set(&mut s, make(&long[..longest]), Origin::Usb).unwrap();
        }
    }
    set(
        &mut s,
        SettingOf::OwnerInfo(RELAY, "Ann|é|555"),
        Origin::Usb,
    )
    .unwrap();
    assert_eq!(s.identity(RELAY).owner_info.as_str(), "Ann\né\n555");
    assert_eq!(s.identity(ENDPOINT).owner_info.as_str(), "");
}

#[test]
fn passwords_must_differ() {
    let mut s = repeater();
    let admin = |p| SettingOf::AdminPassword(RELAY, p);
    let guest = |p| SettingOf::GuestPassword(RELAY, p);
    let read_only = |p| SettingOf::ReadOnlyPassword(RELAY, p);
    set(&mut s, admin("one"), ADMIN).unwrap();
    set(&mut s, guest("two"), ADMIN).unwrap();
    set(&mut s, read_only("three"), ADMIN).unwrap();
    for (setting, key) in [
        (admin("two"), SettingKey::AdminPassword),
        (admin("three"), SettingKey::AdminPassword),
        (guest("one"), SettingKey::GuestPassword),
        (guest("three"), SettingKey::GuestPassword),
        (read_only("one"), SettingKey::ReadOnlyPassword),
        (read_only("two"), SettingKey::ReadOnlyPassword),
    ] {
        assert_eq!(
            set(&mut s, setting, ADMIN),
            Err(SettingsError::PasswordInUse(key))
        );
    }
    // The other identity is another node to the outside.
    let other = SettingOf::GuestPassword(ENDPOINT, "one");
    set(&mut s, other, admin_of(ENDPOINT)).unwrap();

    s.apply(SettingsChange(&[admin("two"), guest("one")]), Origin::Usb)
        .expect("exchanged in one step");

    // Two that are off do not count as the same.
    set(&mut s, guest(""), ADMIN).unwrap();
    set(&mut s, read_only(""), ADMIN).unwrap();
    assert_eq!(s.passwords(RELAY).guest, None);
    assert_eq!(
        set(&mut s, admin(""), Origin::Usb),
        Err(SettingsError::Empty(SettingKey::AdminPassword))
    );
    assert_eq!(
        s.passwords(RELAY).admin.as_ref().map(|p| p.reveal()),
        Some("two")
    );
    assert!(!format!("{s:?}").contains("two"));
}

#[test]
fn relay_not_allowed_says_why() {
    let refusal = |rules: Rules, relay: RelayMode, mode, origin| {
        let mut s = Settings::new(rules);
        s.relay = relay;
        match set(&mut s, SettingOf::Relay(mode), origin) {
            Err(SettingsError::Relay(why)) => Some(why),
            Err(other) => panic!("{other}"),
            Ok(_) => None,
        }
    };
    let combined = rules(Profile::Combined(EndpointKind::Sensor));
    let forbidden = Rules {
        relay_allowed: false,
        ..combined
    };
    let sleeps = Rules {
        sleeps: true,
        ..combined
    };
    use RelayMode::{Disabled, On, Paused};
    for (rules, from, to, origin, expected) in [
        (
            forbidden,
            Disabled,
            On,
            Origin::Usb,
            Some(RelayRefusal::NotAllowed),
        ),
        (
            forbidden,
            Disabled,
            Paused,
            Origin::Usb,
            Some(RelayRefusal::NotAllowed),
        ),
        (
            sleeps,
            Disabled,
            On,
            Origin::Usb,
            Some(RelayRefusal::Sleeps),
        ),
        (
            rules(Profile::Sensor),
            Disabled,
            On,
            Origin::Usb,
            Some(RelayRefusal::NoIdentity),
        ),
        (
            rules(Profile::Sensor),
            Disabled,
            Disabled,
            Origin::Usb,
            None,
        ),
        (
            rules(Profile::Repeater),
            On,
            Disabled,
            Origin::Usb,
            Some(RelayRefusal::OnlyRelays),
        ),
        (rules(Profile::Repeater), On, Paused, ADMIN, None),
        (
            combined,
            Disabled,
            On,
            ADMIN,
            Some(RelayRefusal::NotOverMesh),
        ),
        (
            combined,
            On,
            Disabled,
            SIGNED,
            Some(RelayRefusal::NotOverMesh),
        ),
        (combined, On, Paused, ADMIN, None),
        (combined, Paused, On, SIGNED, None),
        (combined, Disabled, On, Origin::Usb, None),
        (combined, On, Disabled, Origin::Application, None),
    ] {
        assert_eq!(
            refusal(rules, from, to, origin),
            expected,
            "{rules:?} {from:?} {to:?} {origin:?}"
        );
    }
    let told = SettingsError::Relay(RelayRefusal::NotAllowed).to_string();
    assert_eq!(told, "relaying is not allowed on this node");
    let repeater = Rules {
        relay_allowed: false,
        ..rules(Profile::Repeater)
    };
    assert_eq!(Settings::new(repeater).relay, Disabled);
}

#[test]
fn prv_key_only_from_usb() {
    assert!(may_handle_private_key(Origin::Usb));
    for origin in [Origin::Application, ADMIN, SIGNED, Origin::TrialRevert] {
        assert!(!may_handle_private_key(origin), "{origin:?}");
    }
    for origin in [ADMIN, SIGNED] {
        assert_eq!(
            set(&mut repeater(), SettingOf::KeyExport(true), origin),
            Err(SettingsError::UsbOnly(SettingKey::KeyExport))
        );
    }
}

#[test]
fn some_settings_depend_on_the_origin() {
    let mut s = repeater();
    let frequency = SettingOf::Frequency(FREQUENCY);
    assert_eq!(
        set(&mut s, frequency, ADMIN),
        Err(SettingsError::NotOverMesh(SettingKey::Frequency))
    );
    assert_eq!(
        set(&mut s, frequency, Origin::Usb),
        Ok(Applied::AfterReboot)
    );

    let login = SettingOf::StockAdmin(false);
    assert_eq!(
        set(&mut s, login, ADMIN),
        Err(SettingsError::SignatureNeeded(SettingKey::StockAdmin))
    );
    assert_eq!(set(&mut s, login, SIGNED), Ok(Applied::Now));

    let safe_mode = SettingOf::SafeMode(SafeModePolicy::AlwaysAwake);
    for origin in [Origin::Usb, ADMIN, SIGNED] {
        assert_eq!(
            set(&mut s, safe_mode, origin),
            Err(SettingsError::ApplicationOnly(SettingKey::SafeMode))
        );
    }
}

fn radio(sf: u8) -> (Setting<'static>, RadioValues) {
    let lora = LoraParams { sf, ..LORA };
    let values = RadioValues {
        frequency: Some(FREQUENCY),
        lora,
    };
    (SettingOf::Radio(FREQUENCY, lora), values)
}

#[test]
fn remote_radio_change_is_a_trial() {
    let mut s = repeater();
    let ((first, a), (second, b), (third, c)) = (radio(8), radio(9), radio(10));
    assert_eq!(set(&mut s, first, Origin::Usb), Ok(Applied::AfterReboot));
    assert_eq!(s.radio_trial, None);

    assert_eq!(set(&mut s, second, ADMIN), Ok(Applied::Trial));
    let armed = |new| {
        Some(Trial {
            old: a,
            new,
            phase: TrialPhase::Armed,
        })
    };
    assert_eq!(s.radio_trial, armed(b));
    // Another one keeps the last confirmed value.
    assert_eq!(set(&mut s, third, SIGNED), Ok(Applied::Trial));
    assert_eq!(s.radio_trial, armed(c));
    // Back to that value: nothing is left to undo.
    assert_eq!(set(&mut s, first, ADMIN), Ok(Applied::AfterReboot));
    assert_eq!((s.radio, s.radio_trial), (a, None));

    set(&mut s, second, ADMIN).unwrap();
    assert_eq!(set(&mut s, first, Origin::TrialRevert), Ok(Applied::Now));
    assert_eq!((s.radio, s.radio_trial), (a, None));

    set(&mut s, second, ADMIN).unwrap();
    assert_eq!(set(&mut s, third, Origin::Usb), Ok(Applied::AfterReboot));
    assert_eq!((s.radio, s.radio_trial), (c, None));
}

/// The radio still uses the first change then. `apply` cannot know that, so the core must time
/// out the values in use, whatever the settings say.
#[test]
fn second_radio_change_forgets_the_values_in_use() {
    let ((first, a), (second, _), (third, c)) = (radio(8), radio(9), radio(10));
    let mut running = repeater();
    set(&mut running, first, Origin::Usb).unwrap();
    set(&mut running, second, ADMIN).unwrap();
    running.radio_trial.as_mut().unwrap().phase = TrialPhase::Running;

    let mut s = running.clone();
    assert_eq!(set(&mut s, third, ADMIN), Ok(Applied::Trial));
    let armed = Trial {
        old: a,
        new: c,
        phase: TrialPhase::Armed,
    };
    assert_eq!((s.radio, s.radio_trial), (c, Some(armed)));

    // Back to the confirmed value, or a change over USB: no trial is left at all.
    for (change, origin, radio) in [(first, ADMIN, a), (third, Origin::Usb, c)] {
        let mut s = running.clone();
        assert_eq!(set(&mut s, change, origin), Ok(Applied::AfterReboot));
        assert_eq!((s.radio, s.radio_trial), (radio, None));
    }
}

#[test]
fn only_less_power_is_a_trial() {
    let mut s = repeater();
    let power = |dbm| SettingOf::TxPower(Dbm::from_whole(dbm));
    let running = |new| {
        Some(Trial {
            old: Dbm::from_whole(22),
            new: Dbm::from_whole(new),
            phase: TrialPhase::Running,
        })
    };
    assert_eq!(set(&mut s, power(10), Origin::Usb), Ok(Applied::Now));
    assert_eq!(set(&mut s, power(22), ADMIN), Ok(Applied::Now));
    assert_eq!(s.power_trial, None);
    assert_eq!(set(&mut s, power(10), ADMIN), Ok(Applied::Trial));
    assert_eq!(s.power_trial, running(10));
    // More than now, but still less than what was confirmed.
    assert_eq!(set(&mut s, power(15), ADMIN), Ok(Applied::Trial));
    assert_eq!(s.power_trial, running(15));
    // A radio change has a trial of its own.
    set(&mut s, radio(9).0, ADMIN).unwrap();
    assert_eq!(s.power_trial, running(15));
    assert_eq!(set(&mut s, power(22), ADMIN), Ok(Applied::Now));
    assert_eq!(s.power_trial, None);
    assert!(s.radio_trial.is_some());
}

/// Undoing it must not be on trial itself, although it can also lower the power.
#[test]
fn reverting_a_power_trial_ends_it() {
    let mut s = repeater();
    set(&mut s, SettingOf::TxPower(Dbm::from_whole(10)), ADMIN).unwrap();
    let old = s.power_trial.unwrap().old;
    let revert = SettingOf::TxPower(old);
    assert_eq!(set(&mut s, revert, Origin::TrialRevert), Ok(Applied::Now));
    assert_eq!((s.tx_power, s.power_trial), (old, None));

    let lower = SettingOf::TxPower(Dbm::from_whole(5));
    assert_eq!(set(&mut s, lower, Origin::TrialRevert), Ok(Applied::Now));
    assert_eq!(s.power_trial, None);
}

/// `CommonRadioPrefs.cpp:64`, with a board that could do more.
#[test]
fn frequency_range_is_that_of_stock() {
    let mut rules = rules(Profile::Repeater);
    rules.board.min_frequency = Hertz(100_000_000);
    rules.board.max_frequency = Hertz(4_000_000_000);
    let mut s = Settings::new(rules);
    let (min, max) = (150_000_000, 2_500_000_000);
    assert_eq!(s.frequency_range(), (Hertz(min), Hertz(max)));
    for (hertz, good) in [(min, true), (max, true), (min - 1, false), (max + 1, false)] {
        for setting in [
            SettingOf::Frequency(Hertz(hertz)),
            SettingOf::Radio(Hertz(hertz), LORA),
        ] {
            assert_eq!(
                set(&mut s, setting, Origin::Usb).is_ok(),
                good,
                "{setting:?}"
            );
        }
    }
}

/// The two identities of a node are two nodes to the outside, each with its own admins. Only a
/// signer is trusted with both.
#[test]
fn admin_of_one_identity_cannot_change_the_other() {
    let combined = Settings::new(rules(Profile::Combined(EndpointKind::Sensor)));
    let of = |slot| {
        [
            SettingOf::Name(slot, "n"),
            SettingOf::OwnerInfo(slot, "o"),
            SettingOf::AdminPassword(slot, "a"),
            SettingOf::GuestPassword(slot, "g"),
            SettingOf::ReadOnlyPassword(slot, "r"),
            SettingOf::AdvertInterval(slot, 60),
            SettingOf::FloodAdvertInterval(slot, 3),
        ]
    };
    let own: Vec<_> = of(RELAY).iter().map(SettingOf::key).collect();
    for key in SettingKey::ALL {
        let slot = edges(*key).0[0].identity();
        assert_eq!(slot.is_some(), own.contains(key), "{key:?}");
    }
    for (mine, other) in [(ENDPOINT, RELAY), (RELAY, ENDPOINT)] {
        {
            let origin = admin_of(mine);
            for setting in of(other) {
                let mut s = combined.clone();
                assert_eq!(
                    set(&mut s, setting, origin),
                    Err(SettingsError::OtherIdentity(setting.key())),
                    "{setting:?} {origin:?}"
                );
                // Hidden in a group, it takes the whole group with it.
                let group = [SettingOf::Name(mine, "x"), SettingOf::Name(other, "x")];
                assert!(s.apply(SettingsChange(&group), origin).is_err());
                assert_eq!(s, combined);
            }
            for setting in of(mine) {
                assert!(set(&mut combined.clone(), setting, origin).is_ok());
            }
            // Those of the whole node are open to the admin of either.
            assert!(set(&mut combined.clone(), SettingOf::Cad(true), origin).is_ok());
        }
        for origin in [signed_to(mine), Origin::Usb, Origin::Application] {
            assert!(origin.may_change(mine) && origin.may_change(other));
            for setting in of(other) {
                assert!(set(&mut combined.clone(), setting, origin).is_ok());
            }
        }
    }
}

#[test]
fn rules_come_from_the_config() {
    let expected = Rules {
        relay_allowed: false,
        sleeps: true,
        ..rules(Profile::Combined(EndpointKind::Chat))
    };
    let config = NodeConfig {
        profile: expected.profile,
        relay_allowed: expected.relay_allowed,
        sleeps: expected.sleeps,
        board: expected.board,
        settings: &[],
        channels: &[],
        signers: &[],
        contacts: &[],
        version: "",
        board_name: "",
        build_date: "",
        build_time: EpochSecs(0),
    };
    for image_confirmed in [false, true] {
        assert_eq!(
            Rules::new(&config, image_confirmed),
            Rules {
                image_confirmed,
                ..expected
            }
        );
    }
}

#[test]
fn remote_radio_change_waits_for_a_confirmed_image() {
    let mut s = repeater();
    s.rules.image_confirmed = false;
    let before = s.clone();
    for origin in [ADMIN, SIGNED] {
        assert_eq!(
            set(&mut s, radio(9).0, origin),
            Err(SettingsError::ImageUnconfirmed(SettingKey::Radio))
        );
        assert_eq!(s, before);
        // This needs no restart.
        let power = SettingOf::TxPower(Dbm::from_whole(10));
        assert_eq!(set(&mut s.clone(), power, origin), Ok(Applied::Trial));
    }
    assert!(set(&mut s.clone(), radio(9).0, Origin::Usb).is_ok());
    s.rules.image_confirmed = true;
    assert_eq!(set(&mut s, radio(9).0, ADMIN), Ok(Applied::Trial));
}

proptest! {
    /// A command can hand over any number. The error always names the setting.
    #[test]
    fn any_number_is_in_range_or_refused(value: i32, bits: u32) {
        let float = f32::from_bits(bits);
        for setting in [
            SettingOf::InterferenceThreshold(value),
            SettingOf::AgcResetInterval(value),
            SettingOf::MultiAcks(value),
            SettingOf::PathHashMode(value),
            SettingOf::FloodMax(value),
            SettingOf::FloodMaxUnscoped(value),
            SettingOf::FloodMaxAdvert(value),
            SettingOf::AdvertInterval(RELAY, value),
            SettingOf::FloodAdvertInterval(RELAY, value),
            SettingOf::AirtimeFactor(float),
            SettingOf::RxDelayBase(float),
            SettingOf::TxDelayFactor(float),
            SettingOf::DirectTxDelayFactor(float),
            SettingOf::AdcMultiplier(float),
        ] {
            let key = setting.key();
            let mut s = repeater();
            match set(&mut s, setting, ADMIN) {
                Ok(applied) => prop_assert_eq!(applied, Applied::Now),
                Err(error) => {
                    prop_assert!(matches!(error,
                        SettingsError::OutOfRange(k) | SettingsError::NotANumber(k) if k == key));
                    prop_assert_eq!(s, repeater());
                }
            }
        }
    }
}
