//! What the application fixes in code, and what the core starts with.

use amigo_proto::PublicKey;
use amigo_radio::{Dbm, Hertz, RadioState};

use crate::settings::{Setting, Settings};
use crate::types::{
    AirtimeSnapshot, ChannelKeyLen, ClockMark, EpochSecs, IdentityKeys, SleepSnapshot, TimeSource,
};
use amigo_proto::SharedSecret;

/// What kind of node this is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Profile {
    /// Sends and receives messages, and never relays.
    Companion,
    /// Answers requests for its values, and never relays.
    Sensor,
    /// Only relays.
    Repeater,
    /// Relays, and is a companion or sensor with an identity of its own.
    Combined(EndpointKind),
}

/// What the endpoint identity presents itself as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum EndpointKind {
    Chat,
    Sensor,
}

impl Profile {
    /// `None` if there is only the relay identity.
    pub const fn endpoint(self) -> Option<EndpointKind> {
        match self {
            Self::Companion => Some(EndpointKind::Chat),
            Self::Sensor => Some(EndpointKind::Sensor),
            Self::Repeater => None,
            Self::Combined(kind) => Some(kind),
        }
    }

    /// Whether there is a relay identity.
    pub const fn has_relay(self) -> bool {
        matches!(self, Self::Repeater | Self::Combined(_))
    }
}

/// What the board can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct BoardLimits {
    pub min_frequency: Hertz,
    pub max_frequency: Hertz,
    /// Power at the antenna, as are the next two.
    pub min_power: Dbm,
    pub max_power: Dbm,
    pub default_power: Dbm,
    /// The front end's receive amplifier can be switched.
    pub fem_rx_gain: bool,
    /// The front end's transmit amplifier can be switched.
    pub fem_tx_gain: bool,
    /// The scale of the battery voltage can be changed.
    pub adc_multiplier: bool,
}

/// What the application fixes in code. No command can change it.
#[derive(Clone, Copy, Debug)]
pub struct NodeConfig {
    pub profile: Profile,
    /// If false, nothing can turn relaying on.
    pub relay_allowed: bool,
    /// The application puts the node to sleep, so `Combined` cannot relay.
    pub sleeps: bool,
    pub board: BoardLimits,
    /// Settings of a new node. Later ones, from commands, replace them.
    pub settings: &'static [Setting<'static>],
    pub channels: &'static [CodeChannel],
    /// May give signed commands. A command cannot remove them.
    pub signers: &'static [PublicKey],
    pub contacts: &'static [CodeContact],
    /// Replies to `ver`, `board` and the date in `ver`.
    pub version: &'static str,
    pub board_name: &'static str,
    pub build_date: &'static str,
    /// The time is never set to before this.
    pub build_time: EpochSecs,
}

/// A channel that the application has in its code.
#[derive(Clone, Debug)]
pub struct CodeChannel {
    /// At most 32 bytes.
    pub name: &'static str,
    /// Zero after the first 16 bytes, if the key is that short.
    pub secret: SharedSecret,
    pub key_len: ChannelKeyLen,
}

/// A contact that the application has in its code. It is never evicted.
#[derive(Clone, Copy, Debug)]
pub struct CodeContact {
    pub name: &'static str,
    pub key: PublicKey,
    pub node_type: amigo_proto::NodeType,
}

/// Why the node has started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum StartKind {
    PowerOn,
    /// It was asked to restart.
    Reboot,
    /// It restarted because the radio did not recover.
    RadioReboot,
    Crash,
    /// From deep sleep. For trials and counts, this is not a restart.
    Wake,
}

/// What the core starts with, apart from the tables.
#[derive(Clone, Debug)]
pub struct BootState {
    pub config: NodeConfig,
    /// `rules` in them also says whether the running firmware is confirmed.
    pub settings: Settings,
    /// By [`IdentitySlot`](crate::IdentitySlot): endpoint, relay. `None` makes the identity unusable.
    pub keys: [Option<IdentityKeys>; 2],
    /// When each of `keys` was made.
    pub keys_created: [EpochSecs; 2],
    pub clock_mark: ClockMark,
    /// `None` if the clock did not survive.
    pub time: Option<(EpochSecs, TimeSource)>,
    /// `None` if it is unknown what was sent in the last hour.
    pub airtime: Option<AirtimeSnapshot>,
    pub radio: RadioState,
    pub start: StartKind,
    pub sleep: Option<SleepSnapshot>,
    /// The list of signers could not be read, so old commands could run again.
    pub signers_lost: bool,
    /// The random numbers of this start come from real noise. If false, the node creates no
    /// keys and sends nothing, because others could guess its numbers.
    pub random: bool,
}
