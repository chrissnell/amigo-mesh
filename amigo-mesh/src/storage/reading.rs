//! Tells a record that was never written from one that is damaged, and from one that could not be
//! read.

use super::decide::{Contents, Read};
use super::record::{FormatRecord, Key};
use super::store::{Loaded, StoreError};

/// What one store says about one record. The first row that fits counts:
///
/// | Seen | Result |
/// |---|---|
/// | The flash cannot be read, or an item is too long for the buffer, or the library fails | [`Read::Failed`] |
/// | Every bit of the store is blank | [`Read::Empty`] |
/// | A value | What `decode` says |
/// | No value, and the store's [`FormatRecord`] does not know this kind | [`Read::Empty`] |
/// | No value otherwise | [`Read::Corrupt`] |
///
/// `loaded` is the result after all tries, `contents` that of the probe before the store was
/// opened. `format` is `None` if the store has none that is valid.
pub fn read_record<T, E>(
    key: Key,
    loaded: Result<Loaded<'_>, StoreError<E>>,
    contents: Contents,
    format: Option<FormatRecord>,
    decode: impl FnOnce(&[u8]) -> Read<T>,
) -> Read<T> {
    match loaded {
        Err(_) => Read::Failed,
        Ok(_) if contents == Contents::Failed => Read::Failed,
        Ok(_) if contents == Contents::Blank => Read::Empty,
        Ok(Loaded::Found(bytes)) => decode(bytes),
        Ok(Loaded::NeverWritten | Loaded::Lost) => match format {
            Some(format) if !format.known.contains(key) => Read::Empty,
            _ => Read::Corrupt,
        },
    }
}
