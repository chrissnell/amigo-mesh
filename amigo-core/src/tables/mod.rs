//! Operations on the rows of [`CoreResources`](crate::CoreResources).
//!
//! Each table borrows its rows. Nothing here moves a value to another row, so the number of a
//! row stays valid until the value leaves.

mod channels;
mod clients;
mod contacts;
mod neighbours;
mod seen;
mod sent;

use amigo_proto::{NodeHash, PublicKey, SharedSecret};

pub use channels::Channels;
pub use clients::Clients;
pub use contacts::Contacts;
pub use neighbours::Neighbours;
pub use seen::Seen;
pub use sent::Sent;

use crate::event::{RecordValue, RegionError};
use crate::limits::CoreResources;
use crate::region::RegionsMut;
use crate::types::{IdentitySlot, PeerId, Slot};

/// Every row is taken, and none of them may be evicted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Full;

/// Why a saved row was not put in its table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreError {
    /// The table is smaller than it was. For timestamps of a client, also that its row is empty.
    NoSuchRow,
    /// Two rows had the same contact or client, because a power cut came between two saves. One
    /// of them is in use, and the row with this number is empty. Save it as empty, or its old
    /// contents could come back after the other one is removed.
    Duplicate(u8),
    /// The saved regions contradict each other. The table is unchanged.
    Region(RegionError),
}

impl<
    const CONTACTS: usize,
    const CLIENTS: usize,
    const SEEN: usize,
    const TX: usize,
    const RX: usize,
    const INBOX: usize,
    const NEIGHBOURS: usize,
    const REGIONS: usize,
    const CHANNELS: usize,
    const SENT: usize,
> CoreResources<CONTACTS, CLIENTS, SEEN, TX, RX, INBOX, NEIGHBOURS, REGIONS, CHANNELS, SENT>
{
    /// Puts one saved record in its table, before the core starts. Load each client before its
    /// [`RecordValue::Replay`].
    pub fn restore(&mut self, record: RecordValue<'_>) -> Result<(), RestoreError> {
        let tables = self.tables();
        match record {
            RecordValue::Regions { meta, rows } => {
                RegionsMut::new(tables.regions, tables.region_meta)
                    .restore(&meta, rows)
                    .map_err(RestoreError::Region)
            }
            RecordValue::Channel(row, channel) => {
                Channels::new(tables.channels).restore(row, channel)
            }
            RecordValue::Signers(signers) => {
                *tables.signers = *signers;
                Ok(())
            }
            RecordValue::Client(row, client) => Clients::new(tables.clients).restore(row, client),
            RecordValue::Replay {
                row,
                last_command,
                last_request,
            } => Clients::new(tables.clients).restore_replay(row, last_command, last_request),
            RecordValue::Contact(row, contact) => {
                Contacts::new(tables.contacts).restore(row, contact)
            }
        }
    }
}

/// Where a contact or client is, after it was asked to be in the table.
#[derive(Debug, PartialEq, Eq)]
pub enum Placed<T> {
    /// It was there already. Its row is unchanged.
    Known(Slot<T>),
    /// In an empty row.
    New(Slot<T>),
    /// In the row of another, which is gone.
    Replaced { slot: Slot<T>, old: PublicKey },
}

impl<T> Placed<T> {
    pub const fn slot(&self) -> Slot<T> {
        match self {
            Self::Known(slot) | Self::New(slot) | Self::Replaced { slot, .. } => *slot,
        }
    }
}

/// What the start of a key stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup<T> {
    Unknown,
    Unique(T),
    /// More than one.
    Ambiguous,
}

impl<T> Lookup<T> {
    fn of(mut matches: impl Iterator<Item = T>) -> Self {
        match (matches.next(), matches.next()) {
            (None, _) => Self::Unknown,
            (Some(only), None) => Self::Unique(only),
            (Some(_), Some(_)) => Self::Ambiguous,
        }
    }
}

/// Somebody who may have sent a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerMatch<'t> {
    pub id: PeerId,
    pub key: &'t PublicKey,
    /// `None` if it is not calculated yet.
    pub secret: Option<&'t SharedSecret>,
}

/// Everybody that one of our identities knows and whose key starts with this byte.
///
/// Only the check bytes of a packet tell them apart, so try them all. MeshCore's chat node stops
/// after 24 (`BaseChatMesh.h:12`), and then invented contacts could hide a real one.
///
/// The endpoint has contacts and clients, and the relay only clients. A node that is both a
/// contact and a client comes twice. Our own other identity has no row, so it is not here.
pub fn peers<'t>(
    contacts: &'t Contacts<'_>,
    clients: &'t Clients<'_>,
    identity: IdentitySlot,
    hash: NodeHash,
) -> impl Iterator<Item = PeerMatch<'t>> {
    let contacts = match identity {
        IdentitySlot::Endpoint => Some(contacts.candidates(hash)),
        IdentitySlot::Relay => None,
    };
    let contacts = contacts.into_iter().flatten().map(|(id, row)| PeerMatch {
        id: PeerId::Contact(id),
        key: &row.key,
        secret: row.secret.as_ref(),
    });
    let clients = clients
        .candidates(identity, hash)
        .map(|(id, row)| PeerMatch {
            id: PeerId::Client(id),
            key: &row.key,
            secret: row.secret.as_ref(),
        });
    contacts.chain(clients)
}

/// Whether a key starts with this byte. A key of zeros matches nothing: the secret shared with it
/// is the same for every node, so anybody could write in its name (`BaseChatMesh.cpp:207-212`).
fn matches(key: &PublicKey, hash: NodeHash) -> bool {
    key.node_hash() == hash && key.0 != [0; PublicKey::LEN]
}

/// The first empty row.
fn free_row<T>(rows: &[Option<T>]) -> Option<u8> {
    (0..=u8::MAX)
        .zip(rows)
        .find_map(|(index, row)| row.is_none().then_some(index))
}
