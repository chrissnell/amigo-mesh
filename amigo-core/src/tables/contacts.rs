use amigo_proto::{NodeHash, NodeType, PublicKey};

use super::{Full, Lookup, Placed, RestoreError, free_row, matches};
use crate::types::{
    ContactEntry, ContactFlags, ContactId, ContactRow, EpochSecs, MetaDigest, Rows,
};

impl ContactEntry {
    /// Without path, secret or rights.
    pub const fn new(key: PublicKey, node_type: NodeType, last_heard: EpochSecs) -> Self {
        Self {
            key,
            secret: None,
            path: None,
            node_type,
            flags: ContactFlags(0),
            meta: MetaDigest::NONE,
            last_advert: EpochSecs(0),
            last_request: EpochSecs(0),
            last_heard,
        }
    }

    /// Never evicted. Otherwise anybody could push it out with adverts of invented nodes.
    pub const fn is_protected(&self) -> bool {
        const PROTECTED: u8 =
            ContactFlags::FAVOURITE.0 | ContactFlags::ADMIN.0 | ContactFlags::IN_USE.0;
        self.flags.0 & PROTECTED != 0
    }
}

/// The nodes that the endpoint identity can write to.
#[derive(Debug)]
pub struct Contacts<'r> {
    rows: Rows<'r, ContactEntry>,
}

impl<'r> Contacts<'r> {
    pub const fn new(rows: Rows<'r, ContactEntry>) -> Self {
        Self { rows }
    }

    /// All rows, by number.
    pub const fn values(&self) -> &[Option<ContactEntry>] {
        self.rows.values()
    }

    pub fn iter(&self) -> impl Iterator<Item = (ContactId, &ContactEntry)> {
        self.rows.iter()
    }

    pub fn get(&self, id: ContactId) -> Option<&ContactEntry> {
        self.rows.get(id)
    }

    /// Do not change the key. Another node is another contact.
    pub fn get_mut(&mut self, id: ContactId) -> Option<&mut ContactEntry> {
        self.rows.get_mut(id)
    }

    /// Who is in a row now.
    pub fn in_row(&self, row: ContactRow) -> Option<ContactId> {
        self.rows.slot(row.0)
    }

    pub fn find(&self, key: &PublicKey) -> Option<ContactId> {
        self.iter()
            .find_map(|(id, contact)| (contact.key == *key).then_some(id))
    }

    /// Every contact whose key starts with this byte. See [`peers`](super::peers).
    pub fn candidates(&self, hash: NodeHash) -> impl Iterator<Item = (ContactId, &ContactEntry)> {
        self.iter()
            .filter(move |(_, contact)| matches(&contact.key, hash))
    }

    /// An empty prefix stands for nobody.
    pub fn by_prefix(&self, prefix: &[u8]) -> Lookup<ContactId> {
        Lookup::of(
            self.iter()
                .filter_map(|(id, contact)| contact.key.starts_with(prefix).then_some(id)),
        )
    }

    /// Adds a contact. If the table is full, it replaces the one heard longest ago, of those that
    /// are not [protected](ContactEntry::is_protected). If all are, tell the operator, and handle
    /// the packet that led here as usual.
    ///
    /// A known contact stays as it is, whatever else is in `contact`.
    pub fn insert(&mut self, contact: ContactEntry) -> Result<Placed<ContactEntry>, Full> {
        if let Some(id) = self.find(&contact.key) {
            return Ok(Placed::Known(id));
        }
        if let Some(row) = free_row(self.values()) {
            return self.rows.put(row, contact).map(Placed::New).ok_or(Full);
        }
        let (row, old) = self
            .iter()
            .filter(|(_, contact)| !contact.is_protected())
            .min_by_key(|(_, contact)| contact.last_heard)
            .map(|(id, contact)| (id.index(), contact.key))
            .ok_or(Full)?;
        let slot = self.rows.put(row, contact).ok_or(Full)?;
        Ok(Placed::Replaced { slot, old })
    }

    /// Takes the time of a valid advert. False if it is not newer than the last one: then it is
    /// old or a repeat, and nothing in it may be used (`BaseChatMesh.cpp:135`).
    pub fn accept_advert(&mut self, id: ContactId, sent: EpochSecs, now: EpochSecs) -> bool {
        let Some(contact) = self
            .get_mut(id)
            .filter(|contact| contact.last_advert < sent)
        else {
            return false;
        };
        contact.last_advert = sent;
        contact.last_heard = now;
        true
    }

    /// Puts off its eviction. To be called for every opened packet from it.
    pub fn heard(&mut self, id: ContactId, now: EpochSecs) {
        if let Some(contact) = self.get_mut(id) {
            contact.last_heard = now;
        }
    }

    pub fn remove(&mut self, id: ContactId) -> Option<ContactEntry> {
        self.rows.take(id)
    }

    /// Puts a saved contact back in its row. If two rows have the same one, that heard last stays.
    pub fn restore(&mut self, row: ContactRow, contact: &ContactEntry) -> Result<(), RestoreError> {
        if usize::from(row.0) >= self.values().len() {
            return Err(RestoreError::NoSuchRow);
        }
        let other = self.find(&contact.key).filter(|id| id.index() != row.0);
        let duplicate = match other.and_then(|id| Some((id, self.get(id)?.last_heard))) {
            Some((_, heard)) if heard >= contact.last_heard => {
                self.in_row(row).and_then(|id| self.remove(id));
                return Err(RestoreError::Duplicate(row.0));
            }
            Some((id, _)) => self.remove(id).map(|_| id.index()),
            None => None,
        };
        self.rows
            .put(row.0, contact.clone())
            .ok_or(RestoreError::NoSuchRow)?;
        duplicate.map_or(Ok(()), |old| Err(RestoreError::Duplicate(old)))
    }
}
