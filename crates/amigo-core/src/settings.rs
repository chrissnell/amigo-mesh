//! Settings, their defaults and ranges, and who may change them.
//!
//! [`Settings::apply`] is the only way to change them while a node runs. Commands, the
//! application and the end of a trial all use it.

use core::fmt;

use amigo_proto::PathHashSize;
use amigo_radio::{Dbm, Duration, Hertz, LoraParams};

use crate::config::{BoardLimits, EndpointKind, NodeConfig, Profile};
use crate::event::{Hidden, RecordKey};
use crate::types::{EpochSecs, IdentitySlot, Origin, ShortStr, StoredPassword};

/// All settings of a node.
///
/// Read them as they are. To change one, use [`apply`](Self::apply), which checks it. To load
/// saved ones, start with [`new`](Self::new) and `apply` each as [`Origin::Application`], so
/// that a value out of range leaves the default. Then set the trials.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Settings {
    /// Takes effect at the next start.
    pub radio: RadioValues,
    /// At the antenna.
    pub tx_power: Dbm,
    /// Silence after sending, as a multiple of the time on air. 0 to 99, which is a share of the
    /// time of 100 to 1 percent.
    pub airtime_factor: f32,
    pub rx_delay_base: f32,
    pub tx_delay_factor: f32,
    pub direct_tx_delay_factor: f32,
    /// Scan the channel before sending.
    pub cad: bool,
    /// In dB above the noise. 0 is off.
    pub interference_threshold: u8,
    /// In units of 4 seconds. 0 is off.
    pub agc_reset_interval: u8,
    /// Extra copies of an acknowledgement.
    pub multi_acks: u8,
    /// Bytes for each hop in a path, less one.
    pub path_hash_mode: u8,
    pub rx_boosted_gain: bool,
    pub fem_rx_gain: bool,
    pub fem_tx_gain: bool,
    /// In degrees. As `f64`, so that cutting it to millionths gives the same bytes as MeshCore.
    pub latitude: f64,
    pub longitude: f64,
    pub advert_position: AdvertPosition,
    /// 0 is the board's own.
    pub adc_multiplier: f32,
    /// When regions were last saved. Searches can ask for nodes that changed since then.
    pub discovery_modified: EpochSecs,

    pub relay: RelayMode,
    /// Hops that a flood may have behind it and still be relayed, as are the next two.
    pub flood_max: u8,
    pub flood_max_unscoped: u8,
    pub flood_max_advert: u8,
    pub loop_detect: LoopDetect,

    /// By [`IdentitySlot`]: endpoint, relay.
    pub identities: [IdentitySettings; 2],

    pub legal_limit: LegalLimit,
    /// Judge a later copy of a flood again, if the first came by a longer way.
    pub relay_later_copy: bool,
    pub auto_add: AutoAdd,
    pub text_attempts: TextAttempts,
    pub usb_log: UsbLog,
    /// The private key can be read over USB.
    pub key_export: bool,
    pub safe_mode: SafeModePolicy,

    /// Of `radio`.
    pub radio_trial: Option<Trial<RadioValues>>,
    /// Of `tx_power`.
    pub power_trial: Option<Trial<Dbm>>,

    /// Saved in a record of its own, [`RecordKey::Access`].
    pub access: AccessSettings,
    /// Never saved.
    pub rules: Rules,
}

/// What both ends of a link must share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct RadioValues {
    /// There is no default. Without it, the node does not send.
    pub frequency: Option<Hertz>,
    pub lora: LoraParams,
}

/// Settings that each identity has for itself.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct IdentitySettings {
    pub name: ShortStr<{ IdentitySettings::NAME }>,
    /// In minutes, even. 0 is off.
    pub advert_interval: u8,
    /// In hours. 0 is off.
    pub flood_advert_interval: u8,
    pub owner_info: ShortStr<{ IdentitySettings::OWNER_INFO }>,
}

impl IdentitySettings {
    /// Longest name in bytes (`CommonCLI.h`).
    pub const NAME: usize = 31;
    /// Longest owner information in bytes.
    pub const OWNER_INFO: usize = 119;
}

/// Who can log in.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct AccessSettings {
    /// By [`IdentitySlot`]: endpoint, relay.
    pub passwords: [Passwords; 2],
    /// Allow admin by password, at MeshCore's level of protection.
    pub stock_admin: bool,
}

/// The passwords of one identity. Without one, that kind of login is off.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Passwords {
    pub admin: Option<StoredPassword>,
    pub guest: Option<StoredPassword>,
    pub read_only: Option<StoredPassword>,
}

impl Passwords {
    fn differ(&self) -> bool {
        let differ = |a: &Option<StoredPassword>, b: &Option<StoredPassword>| a.is_none() || a != b;
        differ(&self.admin, &self.guest)
            && differ(&self.admin, &self.read_only)
            && differ(&self.guest, &self.read_only)
    }
}

/// What settings must agree with. Only the last can change while the node runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Rules {
    pub profile: Profile,
    pub relay_allowed: bool,
    pub sleeps: bool,
    pub board: BoardLimits,
    /// The running firmware will not be replaced by the one before it at the next start. Until
    /// then, nothing that needs a restart is accepted over the mesh.
    pub image_confirmed: bool,
}

impl Rules {
    pub const fn new(config: &NodeConfig, image_confirmed: bool) -> Self {
        Self {
            profile: config.profile,
            relay_allowed: config.relay_allowed,
            sleeps: config.sleeps,
            board: config.board,
            image_confirmed,
        }
    }
}

/// Which position is in adverts (`CommonCLI.cpp:476`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum AdvertPosition {
    None,
    /// The one from a sensor.
    Share,
    /// The one in the settings.
    Prefs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum RelayMode {
    /// As if there were no relay identity.
    Disabled,
    /// Answers, but relays nothing. MeshCore's `repeat off`.
    Paused,
    On,
}

/// How many times our own hash may be in a flood's path (`CommonCLI.cpp:584`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum LoopDetect {
    Off,
    Minimal,
    Moderate,
    Strict,
}

/// The legal limit on the time on air in an hour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum LegalLimit {
    /// By frequency, where a limit is known.
    Auto,
    Off,
    /// 1 to 1000.
    PerMille(u16),
}

/// Which nodes become contacts when their advert is heard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct AutoAdd {
    pub chat: bool,
    pub repeater: bool,
    pub room: bool,
    pub sensor: bool,
    /// Only with fewer hops than this. 1 is direct reach, and 0 is no limit.
    pub max_hops: u8,
}

impl AutoAdd {
    pub const ALL: Self = Self {
        chat: true,
        repeater: true,
        room: true,
        sensor: true,
        max_hops: 0,
    };
    pub const NONE: Self = Self {
        chat: false,
        repeater: false,
        room: false,
        sensor: false,
        max_hops: 0,
    };
}

/// How often a text is sent until it is acknowledged: 1 to 4 times in all, because there are only
/// four attempt numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct TextAttempts {
    /// Along a known path.
    pub direct: u8,
    /// Then as a flood.
    pub flood: u8,
    /// As a flood, if no path was known at the start.
    pub no_path: u8,
}

/// What the log on USB shows. Each level also shows what the ones before it show.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum UsbLog {
    Warnings,
    Info,
    /// One line for each packet.
    Packets,
    /// Also its path, and what it says without being opened.
    Details,
}

/// When a node that keeps crashing is awake.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum SafeModePolicy {
    AlwaysAwake,
    /// For nodes on battery.
    Windows {
        awake: Duration,
        asleep: Duration,
    },
}

/// A change that is undone unless it is confirmed. It is part of the record that it protects,
/// so that one save covers both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Trial<T> {
    /// The last confirmed value.
    pub old: T,
    /// Undone only if this is still the value.
    pub new: T,
    pub phase: TrialPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum TrialPhase {
    /// Begins at the next start.
    Armed,
    Running,
}

macro_rules! settings {
    (
        values { $($(#[$doc:meta])* $name:ident($($arg:ident: $ty:ty),+),)+ }
        texts { $($(#[$tdoc:meta])* $tname:ident,)+ }
    ) => {
        /// A new value for one setting, with `S` for texts. See [`Setting`].
        ///
        /// Whole numbers have the type that parsing a command gives, so that none is cut
        /// before it is checked.
        #[derive(Clone, Copy, PartialEq)]
        #[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
        pub enum SettingOf<S> {
            $($(#[$doc])* $name($($ty),+),)+
            $($(#[$tdoc])* $tname(IdentitySlot, S),)+
        }

        /// Names a setting, for example in an error.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
        pub enum SettingKey {
            $($name,)+
            $($tname,)+
        }

        impl SettingKey {
            pub const ALL: &'static [Self] = &[$(Self::$name,)+ $(Self::$tname,)+];
        }

        /// Without passwords.
        impl<S: AsRef<str>> fmt::Debug for SettingOf<S> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    $(Self::$name($($arg),+) => {
                        f.debug_tuple(stringify!($name))$(.field($arg))+.finish()
                    })+
                    $(Self::$tname(slot, text) => {
                        let mut out = f.debug_tuple(stringify!($tname));
                        out.field(slot);
                        if self.key().is_password() {
                            out.field(&Hidden(text.as_ref().len())).finish()
                        } else {
                            out.field(&text.as_ref()).finish()
                        }
                    })+
                }
            }
        }

        impl<S> SettingOf<S> {
            pub const fn key(&self) -> SettingKey {
                match self {
                    $(Self::$name(..) => SettingKey::$name,)+
                    $(Self::$tname(..) => SettingKey::$tname,)+
                }
            }

            /// The identity that it belongs to. `None` if it is for the whole node.
            pub const fn identity(&self) -> Option<IdentitySlot> {
                match self {
                    Self::AdvertInterval(slot, _)
                    | Self::FloodAdvertInterval(slot, _)
                    $(| Self::$tname(slot, _))+ => Some(*slot),
                    _ => None,
                }
            }

            /// The same with another type for texts.
            pub fn map<'s, T>(&'s self, text: impl FnOnce(&'s S) -> T) -> SettingOf<T> {
                match self {
                    $(Self::$name($($arg),+) => SettingOf::$name($(*$arg),+),)+
                    $(Self::$tname(slot, value) => SettingOf::$tname(*slot, text(value)),)+
                }
            }
        }
    };
}

settings! {
    values {
        /// Takes effect at the next start. Refused over the mesh, unlike `Radio`.
        Frequency(value: Hertz),
        /// Takes effect at the next start.
        Radio(frequency: Hertz, lora: LoraParams),
        TxPower(value: Dbm),
        /// 0 to 99, as `set dutycycle` needs. `set af` takes only 0 to 9, and must check that
        /// itself (`CommonRadioPrefs.cpp:88`).
        AirtimeFactor(value: f32),
        RxDelayBase(value: f32),
        TxDelayFactor(value: f32),
        DirectTxDelayFactor(value: f32),
        Cad(on: bool),
        InterferenceThreshold(db: i32),
        /// In seconds, rounded down to a multiple of 4.
        AgcResetInterval(seconds: i32),
        MultiAcks(value: i32),
        PathHashMode(value: i32),
        RxBoostedGain(on: bool),
        FemRxGain(on: bool),
        FemTxGain(on: bool),
        Latitude(degrees: f64),
        Longitude(degrees: f64),
        AdvertPosition(value: AdvertPosition),
        AdcMultiplier(value: f32),
        DiscoveryModified(value: EpochSecs),
        Relay(value: RelayMode),
        FloodMax(hops: i32),
        FloodMaxUnscoped(hops: i32),
        FloodMaxAdvert(hops: i32),
        LoopDetect(value: LoopDetect),
        /// In minutes. An odd number loses one.
        AdvertInterval(slot: IdentitySlot, minutes: i32),
        FloodAdvertInterval(slot: IdentitySlot, hours: i32),
        LegalLimit(value: LegalLimit),
        RelayLaterCopy(on: bool),
        AutoAdd(value: AutoAdd),
        TextAttempts(value: TextAttempts),
        UsbLog(value: UsbLog),
        KeyExport(on: bool),
        SafeMode(value: SafeModePolicy),
        StockAdmin(on: bool),
    }
    texts {
        Name,
        /// `|` becomes a new line.
        OwnerInfo,
        /// Empty is refused.
        AdminPassword,
        /// Empty turns guest logins off.
        GuestPassword,
        /// Empty turns read-only logins off.
        ReadOnlyPassword,
    }
}

/// A new value for one setting.
pub type Setting<'a> = SettingOf<&'a str>;

impl SettingKey {
    pub const fn is_password(self) -> bool {
        matches!(
            self,
            Self::AdminPassword | Self::GuestPassword | Self::ReadOnlyPassword
        )
    }

    /// The record that this setting is saved in.
    pub const fn record(self) -> RecordKey {
        match self {
            Self::StockAdmin
            | Self::AdminPassword
            | Self::GuestPassword
            | Self::ReadOnlyPassword => RecordKey::Access,
            _ => RecordKey::Settings,
        }
    }
}

/// Changes that are made together or not at all. All must belong to the same record.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingsChange<'a>(pub &'a [Setting<'a>]);

/// When a change takes effect. For a group, the last that applies to any of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Applied {
    Now,
    AfterReboot,
    /// Undone unless it is confirmed. New radio settings also wait for the next start.
    Trial,
}

/// Why a change was refused. Nothing of its group was applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum SettingsError {
    OutOfRange(SettingKey),
    NotANumber(SettingKey),
    BadCharacters(SettingKey),
    TooLong(SettingKey),
    Empty(SettingKey),
    /// The three passwords of an identity must differ. This one is the same as another.
    PasswordInUse(SettingKey),
    UsbOnly(SettingKey),
    /// A login with a password is not enough.
    SignatureNeeded(SettingKey),
    /// Only the application or USB can change it.
    NotOverMesh(SettingKey),
    ApplicationOnly(SettingKey),
    /// It belongs to this node's other identity, where the sender has no rights.
    OtherIdentity(SettingKey),
    /// It needs a restart, which would also bring back the firmware from before the update.
    ImageUnconfirmed(SettingKey),
    /// The board cannot do this.
    Unsupported(SettingKey),
    Relay(RelayRefusal),
    /// One save cannot cover them all.
    TwoRecords,
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange(key) => write!(f, "{key:?} is out of range"),
            Self::NotANumber(key) => write!(f, "{key:?} is not a number"),
            Self::BadCharacters(key) => write!(f, "{key:?} has characters that are not allowed"),
            Self::TooLong(key) => write!(f, "{key:?} is too long"),
            Self::Empty(key) => write!(f, "{key:?} is empty"),
            Self::PasswordInUse(key) => write!(f, "{key:?} is the same as another password"),
            Self::UsbOnly(key) => write!(f, "{key:?} can only be changed over USB"),
            Self::SignatureNeeded(key) => write!(f, "{key:?} needs USB or a signed command"),
            Self::NotOverMesh(key) => write!(f, "{key:?} cannot be changed over the mesh"),
            Self::ApplicationOnly(key) => write!(f, "{key:?} is set by the application"),
            Self::OtherIdentity(key) => write!(f, "{key:?} belongs to the other identity"),
            Self::ImageUnconfirmed(key) => {
                write!(f, "{key:?} must wait until the new firmware is confirmed")
            }
            Self::Unsupported(key) => write!(f, "this board does not have {key:?}"),
            Self::Relay(refusal) => refusal.fmt(f),
            Self::TwoRecords => f.write_str("these settings cannot be changed together"),
        }
    }
}

impl core::error::Error for SettingsError {}

/// Why relaying cannot be changed like this.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum RelayRefusal {
    /// By the application's code.
    NotAllowed,
    /// This kind of node has no relay identity.
    NoIdentity,
    /// It would miss most packets.
    Sleeps,
    /// A repeater does nothing else.
    OnlyRelays,
    /// It can be paused and resumed over the mesh, but not disabled and enabled.
    NotOverMesh,
}

impl fmt::Display for RelayRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAllowed => "relaying is not allowed on this node",
            Self::NoIdentity => "this kind of node does not relay",
            Self::Sleeps => "a node that sleeps cannot relay",
            Self::OnlyRelays => "a repeater can be paused but not disabled",
            Self::NotOverMesh => "relaying cannot be enabled or disabled over the mesh",
        })
    }
}

/// Reading and replacing a private key is for USB only, whatever the settings say.
pub const fn may_handle_private_key(origin: Origin) -> bool {
    matches!(origin, Origin::Usb)
}

impl Settings {
    /// Power range of MeshCore's command, before the board narrows it (`CommonCLI.cpp:116`).
    const POWER: (Dbm, Dbm) = (Dbm::from_whole(-9), Dbm::from_whole(30));
    /// Frequency range of MeshCore's command (`CommonRadioPrefs.cpp:64`).
    const FREQUENCY: (Hertz, Hertz) = (Hertz(150_000_000), Hertz(2_500_000_000));

    /// The defaults for a kind of node. The application's own come on top.
    pub fn new(rules: Rules) -> Self {
        let endpoint = rules.profile.endpoint();
        let has_relay = rules.profile.has_relay();
        let identity = |flood_advert_interval| IdentitySettings {
            name: ShortStr::EMPTY,
            advert_interval: 0,
            flood_advert_interval,
            owner_info: ShortStr::EMPTY,
        };
        Self {
            radio: RadioValues {
                frequency: None,
                lora: LoraParams {
                    bandwidth: Hertz(62_500),
                    sf: 8,
                    cr: 5,
                },
            },
            tx_power: rules.board.default_power,
            airtime_factor: 1.0,
            rx_delay_base: 0.0,
            tx_delay_factor: 0.5,
            direct_tx_delay_factor: if has_relay { 0.3 } else { 0.2 },
            cad: false,
            interference_threshold: 0,
            agc_reset_interval: 0,
            multi_acks: 0,
            path_hash_mode: 0,
            rx_boosted_gain: true,
            fem_rx_gain: true,
            fem_tx_gain: false,
            latitude: 0.0,
            longitude: 0.0,
            // As in MeshCore: a companion does not tell where it is (`CompanionNodePrefs.h:35`), and
            // a server does (`simple_repeater/MyMesh.cpp:1061`). One setting is for both identities,
            // so a person's node that is also a repeater does not tell either.
            advert_position: match rules.profile {
                Profile::Companion | Profile::Combined(EndpointKind::Chat) => AdvertPosition::None,
                Profile::Sensor | Profile::Repeater | Profile::Combined(EndpointKind::Sensor) => {
                    AdvertPosition::Prefs
                }
            },
            adc_multiplier: 0.0,
            discovery_modified: EpochSecs(0),
            relay: if rules.profile == Profile::Repeater && rules.relay_allowed {
                RelayMode::On
            } else {
                RelayMode::Disabled
            },
            flood_max: 64,
            flood_max_unscoped: 64,
            flood_max_advert: 8,
            loop_detect: LoopDetect::Minimal,
            identities: [identity(0), identity(47)],
            legal_limit: LegalLimit::Auto,
            relay_later_copy: false,
            auto_add: if endpoint == Some(EndpointKind::Chat) {
                AutoAdd::ALL
            } else {
                AutoAdd::NONE
            },
            text_attempts: TextAttempts {
                direct: 3,
                flood: 1,
                no_path: 3,
            },
            usb_log: UsbLog::Warnings,
            key_export: false,
            safe_mode: SafeModePolicy::AlwaysAwake,
            radio_trial: None,
            power_trial: None,
            access: AccessSettings {
                passwords: [Passwords::default(), Passwords::default()],
                stock_admin: true,
            },
            rules,
        }
    }

    pub const fn identity(&self, slot: IdentitySlot) -> &IdentitySettings {
        let [endpoint, relay] = &self.identities;
        match slot {
            IdentitySlot::Endpoint => endpoint,
            IdentitySlot::Relay => relay,
        }
    }

    pub const fn passwords(&self, slot: IdentitySlot) -> &Passwords {
        let [endpoint, relay] = &self.access.passwords;
        match slot {
            IdentitySlot::Endpoint => endpoint,
            IdentitySlot::Relay => relay,
        }
    }

    /// Lowest and highest power that can be set.
    pub fn power_range(&self) -> (Dbm, Dbm) {
        let (min, max) = Self::POWER;
        let board = &self.rules.board;
        (min.max(board.min_power), max.min(board.max_power))
    }

    /// Lowest and highest frequency that can be set.
    pub fn frequency_range(&self) -> (Hertz, Hertz) {
        let (min, max) = Self::FREQUENCY;
        let board = &self.rules.board;
        (min.max(board.min_frequency), max.min(board.max_frequency))
    }

    /// Bytes for each hop in the paths of our own floods.
    pub const fn path_hash_size(&self) -> PathHashSize {
        match self.path_hash_mode {
            0 => PathHashSize::One,
            1 => PathHashSize::Two,
            _ => PathHashSize::Three,
        }
    }

    /// Checks a group of changes and makes all of them, or none.
    ///
    /// Call it on a copy, save that, and use it once it is saved.
    pub fn apply(
        &mut self,
        change: SettingsChange<'_>,
        origin: Origin,
    ) -> Result<Applied, SettingsError> {
        let SettingsChange(changes) = change;
        if let [first, rest @ ..] = changes {
            let record = first.key().record();
            if rest.iter().any(|other| other.key().record() != record) {
                return Err(SettingsError::TwoRecords);
            }
        }
        let mut new = self.clone();
        let mut applied = Applied::Now;
        for change in changes {
            applied = applied.max(new.apply_one(change, origin)?);
        }
        // After the whole group, so that two passwords can be exchanged.
        for change in changes {
            new.check_passwords(change)?;
        }
        *self = new;
        Ok(applied)
    }

    fn apply_one(
        &mut self,
        change: &Setting<'_>,
        origin: Origin,
    ) -> Result<Applied, SettingsError> {
        let key = change.key();
        if change
            .identity()
            .is_some_and(|slot| !origin.may_change(slot))
        {
            return Err(SettingsError::OtherIdentity(key));
        }
        self.check_origin(key, origin)?;
        let mut applied = Applied::Now;
        match *change {
            SettingOf::Frequency(frequency) => {
                applied = self.set_radio(key, frequency, self.radio.lora, origin)?;
            }
            SettingOf::Radio(frequency, lora) => {
                applied = self.set_radio(key, frequency, lora, origin)?;
            }
            SettingOf::TxPower(power) => applied = self.set_power(key, power, origin)?,
            SettingOf::AirtimeFactor(value) => self.airtime_factor = float(key, value, 0.0, 99.0)?,
            SettingOf::RxDelayBase(value) => self.rx_delay_base = float(key, value, 0.0, 20.0)?,
            SettingOf::TxDelayFactor(value) => self.tx_delay_factor = float(key, value, 0.0, 2.0)?,
            SettingOf::DirectTxDelayFactor(value) => {
                self.direct_tx_delay_factor = float(key, value, 0.0, 2.0)?;
            }
            SettingOf::Cad(on) => self.cad = on,
            SettingOf::InterferenceThreshold(db) => {
                self.interference_threshold = int(key, db, 0, 255)?;
            }
            SettingOf::AgcResetInterval(seconds) => {
                if !(0..=1020).contains(&seconds) {
                    return Err(SettingsError::OutOfRange(key));
                }
                self.agc_reset_interval = int(key, seconds / 4, 0, 255)?;
            }
            SettingOf::MultiAcks(value) => self.multi_acks = int(key, value, 0, 1)?,
            SettingOf::PathHashMode(value) => self.path_hash_mode = int(key, value, 0, 2)?,
            SettingOf::RxBoostedGain(on) => self.rx_boosted_gain = on,
            SettingOf::FemRxGain(on) => {
                supported(key, self.rules.board.fem_rx_gain)?;
                self.fem_rx_gain = on;
            }
            SettingOf::FemTxGain(on) => {
                supported(key, self.rules.board.fem_tx_gain)?;
                self.fem_tx_gain = on;
            }
            SettingOf::Latitude(degrees) => self.latitude = degrees_within(key, degrees, 90.0)?,
            SettingOf::Longitude(degrees) => self.longitude = degrees_within(key, degrees, 180.0)?,
            SettingOf::AdvertPosition(value) => self.advert_position = value,
            SettingOf::AdcMultiplier(value) => {
                supported(key, self.rules.board.adc_multiplier)?;
                self.adc_multiplier = float(key, value, 0.0, 10.0)?;
            }
            SettingOf::DiscoveryModified(time) => self.discovery_modified = time,
            SettingOf::Relay(mode) => {
                self.check_relay(mode, origin)
                    .map_err(SettingsError::Relay)?;
                self.relay = mode;
            }
            SettingOf::FloodMax(hops) => self.flood_max = int(key, hops, 0, 64)?,
            SettingOf::FloodMaxUnscoped(hops) => self.flood_max_unscoped = int(key, hops, 0, 64)?,
            SettingOf::FloodMaxAdvert(hops) => self.flood_max_advert = int(key, hops, 0, 64)?,
            SettingOf::LoopDetect(value) => self.loop_detect = value,
            SettingOf::AdvertInterval(slot, minutes) => {
                let minutes = zero_or(key, minutes, 60, 240)?;
                self.identity_mut(slot).advert_interval = minutes & !1;
            }
            SettingOf::FloodAdvertInterval(slot, hours) => {
                self.identity_mut(slot).flood_advert_interval = zero_or(key, hours, 3, 168)?;
            }
            SettingOf::LegalLimit(limit) => {
                if matches!(limit, LegalLimit::PerMille(share) if !(1..=1000).contains(&share)) {
                    return Err(SettingsError::OutOfRange(key));
                }
                self.legal_limit = limit;
            }
            SettingOf::RelayLaterCopy(on) => self.relay_later_copy = on,
            SettingOf::AutoAdd(value) => {
                int(key, i32::from(value.max_hops), 0, 64)?;
                self.auto_add = value;
            }
            SettingOf::TextAttempts(value) => {
                let TextAttempts {
                    direct,
                    flood,
                    no_path,
                } = value;
                let total = u16::from(direct) + u16::from(flood);
                if !(1..=4).contains(&total) || !(1..=4).contains(&no_path) {
                    return Err(SettingsError::OutOfRange(key));
                }
                self.text_attempts = value;
            }
            SettingOf::UsbLog(value) => self.usb_log = value,
            SettingOf::KeyExport(on) => self.key_export = on,
            SettingOf::SafeMode(policy) => {
                let second = Duration::from_secs(1);
                if matches!(policy, SafeModePolicy::Windows { awake, asleep }
                    if awake < second || asleep < second)
                {
                    return Err(SettingsError::OutOfRange(key));
                }
                self.safe_mode = policy;
            }
            SettingOf::StockAdmin(on) => self.access.stock_admin = on,
            SettingOf::Name(slot, name) => {
                // `CommonCLI.cpp:22`
                if name.contains(['[', ']', '\\', ':', ',', '?', '*']) {
                    return Err(SettingsError::BadCharacters(key));
                }
                self.identity_mut(slot).name = text(key, name)?;
            }
            SettingOf::OwnerInfo(slot, info) => {
                let mut info: ShortStr<{ IdentitySettings::OWNER_INFO }> = text(key, info)?;
                info.replace_ascii(b'|', b'\n');
                self.identity_mut(slot).owner_info = info;
            }
            SettingOf::AdminPassword(slot, password) => {
                let password = optional_password(key, password)?;
                if password.is_none() {
                    return Err(SettingsError::Empty(key));
                }
                self.passwords_mut(slot).admin = password;
            }
            SettingOf::GuestPassword(slot, password) => {
                self.passwords_mut(slot).guest = optional_password(key, password)?;
            }
            SettingOf::ReadOnlyPassword(slot, password) => {
                self.passwords_mut(slot).read_only = optional_password(key, password)?;
            }
        }
        Ok(applied)
    }

    fn check_origin(&self, key: SettingKey, origin: Origin) -> Result<(), SettingsError> {
        match key {
            SettingKey::Frequency if origin.is_remote() => Err(SettingsError::NotOverMesh(key)),
            SettingKey::Radio if origin.is_remote() && !self.rules.image_confirmed => {
                Err(SettingsError::ImageUnconfirmed(key))
            }
            SettingKey::KeyExport if origin.is_remote() => Err(SettingsError::UsbOnly(key)),
            SettingKey::StockAdmin if matches!(origin, Origin::StockAdmin { .. }) => {
                Err(SettingsError::SignatureNeeded(key))
            }
            SettingKey::SafeMode if origin != Origin::Application => {
                Err(SettingsError::ApplicationOnly(key))
            }
            _ => Ok(()),
        }
    }

    fn set_radio(
        &mut self,
        key: SettingKey,
        frequency: Hertz,
        lora: LoraParams,
        origin: Origin,
    ) -> Result<Applied, SettingsError> {
        let (min, max) = self.frequency_range();
        if !(min..=max).contains(&frequency) || !lora.is_valid() {
            return Err(SettingsError::OutOfRange(key));
        }
        let new = RadioValues {
            frequency: Some(frequency),
            lora,
        };
        let old = self.radio_trial.map_or(self.radio, |trial| trial.old);
        self.radio = new;
        self.radio_trial = None;
        if origin == Origin::TrialRevert {
            return Ok(Applied::Now);
        }
        if origin.is_remote() && new != old {
            self.radio_trial = Some(Trial {
                old,
                new,
                phase: TrialPhase::Armed,
            });
            return Ok(Applied::Trial);
        }
        Ok(Applied::AfterReboot)
    }

    fn set_power(
        &mut self,
        key: SettingKey,
        new: Dbm,
        origin: Origin,
    ) -> Result<Applied, SettingsError> {
        let (min, max) = self.power_range();
        if !(min..=max).contains(&new) {
            return Err(SettingsError::OutOfRange(key));
        }
        let old = self.power_trial.map_or(self.tx_power, |trial| trial.old);
        self.tx_power = new;
        self.power_trial = None;
        // More power than the last confirmed one cannot cut off an admin.
        if origin.is_remote() && new < old {
            self.power_trial = Some(Trial {
                old,
                new,
                phase: TrialPhase::Running,
            });
            return Ok(Applied::Trial);
        }
        Ok(Applied::Now)
    }

    fn check_relay(&self, mode: RelayMode, origin: Origin) -> Result<(), RelayRefusal> {
        let disable = mode == RelayMode::Disabled;
        let was_disabled = self.relay == RelayMode::Disabled;
        if !self.rules.profile.has_relay() {
            return if disable {
                Ok(())
            } else {
                Err(RelayRefusal::NoIdentity)
            };
        }
        if !disable && !self.rules.relay_allowed {
            return Err(RelayRefusal::NotAllowed);
        }
        if !disable && self.rules.sleeps && self.rules.profile != Profile::Repeater {
            return Err(RelayRefusal::Sleeps);
        }
        if disable && !was_disabled && self.rules.profile == Profile::Repeater {
            return Err(RelayRefusal::OnlyRelays);
        }
        if disable != was_disabled && origin.is_remote() {
            return Err(RelayRefusal::NotOverMesh);
        }
        Ok(())
    }

    fn check_passwords(&self, change: &Setting<'_>) -> Result<(), SettingsError> {
        match change {
            SettingOf::AdminPassword(slot, _)
            | SettingOf::GuestPassword(slot, _)
            | SettingOf::ReadOnlyPassword(slot, _)
                if !self.passwords(*slot).differ() =>
            {
                Err(SettingsError::PasswordInUse(change.key()))
            }
            _ => Ok(()),
        }
    }

    const fn identity_mut(&mut self, slot: IdentitySlot) -> &mut IdentitySettings {
        let [endpoint, relay] = &mut self.identities;
        match slot {
            IdentitySlot::Endpoint => endpoint,
            IdentitySlot::Relay => relay,
        }
    }

    const fn passwords_mut(&mut self, slot: IdentitySlot) -> &mut Passwords {
        let [endpoint, relay] = &mut self.access.passwords;
        match slot {
            IdentitySlot::Endpoint => endpoint,
            IdentitySlot::Relay => relay,
        }
    }
}

fn float(key: SettingKey, value: f32, min: f32, max: f32) -> Result<f32, SettingsError> {
    if value.is_nan() {
        return Err(SettingsError::NotANumber(key));
    }
    if !(min..=max).contains(&value) {
        return Err(SettingsError::OutOfRange(key));
    }
    Ok(value)
}

fn degrees_within(key: SettingKey, value: f64, max: f64) -> Result<f64, SettingsError> {
    if value.is_nan() {
        return Err(SettingsError::NotANumber(key));
    }
    if !(-max..=max).contains(&value) {
        return Err(SettingsError::OutOfRange(key));
    }
    Ok(value)
}

fn int(key: SettingKey, value: i32, min: i32, max: i32) -> Result<u8, SettingsError> {
    if !(min..=max).contains(&value) {
        return Err(SettingsError::OutOfRange(key));
    }
    u8::try_from(value).map_err(|_| SettingsError::OutOfRange(key))
}

fn zero_or(key: SettingKey, value: i32, min: i32, max: i32) -> Result<u8, SettingsError> {
    if value == 0 {
        return Ok(0);
    }
    int(key, value, min, max)
}

const fn supported(key: SettingKey, by_board: bool) -> Result<(), SettingsError> {
    if by_board {
        Ok(())
    } else {
        Err(SettingsError::Unsupported(key))
    }
}

fn text<const N: usize>(key: SettingKey, value: &str) -> Result<ShortStr<N>, SettingsError> {
    ShortStr::new(value).ok_or(SettingsError::TooLong(key))
}

fn optional_password(
    key: SettingKey,
    value: &str,
) -> Result<Option<StoredPassword>, SettingsError> {
    if value.is_empty() {
        return Ok(None);
    }
    StoredPassword::new(value)
        .map(Some)
        .ok_or(SettingsError::TooLong(key))
}
