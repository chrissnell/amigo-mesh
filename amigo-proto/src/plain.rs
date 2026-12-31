//! Returned paths and channel messages, once decrypted.

use crate::advert::until_zero;
use crate::bytes::Reader;
use crate::{AckCode, ParseError, PathRef, PayloadType};

/// A path that leads to the sender, often with an acknowledgement or response in the same packet
/// (`src/Mesh.cpp:160-172`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathReturn<'a> {
    /// The relays, in the order in which our packets have to pass them.
    pub path: PathRef<'a>,
    /// What `extra` is. [`PayloadType::RawCustom`] if there is only filling.
    pub extra_type: PayloadType,
    /// The rest of the data, with any padding at its end.
    pub extra: &'a [u8],
}

impl<'a> PathReturn<'a> {
    /// Reads decrypted data. It must hold the whole path and the type after it.
    pub fn parse(plain: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(plain);
        let path = PathRef::read(&mut from).map_err(|_| ParseError::Malformed)?;
        // The high four bits are reserved.
        let extra_type = from
            .u8()
            .map(PayloadType::from_bits)
            .ok_or(ParseError::Malformed)?;
        Ok(Self {
            path,
            extra_type,
            extra: from.0,
        })
    }

    /// The acknowledgement that came along, if any (`src/helpers/BaseChatMesh.cpp:372`).
    pub fn ack(&self) -> Option<AckCode> {
        if self.extra_type != PayloadType::Ack {
            return None;
        }
        Reader(self.extra).array().map(AckCode)
    }

    /// The response that came along, if any, for [`crate::Response::parse`]
    /// (`src/helpers/BaseChatMesh.cpp:377`).
    pub fn response(&self) -> Option<&'a [u8]> {
        (self.extra_type == PayloadType::Response && !self.extra.is_empty()).then_some(self.extra)
    }
}

/// A text to a channel (`src/helpers/BaseChatMesh.cpp:423-442`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupText<'a> {
    /// The sender's clock, in Unix seconds.
    pub timestamp: u32,
    /// The whole text, normally `name: text`. Any bytes except zero.
    pub text: &'a [u8],
}

impl<'a> GroupText<'a> {
    /// Reads decrypted data. Only plain text is known; other types are refused.
    pub fn parse(plain: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(plain);
        let mut fixed = || Some((from.u32()?, from.u8()?));
        match fixed() {
            Some((timestamp, 0..=3)) => Ok(Self {
                timestamp,
                text: until_zero(from.0),
            }),
            _ => Err(ParseError::Malformed),
        }
    }

    /// The name that the sender gave, and the text after it, split at the first `": "`.
    ///
    /// Nothing proves the name: anyone who has the channel's key can use any name.
    pub fn claimed_sender(&self) -> Option<(&'a [u8], &'a [u8])> {
        let at = self.text.windows(2).position(|pair| pair == b": ")?;
        let (name, rest) = self.text.split_at_checked(at)?;
        Some((name, rest.get(2..)?))
    }
}

/// Data to a channel (`src/helpers/BaseChatMesh.cpp:443-459`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupData<'a> {
    /// Which application it is for. `docs/number_allocations.md` of MeshCore lists them.
    pub data_type: u16,
    /// The data, without padding.
    pub data: &'a [u8],
}

impl<'a> GroupData<'a> {
    /// Reads decrypted data. The stated length must be there.
    pub fn parse(plain: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(plain);
        let mut read = || {
            let data_type = from.u16()?;
            let len = from.u8()?;
            Some(Self {
                data_type,
                data: from.bytes(usize::from(len))?,
            })
        };
        read().ok_or(ParseError::Malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `src/Mesh.cpp:161-172,469-478`
    #[test]
    fn path_return_layout() {
        let plain = [0x42, 1, 2, 3, 4, 0xF3, 5, 6, 7, 8, 9, 0, 0, 0, 0, 0];
        let view = PathReturn::parse(&plain).unwrap();
        assert_eq!(
            (view.path.count(), view.path.as_bytes()),
            (2, &[1, 2, 3, 4][..])
        );
        assert_eq!(
            (view.extra_type, view.extra),
            (PayloadType::Ack, &plain[6..])
        );
        assert_eq!(
            (view.ack(), view.response()),
            (Some(AckCode([5, 6, 7, 8])), None)
        );

        let view = PathReturn::parse(&[0x00, 0x01, 9]).unwrap();
        assert_eq!((view.ack(), view.response()), (None, Some(&[9][..])));
        let view = PathReturn::parse(&[0x00, 0xFF, 1, 2, 3, 4]).unwrap();
        assert_eq!(view.extra_type, PayloadType::RawCustom);
        assert_eq!((view.ack(), view.response()), (None, None));
        assert_eq!(
            PathReturn::parse(&[0x00, 0x03, 1, 2, 3]).unwrap().ack(),
            None
        );
        assert_eq!(PathReturn::parse(&[0x00, 0x01]).unwrap().response(), None);
    }

    #[test]
    fn path_return_overrun_refused() {
        for path_len in 0..=255u8 {
            let mut plain = [0; 80];
            plain[0] = path_len;
            let (size, count) = (usize::from(path_len >> 6) + 1, usize::from(path_len & 63));
            for blocks in 0..=5 {
                // The path and the type of the extra data must both be there.
                let fits = size != 4 && size * count <= 64 && 1 + size * count < blocks * 16;
                let view = PathReturn::parse(&plain[..blocks * 16]);
                assert_eq!(view.is_ok(), fits, "{path_len:02x} {blocks}");
                assert!(view.is_ok() || view == Err(ParseError::Malformed));
            }
        }
    }

    /// `src/helpers/BaseChatMesh.cpp:424-442,536-546`
    #[test]
    fn group_text_layout() {
        let plain = b"\x01\0\0\0\0Ann: hi: \xFF\0\0";
        let view = GroupText::parse(plain).unwrap();
        assert_eq!((view.timestamp, view.text), (1, &b"Ann: hi: \xFF"[..]));
        assert_eq!(view.claimed_sender(), Some((&b"Ann"[..], &b"hi: \xFF"[..])));
        assert_eq!(
            GroupText::parse(b"\0\0\0\0\x03x").unwrap().claimed_sender(),
            None
        );
        assert_eq!(
            GroupText::parse(b"\0\0\0\0\x04x"),
            Err(ParseError::Malformed)
        );
        assert_eq!(GroupText::parse(&[0; 4]), Err(ParseError::Malformed));
        assert_eq!(GroupText::parse(&[0; 5]).unwrap().text, b"");
    }

    /// `src/helpers/BaseChatMesh.cpp:444-459`
    #[test]
    fn group_data_layout() {
        let plain = [0x34, 0x12, 2, 7, 8, 0, 0];
        let view = GroupData::parse(&plain).unwrap();
        assert_eq!((view.data_type, view.data), (0x1234, &[7, 8][..]));
        assert_eq!(
            GroupData::parse(&[0, 0, 4, 1, 2, 3]),
            Err(ParseError::Malformed)
        );
        assert!(GroupData::parse(&[0, 0, 0]).unwrap().data.is_empty());
        assert_eq!(GroupData::parse(&[0, 0]), Err(ParseError::Malformed));
    }
}
