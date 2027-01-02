//! `get` and `set`.
//!
//! [`Set::change`] gives the change for [`Settings::apply`]. Once that has succeeded and is
//! saved, [`Set::accepted`] writes the answer. Otherwise [`Set::refused`] does.

use core::fmt;

use amigo_proto::PublicKey;
use amigo_radio::{Dbm, Hertz, LoraParams};

use super::number::{
    Cut7, Rounded3, atof, atoi, digits_only, looks_like_a_number, single, strtof, whole,
};
use super::parse::{Parts, Refusal};
use super::reply::Reply;
use crate::config::{EndpointKind, Profile};
use crate::event::ChangeError;
use crate::settings::{
    AdvertPosition, AutoAdd, IdentitySettings, LegalLimit, LoopDetect, RelayMode, Setting,
    SettingOf, Settings, SettingsError, TextAttempts, UsbLog, may_handle_private_key,
};
use crate::types::{IdentityKeys, IdentitySlot, Origin, StoredPassword};

/// How `get` compares a name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Match {
    /// Anything can follow, as in `CommonCLI.cpp:663`.
    Start,
    /// The end or a space must follow.
    Word,
    Whole,
    /// Not for `get`.
    Never,
}

macro_rules! names {
    ($($(#[$doc:meta])* $name:ident $text:literal $get:ident,)+) => {
        /// What `get` and `set` can name.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum SettingName { $($(#[$doc])* $name,)+ }

        impl SettingName {
            pub const ALL: &'static [Self] = &[$(Self::$name,)+];

            /// As it is typed.
            pub const fn text(self) -> &'static str {
                match self { $(Self::$name => $text,)+ }
            }

            const fn get_match(self) -> Match {
                match self { $(Self::$name => Match::$get,)+ }
            }
        }
    };
}

// The order is MeshCore's. It matters where one name starts with another.
names! {
    Radio "radio" Whole,
    Frequency "freq" Whole,
    AirtimeFactor "af" Whole,
    DutyCycle "dutycycle" Whole,
    InterferenceThreshold "int.thresh" Whole,
    Cad "cad" Whole,
    RxBoostedGain "radio.rxgain" Whole,
    TxPower "tx" Word,
    RxDelay "rxdelay" Whole,
    AgcResetInterval "agc.reset.interval" Whole,
    PathHashMode "path.hash.mode" Whole,
    MultiAcks "multi.acks" Whole,
    TxDelay "txdelay" Whole,
    DirectTxDelay "direct.txdelay" Whole,
    FemRxGain "radio.fem.rxgain" Whole,

    FloodAdvertInterval "flood.advert.interval" Start,
    AdvertInterval "advert.interval" Start,
    AdvertPosition "advert.loc" Start,
    GuestPassword "guest.password" Start,
    ReadOnlyPassword "ro.password" Start,
    PrivateKey "prv.key" Start,
    Name "name" Start,
    Repeat "repeat" Start,
    Latitude "lat" Start,
    Longitude "lon" Start,
    FloodMaxAdvert "flood.max.advert" Start,
    FloodMaxUnscoped "flood.max.unscoped" Start,
    FloodMax "flood.max" Start,
    OwnerInfo "owner.info" Start,
    LoopDetect "loop.detect" Start,
    PublicKey "public.key" Start,
    Role "role" Start,
    BridgeType "bridge.type" Start,
    BootloaderVersion "bootloader.ver" Start,
    AdcMultiplier "adc.multiplier" Start,
    PowerSupport "pwrmgt.support" Start,
    PowerSource "pwrmgt.source" Start,
    PowerBootReason "pwrmgt.bootreason" Start,
    PowerBootVoltage "pwrmgt.bootmv" Start,
    ExtraSpreadingFactors "extra.sf" Start,

    // From here on, MeshCore does not have them.
    AdminLogin "admin.login" Whole,
    KeyExport "key.export" Whole,
    AirtimeLimit "airtime.limit" Whole,
    UsbLog "usb.log" Whole,
    FloodSecondChance "flood.second.chance" Whole,
    TextAttempts "text.attempts" Whole,
    AutoAdd "auto.add" Whole,

    /// The command `password`, which is not a `set`.
    AdminPassword "password" Never,
}

/// What stops somebody from reading or changing something.
const USB_ONLY: Refusal<'static> = Refusal::Text("Error, USB only");
pub(super) const SIGNATURE_NEEDED: &str = "Error, needs USB or a signed command";

impl SettingName {
    /// Reads what follows `get `.
    pub(super) fn to_get(rest: &str, origin: Origin) -> Result<Self, Refusal<'_>> {
        let found = Self::ALL.iter().copied().find(|name| {
            let after = rest.strip_prefix(name.text());
            after.is_some_and(|after| match name.get_match() {
                Match::Start => true,
                Match::Word => after.is_empty() || after.starts_with(' '),
                Match::Whole => after.is_empty(),
                Match::Never => false,
            })
        });
        let name = found.ok_or(Refusal::UnknownName(rest))?;
        name.check_secret(origin)?;
        Ok(name)
    }

    /// Over the mesh, and with no more than a password, some cannot even be read.
    fn check_secret(self, origin: Origin) -> Result<(), Refusal<'static>> {
        match self {
            Self::PrivateKey if !may_handle_private_key(origin) => Err(USB_ONLY),
            Self::KeyExport if origin.is_remote() => Err(USB_ONLY),
            Self::AdminLogin if matches!(origin, Origin::StockAdmin { .. }) => {
                Err(Refusal::Text(SIGNATURE_NEEDED))
            }
            _ => Ok(()),
        }
    }
}

/// What `get` needs to know.
#[derive(Clone, Copy, Debug)]
pub struct Shown<'a> {
    pub settings: &'a Settings,
    /// The identity that is asked.
    pub slot: IdentitySlot,
    /// Its keys. `None` if it cannot be used.
    pub keys: Option<&'a IdentityKeys>,
    /// The limit on the time on air that is in force, per mille.
    pub legal_limit: Option<u16>,
}

impl SettingName {
    /// Writes the answer to `get`.
    pub fn show(self, node: &Shown<'_>, origin: Origin, reply: &mut Reply) {
        if let Err(refusal) = self.check_secret(origin) {
            return refusal.write(origin, reply);
        }
        let settings = node.settings;
        let identity = settings.identity(node.slot);
        let passwords = settings.passwords(node.slot);
        match self {
            Self::BootloaderVersion => return reply.push("Error: unsupported"),
            Self::AdcMultiplier if !settings.rules.board.adc_multiplier => {
                return reply.push("Error: unsupported");
            }
            Self::FemRxGain if !settings.rules.board.fem_rx_gain => {
                return reply.push("Error: unsupported");
            }
            Self::PowerSource | Self::PowerBootVoltage => {
                return reply.push("ERROR: Power management not supported");
            }
            Self::ExtraSpreadingFactors => return reply.push("No extra SF configured"),
            Self::PrivateKey if !settings.key_export => {
                return reply.push("Error, key export is off");
            }
            Self::PrivateKey | Self::PublicKey if node.keys.is_none() => {
                return reply.push("Error, no identity");
            }
            _ => {}
        }
        reply.push("> ");
        let number = |reply: &mut Reply, n: u32| reply.push_args(format_args!("{n}"));
        let float = |reply: &mut Reply, x: f32| reply.push_args(format_args!("{}", Cut7(x)));
        match self {
            Self::Radio => {
                let lora = settings.radio.lora;
                reply.push_args(format_args!(
                    "{},{},{},{}",
                    Cut7(megahertz(settings.radio.frequency)),
                    Rounded3(single(f64::from(lora.bandwidth.0) / 1e3)),
                    lora.sf,
                    lora.cr
                ));
            }
            Self::Frequency => float(reply, megahertz(settings.radio.frequency)),
            Self::AirtimeFactor => float(reply, settings.airtime_factor),
            Self::DutyCycle => push_duty_cycle(settings.airtime_factor, reply),
            Self::InterferenceThreshold => number(reply, settings.interference_threshold.into()),
            Self::Cad => reply.push(on_off(settings.cad)),
            Self::RxBoostedGain => reply.push(on_off(settings.rx_boosted_gain)),
            Self::TxPower => push_dbm(settings.tx_power, reply),
            Self::RxDelay => float(reply, settings.rx_delay_base),
            Self::AgcResetInterval => number(reply, agc_seconds(settings)),
            Self::PathHashMode => number(reply, settings.path_hash_mode.into()),
            Self::MultiAcks => number(reply, settings.multi_acks.into()),
            Self::TxDelay => float(reply, settings.tx_delay_factor),
            Self::DirectTxDelay => float(reply, settings.direct_tx_delay_factor),
            Self::FemRxGain => reply.push(on_off(settings.fem_rx_gain)),
            Self::FloodAdvertInterval => number(reply, identity.flood_advert_interval.into()),
            Self::AdvertInterval => number(reply, identity.advert_interval.into()),
            Self::AdvertPosition => reply.push(match settings.advert_position {
                AdvertPosition::None => "none",
                AdvertPosition::Share => "share",
                AdvertPosition::Prefs => "prefs",
            }),
            Self::GuestPassword => reply.push(shown(passwords.guest.as_ref())),
            Self::ReadOnlyPassword => reply.push(shown(passwords.read_only.as_ref())),
            Self::PrivateKey => {
                if let Some(keys) = node.keys {
                    reply.push_hex(keys.reveal_private());
                }
            }
            Self::PublicKey => {
                if let Some(keys) = node.keys {
                    reply.push_hex(&keys.public().0);
                }
            }
            Self::Name => reply.push(identity.name.as_str()),
            Self::Repeat => reply.push(on_off(settings.relay == RelayMode::On)),
            Self::Latitude => float(reply, single(settings.latitude)),
            Self::Longitude => float(reply, single(settings.longitude)),
            Self::FloodMaxAdvert => number(reply, settings.flood_max_advert.into()),
            Self::FloodMaxUnscoped => number(reply, settings.flood_max_unscoped.into()),
            Self::FloodMax => number(reply, settings.flood_max.into()),
            Self::OwnerInfo => {
                for (at, line) in identity.owner_info.as_str().split('\n').enumerate() {
                    if at > 0 {
                        reply.push("|");
                    }
                    reply.push(line);
                }
            }
            Self::LoopDetect => reply.push(match settings.loop_detect {
                LoopDetect::Off => "off",
                LoopDetect::Minimal => "minimal",
                LoopDetect::Moderate => "moderate",
                LoopDetect::Strict => "strict",
            }),
            Self::Role => reply.push(role(settings.rules.profile, node.slot)),
            Self::BridgeType => reply.push("none"),
            // 0 stands for the board's own value.
            Self::AdcMultiplier => {
                reply.push_args(format_args!("{:.3}", settings.adc_multiplier));
            }
            Self::PowerSupport => reply.push("unsupported"),
            Self::PowerBootReason => reply.push("Reset: Not available; Shutdown: Not available"),
            Self::AdminLogin => reply.push(on_off(settings.access.stock_admin)),
            Self::KeyExport => reply.push(on_off(settings.key_export)),
            Self::AirtimeLimit => {
                reply.push(on_off(settings.legal_limit != LegalLimit::Off));
                if let Some(limit) = node.legal_limit {
                    reply.push_args(format_args!(", {}.{}%", limit / 10, limit % 10));
                }
            }
            Self::UsbLog => reply.push(match settings.usb_log {
                UsbLog::Warnings => "warnings",
                UsbLog::Info => "info",
                UsbLog::Packets => "packets",
                UsbLog::Details => "details",
            }),
            Self::FloodSecondChance => reply.push(on_off(settings.relay_later_copy)),
            Self::TextAttempts => {
                let TextAttempts { direct, flood, .. } = settings.text_attempts;
                reply.push_args(format_args!("{direct},{flood}"));
            }
            Self::AutoAdd => reply.push(match with_hops(settings.auto_add, 0) {
                AutoAdd::ALL => "on",
                AutoAdd::NONE => "off",
                // Only the application can choose some kinds of nodes.
                _ => "partly",
            }),
            // Answered above, or never asked for.
            Self::BootloaderVersion
            | Self::PowerSource
            | Self::PowerBootVoltage
            | Self::ExtraSpreadingFactors
            | Self::AdminPassword => {}
        }
    }
}

const fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

fn shown(password: Option<&StoredPassword>) -> &str {
    password.map_or("", StoredPassword::reveal)
}

const fn role(profile: Profile, slot: IdentitySlot) -> &'static str {
    match (slot, profile.endpoint()) {
        (IdentitySlot::Endpoint, Some(EndpointKind::Chat)) => "companion",
        (IdentitySlot::Endpoint, Some(EndpointKind::Sensor)) => "sensor",
        (IdentitySlot::Relay, _) | (_, None) => "repeater",
    }
}

/// 0 if there is none yet.
fn megahertz(frequency: Option<Hertz>) -> f32 {
    single(f64::from(frequency.map_or(0, |Hertz(hertz)| hertz)) / 1e6)
}

/// `value` times `scale`, in whole hertz. `None` if there is no such frequency.
fn hertz(value: f64, scale: f64) -> Option<Hertz> {
    let hertz = libm::round(value * scale);
    if !(0.0..f64::from(u32::MAX)).contains(&hertz) {
        return None;
    }
    // In two halves, because each fits an `f32`.
    let (high, low) = (libm::floor(hertz / 65_536.0), hertz % 65_536.0);
    let high = u32::try_from(whole(single(high))).ok()?;
    let low = u32::try_from(whole(single(low))).ok()?;
    Some(Hertz(high * 65_536 + low))
}

fn agc_seconds(settings: &Settings) -> u32 {
    u32::from(settings.agc_reset_interval) * 4
}

/// The share of the time that the node may send, in percent (`CommonRadioPrefs.cpp:96`). Each
/// step is done as in MeshCore, so that the same factor gives the same text.
fn push_duty_cycle(airtime_factor: f32, reply: &mut Reply) {
    let percent = 100.0 / (airtime_factor + 1.0);
    let units = whole(percent);
    let tenths = whole((percent - units as f32) * 10.0 + 0.5);
    reply.push_args(format_args!("{units}.{tenths}%"));
}

/// MeshCore has whole numbers only. A board's own power can lie between them.
fn push_dbm(Dbm(quarters): Dbm, reply: &mut Reply) {
    if quarters % 4 == 0 {
        reply.push_args(format_args!("{}", quarters / 4));
    } else {
        reply.push_args(format_args!("{}", f32::from(quarters) / 4.0));
    }
}

/// A `set` that was read, but not checked against the limits of the node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Set<'a> {
    pub name: SettingName,
    value: Value<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Value<'a> {
    Setting(Setting<'a>),
    // These three depend on what is set now.
    Repeat(bool),
    Attempts { direct: u8, flood: u8 },
    AutoAdd(bool),
}

/// What follows `set `: a name and the text after the space.
pub(super) enum SetText<'a> {
    Setting(Set<'a>),
    /// A key that is to replace the node's own.
    PrivateKey(&'a str),
}

impl<'a> Set<'a> {
    /// Reads what follows `set `.
    pub(super) fn read(
        rest: &'a str,
        origin: Origin,
        slot: IdentitySlot,
    ) -> Result<SetText<'a>, Refusal<'a>> {
        let unknown = Refusal::UnknownConfig(rest);
        let find = |name: &SettingName| {
            let after = rest.strip_prefix(name.text())?;
            let after = match after.strip_prefix(' ') {
                Some(after) => after,
                // No value clears it.
                None if after.is_empty() && *name == SettingName::ReadOnlyPassword => "",
                None => return None,
            };
            Some((*name, after))
        };
        let (name, text) = SettingName::ALL.iter().find_map(find).ok_or(unknown)?;
        name.check_secret(origin)?;

        let on = text.starts_with("on");
        let strict = || match text {
            "on" => Ok(true),
            "off" => Ok(false),
            _ => Err(Refusal::Text("Error, must be on or off")),
        };
        let setting = match name {
            SettingName::PrivateKey => return Ok(SetText::PrivateKey(text)),
            // As if it did not exist, like MeshCore.
            SettingName::Frequency if origin.is_remote() => return Err(unknown),

            SettingName::Radio => {
                let (frequency, lora) = read_radio(&mut Parts::new(text, ','))
                    .ok_or(Refusal::Text("Error, invalid radio params"))?;
                SettingOf::Radio(frequency, lora)
            }
            SettingName::Frequency => {
                SettingOf::Frequency(hertz(atof(text), 1e6).unwrap_or(Hertz(0)))
            }
            SettingName::AirtimeFactor => {
                let value = strtof(text)
                    .filter(|value| looks_like_a_number(text) && (0.0..=9.0).contains(value));
                SettingOf::AirtimeFactor(value.ok_or(Refusal::Text("ERROR: af must be 0-9"))?)
            }
            SettingName::DutyCycle => {
                let percent = single(atof(text));
                if !looks_like_a_number(text) || !(1.0..=100.0).contains(&percent) {
                    return Err(Refusal::Text("ERROR: dutycycle must be 1-100"));
                }
                SettingOf::AirtimeFactor(100.0 / percent - 1.0)
            }
            SettingName::InterferenceThreshold => SettingOf::InterferenceThreshold(atoi(text)),
            SettingName::Cad => SettingOf::Cad(on),
            SettingName::RxBoostedGain => SettingOf::RxBoostedGain(on),
            SettingName::FemRxGain => match text {
                _ if on => SettingOf::FemRxGain(true),
                _ if text.starts_with("off") => SettingOf::FemRxGain(false),
                _ => return Err(Refusal::Text("Error: state must be on or off")),
            },
            SettingName::TxPower => {
                let limit = i32::from(i16::MAX);
                let dbm = i16::try_from(atoi(text).clamp(-limit, limit)).unwrap_or(i16::MAX);
                SettingOf::TxPower(Dbm::from_whole(dbm))
            }
            SettingName::RxDelay => SettingOf::RxDelayBase(single(atof(text))),
            SettingName::TxDelay => SettingOf::TxDelayFactor(single(atof(text))),
            SettingName::DirectTxDelay => SettingOf::DirectTxDelayFactor(single(atof(text))),
            SettingName::AgcResetInterval => SettingOf::AgcResetInterval(atoi(text)),
            SettingName::PathHashMode => SettingOf::PathHashMode(atoi(text)),
            SettingName::MultiAcks => SettingOf::MultiAcks(atoi(text)),
            SettingName::FloodAdvertInterval => {
                SettingOf::FloodAdvertInterval(slot, positive(digits_only(text)))
            }
            SettingName::AdvertInterval => {
                SettingOf::AdvertInterval(slot, positive(digits_only(text)))
            }
            SettingName::AdvertPosition => SettingOf::AdvertPosition(
                one_of(
                    text,
                    &[
                        ("none", AdvertPosition::None),
                        ("share", AdvertPosition::Share),
                        ("prefs", AdvertPosition::Prefs),
                    ],
                )
                .ok_or(Refusal::Text("Error, invalid policy"))?,
            ),
            SettingName::LoopDetect => SettingOf::LoopDetect(
                one_of(
                    text,
                    &[
                        ("off", LoopDetect::Off),
                        ("minimal", LoopDetect::Minimal),
                        ("moderate", LoopDetect::Moderate),
                        ("strict", LoopDetect::Strict),
                    ],
                )
                .ok_or(Refusal::Text(
                    "Error, must be: off, minimal, moderate, or strict",
                ))?,
            ),
            SettingName::GuestPassword => SettingOf::GuestPassword(slot, text),
            SettingName::ReadOnlyPassword => SettingOf::ReadOnlyPassword(slot, text),
            SettingName::Name => SettingOf::Name(slot, text),
            SettingName::OwnerInfo => SettingOf::OwnerInfo(slot, text),
            // Anything else turns it on, as in MeshCore.
            SettingName::Repeat => return Ok(name.with(Value::Repeat(!text.starts_with("off")))),
            SettingName::Latitude => SettingOf::Latitude(atof(text)),
            SettingName::Longitude => SettingOf::Longitude(atof(text)),
            SettingName::FloodMaxAdvert => SettingOf::FloodMaxAdvert(atoi(text)),
            SettingName::FloodMaxUnscoped => SettingOf::FloodMaxUnscoped(atoi(text)),
            SettingName::FloodMax => SettingOf::FloodMax(atoi(text)),
            SettingName::AdcMultiplier => SettingOf::AdcMultiplier(single(atof(text))),

            SettingName::AdminLogin => SettingOf::StockAdmin(strict()?),
            SettingName::KeyExport => SettingOf::KeyExport(strict()?),
            SettingName::AirtimeLimit => SettingOf::LegalLimit(if strict()? {
                LegalLimit::Auto
            } else {
                LegalLimit::Off
            }),
            SettingName::UsbLog => SettingOf::UsbLog(match text {
                "warnings" => UsbLog::Warnings,
                "info" => UsbLog::Info,
                "packets" => UsbLog::Packets,
                "details" => UsbLog::Details,
                _ => {
                    return Err(Refusal::Text(
                        "Error, must be: warnings, info, packets, or details",
                    ));
                }
            }),
            SettingName::FloodSecondChance => SettingOf::RelayLaterCopy(strict()?),
            SettingName::TextAttempts => {
                let read = || {
                    let (direct, flood) = text.split_once(',')?;
                    Some(Value::Attempts {
                        direct: direct.parse().ok()?,
                        flood: flood.parse().ok()?,
                    })
                };
                return Ok(name.with(read().ok_or(Refusal::Text(ATTEMPTS))?));
            }
            SettingName::AutoAdd => return Ok(name.with(Value::AutoAdd(strict()?))),

            SettingName::PublicKey
            | SettingName::Role
            | SettingName::BridgeType
            | SettingName::BootloaderVersion
            | SettingName::PowerSupport
            | SettingName::PowerSource
            | SettingName::PowerBootReason
            | SettingName::PowerBootVoltage
            | SettingName::ExtraSpreadingFactors
            | SettingName::AdminPassword => return Err(unknown),
        };
        Ok(name.with(Value::Setting(setting)))
    }

    /// The command `password`.
    pub(super) const fn admin_password(password: &'a str, slot: IdentitySlot) -> Self {
        Self {
            name: SettingName::AdminPassword,
            value: Value::Setting(SettingOf::AdminPassword(slot, password)),
        }
    }

    /// The change to make, where `now` is what is set.
    pub const fn change(&self, now: &Settings) -> Setting<'a> {
        match self.value {
            Value::Setting(setting) => setting,
            Value::Repeat(true) => SettingOf::Relay(RelayMode::On),
            // A relay that is disabled repeats nothing. Pausing would enable it.
            Value::Repeat(false) => SettingOf::Relay(match now.relay {
                RelayMode::Disabled => RelayMode::Disabled,
                RelayMode::Paused | RelayMode::On => RelayMode::Paused,
            }),
            Value::Attempts { direct, flood } => SettingOf::TextAttempts(TextAttempts {
                direct,
                flood,
                no_path: now.text_attempts.no_path,
            }),
            Value::AutoAdd(on) => {
                let kinds = if on { AutoAdd::ALL } else { AutoAdd::NONE };
                SettingOf::AutoAdd(with_hops(kinds, now.auto_add.max_hops))
            }
        }
    }
}

const ATTEMPTS: &str = "Error, must be 1-4 in total";

const fn with_hops(add: AutoAdd, max_hops: u8) -> AutoAdd {
    AutoAdd { max_hops, ..add }
}

fn positive(n: u32) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

fn one_of<T: Copy>(text: &str, all: &[(&str, T)]) -> Option<T> {
    let found = all.iter().find(|(name, _)| text.starts_with(name));
    found.map(|(_, value)| *value)
}

/// Frequency in MHz, bandwidth in kHz, spreading factor and coding rate. Whether a radio can use
/// them is only checked for the last three.
pub(super) fn read_radio(parts: &mut Parts<'_>) -> Option<(Hertz, LoraParams)> {
    let frequency = hertz(atof(parts.next()?), 1e6)?;
    let bandwidth = hertz(f64::from(strtof(parts.next()?)?), 1e3)?;
    let sf = u8::try_from(atoi(parts.next()?)).ok()?;
    let cr = u8::try_from(atoi(parts.next()?)).ok()?;
    let lora = LoraParams { bandwidth, sf, cr };
    lora.is_valid().then_some((frequency, lora))
}

impl SettingName {
    const fn with(self, value: Value<'_>) -> SetText<'_> {
        SetText::Setting(Set { name: self, value })
    }

    /// Writes the answer to a `set` that was made. `new` are the settings with the change, and
    /// `slot` is the identity that was asked.
    pub fn accepted(self, new: &Settings, slot: IdentitySlot, reply: &mut Reply) {
        match self {
            Self::Radio | Self::Frequency => reply.push("OK - reboot to apply"),
            Self::DutyCycle => {
                reply.push("OK - ");
                push_duty_cycle(new.airtime_factor, reply);
            }
            Self::AgcResetInterval => reply.push_args(format_args!(
                "OK - interval rounded to {}",
                agc_seconds(new)
            )),
            Self::FemRxGain => {
                reply.push("OK - LoRa FEM RX gain ");
                reply.push(on_off(new.fem_rx_gain));
            }
            Self::Repeat => reply.push(if new.relay == RelayMode::On {
                "OK - repeat is now ON"
            } else {
                "OK - repeat is now OFF"
            }),
            Self::AdcMultiplier if new.adc_multiplier == 0.0 => {
                reply.push("OK - using default board multiplier");
            }
            Self::AdcMultiplier => reply.push_args(format_args!(
                "OK - multiplier set to {:.3}",
                new.adc_multiplier
            )),
            // Repeated so that the admin sees a mistake in time.
            Self::AdminPassword => {
                reply.push("password now: ");
                reply.push(shown(new.passwords(slot).admin.as_ref()));
            }
            _ => reply.push("OK"),
        }
    }

    /// Writes the answer to a `set` that was not made. `now` is what is set.
    pub fn refused(self, error: &ChangeError, now: &Settings, reply: &mut Reply) {
        let error = match error {
            ChangeError::Settings(error) => error,
            ChangeError::Busy => return reply.push("Err - busy"),
            ChangeError::Save(_) => return reply.push("Err - save failed"),
            _ => return reply.push("Error"),
        };
        match error {
            SettingsError::OutOfRange(_) | SettingsError::NotANumber(_) => {
                self.out_of_range(now, reply);
            }
            SettingsError::TooLong(_) => {
                let max = match self {
                    Self::Name => IdentitySettings::NAME,
                    Self::OwnerInfo => IdentitySettings::OWNER_INFO,
                    _ => StoredPassword::MAX,
                };
                reply.push_args(format_args!("Error, max {max} bytes"));
            }
            SettingsError::PasswordInUse(_) => reply.push(match self {
                Self::GuestPassword => "Error, must differ from admin and ro passwords",
                Self::ReadOnlyPassword => "Error, must differ from admin and guest passwords",
                _ => "Error, must differ from guest and ro passwords",
            }),
            SettingsError::Relay(refusal) => reply.push_args(format_args!("Error, {refusal}")),
            SettingsError::BadCharacters(_) => reply.push("Error, bad chars"),
            SettingsError::Empty(_) => reply.push("Error, password is empty"),
            SettingsError::UsbOnly(_) | SettingsError::NotOverMesh(_) => {
                USB_ONLY.write(Origin::Usb, reply);
            }
            SettingsError::SignatureNeeded(_) => reply.push(SIGNATURE_NEEDED),
            SettingsError::OtherIdentity(_) => {
                reply.push("Error, belongs to the other identity");
            }
            SettingsError::ImageUnconfirmed(_) => {
                reply.push("Error, new firmware is not confirmed yet");
            }
            SettingsError::Unsupported(_) => reply.push("Error: unsupported"),
            SettingsError::ApplicationOnly(_) | SettingsError::TwoRecords => reply.push("Error"),
        }
    }

    fn out_of_range(self, now: &Settings, reply: &mut Reply) {
        reply.push(match self {
            Self::Radio => "Error, invalid radio params",
            Self::AirtimeFactor => "ERROR: af must be 0-9",
            Self::DutyCycle => "ERROR: dutycycle must be 1-100",
            Self::RxDelay => "Error, must be 0-20",
            Self::TxDelay | Self::DirectTxDelay => "Error, must be 0-2",
            Self::PathHashMode => "Error, must be 0,1, or 2",
            Self::FloodMax | Self::FloodMaxAdvert | Self::FloodMaxUnscoped => "Error, max 64",
            Self::AdvertInterval => "Error: interval range is 60-240 minutes",
            Self::FloodAdvertInterval => "Error: interval range is 3-168 hours",
            Self::TextAttempts => ATTEMPTS,
            // MeshCore takes the rest whatever they are, so these texts are ours.
            Self::InterferenceThreshold => "Error, must be 0-255",
            Self::AgcResetInterval => "Error, must be 0-1020",
            Self::MultiAcks => "Error, must be 0 or 1",
            Self::Latitude => "Error, must be -90 to 90",
            Self::Longitude => "Error, must be -180 to 180",
            Self::AdcMultiplier => "Error, must be 0-10",
            Self::TxPower => {
                let (Dbm(min), Dbm(max)) = now.power_range();
                // Whole numbers inside the range.
                let (min, max) = (-(-min).div_euclid(4), max.div_euclid(4));
                return reply.push_args(format_args!("Error, must be {min} to {max}"));
            }
            Self::Frequency => {
                let (min, max) = now.frequency_range();
                let mhz =
                    |hertz: Hertz| fmt::from_fn(move |f| write!(f, "{}", f64::from(hertz.0) / 1e6));
                let (min, max) = (mhz(min), mhz(max));
                return reply.push_args(format_args!("Error, must be {min} to {max} MHz"));
            }
            _ => "Error",
        });
    }
}

/// Writes the answer to a [`Command::SetPrivateKey`](super::Command::SetPrivateKey). `None` if the
/// key was refused.
pub fn key_replaced(new: Option<&PublicKey>, reply: &mut Reply) {
    match new {
        Some(key) => {
            reply.push("OK, reboot to apply! New pubkey: ");
            reply.push_hex(&key.0);
        }
        None => reply.push(BAD_KEY),
    }
}

pub(super) const BAD_KEY: &str = "Error, bad key";
