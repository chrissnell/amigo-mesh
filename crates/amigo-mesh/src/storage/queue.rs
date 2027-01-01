//! Which records are to be saved, and when. It does no input or output itself.
//!
//! [`SaveQueue`] holds keys, not values. The value is taken when its turn comes, so changes that
//! follow each other closely are saved once. Every request brings a token, and every token comes
//! back once, with the result of a save that began after the request.
//!
//! The one who writes does this, whenever [`SaveQueue::next_due`] has passed:
//!
//! 1. [`SaveQueue::start`] gives a key. Take a copy of its value at once.
//! 2. Write it to every store that keeps it.
//! 3. [`SaveQueue::finish`] with the [`Outcome`], and hand out the tokens that it returns.

use amigo_core::event::{PersistClass, PersistError};
use amigo_radio::{Duration, Instant};
use heapless::Vec;

use super::flash::FlashError;
use super::store::StoreError;

/// How long a [`PersistClass::Prompt`] save waits for more changes.
pub const PROMPT_DELAY: Duration = Duration::from_secs(5);
/// The same for [`PersistClass::Lazy`].
pub const LAZY_DELAY: Duration = Duration::from_secs(5 * 60);
/// Tries before a save counts as failed.
pub const SAVE_TRIES: u8 = 3;
/// Between these tries.
pub const TRY_PAUSE: Duration = Duration::from_millis(100);
/// After a failed save, and to complete one that reached only one of two stores.
pub const RETRY_DELAY: Duration = Duration::from_secs(10 * 60);

/// How one attempt to write a record ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Saved,
    /// One of two stores has it. That is enough for now.
    OneCopy,
    /// It does not fit. Trying again would not help.
    NoRoom,
    /// The flash may not be changed now, although nothing is wrong with it.
    Refused,
    Failed,
}

impl Outcome {
    /// For a record that is in one store. [`super::store::Saved`] says more than this: look at it
    /// too.
    pub fn of_one<T, E>(result: &Result<T, StoreError<FlashError<E>>>) -> Self {
        match result {
            Ok(_) => Self::Saved,
            Err(StoreError::Full | StoreError::TooLong { .. }) => Self::NoRoom,
            Err(StoreError::Flash(FlashError::Refused) | StoreError::Newer { .. }) => Self::Refused,
            Err(_) => Self::Failed,
        }
    }

    /// For a record that is in two stores.
    pub fn of_two(a: Self, b: Self) -> Self {
        match (a, b) {
            (Self::Saved, Self::Saved) => Self::Saved,
            (Self::Saved, _) | (_, Self::Saved) => Self::OneCopy,
            (Self::Failed, _) | (_, Self::Failed) => Self::Failed,
            (Self::Refused, _) | (_, Self::Refused) => Self::Refused,
            _ => Self::NoRoom,
        }
    }
}

/// Something is wrong with the flash, and the operator should know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StorageFault {
    /// At least one record is in only one of its two stores.
    OneCopy,
    /// Saves fail.
    NoSaves,
}

/// How far [`SaveQueue::flush`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Flushed {
    NotYet,
    /// Everything is saved.
    Complete,
    /// What is left was tried and could not be saved.
    WithFailures,
}

/// What [`SaveQueue::finish`] hands back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer<T, const TOKENS: usize> {
    pub result: Result<(), PersistError>,
    /// All get this result. Empty if the same save is to be tried again.
    pub tokens: Vec<T, TOKENS>,
}

#[derive(Debug, Clone, Copy)]
struct Entry<K> {
    key: K,
    due: Instant,
    /// Attempts that failed. More requests do not set it back, or they could put off the answer to
    /// the first for ever.
    tries: u8,
    critical: bool,
    /// It was tried, and waits for [`RETRY_DELAY`].
    failed: bool,
    one_copy: bool,
}

#[derive(Debug, Clone, Copy)]
struct Open<K, T> {
    key: K,
    token: T,
    /// The save that is being written began after this request.
    writing: bool,
}

/// `KEYS` records can wait at the same time, and `TOKENS` requests be without an answer.
#[derive(Debug)]
pub struct SaveQueue<K, T, const KEYS: usize, const TOKENS: usize> {
    waiting: Vec<Entry<K>, KEYS>,
    writing: Option<Entry<K>>,
    open: Vec<Open<K, T>, TOKENS>,
    no_saves: bool,
    flushing: bool,
}

impl<K: Copy + Eq, T: Copy, const KEYS: usize, const TOKENS: usize> Default
    for SaveQueue<K, T, KEYS, TOKENS>
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Copy + Eq, T: Copy, const KEYS: usize, const TOKENS: usize> SaveQueue<K, T, KEYS, TOKENS> {
    pub const fn new() -> Self {
        Self {
            waiting: Vec::new(),
            writing: None,
            open: Vec::new(),
            no_saves: false,
            flushing: false,
        }
    }

    /// Asks for a record to be saved. An error means that there is no place for the request. The
    /// token must then be answered at once with that error, and will not come back.
    ///
    /// When the last place is taken, everything that waits is written at once.
    pub fn request(
        &mut self,
        now: Instant,
        key: K,
        class: PersistClass,
        token: T,
    ) -> Result<(), PersistError> {
        if self.open.is_full() || !self.has_place(key) {
            self.hurry(now);
            return Err(PersistError::Full);
        }
        self.wait(self.entry(now, key, class));
        let writing = false;
        let _ = self.open.push(Open {
            key,
            token,
            writing,
        });
        if self.open.is_full() || self.waiting.len() >= self.places() {
            self.hurry(now);
        }
        Ok(())
    }

    /// Like [`SaveQueue::request`], but nobody waits for the answer.
    pub fn request_silently(
        &mut self,
        now: Instant,
        key: K,
        class: PersistClass,
    ) -> Result<(), PersistError> {
        if !self.has_place(key) {
            self.hurry(now);
            return Err(PersistError::Full);
        }
        self.wait(self.entry(now, key, class));
        Ok(())
    }

    /// Makes the records due now that `which` names.
    pub fn start_soon(&mut self, now: Instant, which: impl Fn(&K) -> bool) {
        for entry in self.waiting.iter_mut().filter(|entry| which(&entry.key)) {
            entry.due = entry.due.min(now);
        }
    }

    /// Requests without an answer.
    pub fn open(&self) -> usize {
        self.open.len()
    }

    /// Whether the key from [`SaveQueue::start`] has not had its [`SaveQueue::finish`].
    pub fn is_writing(&self) -> bool {
        self.writing.is_some()
    }

    /// When [`SaveQueue::start`] will give a key. `None` if nothing waits, or if a save is being
    /// written.
    pub fn next_due(&self) -> Option<Instant> {
        if self.writing.is_some() {
            return None;
        }
        self.waiting.iter().map(|entry| entry.due).min()
    }

    /// The record to write now, critical ones first. Call [`SaveQueue::finish`] afterwards,
    /// whatever happens.
    pub fn start(&mut self, now: Instant) -> Option<K> {
        if self.writing.is_some() {
            return None;
        }
        let (index, _) = self
            .waiting
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.due <= now)
            .min_by_key(|(_, entry)| (!entry.critical, entry.due))?;
        let entry = self.waiting.swap_remove(index);
        self.writing = Some(entry);
        for open in self.open.iter_mut().filter(|open| open.key == entry.key) {
            open.writing = true;
        }
        Some(entry.key)
    }

    /// Says how writing the record from [`SaveQueue::start`] ended.
    pub fn finish(&mut self, now: Instant, outcome: Outcome) -> Answer<T, TOKENS> {
        let none = Answer {
            result: Ok(()),
            tokens: Vec::new(),
        };
        let Some(mut entry) = self.writing.take() else {
            return none;
        };
        entry.tries = entry.tries.saturating_add(1);
        if outcome == Outcome::Failed && entry.tries < SAVE_TRIES {
            entry.due = now + TRY_PAUSE;
            self.wait(entry);
            self.open.iter_mut().for_each(|open| open.writing = false);
            return none;
        }

        let result = match outcome {
            Outcome::Saved | Outcome::OneCopy => Ok(()),
            Outcome::NoRoom => Err(PersistError::Full),
            Outcome::Refused => Err(PersistError::Refused),
            Outcome::Failed => Err(PersistError::Flash),
        };
        let works_again = result.is_ok() && self.no_saves;
        self.no_saves = match outcome {
            Outcome::Saved | Outcome::OneCopy => false,
            Outcome::Failed => true,
            Outcome::NoRoom | Outcome::Refused => self.no_saves,
        };
        // After a failure the flash may hold the new value, although whoever asked for it has
        // been told otherwise and has taken it back. So this too is written again.
        if !matches!(outcome, Outcome::Saved | Outcome::NoRoom) {
            self.wait(Entry {
                due: now + RETRY_DELAY,
                tries: 0,
                critical: false,
                failed: true,
                one_copy: entry.one_copy || outcome == Outcome::OneCopy,
                ..entry
            });
        }
        if works_again {
            // Those with one copy only when both stores work, or they would be tried for ever.
            for entry in &mut self.waiting {
                if outcome == Outcome::Saved || !entry.one_copy {
                    entry.due = entry.due.min(now);
                    entry.failed = false;
                }
            }
        }

        let mut tokens = Vec::new();
        self.open.retain(|open| {
            if open.writing {
                let _ = tokens.push(open.token);
            }
            !open.writing
        });
        if self.flushed() != Flushed::NotYet {
            self.flushing = false;
        }
        Answer { result, tokens }
    }

    /// Everything that waits becomes due now, and so does what is requested until it is done.
    /// Before a planned restart or sleep, write until [`SaveQueue::flushed`] says that it is.
    pub fn flush(&mut self, now: Instant) {
        self.hurry(now);
        for entry in &mut self.waiting {
            entry.failed = false;
        }
        self.flushing = self.flushed() == Flushed::NotYet;
    }

    pub fn flushed(&self) -> Flushed {
        if self.writing.is_some() || self.waiting.iter().any(|entry| !entry.failed) {
            Flushed::NotYet
        } else if self.waiting.is_empty() {
            Flushed::Complete
        } else {
            Flushed::WithFailures
        }
    }

    pub fn fault(&self) -> Option<StorageFault> {
        let mut entries = self.waiting.iter().chain(&self.writing);
        if self.no_saves {
            Some(StorageFault::NoSaves)
        } else {
            entries
                .any(|entry| entry.one_copy)
                .then_some(StorageFault::OneCopy)
        }
    }

    /// The record that is being written may have to come back to the list.
    fn places(&self) -> usize {
        KEYS.saturating_sub(usize::from(self.writing.is_some()))
    }

    fn has_place(&self, key: K) -> bool {
        self.waiting.len() < self.places() || self.waiting.iter().any(|entry| entry.key == key)
    }

    fn entry(&self, now: Instant, key: K, class: PersistClass) -> Entry<K> {
        let delay = match class {
            _ if self.flushing => Duration::ZERO,
            PersistClass::Critical => Duration::ZERO,
            PersistClass::Prompt => PROMPT_DELAY,
            PersistClass::Lazy => LAZY_DELAY,
        };
        Entry {
            key,
            due: now + delay,
            tries: 0,
            critical: class == PersistClass::Critical,
            failed: false,
            one_copy: false,
        }
    }

    fn hurry(&mut self, now: Instant) {
        for entry in &mut self.waiting {
            entry.due = entry.due.min(now);
        }
    }

    /// Adds to the list, or merges with what already waits for this key.
    fn wait(&mut self, new: Entry<K>) {
        if let Some(old) = self.waiting.iter_mut().find(|entry| entry.key == new.key) {
            *old = Entry {
                key: new.key,
                due: old.due.min(new.due),
                tries: old.tries.max(new.tries),
                critical: old.critical || new.critical,
                failed: old.failed && new.failed,
                one_copy: old.one_copy || new.one_copy,
            };
        } else {
            let _ = self.waiting.push(new);
        }
    }
}
