//! Reading and writing without indexing.

use core::fmt;

use crate::outer::BLOCK;
use crate::{BuildError, MAX_PAYLOAD};

/// Takes fields from the front of a slice.
#[derive(Clone, Copy)]
pub(crate) struct Reader<'a>(pub(crate) &'a [u8]);

impl<'a> Reader<'a> {
    pub(crate) fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*head)
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        self.array::<1>().map(u8::from_le_bytes)
    }

    pub(crate) fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    pub(crate) fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(head)
    }
}

/// Appends to the front part of a slice.
pub(crate) struct Writer<'a> {
    pub(crate) out: &'a mut [u8],
    pub(crate) len: usize,
}

impl Writer<'_> {
    /// Writes all of `bytes`, or nothing.
    pub(crate) fn put(&mut self, bytes: &[u8]) -> Result<(), BuildError> {
        let room = self.out.get_mut(self.len..).unwrap_or_default();
        let (target, _) = room
            .split_at_mut_checked(bytes.len())
            .ok_or(BuildError::TooLarge)?;
        target.copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }
}

/// Up to `N` bytes in their own memory. `N` is at most 255.
///
/// `Debug` prints only the length, because the contents may be private.
#[derive(Clone)]
pub struct Buf<const N: usize> {
    len: u8,
    /// Zero after `len` bytes.
    bytes: [u8; N],
}

/// The payload of one packet.
pub type PayloadBuf = Buf<MAX_PAYLOAD>;

/// Data before encryption or after decryption. Holds the most that fits a packet in whole blocks.
pub type PlainBuf = Buf<176>;

impl<const N: usize> Buf<N> {
    /// An empty buffer.
    pub const fn new() -> Self {
        const { assert!(N <= 255) };
        Self {
            len: 0,
            bytes: [0; N],
        }
    }

    /// A copy of `bytes`, if they fit.
    pub fn from_slice(bytes: &[u8]) -> Result<Self, BuildError> {
        let mut buf = Self::new();
        buf.extend(bytes)?;
        Ok(buf)
    }

    /// Appends all of `bytes`, or nothing if they do not fit.
    pub fn extend(&mut self, bytes: &[u8]) -> Result<(), BuildError> {
        let mut to = Writer {
            out: &mut self.bytes,
            len: usize::from(self.len),
        };
        to.put(bytes)?;
        self.len = u8::try_from(to.len).map_err(|_| BuildError::TooLarge)?;
        Ok(())
    }

    /// Appends zeros up to a multiple of 16 bytes, as encryption needs (`src/Utils.cpp:116-122`).
    /// A whole block at the end gets no padding.
    pub fn pad(&mut self) -> Result<(), BuildError> {
        const ZEROS: [u8; BLOCK] = [0; BLOCK];
        let missing = self.len().next_multiple_of(BLOCK) - self.len();
        self.extend(ZEROS.get(..missing).unwrap_or_default())
    }

    /// The bytes written so far.
    pub fn as_slice(&self) -> &[u8] {
        self.bytes.get(..self.len()).unwrap_or_default()
    }

    /// The bytes written so far, to change in place.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.bytes
            .get_mut(..usize::from(self.len))
            .unwrap_or_default()
    }

    /// How many bytes were written.
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    /// Whether nothing was written.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<const N: usize> Default for Buf<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> AsRef<[u8]> for Buf<N> {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl<const N: usize> PartialEq for Buf<N> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const N: usize> Eq for Buf<N> {}

impl<const N: usize> fmt::Debug for Buf<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Buf({} of {N} bytes)", self.len)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::format;

    use super::*;

    #[test]
    fn buf_takes_all_or_nothing() {
        let mut buf = Buf::<4>::from_slice(&[1, 2, 3]).unwrap();
        assert_eq!(buf.extend(&[4, 5]), Err(BuildError::TooLarge));
        assert_eq!(buf.as_slice(), [1, 2, 3]);
        buf.extend(&[4]).unwrap();
        buf.extend(&[]).unwrap();
        assert_eq!((buf.len(), buf.as_slice()), (4, &[1, 2, 3, 4][..]));
        assert_eq!(format!("{buf:?}"), "Buf(4 of 4 bytes)");
    }

    /// `src/Utils.cpp:111-123`
    #[test]
    fn padding_fills_the_last_block() {
        for (len, padded) in [
            (0, 0),
            (1, 16),
            (15, 16),
            (16, 16),
            (17, 32),
            (161, 176),
            (176, 176),
        ] {
            let mut buf = PlainBuf::from_slice(&[7; 176][..len]).unwrap();
            buf.pad().unwrap();
            assert_eq!(buf.len(), padded);
            assert!(buf.as_slice()[len..].iter().all(|&byte| byte == 0));
        }
    }
}
