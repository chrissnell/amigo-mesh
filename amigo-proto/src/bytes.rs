//! Reading and writing without indexing.

use crate::BuildError;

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
