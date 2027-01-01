use amigo_proto::PacketHash;
use amigo_radio::Instant;

use crate::types::{SeenBefore, SeenRow, SeenState, Uptime};

/// The packets seen last, so that no copy is handled twice.
///
/// A ring: a new packet replaces the oldest one. Hearing a packet again does not make it newer
/// (`SimpleMeshTables.h:9-57`).
#[derive(Debug)]
pub struct Seen<'r> {
    rows: &'r mut [Option<SeenRow>],
    /// The row for the next packet. The rows before it are the newest. Those from it on are the
    /// oldest, or still empty.
    next: usize,
}

impl<'r> Seen<'r> {
    /// Starts with the packets from before a sleep, oldest first, and nothing else.
    pub fn new(rows: &'r mut [Option<SeenRow>], before: &[Option<SeenBefore>]) -> Self {
        rows.fill(None);
        let mut seen = Self { rows, next: 0 };
        for packet in before.iter().flatten() {
            seen.push(SeenRow {
                hash: packet.hash,
                at: 0,
                state: packet.state,
            });
        }
        seen
    }

    /// What became of a packet when it was heard before. `None` if it is new.
    pub fn get(&self, hash: &PacketHash) -> Option<SeenState> {
        Some(self.rows.get(self.find(hash)?)?.as_ref()?.state)
    }

    /// Remembers a packet. If it is known, only its state changes, not its age.
    ///
    /// Mark our own when they are queued, not when they are sent, so that an early echo is a
    /// repeat (`Mesh.cpp:651`). Do not mark one that was dropped because of a limit: a later copy
    /// gets a new chance.
    pub fn mark(&mut self, hash: &PacketHash, state: SeenState, now: Instant) {
        let known = self.find(hash).and_then(|row| self.rows.get_mut(row));
        if let Some(Some(row)) = known {
            row.state = state;
        } else {
            self.push(SeenRow {
                hash: *hash,
                at: Uptime::at(now).as_secs(),
                state,
            });
        }
    }

    /// The newest packets, as many as fit, in the order that [`new`](Self::new) expects.
    pub fn save(&self, to: &mut [Option<SeenBefore>]) {
        to.fill(None);
        let (newer, older) = self.by_age();
        let oldest_first = || older.iter().chain(newer).flatten();
        let skipped = oldest_first().count().saturating_sub(to.len());
        for (to, row) in to.iter_mut().zip(oldest_first().skip(skipped)) {
            *to = Some(SeenBefore {
                hash: row.hash,
                state: row.state,
            });
        }
    }

    fn by_age(&self) -> (&[Option<SeenRow>], &[Option<SeenRow>]) {
        self.rows.split_at_checked(self.next).unwrap_or_default()
    }

    /// Newest first, because most copies come soon after each other.
    fn find(&self, hash: &PacketHash) -> Option<usize> {
        let is_it = |row: &Option<SeenRow>| row.as_ref().is_some_and(|row| row.hash == *hash);
        let (newer, older) = self.by_age();
        newer
            .iter()
            .rposition(is_it)
            .or_else(|| Some(self.next + older.iter().rposition(is_it)?))
    }

    fn push(&mut self, row: SeenRow) {
        if let Some(oldest) = self.rows.get_mut(self.next) {
            *oldest = Some(row);
            self.next += 1;
        }
        if self.next >= self.rows.len() {
            self.next = 0;
        }
    }
}
