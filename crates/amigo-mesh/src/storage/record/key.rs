//! The number of each record in the stores.

use core::ops::Range;

use amigo_core::event::{PersistClass, RecordKey};
use amigo_core::{ClientRow, ContactRow, IdentitySlot};

use super::super::decide::Kind;
use super::{config, identity, network, node, peers};

/// Names a record: one of the core's, or one of the runtime's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Core(RecordKey),
    /// Which kinds of record a store has had. Each core area and the last known good settings
    /// have their own.
    Format,
    Boot,
    /// A factory reset that has begun. It is gone once the node has started anew.
    Reset,
    /// The last [`DIAGNOSTIC_ROWS`] crashes. The one with the lowest revision is replaced next.
    Crash(u8),
    /// The same for events.
    Event(u8),
}

/// How many crashes and how many events are kept.
pub const DIAGNOSTIC_ROWS: u8 = 8;

const CLIENTS: u16 = 0x0100;
const CRASHES: u16 = 0x0200;
const EVENTS: u16 = 0x0300;
const BOOT: u16 = 0x0400;
const RESET: u16 = 0x0401;
const CONTACTS: u16 = 0x1000;
const CONTACT_METAS: u16 = 0x1100;

/// Records among the last known good settings.
pub const LAST_KNOWN_GOOD_KEYS: Range<u16> = 1..6;
/// Records in both core areas, without the clients.
pub const CORE_KEYS: Range<u16> = 1..11;
/// Records about starts, crashes and events.
pub const DIAGNOSTIC_KEYS: [Range<u16>; 3] = [
    BOOT..RESET + 1,
    rows(CRASHES, DIAGNOSTIC_ROWS as u16),
    rows(EVENTS, DIAGNOSTIC_ROWS as u16),
];

pub const fn client_keys(count: u16) -> Range<u16> {
    rows(CLIENTS, count)
}

pub const fn contact_keys(count: u16) -> Range<u16> {
    rows(CONTACTS, count)
}

pub const fn contact_meta_keys(count: u16) -> Range<u16> {
    rows(CONTACT_METAS, count)
}

const fn rows(first: u16, count: u16) -> Range<u16> {
    assert!(count <= 256, "the number of a row is one byte");
    first..first + count
}

impl Key {
    /// The key in the store. These numbers never change, and none is used again for another
    /// record.
    pub const fn number(self) -> u16 {
        match self {
            Self::Format => 1,
            Self::Core(key) => match key {
                RecordKey::Settings => 2,
                RecordKey::Access => 3,
                RecordKey::Regions => 4,
                RecordKey::Channels => 5,
                RecordKey::Signers => 6,
                RecordKey::ClockMark => 7,
                RecordKey::Replay => 8,
                RecordKey::Identity(IdentitySlot::Endpoint) => 9,
                RecordKey::Identity(IdentitySlot::Relay) => 10,
                RecordKey::Client(ClientRow(row)) => CLIENTS + row as u16,
                RecordKey::Contact(ContactRow(row)) => CONTACTS + row as u16,
                RecordKey::ContactMeta(ContactRow(row)) => CONTACT_METAS + row as u16,
            },
            Self::Boot => BOOT,
            Self::Reset => RESET,
            Self::Crash(row) => CRASHES + row as u16,
            Self::Event(row) => EVENTS + row as u16,
        }
    }

    /// `None` for a number of newer firmware.
    pub const fn from_number(number: u16) -> Option<Self> {
        let [high, low] = number.to_be_bytes();
        let row = match high {
            0x01 => return Some(Self::Core(RecordKey::Client(ClientRow(low)))),
            0x02 => return Some(Self::Crash(low)),
            0x03 => return Some(Self::Event(low)),
            0x10 => return Some(Self::Core(RecordKey::Contact(ContactRow(low)))),
            0x11 => return Some(Self::Core(RecordKey::ContactMeta(ContactRow(low)))),
            _ => number,
        };
        Some(match row {
            1 => Self::Format,
            2 => Self::Core(RecordKey::Settings),
            3 => Self::Core(RecordKey::Access),
            4 => Self::Core(RecordKey::Regions),
            5 => Self::Core(RecordKey::Channels),
            6 => Self::Core(RecordKey::Signers),
            7 => Self::Core(RecordKey::ClockMark),
            8 => Self::Core(RecordKey::Replay),
            9 => Self::Core(RecordKey::Identity(IdentitySlot::Endpoint)),
            10 => Self::Core(RecordKey::Identity(IdentitySlot::Relay)),
            BOOT => Self::Boot,
            RESET => Self::Reset,
            _ => return None,
        })
    }

    /// Longest encoded record.
    pub const fn limit(self) -> usize {
        match self {
            Self::Core(key) => match key {
                RecordKey::Identity(_) => identity::IDENTITY.limit,
                RecordKey::Settings => config::SETTINGS.limit,
                RecordKey::Access => config::ACCESS.limit,
                RecordKey::Regions => network::REGIONS.limit,
                RecordKey::Channels => network::CHANNELS.limit,
                RecordKey::Signers => peers::SIGNERS.limit,
                RecordKey::ClockMark => node::CLOCK_MARK.limit,
                RecordKey::Client(_) => peers::CLIENT.limit,
                RecordKey::Replay => peers::REPLAY.limit,
                RecordKey::Contact(_) => peers::CONTACT.limit,
                RecordKey::ContactMeta(_) => peers::CONTACT_META.limit,
            },
            Self::Format => node::FORMAT.limit,
            Self::Boot => node::BOOT.limit,
            Self::Reset => node::RESET.limit,
            Self::Crash(_) => node::CRASH.limit,
            Self::Event(_) => node::EVENT.limit,
        }
    }

    /// What replaces a lost one, for the records in both core areas. `None` for [`Key::Format`],
    /// which each store has for itself, and for records that are in one store only.
    pub const fn kind(self) -> Option<Kind> {
        let Self::Core(key) = self else { return None };
        Some(match key {
            RecordKey::Identity(_) => Kind::Identity,
            RecordKey::Settings => Kind::Settings,
            RecordKey::Access => Kind::Access,
            RecordKey::Regions => Kind::Regions,
            RecordKey::Channels => Kind::Channels,
            RecordKey::Signers => Kind::Signers,
            RecordKey::ClockMark => Kind::ClockMark,
            RecordKey::Client(_) => Kind::Client,
            RecordKey::Replay => Kind::Replay,
            RecordKey::Contact(_) | RecordKey::ContactMeta(_) => return None,
        })
    }

    /// How urgent a save of the runtime's own records is. The core says it for its records each
    /// time, so they give `None`.
    pub const fn own_class(self) -> Option<PersistClass> {
        match self {
            Self::Core(_) => None,
            Self::Format | Self::Reset => Some(PersistClass::Critical),
            Self::Boot | Self::Crash(_) | Self::Event(_) => Some(PersistClass::Prompt),
        }
    }
}
