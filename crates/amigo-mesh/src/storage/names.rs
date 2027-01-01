//! Names and positions of contacts that wait to be saved.
//!
//! The core does not keep them, so each is copied here when it is announced.

use amigo_core::ContactRow;
use amigo_core::event::ContactMeta;
use amigo_proto::{NodeType, Position, PublicKey};
use heapless::Vec;

use super::record::MAX_CONTACT_NAME;

/// How many can wait.
pub const NAMES: usize = 8;
/// From this many on, they are written at once.
pub const MANY_NAMES: usize = 6;

/// There is no room, or the name is longer than any that an advert can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoRoom;

/// What one advert said.
#[derive(Clone, PartialEq, Eq)]
pub struct WaitingName {
    row: ContactRow,
    key: PublicKey,
    node_type: NodeType,
    name: Vec<u8, MAX_CONTACT_NAME>,
    pub position: Option<Position>,
    /// Another one for the same row has another number.
    number: u32,
}

impl WaitingName {
    pub const fn number(&self) -> u32 {
        self.number
    }

    pub fn as_meta(&self) -> ContactMeta<'_> {
        ContactMeta {
            key: self.key,
            node_type: self.node_type,
            name: &self.name,
            position: self.position,
        }
    }
}

/// Without the name, as for [`ContactMeta`].
impl core::fmt::Debug for WaitingName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "WaitingName({:?}, {} bytes)", self.row, self.name.len())
    }
}

#[derive(Debug, Default)]
pub struct NameQueue {
    names: Vec<WaitingName, NAMES>,
    last: u32,
}

impl NameQueue {
    pub const fn new() -> Self {
        Self {
            names: Vec::new(),
            last: 0,
        }
    }

    /// Whether [`NameQueue::add`] will work.
    pub fn has_room(&self, row: ContactRow, meta: &ContactMeta<'_>) -> bool {
        meta.name.len() <= MAX_CONTACT_NAME && (!self.names.is_full() || self.get(row).is_some())
    }

    /// Takes the place of one that waits for this row. An advert without a position keeps the one
    /// that waits, if it is from the same node.
    pub fn add(&mut self, row: ContactRow, meta: &ContactMeta<'_>) -> Result<(), NoRoom> {
        let old = self.names.iter().position(|name| name.row == row);
        let old = old.and_then(|index| self.names.get_mut(index));
        let same_key = old.as_ref().filter(|old| old.key == meta.key);
        let number = self.last.wrapping_add(1);
        let new = WaitingName {
            row,
            key: meta.key,
            node_type: meta.node_type,
            name: Vec::from_slice(meta.name).map_err(|_| NoRoom)?,
            position: meta
                .position
                .or_else(|| same_key.and_then(|old| old.position)),
            number,
        };
        match old {
            Some(old) => *old = new,
            None => self.names.push(new).map_err(|_| NoRoom)?,
        }
        self.last = number;
        Ok(())
    }

    pub fn get(&self, row: ContactRow) -> Option<&WaitingName> {
        self.names.iter().find(|name| name.row == row)
    }

    /// Forgets the one that was saved, unless a newer one has taken its place.
    pub fn remove(&mut self, number: u32) {
        self.names.retain(|name| name.number != number);
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
}
