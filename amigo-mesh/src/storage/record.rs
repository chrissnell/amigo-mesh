//! The format of a record in flash.
//!
//! | Bytes | Contents |
//! |---|---|
//! | 1 | Version of the record's format, from 1 |
//! | 4 | Revision, which rises by one at each save |
//! | 1 + 2 + n, repeated | Tag, length n, value |
//!
//! Numbers are little-endian. A reader skips tags it does not know, and uses a default for one
//! that is missing, so older and newer firmware can read each other's records. Therefore a tag
//! is never used again for something else. The version rises only for a change that older
//! firmware must not misread. It then refuses the record, and must leave it as it is.
//!
//! There is no checksum here, because the storage library has one for each item.

use core::fmt;

/// Bytes before the first field.
pub const HEADER_SIZE: usize = 5;
/// Bytes that a field needs besides its value.
pub const FIELD_OVERHEAD: usize = 3;
/// No record may be longer, so that one always fits a flash sector of 4 KB.
pub const MAX_RECORD_SIZE: usize = 3 * 1024;
/// Never used for a field, because erased flash reads as this.
pub const RESERVED_TAG: u8 = 0xFF;

/// Encoded size of a field, to calculate the size of a record at compile time.
pub const fn field_size(value_size: usize) -> usize {
    FIELD_OVERHEAD + value_size
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// Written by newer firmware. This counts as a failed read, not as damage: the record is
    /// good, and must not be repaired or replaced.
    Newer {
        version: u8,
    },
    Corrupt,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Newer { version } => write!(f, "record has the newer version {version}"),
            Self::Corrupt => f.write_str("record is damaged"),
        }
    }
}

impl core::error::Error for DecodeError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    /// The buffer, [`MAX_RECORD_SIZE`] or the length of a field is too small for the value.
    TooLong,
    /// Version 0 or [`RESERVED_TAG`].
    Reserved,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLong => "record is too long",
            Self::Reserved => "version or tag is reserved",
        })
    }
}

impl core::error::Error for EncodeError {}

/// A type that can be the value of a field.
pub trait FieldValue<'a>: Sized {
    /// `None` if the bytes are not a valid value, for example because of their number.
    fn from_bytes(bytes: &'a [u8]) -> Option<Self>;

    /// Calls `write` once with the encoded value.
    fn with_bytes<R>(&self, write: impl FnOnce(&[u8]) -> R) -> R;
}

macro_rules! integer_values {
    ($($int:ty),*) => {$(
        impl FieldValue<'_> for $int {
            fn from_bytes(bytes: &[u8]) -> Option<Self> {
                bytes.try_into().ok().map(Self::from_le_bytes)
            }

            fn with_bytes<R>(&self, write: impl FnOnce(&[u8]) -> R) -> R {
                write(&self.to_le_bytes())
            }
        }
    )*};
}

integer_values!(u8, u16, u32, u64, i8, i16, i32, i64);

impl FieldValue<'_> for bool {
    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        match bytes {
            [0] => Some(false),
            [1] => Some(true),
            _ => None,
        }
    }

    fn with_bytes<R>(&self, write: impl FnOnce(&[u8]) -> R) -> R {
        write(&[u8::from(*self)])
    }
}

impl<const N: usize> FieldValue<'_> for [u8; N] {
    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok()
    }

    fn with_bytes<R>(&self, write: impl FnOnce(&[u8]) -> R) -> R {
        write(self)
    }
}

impl<'a> FieldValue<'a> for &'a [u8] {
    fn from_bytes(bytes: &'a [u8]) -> Option<Self> {
        Some(bytes)
    }

    fn with_bytes<R>(&self, write: impl FnOnce(&[u8]) -> R) -> R {
        write(self)
    }
}

impl<'a> FieldValue<'a> for &'a str {
    fn from_bytes(bytes: &'a [u8]) -> Option<Self> {
        core::str::from_utf8(bytes).ok()
    }

    fn with_bytes<R>(&self, write: impl FnOnce(&[u8]) -> R) -> R {
        write(self.as_bytes())
    }
}

/// A list of fields whose tags and lengths have been checked. As a value, it is a group: a row
/// of a table, for example, that can gain fields later like the record itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, DecodeError> {
        let mut rest = bytes;
        while !rest.is_empty() {
            let (tag, _, after) = split_field(rest).ok_or(DecodeError::Corrupt)?;
            if tag == RESERVED_TAG {
                return Err(DecodeError::Corrupt);
            }
            rest = after;
        }
        Ok(Self(bytes))
    }

    /// The value of a field, or `None` if it is missing. A value of the wrong form is `Corrupt`,
    /// as is a second field with this tag.
    pub fn get<T: FieldValue<'a>>(&self, tag: u8) -> Result<Option<T>, DecodeError> {
        let mut values = self.all(tag);
        let first = values.next().transpose()?;
        match values.next() {
            None => Ok(first),
            Some(_) => Err(DecodeError::Corrupt),
        }
    }

    /// The values of every field with this tag, in the order written.
    pub fn all<T: FieldValue<'a>>(&self, tag: u8) -> impl Iterator<Item = Result<T, DecodeError>> {
        self.iter()
            .filter(move |(found, _)| *found == tag)
            .map(|(_, bytes)| T::from_bytes(bytes).ok_or(DecodeError::Corrupt))
    }

    /// Every tag and value, also unknown ones.
    pub fn iter(&self) -> impl Iterator<Item = (u8, &'a [u8])> + use<'a> {
        let mut rest = self.0;
        core::iter::from_fn(move || {
            let (tag, value, after) = split_field(rest)?;
            rest = after;
            Some((tag, value))
        })
    }
}

impl<'a> FieldValue<'a> for Fields<'a> {
    fn from_bytes(bytes: &'a [u8]) -> Option<Self> {
        Self::parse(bytes).ok()
    }

    fn with_bytes<R>(&self, write: impl FnOnce(&[u8]) -> R) -> R {
        write(self.0)
    }
}

/// Tag, value, and what follows the field.
fn split_field(bytes: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let ([tag, low, high], rest) = bytes.split_first_chunk()?;
    let length = usize::from(u16::from_le_bytes([*low, *high]));
    let (value, after) = rest.split_at_checked(length)?;
    Some((*tag, value, after))
}

/// A record read from flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record<'a> {
    pub version: u8,
    pub rev: u32,
    pub fields: Fields<'a>,
}

impl<'a> Record<'a> {
    /// `known` is the highest version this firmware understands. A higher one is reported before
    /// anything else is looked at, because the rest may have changed.
    pub fn decode(bytes: &'a [u8], known: u8) -> Result<Self, DecodeError> {
        let (&version, rest) = bytes.split_first().ok_or(DecodeError::Corrupt)?;
        if version == 0 {
            return Err(DecodeError::Corrupt);
        }
        if version > known {
            return Err(DecodeError::Newer { version });
        }
        let (rev, fields) = rest.split_first_chunk().ok_or(DecodeError::Corrupt)?;
        Ok(Self {
            version,
            rev: u32::from_le_bytes(*rev),
            fields: Fields::parse(fields)?,
        })
    }
}

/// Writes a record into a buffer. A field that does not fit is left out completely, and the
/// error must not be ignored.
#[derive(Debug)]
pub struct Encoder<'a> {
    buffer: &'a mut [u8],
    length: usize,
}

impl<'a> Encoder<'a> {
    pub fn new(buffer: &'a mut [u8], version: u8, rev: u32) -> Result<Self, EncodeError> {
        if version == 0 {
            return Err(EncodeError::Reserved);
        }
        let mut encoder = Self { buffer, length: 0 };
        encoder.append(&[version])?;
        encoder.append(&rev.to_le_bytes())?;
        Ok(encoder)
    }

    pub fn put<'v, T: FieldValue<'v>>(&mut self, tag: u8, value: T) -> Result<(), EncodeError> {
        value.with_bytes(|bytes| self.put_group(tag, |encoder| encoder.append(bytes)))
    }

    /// Writes a field that contains the fields written by `write`. Read it as [`Fields`].
    pub fn put_group(
        &mut self,
        tag: u8,
        write: impl FnOnce(&mut Self) -> Result<(), EncodeError>,
    ) -> Result<(), EncodeError> {
        if tag == RESERVED_TAG {
            return Err(EncodeError::Reserved);
        }
        let start = self.length;
        let result = self.append(&[tag, 0, 0]).and_then(|()| {
            let value = self.length;
            write(self)?;
            let length = self.length.saturating_sub(value);
            let length = u16::try_from(length).map_err(|_| EncodeError::TooLong)?;
            self.buffer
                .get_mut(start + 1..value)
                .ok_or(EncodeError::TooLong)?
                .copy_from_slice(&length.to_le_bytes());
            Ok(())
        });
        if result.is_err() {
            self.length = start;
        }
        result
    }

    /// The finished record.
    pub fn finish(self) -> &'a [u8] {
        self.buffer.get(..self.length).unwrap_or_default()
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), EncodeError> {
        let end = self
            .length
            .checked_add(bytes.len())
            .filter(|end| *end <= MAX_RECORD_SIZE)
            .ok_or(EncodeError::TooLong)?;
        self.buffer
            .get_mut(self.length..end)
            .ok_or(EncodeError::TooLong)?
            .copy_from_slice(bytes);
        self.length = end;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec;
    use std::vec::Vec;

    use proptest::prelude::*;

    use super::*;

    const VERSION: u8 = 1;

    fn encode(write: impl FnOnce(&mut Encoder<'_>) -> Result<(), EncodeError>) -> Vec<u8> {
        let mut buffer = [0; MAX_RECORD_SIZE];
        let mut encoder = Encoder::new(&mut buffer, VERSION, 9).unwrap();
        write(&mut encoder).unwrap();
        encoder.finish().to_vec()
    }

    fn decode(bytes: &[u8]) -> Result<Record<'_>, DecodeError> {
        Record::decode(bytes, VERSION)
    }

    #[test]
    fn format_is_fixed() {
        let bytes = encode(|e| {
            e.put(1, 0x1234_u16)?;
            e.put(2, "hi")?;
            e.put_group(3, |row| row.put(4, true))
        });
        let expected = [
            1, 9, 0, 0, 0, // version, revision
            1, 2, 0, 0x34, 0x12, // number
            2, 2, 0, b'h', b'i', // text
            3, 4, 0, 4, 1, 0, 1, // group with one field
        ];
        assert_eq!(bytes, expected);
    }

    #[test]
    fn every_kind_of_value_round_trips() {
        let bytes = encode(|e| {
            e.put(1, u8::MAX)?;
            e.put(2, u16::MAX - 1)?;
            e.put(3, u32::MAX - 1)?;
            e.put(4, u64::MAX - 1)?;
            e.put(5, i8::MIN)?;
            e.put(6, i16::MIN)?;
            e.put(7, i32::MIN)?;
            e.put(8, i64::MIN)?;
            e.put(9, false)?;
            e.put(10, [7_u8; 32])?;
            e.put(11, "Zürich")?;
            e.put(12, &b"\x00\xFF"[..])?;
            e.put(13, "")
        });
        let record = decode(&bytes).unwrap();
        assert_eq!((record.version, record.rev), (VERSION, 9));
        let fields = record.fields;
        assert_eq!(fields.get(1), Ok(Some(u8::MAX)));
        assert_eq!(fields.get(2), Ok(Some(u16::MAX - 1)));
        assert_eq!(fields.get(3), Ok(Some(u32::MAX - 1)));
        assert_eq!(fields.get(4), Ok(Some(u64::MAX - 1)));
        assert_eq!(fields.get(5), Ok(Some(i8::MIN)));
        assert_eq!(fields.get(6), Ok(Some(i16::MIN)));
        assert_eq!(fields.get(7), Ok(Some(i32::MIN)));
        assert_eq!(fields.get(8), Ok(Some(i64::MIN)));
        assert_eq!(fields.get(9), Ok(Some(false)));
        assert_eq!(fields.get(10), Ok(Some([7_u8; 32])));
        assert_eq!(fields.get(11), Ok(Some("Zürich")));
        assert_eq!(fields.get(12), Ok(Some(&b"\x00\xFF"[..])));
        assert_eq!(fields.get(13), Ok(Some("")));
    }

    #[test]
    fn rows_round_trip() {
        let rows = [(1_u32, "one"), (2, "two"), (3, "")];
        let bytes = encode(|e| {
            for (number, name) in rows {
                e.put_group(5, |row| {
                    row.put(1, number)?;
                    row.put(2, name)
                })?;
            }
            Ok(())
        });
        let record = decode(&bytes).unwrap();
        let read: Vec<_> = record
            .fields
            .all::<Fields>(5)
            .map(|row| {
                let row = row.unwrap();
                (row.get(1).unwrap().unwrap(), row.get(2).unwrap().unwrap())
            })
            .collect();
        assert_eq!(read, rows);
    }

    #[test]
    fn unknown_tag_is_skipped() {
        let bytes = encode(|e| {
            e.put(200, [1_u8; 40])?;
            e.put(1, 5_u8)?;
            e.put_group(201, |row| row.put(1, 6_u8))?;
            e.put(2, 7_u8)
        });
        let fields = decode(&bytes).unwrap().fields;
        assert_eq!(fields.get(1), Ok(Some(5_u8)));
        assert_eq!(fields.get(2), Ok(Some(7_u8)));
        assert_eq!(fields.iter().count(), 4);
    }

    #[test]
    fn missing_tag_gets_default() {
        let bytes = encode(|e| e.put(1, 5_u8));
        let value: Option<u16> = decode(&bytes).unwrap().fields.get(2).unwrap();
        assert_eq!(value.unwrap_or(1234), 1234);
    }

    #[test]
    fn newer_version_is_failed() {
        let newer = Err(DecodeError::Newer { version: 2 });
        assert_eq!(decode(&[2, 0, 0, 0, 0]), newer);
        // What follows may have another form, so it is not judged.
        assert_eq!(decode(&[2]), newer);
        assert_eq!(decode(&[2, 9, 9, 9, 9, 1, 0xFF, 0xFF]), newer);
        assert!(Record::decode(&[2, 0, 0, 0, 0], 2).is_ok());
        assert!(Record::decode(&[1, 0, 0, 0, 0], 2).is_ok());
    }

    #[test]
    fn damaged_structure_is_corrupt() {
        let good = encode(|e| {
            e.put(1, 5_u32)?;
            e.put(2, "name")
        });
        let boundaries = [HEADER_SIZE, HEADER_SIZE + field_size(4)];
        for length in 0..good.len() {
            let result = decode(&good[..length]);
            assert_eq!(result.is_ok(), boundaries.contains(&length), "{length}");
        }
        let cases: [&[u8]; 4] = [
            &[],
            &[0, 1, 0, 0, 0],
            &[1, 0, 0, 0, 0, 1, 2, 0, 0],
            &[1, 0, 0, 0, 0, RESERVED_TAG, 0, 0],
        ];
        for bytes in cases {
            assert_eq!(decode(bytes), Err(DecodeError::Corrupt), "{bytes:?}");
        }
        assert!(decode(&[0xFF; 64]).is_err());
    }

    #[test]
    fn wrong_values_are_corrupt() {
        let bytes = encode(|e| {
            e.put(1, [1_u8, 2, 3])?;
            e.put(2, 2_u8)?;
            e.put(3, &b"\xC3"[..])?;
            e.put(4, 1_u8)?;
            e.put(4, 1_u8)
        });
        let fields = decode(&bytes).unwrap().fields;
        assert_eq!(fields.get::<u32>(1), Err(DecodeError::Corrupt));
        assert_eq!(fields.get::<Fields>(1), Err(DecodeError::Corrupt));
        assert_eq!(fields.get::<bool>(2), Err(DecodeError::Corrupt));
        assert_eq!(fields.get::<&str>(3), Err(DecodeError::Corrupt));
        assert_eq!(fields.get::<u8>(4), Err(DecodeError::Corrupt));
        assert_eq!(fields.all::<u8>(4).count(), 2);
    }

    #[test]
    fn field_that_does_not_fit_is_left_out() {
        let mut buffer = [0; HEADER_SIZE + field_size(2) + field_size(3)];
        let mut encoder = Encoder::new(&mut buffer, VERSION, 1).unwrap();
        encoder.put(1, 7_u16).unwrap();
        assert_eq!(encoder.put(2, 7_u32), Err(EncodeError::TooLong));
        let group = encoder.put_group(3, |row| {
            row.put(1, 1_u8)?;
            row.put(2, 1_u8)
        });
        assert_eq!(group, Err(EncodeError::TooLong));
        assert_eq!(encoder.put(4, [0_u8; 3]), Ok(()));
        let record = decode(encoder.finish()).unwrap();
        let tags: Vec<u8> = record.fields.iter().map(|(tag, _)| tag).collect();
        assert_eq!(tags, [1, 4]);
    }

    #[test]
    fn encoder_refuses_what_cannot_be_read() {
        let mut buffer = [0; 2 * MAX_RECORD_SIZE];
        let version_0 = Encoder::new(&mut buffer, 0, 1);
        assert_eq!(version_0.unwrap_err(), EncodeError::Reserved);
        let short = Encoder::new(&mut [0; HEADER_SIZE - 1], 1, 1).unwrap_err();
        assert_eq!(short, EncodeError::TooLong);

        let mut encoder = Encoder::new(&mut buffer, VERSION, 1).unwrap();
        assert_eq!(encoder.put(RESERVED_TAG, 1_u8), Err(EncodeError::Reserved));
        let room = MAX_RECORD_SIZE - HEADER_SIZE - FIELD_OVERHEAD;
        let value = vec![1; room + 1];
        assert_eq!(encoder.put(1, &value[..]), Err(EncodeError::TooLong));
        encoder.put(1, &value[..room]).unwrap();
        assert_eq!(encoder.finish().len(), MAX_RECORD_SIZE);
    }

    /// Reads everything in every form, as record types do, and groups inside groups.
    fn read_all(fields: Fields<'_>, depth: u8) {
        for (tag, bytes) in fields.iter() {
            let _ = fields.get::<u32>(tag);
            let _ = fields.get::<bool>(tag);
            let _ = fields.get::<[u8; 32]>(tag);
            let _ = fields.get::<&str>(tag);
            assert!(fields.all::<&[u8]>(tag).any(|value| value == Ok(bytes)));
            if let (Ok(inner), 1..) = (Fields::parse(bytes), depth) {
                read_all(inner, depth - 1);
            }
        }
    }

    proptest! {
        #[test]
        fn random_bytes_never_panic(bytes: Vec<u8>, known: u8) {
            if let Ok(record) = Record::decode(&bytes, known) {
                prop_assert!(record.version != 0 && record.version <= known);
                read_all(record.fields, 3);
            }
        }

        #[test]
        fn damaged_records_never_panic(
            fields in prop::collection::vec(
                (0..4_u8, prop::collection::vec(any::<u8>(), 0..20)), 0..10),
            flips in prop::collection::vec((any::<prop::sample::Index>(), 0..8_u8), 0..4),
        ) {
            let mut bytes = encode(|e| {
                fields.iter().try_for_each(|(tag, value)| e.put(*tag, &value[..]))
            });
            for (index, bit) in flips {
                let index = index.index(bytes.len());
                bytes[index] ^= 1 << bit;
            }
            if let Ok(record) = Record::decode(&bytes, VERSION) {
                read_all(record.fields, 3);
            }
        }

        #[test]
        fn fields_round_trip(
            rev: u32,
            version in 1..=u8::MAX,
            fields in prop::collection::vec(
                (0..RESERVED_TAG, prop::collection::vec(any::<u8>(), 0..60)), 0..40),
        ) {
            let mut buffer = [0; MAX_RECORD_SIZE];
            let mut encoder = Encoder::new(&mut buffer, version, rev).unwrap();
            for (tag, value) in &fields {
                encoder.put(*tag, &value[..]).unwrap();
            }
            let bytes = encoder.finish();
            let size: usize = fields.iter().map(|(_, value)| field_size(value.len())).sum();
            prop_assert_eq!(bytes.len(), HEADER_SIZE + size);

            let record = Record::decode(bytes, version).unwrap();
            prop_assert_eq!((record.version, record.rev), (version, rev));
            let read: Vec<_> = record.fields.iter().map(|(t, v)| (t, v.to_vec())).collect();
            prop_assert_eq!(read, fields);
        }
    }
}
