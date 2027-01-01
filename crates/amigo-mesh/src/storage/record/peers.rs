//! Signers, clients and contacts.

use amigo_core::event::ContactMeta;
use amigo_core::{
    ClientEntry, ClientRow, ContactEntry, ContactFlags, EpochSecs, IdentitySlot, MetaDigest,
    Permissions, SignerList, SignerRow, SignerSource,
};
use amigo_proto::{
    MAX_ADVERT_DATA, MAX_PATH, NodeType, PathBuf, PathRef, Position, PublicKey, SharedSecret,
};

use super::super::decide::Read;
use super::{
    Coded, DecodeError, EncodeError, Encoder, Fields, Form, HEADER_SIZE, codes, field_size as size,
};

codes! {
    SignerSource { Operator = 0, Code = 1 }
    IdentitySlot { Endpoint = 0, Relay = 1 }
}

const KEY: usize = PublicKey::LEN;
const PATH_SIZE: usize = size(1 + MAX_PATH);

fn put_path(e: &mut Encoder<'_>, tag: u8, path: Option<&PathBuf>) -> Result<(), EncodeError> {
    let Some(path) = path.map(PathBuf::as_ref) else {
        return Ok(());
    };
    e.put_group(tag, |e| {
        e.append(&[path.path_len().to_byte()])?;
        e.append(path.as_bytes())
    })
}

fn path(fields: &Fields<'_>, tag: u8) -> Result<Option<PathBuf>, DecodeError> {
    let Some(bytes) = fields.get::<&[u8]>(tag)? else {
        return Ok(None);
    };
    let (len, hashes) = bytes.split_first().ok_or(DecodeError::Corrupt)?;
    let path = PathRef::parse(*len, hashes).map_err(|_| DecodeError::Corrupt)?;
    Ok(Some(path.into()))
}

/// The first bytes of a key, to notice that a row now belongs to another node.
fn key_start<const N: usize>(key: &PublicKey) -> [u8; N] {
    let mut start = [0; N];
    for (to, from) in start.iter_mut().zip(key.as_bytes()) {
        *to = *from;
    }
    start
}

/// Marks a row that holds nobody. It is saved like any other value, so that the one before it
/// cannot come back.
pub(super) const VACANT: u8 = 1;
const VACANT_SIZE: usize = HEADER_SIZE + size(1);

pub(super) fn is_vacant(fields: &Fields<'_>) -> Result<bool, DecodeError> {
    Ok(fields.get(VACANT)?.unwrap_or(false))
}

// ---- Signers ----

mod signer_tag {
    pub const FLOOR: u8 = 1;
    pub const ROW: u8 = 2;

    pub const NUMBER: u8 = 1;
    pub const KEY: u8 = 2;
    pub const SOURCE: u8 = 3;
    pub const REMOVED: u8 = 4;
    pub const LAST_NUMBER: u8 = 5;
    pub const LAST_SIGNATURE: u8 = 6;
}

pub(super) const SIGNERS_SIZE: usize =
    HEADER_SIZE + size(4) + SignerList::ROWS * size(3 * size(1) + size(KEY) + 2 * size(4));
pub(super) const SIGNERS: Form = Form::new(1, 640, SIGNERS_SIZE);

pub fn encode_signers<'b>(
    signers: &SignerList,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    let SignerList { rows, floor } = signers;
    SIGNERS.encode(buffer, rev, |e| {
        e.put(signer_tag::FLOOR, *floor)?;
        for (number, row) in (0_u8..).zip(rows) {
            let Some(SignerRow {
                key,
                source,
                removed,
                last_number,
                last_signature,
            }) = row
            else {
                continue;
            };
            e.put_group(signer_tag::ROW, |e| {
                e.put(signer_tag::NUMBER, number)?;
                e.put(signer_tag::KEY, *key.as_bytes())?;
                e.put(signer_tag::SOURCE, source.code())?;
                e.put(signer_tag::REMOVED, *removed)?;
                e.put(signer_tag::LAST_NUMBER, *last_number)?;
                e.put(signer_tag::LAST_SIGNATURE, *last_signature)
            })?;
        }
        Ok(())
    })
}

/// Reads the signers. Nothing has a default, because a wrong number or floor would let an old
/// command run again.
pub fn read_signers(bytes: &[u8]) -> Read<SignerList> {
    SIGNERS.read(bytes, |fields| {
        let mut signers = SignerList {
            floor: fields.need(signer_tag::FLOOR)?,
            ..SignerList::EMPTY
        };
        for row in fields.all::<Fields>(signer_tag::ROW) {
            let row = row?;
            let number: u8 = row.need(signer_tag::NUMBER)?;
            let place = signers
                .rows
                .get_mut(usize::from(number))
                .filter(|place| place.is_none())
                .ok_or(DecodeError::Corrupt)?;
            let source = row.need(signer_tag::SOURCE)?;
            *place = Some(SignerRow {
                key: PublicKey(row.need(signer_tag::KEY)?),
                source: SignerSource::from_code(source).ok_or(DecodeError::Corrupt)?,
                removed: row.need(signer_tag::REMOVED)?,
                last_number: row.need(signer_tag::LAST_NUMBER)?,
                last_signature: row.need(signer_tag::LAST_SIGNATURE)?,
            });
        }
        Ok(signers)
    })
}

// ---- Clients ----

mod client_tag {
    pub const KEY: u8 = 2;
    pub const SECRET: u8 = 3;
    pub const PATH: u8 = 4;
    pub const IDENTITY: u8 = 5;
    pub const PERMISSIONS: u8 = 6;
    pub const IDENTITY_REV: u8 = 7;
    pub const LAST_ACTIVE: u8 = 8;
    pub const PINNED: u8 = 9;
}

pub(super) const CLIENT_SIZE: usize =
    HEADER_SIZE + 2 * size(KEY) + PATH_SIZE + 3 * size(1) + 2 * size(4);
pub(super) const CLIENT: Form = Form::new(1, 192, CLIENT_SIZE);
const _: () = assert!(VACANT_SIZE <= CLIENT_SIZE);

/// A guest and a login with a shared password are not kept, as in MeshCore
/// (`ClientACL.cpp:64`).
const fn is_kept(client: &ClientEntry) -> bool {
    !client.shared_login && client.permissions.0 != 0
}

/// Saves a client. A row that is empty or not to be kept is saved as vacant.
///
/// `identity_rev` is the revision of the record of the identity that the client belongs to. The
/// shared secret was made with that identity, and is good for no other.
pub fn encode_client<'b>(
    client: Option<&ClientEntry>,
    identity_rev: u32,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    CLIENT.encode(buffer, rev, |e| {
        let Some(client) = client.filter(|client| is_kept(client)) else {
            return e.put(VACANT, true);
        };
        let ClientEntry {
            key,
            secret,
            path,
            identity,
            permissions,
            shared_login: _,
            pinned,
            // These begin again at each start.
            failures: _,
            failures_since: _,
            // In a record of their own, because they change often.
            last_command: _,
            last_request: _,
            last_active,
        } = client;
        e.put(client_tag::KEY, *key.as_bytes())?;
        if let Some(secret) = secret {
            e.put(client_tag::SECRET, *secret.as_bytes())?;
        }
        put_path(e, client_tag::PATH, path.as_ref())?;
        e.put(client_tag::IDENTITY, identity.code())?;
        e.put(client_tag::PERMISSIONS, permissions.0)?;
        e.put(client_tag::IDENTITY_REV, identity_rev)?;
        e.put(client_tag::LAST_ACTIVE, last_active.0)?;
        e.put(client_tag::PINNED, *pinned)
    })
}

/// A client as it was saved. Its timestamps are in [`ReplayRecord`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredClient {
    entry: ClientEntry,
    identity_rev: u32,
}

impl StoredClient {
    /// The identity whose revision [`into_entry`](Self::into_entry) needs.
    pub const fn identity(&self) -> IdentitySlot {
        self.entry.identity
    }

    /// The revision of that identity when this was saved. A new identity must get a higher one.
    pub const fn identity_rev(&self) -> u32 {
        self.identity_rev
    }

    /// The row for the core. The shared secret is left out if the identity has changed since.
    pub fn into_entry(self, identity_rev: u32) -> ClientEntry {
        let Self {
            mut entry,
            identity_rev: saved,
        } = self;
        if saved != identity_rev {
            entry.secret = None;
        }
        entry
    }
}

/// `None` is a vacant row.
pub fn read_client(bytes: &[u8]) -> Read<Option<StoredClient>> {
    CLIENT.read(bytes, |fields| {
        if is_vacant(&fields)? {
            return Ok(None);
        }
        let identity = fields.need(client_tag::IDENTITY)?;
        let entry = ClientEntry {
            key: PublicKey(fields.need(client_tag::KEY)?),
            secret: fields.get(client_tag::SECRET)?.map(SharedSecret),
            path: path(&fields, client_tag::PATH)?,
            identity: IdentitySlot::from_code(identity).ok_or(DecodeError::Corrupt)?,
            permissions: Permissions(fields.need(client_tag::PERMISSIONS)?),
            shared_login: false,
            pinned: fields.need(client_tag::PINNED)?,
            failures: 0,
            failures_since: 0,
            last_command: EpochSecs(0),
            last_request: EpochSecs(0),
            last_active: EpochSecs(fields.need(client_tag::LAST_ACTIVE)?),
        };
        Ok(Some(StoredClient {
            entry,
            identity_rev: fields.need(client_tag::IDENTITY_REV)?,
        }))
    })
}

// ---- Timestamps of clients ----

mod replay_tag {
    pub const ROW: u8 = 1;
    /// Row, start of the key, last command, last request. One field instead of four, because
    /// each costs 3 bytes.
    pub const TIMES: u8 = 1;
}

const REPLAY_LIMIT: usize = 640;
const REPLAY_ROW_SIZE: usize = size(size(1 + 4 + 4 + 4));
/// The most clients whose timestamps fit in one record.
pub const MAX_CLIENTS: usize = (REPLAY_LIMIT - HEADER_SIZE) / REPLAY_ROW_SIZE;
pub(super) const REPLAY_SIZE: usize = HEADER_SIZE + MAX_CLIENTS * REPLAY_ROW_SIZE;
pub(super) const REPLAY: Form = Form::new(1, REPLAY_LIMIT, REPLAY_SIZE);

/// Saves the newest timestamps of the clients that are saved themselves.
pub fn encode_replay<'b>(
    clients: &[Option<ClientEntry>],
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    REPLAY.encode(buffer, rev, |e| {
        for (number, client) in (0..=u8::MAX).zip(clients) {
            let Some(client) = client.as_ref().filter(|client| is_kept(client)) else {
                continue;
            };
            e.put_group(replay_tag::ROW, |e| {
                e.put_group(replay_tag::TIMES, |e| {
                    e.append(&[number])?;
                    e.append(&key_start::<4>(&client.key))?;
                    e.append(&client.last_command.0.to_le_bytes())?;
                    e.append(&client.last_request.0.to_le_bytes())
                })
            })?;
        }
        Ok(())
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplayRecord<'a>(Fields<'a>);

impl ReplayRecord<'_> {
    /// The newest command and request of the client in this row. `None` if there are none, or if
    /// they are from another client that had the row before.
    pub fn times(&self, row: ClientRow, key: &PublicKey) -> Option<(EpochSecs, EpochSecs)> {
        self.0
            .all(replay_tag::ROW)
            .filter_map(|fields| times(&fields.ok()?).ok())
            .find(|(found, start, ..)| *found == row && *start == key_start(key))
            .map(|(.., command, request)| (command, request))
    }
}

pub fn read_replay(bytes: &[u8]) -> Read<ReplayRecord<'_>> {
    REPLAY.read(bytes, |fields| {
        let mut last = None;
        for row in fields.all(replay_tag::ROW) {
            let (number, ..) = times(&row?)?;
            // They are saved in order, so this also finds a number that is there twice.
            if last >= Some(number) {
                return Err(DecodeError::Corrupt);
            }
            last = Some(number);
        }
        Ok(ReplayRecord(fields))
    })
}

fn times(row: &Fields<'_>) -> Result<(ClientRow, [u8; 4], EpochSecs, EpochSecs), DecodeError> {
    let bytes: [u8; 13] = row.need(replay_tag::TIMES)?;
    let [number, k0, k1, k2, k3, c0, c1, c2, c3, r0, r1, r2, r3] = bytes;
    Ok((
        ClientRow(number),
        [k0, k1, k2, k3],
        EpochSecs(u32::from_le_bytes([c0, c1, c2, c3])),
        EpochSecs(u32::from_le_bytes([r0, r1, r2, r3])),
    ))
}

// ---- Contacts ----

mod contact_tag {
    pub const KEY: u8 = 2;
    pub const PATH: u8 = 3;
    pub const NODE_TYPE: u8 = 4;
    pub const FLAGS: u8 = 5;
    pub const META: u8 = 6;
    pub const LAST_ADVERT: u8 = 7;
    pub const LAST_REQUEST: u8 = 8;
    pub const LAST_HEARD: u8 = 9;
}

pub(super) const CONTACT_SIZE: usize =
    HEADER_SIZE + size(KEY) + PATH_SIZE + 2 * size(1) + size(3) + 3 * size(4);
pub(super) const CONTACT: Form = Form::new(1, 192, CONTACT_SIZE);
const _: () = assert!(VACANT_SIZE <= CONTACT_SIZE);

/// Saves a contact, or a vacant row. The shared secret is calculated again when it is needed.
pub fn encode_contact<'b>(
    contact: Option<&ContactEntry>,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    CONTACT.encode(buffer, rev, |e| {
        let Some(ContactEntry {
            key,
            secret: _,
            path,
            node_type,
            flags,
            meta,
            last_advert,
            last_request,
            last_heard,
        }) = contact
        else {
            return e.put(VACANT, true);
        };
        e.put(contact_tag::KEY, *key.as_bytes())?;
        put_path(e, contact_tag::PATH, path.as_ref())?;
        e.put(contact_tag::NODE_TYPE, node_type.bits())?;
        e.put(contact_tag::FLAGS, flags.0)?;
        e.put(contact_tag::META, meta.0)?;
        e.put(contact_tag::LAST_ADVERT, last_advert.0)?;
        e.put(contact_tag::LAST_REQUEST, last_request.0)?;
        e.put(contact_tag::LAST_HEARD, last_heard.0)
    })
}

/// `None` is a vacant row.
pub fn read_contact(bytes: &[u8]) -> Read<Option<ContactEntry>> {
    CONTACT.read(bytes, |fields| {
        if is_vacant(&fields)? {
            return Ok(None);
        }
        Ok(Some(ContactEntry {
            key: PublicKey(fields.need(contact_tag::KEY)?),
            secret: None,
            path: path(&fields, contact_tag::PATH)?,
            node_type: NodeType::from_bits(fields.need(contact_tag::NODE_TYPE)?),
            flags: ContactFlags(fields.need(contact_tag::FLAGS)?),
            meta: MetaDigest(fields.need(contact_tag::META)?),
            last_advert: EpochSecs(fields.need(contact_tag::LAST_ADVERT)?),
            last_request: EpochSecs(fields.need(contact_tag::LAST_REQUEST)?),
            last_heard: EpochSecs(fields.need(contact_tag::LAST_HEARD)?),
        }))
    })
}

// ---- Names and positions of contacts ----

mod meta_tag {
    pub const KEY_START: u8 = 1;
    pub const NODE_TYPE: u8 = 2;
    pub const NAME: u8 = 3;
    pub const LATITUDE: u8 = 4;
    pub const LONGITUDE: u8 = 5;
}

/// An advert also has a byte of flags, so no name from the air is longer.
pub const MAX_CONTACT_NAME: usize = MAX_ADVERT_DATA - 1;
pub(super) const CONTACT_META_SIZE: usize =
    HEADER_SIZE + size(8) + size(1) + size(MAX_CONTACT_NAME) + 2 * size(4);
pub(super) const CONTACT_META: Form = Form::new(1, 192, CONTACT_META_SIZE);

/// Saves what an advert said. Without a position, none is saved: fill in the one that is there
/// already first, if it is from the same key.
pub fn encode_contact_meta<'b>(
    meta: &ContactMeta<'_>,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    let ContactMeta {
        key,
        node_type,
        name,
        position,
    } = meta;
    if name.len() > MAX_CONTACT_NAME {
        return Err(EncodeError::TooLong);
    }
    CONTACT_META.encode(buffer, rev, |e| {
        e.put(meta_tag::KEY_START, key_start::<8>(key))?;
        e.put(meta_tag::NODE_TYPE, node_type.bits())?;
        e.put(meta_tag::NAME, *name)?;
        if let Some(Position {
            latitude,
            longitude,
        }) = position
        {
            e.put(meta_tag::LATITUDE, *latitude)?;
            e.put(meta_tag::LONGITUDE, *longitude)?;
        }
        Ok(())
    })
}

/// A name and position. The node that they belong to may have left its row since.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ContactMetaRecord<'a> {
    key_start: [u8; 8],
    node_type: NodeType,
    name: &'a [u8],
    position: Option<Position>,
}

impl<'a> ContactMetaRecord<'a> {
    /// `None` if it belongs to another node that had the row before.
    pub fn of(&self, key: &PublicKey) -> Option<ContactMeta<'a>> {
        (self.key_start == key_start(key)).then_some(ContactMeta {
            key: *key,
            node_type: self.node_type,
            name: self.name,
            position: self.position,
        })
    }
}

/// Without the name, as for [`ContactMeta`].
impl core::fmt::Debug for ContactMetaRecord<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ContactMetaRecord(name of {} bytes)", self.name.len())
    }
}

pub fn read_contact_meta(bytes: &[u8]) -> Read<ContactMetaRecord<'_>> {
    CONTACT_META.read(bytes, |fields| {
        let name: &[u8] = fields.need(meta_tag::NAME)?;
        if name.len() > MAX_CONTACT_NAME {
            return Err(DecodeError::Corrupt);
        }
        let latitude = fields.get(meta_tag::LATITUDE)?;
        let longitude = fields.get(meta_tag::LONGITUDE)?;
        Ok(ContactMetaRecord {
            key_start: fields.need(meta_tag::KEY_START)?,
            node_type: NodeType::from_bits(fields.need(meta_tag::NODE_TYPE)?),
            name,
            position: match (latitude, longitude) {
                (Some(latitude), Some(longitude)) => Some(Position {
                    latitude,
                    longitude,
                }),
                (None, None) => None,
                _ => return Err(DecodeError::Corrupt),
            },
        })
    })
}
