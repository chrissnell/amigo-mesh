//! Factory reset.
//!
//! It takes seconds, and the power can fail in the meantime. So it is noted first, in a store that
//! is erased last. If the note is there when the node starts, the reset is finished then.
//!
//! 1. Erase the diagnostics, and note the reset there.
//! 2. Erase everything else. Identities that are to be kept stay in one core area while the other
//!    one is erased, and the clock mark stays with them: others would ignore a known node whose
//!    time goes back.
//! 3. Note that everything is erased. Nothing is saved any more until the node starts again.
//! 4. The next start writes the records of a new node, and erases the note last.

use core::fmt;

use amigo_core::IdentitySlot;
use amigo_core::event::RecordKey;
use embedded_storage_async::nor_flash::MultiwriteNorFlash;

use super::decide::Read;
use super::flash::FlashError;
use super::probe::READ_TRIES;
use super::queue::Outcome;
use super::record::{Key, ResetRecord, encode_reset, read_clock_mark, read_identity, read_reset};
use super::store::Loaded;
use super::stores::{Area, Stores, Wiped};

/// What a factory reset leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResetForm {
    /// Others still know the node. It also keeps its time, and refuses signed commands from
    /// before the reset.
    KeepIdentities,
    /// The next start creates new identities.
    Everything,
}

/// Why a factory reset is not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResetError {
    /// The identities to keep cannot be read. Nothing was changed.
    Unreadable,
    /// The flash could not be changed. If the reset has begun, the next start goes on with it.
    Flash,
}

impl fmt::Display for ResetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unreadable => "the identities cannot be read",
            Self::Flash => "the flash could not be erased",
        })
    }
}

impl core::error::Error for ResetError {}

/// Records that stay with [`ResetForm::KeepIdentities`].
pub(super) const KEPT: [RecordKey; 3] = [
    RecordKey::Identity(IdentitySlot::Endpoint),
    RecordKey::Identity(IdentitySlot::Relay),
    RecordKey::ClockMark,
];

impl<F, E, const CONTACTS: usize, const CONTACT_KEYS: usize> Stores<F, CONTACTS, CONTACT_KEYS>
where
    F: MultiwriteNorFlash<Error = FlashError<E>>,
{
    /// Begins a reset and erases everything. From then on nothing is saved, also after an error.
    pub async fn factory_reset(
        &mut self,
        form: ResetForm,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Result<(), ResetError> {
        let keep = form == ResetForm::KeepIdentities;
        // If this is the second try, the note may be the only sign of what is half erased.
        let note = if self.closed {
            self.reset_note(value, pause).await
        } else {
            if keep && !self.writable.core {
                return Err(ResetError::Unreadable);
            }
            if keep {
                for key in KEPT {
                    self.kept_rev(key, Area::A, value, pause).await?;
                    self.kept_rev(key, Area::B, value, pause).await?;
                }
            }
            None
        };
        self.closed = true;
        if note.is_none() {
            self.erase_area(Area::Diagnostics, pause).await?;
        }
        self.note_reset(keep, false).await?;
        let erased = self.erase_for_reset(form, value, pause).await;
        erased.map_err(|_| ResetError::Flash)
    }

    /// The note of a reset that has begun.
    pub async fn reset_note(
        &mut self,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Option<ResetRecord> {
        let loaded = self.fetch(Area::Diagnostics, Key::Reset, value, pause);
        match loaded.await {
            Ok(Loaded::Found(bytes)) => match read_reset(bytes) {
                Read::Found { value, .. } => Some(value),
                _ => None,
            },
            _ => None,
        }
    }

    /// Everything after the first note. It can be repeated from the beginning at any time.
    pub async fn erase_for_reset(
        &mut self,
        form: ResetForm,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Result<(), ResetError> {
        let keep = form == ResetForm::KeepIdentities;
        if keep {
            self.make_kept_equal(value, pause).await?;
        }
        self.erase_area(Area::LastKnownGood, pause).await?;
        let mut tries = 1;
        while self.erase_contacts().await.is_err() {
            again(&mut tries, pause).await?;
        }
        self.erase_others(value, pause).await?;
        for (area, other) in [(Area::A, Area::B), (Area::B, Area::A)] {
            self.erase_area(area, pause).await?;
            if keep {
                for key in KEPT {
                    self.copy_kept(key, other, area, value, pause).await?;
                }
            }
        }
        self.note_reset(keep, true).await
    }

    /// The last step: without the note, the node is a new one. What is saved before that would be
    /// lost at the next start.
    pub async fn end_reset(&mut self, pause: &mut impl AsyncFnMut()) -> Result<(), ResetError> {
        self.erase_area(Area::Diagnostics, pause).await
    }

    /// An interrupted reset can leave an identity in one area only.
    async fn make_kept_equal(
        &mut self,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Result<(), ResetError> {
        for key in KEPT {
            let a = self.kept_rev(key, Area::A, value, pause).await?;
            let b = self.kept_rev(key, Area::B, value, pause).await?;
            if a > b {
                self.copy_kept(key, Area::A, Area::B, value, pause).await?;
            } else if b > a {
                self.copy_kept(key, Area::B, Area::A, value, pause).await?;
            }
        }
        Ok(())
    }

    /// `None` if this area has no good copy.
    async fn kept_rev(
        &mut self,
        key: RecordKey,
        area: Area,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Result<Option<u32>, ResetError> {
        let mut value = Wiped(value);
        let loaded = self.fetch(area, Key::Core(key), &mut value, pause).await;
        let state = match loaded.map_err(|_| ResetError::Unreadable)? {
            Loaded::Found(bytes) if key == RecordKey::ClockMark => read_clock_mark(bytes).state(),
            Loaded::Found(bytes) => read_identity(bytes).state(),
            Loaded::NeverWritten | Loaded::Lost => return Ok(None),
        };
        match state {
            Read::Failed => Err(ResetError::Unreadable),
            state => Ok(state.rev()),
        }
    }

    async fn copy_kept(
        &mut self,
        key: RecordKey,
        from: Area,
        to: Area,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Result<(), ResetError> {
        if self.kept_rev(key, from, value, pause).await?.is_none() {
            return Ok(());
        }
        let key = Key::Core(key);
        let mut value = Wiped(value);
        let loaded = self.fetch(from, key, &mut value, pause).await;
        let Ok(Loaded::Found(bytes)) = loaded else {
            return Err(ResetError::Unreadable);
        };
        let mut tries = 1;
        while self.save(to, key, bytes).await != Outcome::Saved {
            again(&mut tries, pause).await?;
        }
        Ok(())
    }

    async fn note_reset(&mut self, keep: bool, erased: bool) -> Result<(), ResetError> {
        let note = ResetRecord {
            keep_identities: keep,
            erased,
        };
        let rev = self.next_rev(Key::Reset);
        let mut bytes = [0; 64];
        let bytes = encode_reset(note, rev, &mut bytes).map_err(|_| ResetError::Flash)?;
        match self.save(Area::Diagnostics, Key::Reset, bytes).await {
            Outcome::Saved => Ok(()),
            _ => Err(ResetError::Flash),
        }
    }

    async fn erase_area(
        &mut self,
        area: Area,
        pause: &mut impl AsyncFnMut(),
    ) -> Result<(), ResetError> {
        let mut tries = 1;
        while self.erase(area).await.is_err() {
            again(&mut tries, pause).await?;
        }
        Ok(())
    }

    /// These can be large and mostly blank, so blank sectors are left alone.
    async fn erase_others(
        &mut self,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Result<(), ResetError> {
        const CHUNK: usize = 256;
        let chunk = value.get_mut(..CHUNK).ok_or(ResetError::Flash)?;
        for flash in &mut self.others {
            for start in (0..flash.capacity() as u32).step_by(F::ERASE_SIZE) {
                let end = start + F::ERASE_SIZE as u32;
                let mut blank = true;
                for offset in (start..end).step_by(CHUNK) {
                    // What cannot be read is erased too.
                    let read = flash.read(offset, chunk).await;
                    if read.is_err() || chunk.iter().any(|byte| *byte != 0xFF) {
                        blank = false;
                        break;
                    }
                }
                let mut tries = 1;
                while !blank && flash.erase(start, end).await.is_err() {
                    again(&mut tries, pause).await?;
                }
            }
        }
        Ok(())
    }
}

async fn again(tries: &mut u32, pause: &mut impl AsyncFnMut()) -> Result<(), ResetError> {
    if *tries >= READ_TRIES {
        return Err(ResetError::Flash);
    }
    *tries += 1;
    pause().await;
    Ok(())
}
