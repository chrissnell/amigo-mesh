//! What became of the packets that we relayed, for the log. Nothing else depends on it.

use amigo_proto::{PacketHash, PathRef};
use amigo_radio::{Duration, Instant};

/// As many as the outgoing table has rows in its default size.
const WAITING: usize = 16;
/// Others repeat a flood within seconds, so a few are enough.
const RELAYED: usize = 16;

/// Two rings.
#[derive(Debug)]
pub struct Trail {
    waiting: [Waiting; WAITING],
    relayed: [Option<Relayed>; RELAYED],
    next_waiting: usize,
    next_relayed: usize,
}

#[derive(Clone, Copy, Debug)]
struct Waiting {
    /// That of the row in the outgoing table.
    order: u32,
    /// In milliseconds. Wraps around.
    since: u32,
}

/// A flood that we have sent on.
#[derive(Clone, Copy, Debug)]
struct Relayed {
    hash: PacketHash,
    /// Of the path that we sent, with our own prefix at its end.
    path: u32,
    hops: u8,
    came_back: bool,
}

/// A copy of a flood that we have relayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Copied {
    /// Its path begins with the whole path that we sent, and goes on after it.
    pub through_us: bool,
    /// The first copy of this packet for which that is so.
    pub is_first: bool,
}

impl Trail {
    pub const fn new() -> Self {
        Self {
            waiting: [Waiting { order: 0, since: 0 }; WAITING],
            relayed: [None; RELAYED],
            next_waiting: 0,
            next_relayed: 0,
        }
    }

    /// A packet to relay is in the outgoing table now.
    pub fn on_queued(&mut self, order: u32, now: Instant) {
        let since = milliseconds(now);
        if let Some(row) = self.waiting.get_mut(self.next_waiting) {
            *row = Waiting { order, since };
        }
        self.next_waiting = (self.next_waiting + 1) % WAITING;
    }

    /// How long it waited until `until`. `None` if it was not noted.
    pub fn waited(&self, order: u32, until: Instant) -> Option<Duration> {
        let row = self.waiting.iter().find(|row| row.order == order)?;
        let waited = milliseconds(until).wrapping_sub(row.since);
        Some(Duration::from_millis(waited.into()))
    }

    /// A flood has gone out with this path.
    pub fn on_relayed(&mut self, hash: PacketHash, path: PathRef<'_>) {
        if let Some(row) = self.relayed.get_mut(self.next_relayed) {
            *row = Some(Relayed {
                hash,
                path: digest(path.hash_size().len(), path.as_bytes()),
                hops: u8::try_from(path.count()).unwrap_or(u8::MAX),
                came_back: false,
            });
        }
        self.next_relayed = (self.next_relayed + 1) % RELAYED;
    }

    /// A flood was heard. `None` if we have not relayed it, or too long ago.
    pub fn on_heard(&mut self, hash: &PacketHash, path: PathRef<'_>) -> Option<Copied> {
        let mut rows = self.relayed.iter_mut().flatten();
        let row = rows.find(|row| row.hash == *hash)?;
        let (size, hops) = (path.hash_size().len(), usize::from(row.hops));
        let before = path.as_bytes().get(..hops * size);
        let through_us =
            path.count() > hops && before.is_some_and(|before| digest(size, before) == row.path);
        let is_first = through_us && !row.came_back;
        row.came_back |= through_us;
        Some(Copied {
            through_us,
            is_first,
        })
    }
}

fn milliseconds(at: Instant) -> u32 {
    let low = (at.as_micros() / 1000) & u64::from(u32::MAX);
    u32::try_from(low).unwrap_or(0)
}

/// FNV-1a. Paths are public, and nobody gains anything from two that are alike here.
fn digest(size: usize, path: &[u8]) -> u32 {
    let size = u8::try_from(size).unwrap_or(0);
    let bytes = core::iter::once(&size).chain(path);
    bytes.fold(0x811C_9DC5, |digest, byte| {
        (digest ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    })
}
