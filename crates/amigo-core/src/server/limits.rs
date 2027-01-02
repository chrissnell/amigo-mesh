//! How often others may try something.
//!
//! Each limit belongs to one known client, or to all unknown senders together. Nothing that one
//! sends can use up the limit of a known other.

use amigo_radio::{Duration, Instant};

use crate::types::{ClientEntry, ClientId, EpochSecs, Slot, Uptime};

/// Wrong passwords: of one known client, or of all unknown senders.
pub(super) const WRONG_PASSWORDS: Limit = Limit {
    most: 5,
    every: Duration::from_secs(600),
};
/// Questions without a login (`simple_repeater/MyMesh.cpp:1003`).
pub(super) const QUERIES: Limit = Limit {
    most: 4,
    every: Duration::from_secs(180),
};

#[derive(Clone, Copy, Debug)]
pub(super) struct Limit {
    most: u8,
    every: Duration,
}

/// A time that starts with the first try, as in `RateLimiter.h`, but by a clock that nobody sets.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Window {
    since: Option<Instant>,
    used: u8,
}

impl Window {
    pub fn is_full(&self, limit: Limit, now: Instant) -> bool {
        self.used >= limit.most && self.since.is_some_and(|since| since + limit.every > now)
    }

    pub fn count(&mut self, limit: Limit, now: Instant) {
        if self.since.is_none_or(|since| since + limit.every <= now) {
            (self.since, self.used) = (Some(now), 0);
        }
        self.used = self.used.saturating_add(1);
    }

    /// Counts one more, unless there were enough.
    pub fn allow(&mut self, limit: Limit, now: Instant) -> bool {
        let allowed = !self.is_full(limit, now);
        if allowed {
            self.count(limit, now);
        }
        allowed
    }
}

fn window_of(client: &ClientEntry, now: Instant) -> bool {
    let passed = Uptime::at(now)
        .as_secs()
        .saturating_sub(client.failures_since);
    client.failures > 0 && u64::from(passed) < WRONG_PASSWORDS.every.as_secs()
}

/// Whether a known client has sent too many wrong passwords.
pub(super) fn is_locked(client: &ClientEntry, now: Instant) -> bool {
    client.failures >= WRONG_PASSWORDS.most && window_of(client, now)
}

pub(super) fn count_wrong(client: &mut ClientEntry, now: Instant) {
    if !window_of(client, now) {
        (client.failures, client.failures_since) = (0, Uptime::at(now).as_secs());
    }
    client.failures = client.failures.saturating_add(1);
}

/// The time in the newest wrong login of each known client.
///
/// A wrong password does not move [`ClientEntry::last_command`]. So anybody could send an old
/// wrong login of a client again, until that client is locked out. With this, each counts once.
#[derive(Debug)]
pub(super) struct WrongLogins([(ClientId, EpochSecs); WrongLogins::ROWS]);

impl WrongLogins {
    /// One for each client in tables of the usual size. In larger ones, some clients share one.
    const ROWS: usize = 32;

    pub const fn new() -> Self {
        // Every login is newer than this.
        Self([(Slot::new(0, 0), EpochSecs(0)); Self::ROWS])
    }

    fn of(&mut self, client: ClientId) -> Option<&mut (ClientId, EpochSecs)> {
        self.0.get_mut(usize::from(client.index()) % Self::ROWS)
    }

    /// Whether this login is no newer than a wrong one of the same client.
    pub fn has(&mut self, client: ClientId, time: EpochSecs) -> bool {
        let newest = self.of(client);
        newest.is_some_and(|(id, newest)| *id == client && time <= *newest)
    }

    pub fn add(&mut self, client: ClientId, time: EpochSecs) {
        if let Some(place) = self.of(client) {
            *place = (client, time);
        }
    }
}
