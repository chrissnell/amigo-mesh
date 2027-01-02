//! Settings and passwords.

use amigo_core::settings::{
    AccessSettings, AdvertPosition, AutoAdd, IdentitySettings, LegalLimit, LoopDetect, Passwords,
    RadioValues, RelayMode, Rules, SafeModePolicy, Setting, SettingOf, Settings, SettingsChange,
    SettingsError, TextAttempts, Trial, TrialPhase, UsbLog,
};
use amigo_core::{EpochSecs, IdentitySlot, Origin, StoredPassword};
use amigo_radio::{Dbm, Duration, Hertz, LoraParams};

use super::super::decide::Read;
use super::{
    Coded, DecodeError, EncodeError, Encoder, Fields, Form, HEADER_SIZE, codes, field_size as size,
};

codes! {
    AdvertPosition { None = 0, Share = 1, Prefs = 2 }
    RelayMode { Disabled = 0, Paused = 1, On = 2 }
    LoopDetect { Off = 0, Minimal = 1, Moderate = 2, Strict = 3 }
    UsbLog { Warnings = 0, Info = 1, Packets = 2, Details = 3 }
    TrialPhase { Armed = 0, Running = 1 }
}

// ---- Settings ----

mod tag {
    pub const RADIO: u8 = 1;
    pub const TX_POWER: u8 = 2;
    pub const AIRTIME_FACTOR: u8 = 3;
    pub const RX_DELAY_BASE: u8 = 4;
    pub const TX_DELAY_FACTOR: u8 = 5;
    pub const DIRECT_TX_DELAY_FACTOR: u8 = 6;
    pub const CAD: u8 = 7;
    pub const INTERFERENCE_THRESHOLD: u8 = 8;
    pub const AGC_RESET_INTERVAL: u8 = 9;
    pub const MULTI_ACKS: u8 = 10;
    pub const PATH_HASH_MODE: u8 = 11;
    pub const RX_BOOSTED_GAIN: u8 = 12;
    pub const FEM_RX_GAIN: u8 = 13;
    pub const FEM_TX_GAIN: u8 = 14;
    pub const LATITUDE: u8 = 15;
    pub const LONGITUDE: u8 = 16;
    pub const ADVERT_POSITION: u8 = 17;
    pub const ADC_MULTIPLIER: u8 = 18;
    pub const DISCOVERY_MODIFIED: u8 = 19;
    pub const RELAY: u8 = 20;
    pub const FLOOD_MAX: u8 = 21;
    pub const FLOOD_MAX_UNSCOPED: u8 = 22;
    pub const FLOOD_MAX_ADVERT: u8 = 23;
    pub const LOOP_DETECT: u8 = 24;
    /// By identity: endpoint, relay.
    pub const IDENTITIES: [u8; 2] = [25, 26];
    pub const LEGAL_LIMIT: u8 = 27;
    pub const RELAY_LATER_COPY: u8 = 28;
    pub const AUTO_ADD: u8 = 29;
    pub const TEXT_ATTEMPTS: u8 = 30;
    pub const USB_LOG: u8 = 31;
    pub const KEY_EXPORT: u8 = 32;
    pub const SAFE_MODE: u8 = 33;
    pub const RADIO_TRIAL: u8 = 34;
    pub const POWER_TRIAL: u8 = 35;

    pub mod radio {
        pub const FREQUENCY: u8 = 1;
        pub const BANDWIDTH: u8 = 2;
        pub const SPREADING_FACTOR: u8 = 3;
        pub const CODING_RATE: u8 = 4;
    }
    pub mod identity {
        pub const NAME: u8 = 1;
        pub const ADVERT_INTERVAL: u8 = 2;
        pub const FLOOD_ADVERT_INTERVAL: u8 = 3;
        pub const OWNER_INFO: u8 = 4;
    }
    pub mod auto_add {
        pub const TYPES: u8 = 1;
        pub const MAX_HOPS: u8 = 2;
    }
    pub mod text_attempts {
        pub const DIRECT: u8 = 1;
        pub const FLOOD: u8 = 2;
        pub const NO_PATH: u8 = 3;
    }
    /// None of them in a node that is always awake. In microseconds.
    pub mod safe_mode {
        pub const AWAKE: u8 = 1;
        pub const ASLEEP: u8 = 2;
    }
}

/// Trials of settings and of the default region.
pub(super) mod trial_tag {
    pub const OLD: u8 = 1;
    pub const NEW: u8 = 2;
    pub const PHASE: u8 = 3;
}

/// Numbers in the legal limit that are not a share.
const LIMIT_AUTO: u16 = 0;
const LIMIT_OFF: u16 = u16::MAX;

const RADIO_SIZE: usize = size(size(4) + size(4) + size(1) + size(1));
pub(super) const SETTINGS_SIZE: usize = {
    let floats = 5 * size(4);
    let switches = 6 * size(1);
    let whole_numbers = 7 * size(4);
    let choices = 4 * size(1);
    let identity =
        size(size(IdentitySettings::NAME) + size(4) + size(4) + size(IdentitySettings::OWNER_INFO));
    HEADER_SIZE
        + RADIO_SIZE
        + size(2) // power
        + floats
        + switches
        + whole_numbers
        + 2 * size(8) // position
        + size(4) // discovery
        + choices
        + 2 * identity
        + size(2) // legal limit
        + size(2 * size(1)) // contacts to add
        + size(3 * size(1)) // attempts
        + size(2 * size(8)) // safe mode
        + size(2 * RADIO_SIZE + size(1)) // trials
        + size(2 * size(2) + size(1))
};
pub(super) const SETTINGS: Form = Form::new(1, 1024, SETTINGS_SIZE);

/// Saves everything except `access`, which has a record of its own, and `rules`, which are not
/// saved. Each field holds what the [`Setting`] of that name takes.
pub fn encode_settings<'b>(
    settings: &Settings,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    // Without `..`, so that a new setting cannot be forgotten here.
    let Settings {
        radio,
        tx_power,
        airtime_factor,
        rx_delay_base,
        tx_delay_factor,
        direct_tx_delay_factor,
        cad,
        interference_threshold,
        agc_reset_interval,
        multi_acks,
        path_hash_mode,
        rx_boosted_gain,
        fem_rx_gain,
        fem_tx_gain,
        latitude,
        longitude,
        advert_position,
        adc_multiplier,
        discovery_modified,
        relay,
        flood_max,
        flood_max_unscoped,
        flood_max_advert,
        loop_detect,
        identities,
        legal_limit,
        relay_later_copy,
        auto_add,
        text_attempts,
        usb_log,
        key_export,
        safe_mode,
        radio_trial,
        power_trial,
        access: _,
        rules: _,
    } = settings;
    SETTINGS.encode(buffer, rev, |e| {
        put_radio(e, tag::RADIO, radio)?;
        e.put(tag::TX_POWER, tx_power.0)?;
        e.put(tag::AIRTIME_FACTOR, *airtime_factor)?;
        e.put(tag::RX_DELAY_BASE, *rx_delay_base)?;
        e.put(tag::TX_DELAY_FACTOR, *tx_delay_factor)?;
        e.put(tag::DIRECT_TX_DELAY_FACTOR, *direct_tx_delay_factor)?;
        e.put(tag::CAD, *cad)?;
        e.put(
            tag::INTERFERENCE_THRESHOLD,
            i32::from(*interference_threshold),
        )?;
        e.put(tag::AGC_RESET_INTERVAL, i32::from(*agc_reset_interval) * 4)?;
        e.put(tag::MULTI_ACKS, i32::from(*multi_acks))?;
        e.put(tag::PATH_HASH_MODE, i32::from(*path_hash_mode))?;
        e.put(tag::RX_BOOSTED_GAIN, *rx_boosted_gain)?;
        e.put(tag::FEM_RX_GAIN, *fem_rx_gain)?;
        e.put(tag::FEM_TX_GAIN, *fem_tx_gain)?;
        e.put(tag::LATITUDE, *latitude)?;
        e.put(tag::LONGITUDE, *longitude)?;
        e.put(tag::ADVERT_POSITION, advert_position.code())?;
        e.put(tag::ADC_MULTIPLIER, *adc_multiplier)?;
        e.put(tag::DISCOVERY_MODIFIED, discovery_modified.0)?;
        e.put(tag::RELAY, relay.code())?;
        e.put(tag::FLOOD_MAX, i32::from(*flood_max))?;
        e.put(tag::FLOOD_MAX_UNSCOPED, i32::from(*flood_max_unscoped))?;
        e.put(tag::FLOOD_MAX_ADVERT, i32::from(*flood_max_advert))?;
        e.put(tag::LOOP_DETECT, loop_detect.code())?;
        for (tag, identity) in tag::IDENTITIES.into_iter().zip(identities) {
            put_identity(e, tag, identity)?;
        }
        e.put(
            tag::LEGAL_LIMIT,
            match *legal_limit {
                LegalLimit::Auto => LIMIT_AUTO,
                LegalLimit::Off => LIMIT_OFF,
                LegalLimit::PerMille(share) => share,
            },
        )?;
        e.put(tag::RELAY_LATER_COPY, *relay_later_copy)?;
        e.put_group(tag::AUTO_ADD, |e| {
            let AutoAdd {
                chat,
                repeater,
                room,
                sensor,
                max_hops,
            } = *auto_add;
            let types = [chat, repeater, room, sensor];
            let bits = types.iter().zip(0..).map(|(on, bit)| u8::from(*on) << bit);
            e.put(tag::auto_add::TYPES, bits.sum::<u8>())?;
            e.put(tag::auto_add::MAX_HOPS, max_hops)
        })?;
        e.put_group(tag::TEXT_ATTEMPTS, |e| {
            let TextAttempts {
                direct,
                flood,
                no_path,
            } = *text_attempts;
            e.put(tag::text_attempts::DIRECT, direct)?;
            e.put(tag::text_attempts::FLOOD, flood)?;
            e.put(tag::text_attempts::NO_PATH, no_path)
        })?;
        e.put(tag::USB_LOG, usb_log.code())?;
        e.put(tag::KEY_EXPORT, *key_export)?;
        e.put_group(tag::SAFE_MODE, |e| match *safe_mode {
            SafeModePolicy::AlwaysAwake => Ok(()),
            SafeModePolicy::Windows { awake, asleep } => {
                e.put(tag::safe_mode::AWAKE, awake.as_micros())?;
                e.put(tag::safe_mode::ASLEEP, asleep.as_micros())
            }
        })?;
        if let Some(Trial { old, new, phase }) = radio_trial {
            e.put_group(tag::RADIO_TRIAL, |e| {
                put_radio(e, trial_tag::OLD, old)?;
                put_radio(e, trial_tag::NEW, new)?;
                e.put(trial_tag::PHASE, phase.code())
            })?;
        }
        if let Some(Trial { old, new, phase }) = power_trial {
            e.put_group(tag::POWER_TRIAL, |e| {
                e.put(trial_tag::OLD, old.0)?;
                e.put(trial_tag::NEW, new.0)?;
                e.put(trial_tag::PHASE, phase.code())
            })?;
        }
        Ok(())
    })
}

fn put_radio(e: &mut Encoder<'_>, tag: u8, values: &RadioValues) -> Result<(), EncodeError> {
    let RadioValues {
        frequency,
        lora: LoraParams { bandwidth, sf, cr },
    } = values;
    e.put_group(tag, |e| {
        if let Some(frequency) = frequency {
            e.put(tag::radio::FREQUENCY, frequency.0)?;
        }
        e.put(tag::radio::BANDWIDTH, bandwidth.0)?;
        e.put(tag::radio::SPREADING_FACTOR, *sf)?;
        e.put(tag::radio::CODING_RATE, *cr)
    })
}

fn radio(fields: &Fields<'_>) -> Result<RadioValues, DecodeError> {
    Ok(RadioValues {
        frequency: fields.get(tag::radio::FREQUENCY)?.map(Hertz),
        lora: LoraParams {
            bandwidth: Hertz(fields.need(tag::radio::BANDWIDTH)?),
            sf: fields.need(tag::radio::SPREADING_FACTOR)?,
            cr: fields.need(tag::radio::CODING_RATE)?,
        },
    })
}

fn put_identity(
    e: &mut Encoder<'_>,
    tag: u8,
    identity: &IdentitySettings,
) -> Result<(), EncodeError> {
    let IdentitySettings {
        name,
        advert_interval,
        flood_advert_interval,
        owner_info,
    } = identity;
    e.put_group(tag, |e| {
        e.put(tag::identity::NAME, name.as_str())?;
        e.put(tag::identity::ADVERT_INTERVAL, i32::from(*advert_interval))?;
        let hours = i32::from(*flood_advert_interval);
        e.put(tag::identity::FLOOD_ADVERT_INTERVAL, hours)?;
        e.put(tag::identity::OWNER_INFO, owner_info.as_str())
    })
}

/// Makes a setting from a saved value.
type Make<T> = fn(T) -> Setting<'static>;
type MakePassword = fn(IdentitySlot, &str) -> Setting<'_>;

/// Settings from a record.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedSettings {
    /// `access` is that of a new node. Load it from its own record.
    pub settings: Settings,
    /// Saved values that this firmware does not take, for example because the application now
    /// allows less. They have their defaults.
    pub refused: u8,
}

impl LoadedSettings {
    fn set(&mut self, change: Setting<'_>) {
        match self
            .settings
            .apply(SettingsChange(&[change]), Origin::Application)
        {
            // What the board does not have makes no difference.
            Ok(_) | Err(SettingsError::Unsupported(_)) => {}
            Err(_) => self.refused = self.refused.saturating_add(1),
        }
    }

    /// For choices: an unknown number is a choice of newer firmware.
    fn set_code<T: Coded>(
        &mut self,
        fields: &Fields<'_>,
        tag: u8,
        setting: Make<T>,
    ) -> Result<(), DecodeError> {
        if let Some(code) = fields.get(tag)? {
            match T::from_code(code) {
                Some(value) => self.set(setting(value)),
                None => self.refused = self.refused.saturating_add(1),
            }
        }
        Ok(())
    }
}

/// Reads settings. They start as those of a new node with these rules, and every saved value is
/// checked like a new one. What is missing or out of range keeps its default.
pub fn read_settings(bytes: &[u8], rules: Rules) -> Read<LoadedSettings> {
    SETTINGS.read(bytes, |fields| {
        let mut to = LoadedSettings {
            settings: Settings::new(rules),
            refused: 0,
        };
        // Without a frequency there was nothing but the defaults.
        if let Some(group) = fields.get::<Fields>(tag::RADIO)?
            && let RadioValues {
                frequency: Some(frequency),
                lora,
            } = radio(&group)?
        {
            to.set(SettingOf::Radio(frequency, lora));
        }
        if let Some(power) = fields.get(tag::TX_POWER)? {
            to.set(SettingOf::TxPower(Dbm(power)));
        }
        read_plain(&fields, &mut to)?;
        to.set_code(&fields, tag::ADVERT_POSITION, SettingOf::AdvertPosition)?;
        to.set_code(&fields, tag::RELAY, SettingOf::Relay)?;
        to.set_code(&fields, tag::LOOP_DETECT, SettingOf::LoopDetect)?;
        to.set_code(&fields, tag::USB_LOG, SettingOf::UsbLog)?;
        if let Some(time) = fields.get(tag::DISCOVERY_MODIFIED)? {
            to.set(SettingOf::DiscoveryModified(EpochSecs(time)));
        }
        for (slot, tag) in IdentitySlot::ALL.into_iter().zip(tag::IDENTITIES) {
            if let Some(group) = fields.get(tag)? {
                read_identity(&group, slot, &mut to)?;
            }
        }
        if let Some(limit) = fields.get(tag::LEGAL_LIMIT)? {
            to.set(SettingOf::LegalLimit(match limit {
                LIMIT_AUTO => LegalLimit::Auto,
                LIMIT_OFF => LegalLimit::Off,
                share => LegalLimit::PerMille(share),
            }));
        }
        read_groups(&fields, &mut to)?;

        if let Some(trial) = fields.get::<Fields>(tag::RADIO_TRIAL)? {
            to.settings.radio_trial = Some(Trial {
                old: radio(&trial.need(trial_tag::OLD)?)?,
                new: radio(&trial.need(trial_tag::NEW)?)?,
                phase: trial_phase(&trial)?,
            });
        }
        if let Some(trial) = fields.get::<Fields>(tag::POWER_TRIAL)? {
            to.settings.power_trial = Some(Trial {
                old: Dbm(trial.need(trial_tag::OLD)?),
                new: Dbm(trial.need(trial_tag::NEW)?),
                phase: trial_phase(&trial)?,
            });
        }
        Ok(to)
    })
}

/// Fields that hold one number or switch.
fn read_plain(fields: &Fields<'_>, to: &mut LoadedSettings) -> Result<(), DecodeError> {
    const SWITCHES: [(u8, Make<bool>); 6] = [
        (tag::CAD, SettingOf::Cad),
        (tag::RX_BOOSTED_GAIN, SettingOf::RxBoostedGain),
        (tag::FEM_RX_GAIN, SettingOf::FemRxGain),
        (tag::FEM_TX_GAIN, SettingOf::FemTxGain),
        (tag::RELAY_LATER_COPY, SettingOf::RelayLaterCopy),
        (tag::KEY_EXPORT, SettingOf::KeyExport),
    ];
    const WHOLE_NUMBERS: [(u8, Make<i32>); 7] = [
        (
            tag::INTERFERENCE_THRESHOLD,
            SettingOf::InterferenceThreshold,
        ),
        (tag::AGC_RESET_INTERVAL, SettingOf::AgcResetInterval),
        (tag::MULTI_ACKS, SettingOf::MultiAcks),
        (tag::PATH_HASH_MODE, SettingOf::PathHashMode),
        (tag::FLOOD_MAX, SettingOf::FloodMax),
        (tag::FLOOD_MAX_UNSCOPED, SettingOf::FloodMaxUnscoped),
        (tag::FLOOD_MAX_ADVERT, SettingOf::FloodMaxAdvert),
    ];
    const FLOATS: [(u8, Make<f32>); 5] = [
        (tag::AIRTIME_FACTOR, SettingOf::AirtimeFactor),
        (tag::RX_DELAY_BASE, SettingOf::RxDelayBase),
        (tag::TX_DELAY_FACTOR, SettingOf::TxDelayFactor),
        (tag::DIRECT_TX_DELAY_FACTOR, SettingOf::DirectTxDelayFactor),
        (tag::ADC_MULTIPLIER, SettingOf::AdcMultiplier),
    ];
    const DEGREES: [(u8, Make<f64>); 2] = [
        (tag::LATITUDE, SettingOf::Latitude),
        (tag::LONGITUDE, SettingOf::Longitude),
    ];
    for (tag, setting) in SWITCHES {
        if let Some(on) = fields.get(tag)? {
            to.set(setting(on));
        }
    }
    for (tag, setting) in WHOLE_NUMBERS {
        if let Some(number) = fields.get(tag)? {
            to.set(setting(number));
        }
    }
    for (tag, setting) in FLOATS {
        if let Some(number) = fields.get(tag)? {
            to.set(setting(number));
        }
    }
    for (tag, setting) in DEGREES {
        if let Some(number) = fields.get(tag)? {
            to.set(setting(number));
        }
    }
    Ok(())
}

fn read_identity(
    group: &Fields<'_>,
    slot: IdentitySlot,
    to: &mut LoadedSettings,
) -> Result<(), DecodeError> {
    if let Some(name) = group.get(tag::identity::NAME)? {
        to.set(SettingOf::Name(slot, name));
    }
    if let Some(minutes) = group.get(tag::identity::ADVERT_INTERVAL)? {
        to.set(SettingOf::AdvertInterval(slot, minutes));
    }
    if let Some(hours) = group.get(tag::identity::FLOOD_ADVERT_INTERVAL)? {
        to.set(SettingOf::FloodAdvertInterval(slot, hours));
    }
    if let Some(info) = group.get(tag::identity::OWNER_INFO)? {
        to.set(SettingOf::OwnerInfo(slot, info));
    }
    Ok(())
}

/// Settings of several values that belong together.
fn read_groups(fields: &Fields<'_>, to: &mut LoadedSettings) -> Result<(), DecodeError> {
    if let Some(group) = fields.get::<Fields>(tag::AUTO_ADD)? {
        let types: u8 = group.need(tag::auto_add::TYPES)?;
        to.set(SettingOf::AutoAdd(AutoAdd {
            chat: types & 1 != 0,
            repeater: types & 2 != 0,
            room: types & 4 != 0,
            sensor: types & 8 != 0,
            max_hops: group.need(tag::auto_add::MAX_HOPS)?,
        }));
    }
    if let Some(group) = fields.get::<Fields>(tag::TEXT_ATTEMPTS)? {
        to.set(SettingOf::TextAttempts(TextAttempts {
            direct: group.need(tag::text_attempts::DIRECT)?,
            flood: group.need(tag::text_attempts::FLOOD)?,
            no_path: group.need(tag::text_attempts::NO_PATH)?,
        }));
    }
    if let Some(group) = fields.get::<Fields>(tag::SAFE_MODE)? {
        let awake = group.get(tag::safe_mode::AWAKE)?;
        let asleep = group.get(tag::safe_mode::ASLEEP)?;
        to.set(SettingOf::SafeMode(match (awake, asleep) {
            (None, None) => SafeModePolicy::AlwaysAwake,
            (Some(awake), Some(asleep)) => SafeModePolicy::Windows {
                awake: Duration::from_micros(awake),
                asleep: Duration::from_micros(asleep),
            },
            _ => return Err(DecodeError::Corrupt),
        }));
    }
    Ok(())
}

pub(super) fn trial_phase(trial: &Fields<'_>) -> Result<TrialPhase, DecodeError> {
    TrialPhase::from_code(trial.need(trial_tag::PHASE)?).ok_or(DecodeError::Corrupt)
}

// ---- Passwords ----

mod access_tag {
    /// By identity: endpoint, relay.
    pub const IDENTITIES: [u8; 2] = [1, 2];
    pub const STOCK_ADMIN: u8 = 3;

    pub const ADMIN: u8 = 1;
    pub const GUEST: u8 = 2;
    pub const READ_ONLY: u8 = 3;
}

pub(super) const ACCESS_SIZE: usize =
    HEADER_SIZE + 2 * size(3 * size(StoredPassword::MAX)) + size(1);
pub(super) const ACCESS: Form = Form::new(1, 128, ACCESS_SIZE);

pub fn encode_access<'b>(
    access: &AccessSettings,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    let AccessSettings {
        passwords,
        stock_admin,
    } = access;
    ACCESS.encode(buffer, rev, |e| {
        for (tag, identity) in access_tag::IDENTITIES.into_iter().zip(passwords) {
            let Passwords {
                admin,
                guest,
                read_only,
            } = identity;
            e.put_group(tag, |e| {
                for (tag, password) in [
                    (access_tag::ADMIN, admin),
                    (access_tag::GUEST, guest),
                    (access_tag::READ_ONLY, read_only),
                ] {
                    if let Some(password) = password {
                        e.put(tag, password.reveal())?;
                    }
                }
                Ok(())
            })?;
        }
        e.put(access_tag::STOCK_ADMIN, *stock_admin)
    })
}

/// Reads passwords. Unlike in [`read_settings`], nothing gets a default: a record with a
/// password that cannot be, or without the switch for logins, is damaged. Otherwise the damage
/// could allow a login that was turned off.
pub fn read_access(bytes: &[u8], rules: Rules) -> Read<AccessSettings> {
    const PASSWORDS: [(u8, MakePassword); 3] = [
        (access_tag::ADMIN, |slot, text| {
            SettingOf::AdminPassword(slot, text)
        }),
        (access_tag::GUEST, |slot, text| {
            SettingOf::GuestPassword(slot, text)
        }),
        (access_tag::READ_ONLY, |slot, text| {
            SettingOf::ReadOnlyPassword(slot, text)
        }),
    ];
    ACCESS.read(bytes, |fields| {
        let mut settings = Settings::new(rules);
        let mut set = |change: Setting<'_>| {
            settings
                .apply(SettingsChange(&[change]), Origin::Application)
                .map_err(|_| DecodeError::Corrupt)
        };
        for (slot, tag) in IdentitySlot::ALL.into_iter().zip(access_tag::IDENTITIES) {
            let group: Fields<'_> = fields.need(tag)?;
            for (tag, setting) in PASSWORDS {
                if let Some(password) = group.get(tag)? {
                    set(setting(slot, password))?;
                }
            }
        }
        set(SettingOf::StockAdmin(fields.need(access_tag::STOCK_ADMIN)?))?;
        Ok(settings.access)
    })
}
