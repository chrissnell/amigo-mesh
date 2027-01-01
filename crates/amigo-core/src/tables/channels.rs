use amigo_proto::ChannelHash;

use super::{RestoreError, free_row};
use crate::types::{ChannelId, ChannelRow};

/// The channels whose packets we can open.
#[derive(Debug)]
pub struct Channels<'r> {
    rows: &'r mut [Option<ChannelRow>],
}

impl<'r> Channels<'r> {
    pub const fn new(rows: &'r mut [Option<ChannelRow>]) -> Self {
        Self { rows }
    }

    /// All rows, by number.
    pub const fn values(&self) -> &[Option<ChannelRow>] {
        self.rows
    }

    pub fn iter(&self) -> impl Iterator<Item = (ChannelId, &ChannelRow)> {
        (0..=u8::MAX)
            .zip(self.rows.iter())
            .filter_map(|(index, row)| Some((ChannelId(index), row.as_ref()?)))
    }

    pub fn get(&self, id: ChannelId) -> Option<&ChannelRow> {
        self.rows.get(usize::from(id.0))?.as_ref()
    }

    /// Every channel with this hash. Try them all: only the check bytes of a packet tell them
    /// apart.
    ///
    /// A channel without a name counts as empty, as in MeshCore (`BaseChatMesh.cpp:413`).
    /// Otherwise packets with a key of zeros would belong to it.
    pub fn candidates(&self, hash: ChannelHash) -> impl Iterator<Item = (ChannelId, &ChannelRow)> {
        self.iter()
            .filter(move |(_, channel)| channel.hash == hash && !channel.name.is_empty())
    }

    /// The first empty row. `None` if the table is full: no channel is ever evicted.
    pub fn free(&self) -> Option<ChannelId> {
        free_row(self.rows).map(ChannelId)
    }

    /// Fills or empties a row. False if there is no such row.
    pub fn set(&mut self, id: ChannelId, channel: Option<ChannelRow>) -> bool {
        let Some(row) = self.rows.get_mut(usize::from(id.0)) else {
            return false;
        };
        *row = channel;
        true
    }

    /// Puts a saved channel back in its row.
    pub fn restore(&mut self, id: ChannelId, channel: &ChannelRow) -> Result<(), RestoreError> {
        let found = self.set(id, Some(channel.clone()));
        found.then_some(()).ok_or(RestoreError::NoSuchRow)
    }
}
