//! The keys of an identity.

use amigo_core::event::IdentityRecord;
use amigo_core::{EpochSecs, IdentityKeys};
use amigo_proto::PublicKey;

use super::super::decide::Read;
use super::peers::{VACANT, is_vacant};
use super::{DecodeError, EncodeError, Form, HEADER_SIZE, field_size as size};

mod tag {
    // 1 marks a node without this identity.
    pub const PRIVATE: u8 = 2;
    pub const PUBLIC: u8 = 3;
    pub const CREATED: u8 = 4;
}

const PRIVATE: usize = 64;
pub(super) const IDENTITY_SIZE: usize =
    HEADER_SIZE + size(PRIVATE) + size(PublicKey::LEN) + size(4);
/// The version stays at 1 for good. Otherwise a node would lose its identity when it goes back to
/// older firmware.
pub(super) const IDENTITY: Form = Form::new(1, 160, IDENTITY_SIZE);

/// Saves an identity, or that the node has none. Erase `buffer` afterwards: it holds the private
/// key.
pub fn encode_identity<'b>(
    identity: Option<IdentityRecord<'_>>,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    IDENTITY.encode(buffer, rev, |e| {
        let Some(IdentityRecord { keys, created }) = identity else {
            return e.put(VACANT, true);
        };
        // As a slice, so that the key is not copied on the way.
        e.put(tag::PRIVATE, keys.reveal_private().as_slice())?;
        e.put(tag::PUBLIC, *keys.public().as_bytes())?;
        e.put(tag::CREATED, created.0)
    })
}

/// An identity from a record, and when it was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredIdentity {
    pub keys: IdentityKeys,
    pub created: EpochSecs,
}

/// Reads an identity. `None` is a node that has none in this place.
///
/// The public key is calculated from the private one and must be the saved one, so this does one
/// public-key operation, about 9 ms. Erase `bytes` afterwards: they hold the private key.
pub fn read_identity(bytes: &[u8]) -> Read<Option<StoredIdentity>> {
    IDENTITY.read(bytes, |fields| {
        if is_vacant(&fields)? {
            return Ok(None);
        }
        // Borrowed, so that there is no copy to erase.
        let private: &[u8] = fields.need(tag::PRIVATE)?;
        let private = private.try_into().map_err(|_| DecodeError::Corrupt)?;
        let public = PublicKey(fields.need(tag::PUBLIC)?);
        let created = EpochSecs(fields.need(tag::CREATED)?);
        let keys = IdentityKeys::from_private(private).map_err(|_| DecodeError::Corrupt)?;
        if *keys.public() != public {
            return Err(DecodeError::Corrupt);
        }
        Ok(Some(StoredIdentity { keys, created }))
    })
}
