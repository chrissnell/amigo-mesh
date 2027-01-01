use amigo_proto::{Advert, NodeType, PublicKey};
use amigo_radio::{Db, Instant};

use crate::types::{EpochSecs, NeighbourRow, NeighbourSource, Uptime};

/// The repeaters in direct reach.
#[derive(Debug)]
pub struct Neighbours<'r> {
    rows: &'r mut [Option<NeighbourRow>],
}

impl<'r> Neighbours<'r> {
    pub const fn new(rows: &'r mut [Option<NeighbourRow>]) -> Self {
        Self { rows }
    }

    /// In no particular order.
    pub fn iter(&self) -> impl Iterator<Item = &NeighbourRow> {
        self.rows.iter().flatten()
    }

    /// Learns from a valid advert. Only that of a repeater counts, heard without any hop between.
    /// Returns whether it did.
    ///
    /// `share` means region codes of 0 and 0: somebody passes on a contact, and it can be far away
    /// (`simple_repeater/MyMesh.cpp:771-789`). An older time than before is fine, or a repeater
    /// whose clock was reset would vanish.
    pub fn heard_advert(
        &mut self,
        advert: &Advert<'_>,
        hops: usize,
        share: bool,
        snr: Db,
        now: Instant,
    ) -> bool {
        let is_repeater = advert
            .data()
            .is_some_and(|data| data.node_type == NodeType::REPEATER);
        if hops != 0 || share || !is_repeater {
            return false;
        }
        self.heard(NeighbourRow {
            key: advert.key,
            last_advert: EpochSecs(advert.timestamp),
            heard_at: Uptime::at(now).as_secs(),
            heard_in: NeighbourSource::Advert,
            snr,
        })
    }

    /// Learns from an answer to our search, if it is from a repeater. Returns whether it did.
    pub fn heard_discovery(
        &mut self,
        key: &PublicKey,
        node_type: NodeType,
        snr: Db,
        now: Instant,
    ) -> bool {
        if node_type != NodeType::REPEATER {
            return false;
        }
        let known = self.iter().find(|row| row.key == *key);
        self.heard(NeighbourRow {
            key: *key,
            last_advert: known.map_or(EpochSecs(0), |row| row.last_advert),
            heard_at: Uptime::at(now).as_secs(),
            heard_in: NeighbourSource::Discovery,
            snr,
        })
    }

    /// Forgets every neighbour whose key starts with this, so all for an empty prefix
    /// (`simple_repeater/MyMesh.cpp:1272`).
    pub fn remove(&mut self, prefix: &[u8]) {
        for row in self.rows.iter_mut() {
            if row.is_some_and(|row| row.key.0.starts_with(prefix)) {
                *row = None;
            }
        }
    }

    /// If the table is full, the one heard longest ago goes.
    fn heard(&mut self, neighbour: NeighbourRow) -> bool {
        let known = self
            .rows
            .iter()
            .position(|row| row.is_some_and(|row| row.key == neighbour.key));
        let row = known.or_else(|| self.oldest());
        let Some(row) = row.and_then(|row| self.rows.get_mut(row)) else {
            return false;
        };
        *row = Some(neighbour);
        true
    }

    /// An empty row comes before all others.
    fn oldest(&self) -> Option<usize> {
        let rows = self.rows.iter().enumerate();
        rows.min_by_key(|(_, row)| row.map(|row| row.heard_at))
            .map(|(index, _)| index)
    }
}
