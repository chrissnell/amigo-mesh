//! What to do with each important record when a node starts.
//!
//! These records are kept in two core areas, and some also among the last known good settings.
//! Each copy has a revision number that rises with every save. [`decide`] is given what was read
//! and says which value to use, what to write, and what to tell the operator. It does nothing
//! itself, so every case can be tested.
//!
//! Two rules matter most:
//! - If anything in a core area could not be read, nothing is written. What is there may be good.
//!   If the last known good settings could not be read, no lost record is replaced.
//! - Defaults are used without telling anyone only if all three stores are blank.

use core::cmp::Ordering;

/// The result of reading one copy of a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read<T> {
    Found {
        value: T,
        rev: u32,
    },
    /// Never written.
    Empty,
    /// It was written, but no valid value is left.
    Corrupt,
    /// It could not be read, or newer firmware wrote it. It must not be overwritten.
    Failed,
}

impl<T> Read<T> {
    pub fn map<U>(self, change: impl FnOnce(T) -> U) -> Read<U> {
        match self {
            Self::Found { value, rev } => Read::Found {
                value: change(value),
                rev,
            },
            Self::Empty => Read::Empty,
            Self::Corrupt => Read::Corrupt,
            Self::Failed => Read::Failed,
        }
    }

    /// Drops the value and keeps what is known about the copy.
    pub fn state(&self) -> Read<()> {
        match self {
            Self::Found { rev, .. } => Read::Found {
                value: (),
                rev: *rev,
            },
            Self::Empty => Read::Empty,
            Self::Corrupt => Read::Corrupt,
            Self::Failed => Read::Failed,
        }
    }

    pub const fn rev(&self) -> Option<u32> {
        match self {
            Self::Found { rev, .. } => Some(*rev),
            _ => None,
        }
    }
}

/// What a whole store holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Contents {
    /// Erased, or never used.
    Blank,
    Used,
    /// Some of it could not be read, or was written by newer firmware.
    Failed,
}

/// The state of the three stores after **everything** in them has been read. A store is
/// [`Contents::Failed`] as soon as one read in it gives [`Read::Failed`], for any record. So one
/// failed read also protects all other records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stores {
    pub core_a: Contents,
    pub core_b: Contents,
    pub last_known_good: Contents,
}

impl Stores {
    pub const BLANK: Self = Self {
        core_a: Contents::Blank,
        core_b: Contents::Blank,
        last_known_good: Contents::Blank,
    };
}

/// Records that differ in what replaces them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Settings,
    /// Passwords.
    Access,
    Regions,
    Channels,
    /// One of the two identities.
    Identity,
    /// Who may send signed commands.
    Signers,
    /// The time below which all sent timestamps are.
    ClockMark,
    /// One client that has logged in.
    Client,
    /// The last timestamp of each client.
    Replay,
}

impl Kind {
    pub const ALL: [Self; 9] = [
        Self::Settings,
        Self::Access,
        Self::Regions,
        Self::Channels,
        Self::Identity,
        Self::Signers,
        Self::ClockMark,
        Self::Client,
        Self::Replay,
    ];

    /// Whether there is a third copy among the last known good settings.
    pub const fn has_last_known_good(self) -> bool {
        matches!(
            self,
            Self::Settings | Self::Access | Self::Regions | Self::Channels
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CoreArea {
    A,
    B,
}

/// Something that the operator should see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Event {
    /// This copy was lost or far too old. The other one replaces it.
    CopyRepaired(CoreArea),
    /// Both copies were lost. The last known good value replaces them.
    LastKnownGoodUsed,
    /// All copies were lost, and [`Replacement`] takes their place.
    Lost(Kind),
}

/// What takes the place of a record that is lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Replacement {
    /// The application's settings, otherwise the built-in ones. Remote login is off, unless the
    /// application itself turns it on.
    DefaultsWithoutLogin,
    /// A new identity. Other records are kept, the other identity too.
    NewIdentity,
    /// An empty list. A signer that is added later needs numbers above the clock mark, or its
    /// old commands could be used again.
    NoSigners,
    /// The highest of all times that are known not to be in the future, plus one day.
    EstimatedClock,
    /// Nothing is written. The client must log in again.
    NoClient,
    /// Zero for each client.
    NoTimestamps,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision<T> {
    /// Write nothing to either core area or the last known good settings. The value with the
    /// highest revision may be used, in RAM only. Without an identity the node must not
    /// transmit, and must not create one.
    SafeMode { best: Option<(T, u32)> },
    /// Use this value, and write it to `rewrite` as well.
    Use {
        value: T,
        rev: u32,
        rewrite: Option<CoreArea>,
        event: Option<Event>,
    },
    /// Use this value from the last known good settings, and write it to both core areas.
    Restore { value: T, rev: u32, event: Event },
    /// The node has never been used. Take the application's settings, otherwise the built-in
    /// ones, and create an identity.
    FirstStart,
    /// The value is lost. The loss of a client has no event: a row that was never used looks
    /// the same.
    Replace {
        with: Replacement,
        event: Option<Event>,
    },
}

impl<T> Decision<T> {
    /// Whether this record is to be written to this area.
    pub fn writes(&self, area: CoreArea) -> bool {
        match self {
            Self::SafeMode { .. } => false,
            Self::Use { rewrite, .. } => *rewrite == Some(area),
            Self::Restore { .. } | Self::FirstStart => true,
            Self::Replace { with, .. } => *with != Replacement::NoClient,
        }
    }

    pub fn event(&self) -> Option<Event> {
        match self {
            Self::SafeMode { .. } | Self::FirstStart => None,
            Self::Use { event, .. } | Self::Replace { event, .. } => *event,
            Self::Restore { event, .. } => Some(*event),
        }
    }
}

/// Decides for one record. `last_known_good` is [`Read::Empty`] for a [`Kind`] that has no copy
/// there.
pub fn decide<T>(
    kind: Kind,
    stores: Stores,
    a: Read<T>,
    b: Read<T>,
    last_known_good: Read<T>,
) -> Decision<T> {
    let failed =
        |contents, read: &Read<T>| contents == Contents::Failed || matches!(read, Read::Failed);
    let core_failed = failed(stores.core_a, &a) || failed(stores.core_b, &b);
    let blank = stores == Stores::BLANK
        && [&a, &b, &last_known_good]
            .iter()
            .all(|read| matches!(read, Read::Empty));
    let last_failed = failed(stores.last_known_good, &last_known_good);

    match (a, b) {
        (a, b) if core_failed => Decision::SafeMode {
            best: newer(found(a), found(b)).or(found(last_known_good)),
        },
        (
            Read::Found { value, rev },
            Read::Found {
                value: other,
                rev: other_rev,
            },
        ) => {
            // One behind is what a power cut between the two writes leaves.
            let far_apart = rev.abs_diff(other_rev) > 1;
            let (value, rev, rewrite) = match rev.cmp(&other_rev) {
                Ordering::Equal => (value, rev, None),
                Ordering::Greater => (value, rev, Some(CoreArea::B)),
                Ordering::Less => (other, other_rev, Some(CoreArea::A)),
            };
            let event = rewrite.filter(|_| far_apart).map(Event::CopyRepaired);
            Decision::Use {
                value,
                rev,
                rewrite,
                event,
            }
        }
        (Read::Found { value, rev }, _) => use_only(value, rev, CoreArea::B),
        (_, Read::Found { value, rev }) => use_only(value, rev, CoreArea::A),
        // An unreadable store is not blank, and may hold the only good copy. An absent client is
        // no reason to stop: nothing is written for it, and unused rows are always absent.
        _ if last_failed && kind != Kind::Client => Decision::SafeMode { best: None },
        _ if blank => Decision::FirstStart,
        _ => match last_known_good {
            Read::Found { value, rev } if kind.has_last_known_good() => Decision::Restore {
                value,
                rev,
                event: Event::LastKnownGoodUsed,
            },
            _ => lost(kind),
        },
    }
}

fn found<T>(read: Read<T>) -> Option<(T, u32)> {
    match read {
        Read::Found { value, rev } => Some((value, rev)),
        _ => None,
    }
}

fn newer<T>(a: Option<(T, u32)>, b: Option<(T, u32)>) -> Option<(T, u32)> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if b.1 > a.1 { b } else { a }),
        (a, b) => a.or(b),
    }
}

fn use_only<T>(value: T, rev: u32, missing: CoreArea) -> Decision<T> {
    Decision::Use {
        value,
        rev,
        rewrite: Some(missing),
        event: Some(Event::CopyRepaired(missing)),
    }
}

fn lost<T>(kind: Kind) -> Decision<T> {
    let with = match kind {
        Kind::Settings | Kind::Access | Kind::Regions | Kind::Channels => {
            Replacement::DefaultsWithoutLogin
        }
        Kind::Identity => Replacement::NewIdentity,
        Kind::Signers => Replacement::NoSigners,
        Kind::ClockMark => Replacement::EstimatedClock,
        Kind::Client => Replacement::NoClient,
        Kind::Replay => Replacement::NoTimestamps,
    };
    Decision::Replace {
        with,
        event: (kind != Kind::Client).then_some(Event::Lost(kind)),
    }
}
