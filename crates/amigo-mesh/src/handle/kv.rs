//! Small values that outlast a restart.

use core::fmt;
use core::future::poll_fn;
use core::task::{Context, Poll};

/// An application's own values in flash. Each application has its own part, named by `main`, so
/// two can use the same key.
///
/// Every task may have a copy. If several use it at the same time, they wait for each other.
#[derive(Clone, Copy)]
pub struct Kv {
    backend: &'static dyn Backend,
    app: &'static str,
}

/// Why a value was not read or saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KvError {
    /// There is no room. All values are as before.
    Full,
    /// The key is empty or longer than [`Kv::MAX_KEY`], or the value is longer than `main` allows.
    TooLong,
    /// The value has this many bytes, which is more than the buffer.
    BufferTooSmall { needed: usize },
    /// The flash does not work.
    Flash,
}

impl fmt::Display for KvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full => f.write_str("no room"),
            Self::TooLong => f.write_str("key or value too long"),
            Self::BufferTooSmall { needed } => write!(f, "the value has {needed} bytes"),
            Self::Flash => f.write_str("flash failed"),
        }
    }
}

impl core::error::Error for KvError {}

/// What is behind a [`Kv`]. The functions are called until they return `Ready`, or no more.
pub(crate) trait Backend: Send + Sync {
    /// The length of the value, which is in `buffer` if it fits.
    fn poll_get(
        &self,
        cx: &mut Context<'_>,
        name: (&str, &str),
        buffer: &mut [u8],
    ) -> Poll<Result<Option<usize>, KvError>>;

    /// `None` removes the value.
    fn poll_set(
        &self,
        cx: &mut Context<'_>,
        name: (&str, &str),
        value: Option<&[u8]>,
    ) -> Poll<Result<(), KvError>>;
}

impl Kv {
    /// Longest key in bytes. `main` gives each application a name of at most 15 bytes, which is
    /// saved in front of it.
    pub const MAX_KEY: usize = 16;

    #[cfg_attr(
        not(any(test, feature = "fake")),
        allow(dead_code, reason = "called when a node starts")
    )]
    pub(crate) const fn new(backend: &'static dyn Backend, app: &'static str) -> Self {
        Self { backend, app }
    }

    /// Reads a value into `buffer`. `None` if there is none.
    ///
    /// If the flash is damaged, this can be an older value. What must never be old needs to be
    /// saved under two keys.
    pub async fn get<'b>(
        &self,
        key: &str,
        buffer: &'b mut [u8],
    ) -> Result<Option<&'b [u8]>, KvError> {
        check(key)?;
        let found = poll_fn(|cx| self.backend.poll_get(cx, (self.app, key), buffer)).await?;
        let Some(needed) = found else {
            return Ok(None);
        };
        let value = buffer.get(..needed);
        value.ok_or(KvError::BufferTooSmall { needed }).map(Some)
    }

    /// Saves a value. After `Ok` it is in flash. If this is dropped or fails, or the power does,
    /// the value is the old one or the new one, and never a mixture.
    pub async fn set(&self, key: &str, value: &[u8]) -> Result<(), KvError> {
        self.put(key, Some(value)).await
    }

    /// Removes a value, if there is one.
    pub async fn remove(&self, key: &str) -> Result<(), KvError> {
        self.put(key, None).await
    }

    async fn put(&self, key: &str, value: Option<&[u8]>) -> Result<(), KvError> {
        check(key)?;
        poll_fn(|cx| self.backend.poll_set(cx, (self.app, key), value)).await
    }
}

const fn check(key: &str) -> Result<(), KvError> {
    if key.is_empty() || key.len() > Kv::MAX_KEY {
        return Err(KvError::TooLong);
    }
    Ok(())
}

impl fmt::Debug for Kv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Kv({})", self.app)
    }
}
