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
//!
//! # Rules for a change of a record
//!
//! - A new field gets a new tag, and a default for records without it.
//! - A table has one group for each row, all with one tag, so that rows can gain fields too.
//! - A new value for a field that older firmware reads as damage needs a higher version. In the
//!   settings and the clock mark it does not: there, an unknown value gives the default.
//! - Each limit is checked when this is compiled, with the longest value of every field.
//! - Keep the samples in `testdata/storage/`. What was saved once must load for ever.

mod config;
mod identity;
mod key;
mod network;
mod node;
mod peers;

pub use config::{LoadedSettings, encode_access, encode_settings, read_access, read_settings};
pub use identity::{StoredIdentity, encode_identity, read_identity};
pub use key::{
    CORE_KEYS, DIAGNOSTIC_KEYS, DIAGNOSTIC_ROWS, Key, LAST_KNOWN_GOOD_KEYS, client_keys,
    contact_keys, contact_meta_keys,
};
pub use network::{
    ChannelsRecord, MAX_CHANNELS, MAX_REGIONS, RegionsRecord, encode_channels, encode_regions,
    read_channels, read_regions,
};
pub use node::{
    BootRecord, CrashKind, CrashRadio, CrashRecord, EventRecord, FormatRecord, KnownKinds, LAYOUT,
    MAX_ADDRESSES, ResetRecord, encode_boot, encode_clock_mark, encode_crash, encode_event,
    encode_format, encode_reset, read_boot, read_clock_mark, read_crash, read_event, read_format,
    read_reset,
};
pub use peers::{
    ContactMetaRecord, MAX_CLIENTS, MAX_CONTACT_NAME, ReplayRecord, StoredClient, encode_client,
    encode_contact, encode_contact_meta, encode_replay, encode_signers, read_client, read_contact,
    read_contact_meta, read_replay, read_signers,
};

use core::fmt;

use amigo_core::CoreResources;

use super::decide::Read;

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
    /// The change is for a row that the table does not have.
    NoSuchRow,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLong => "record is too long",
            Self::Reserved => "version or tag is reserved",
            Self::NoSuchRow => "the table has no such row",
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

macro_rules! number_values {
    ($($number:ty),*) => {$(
        impl FieldValue<'_> for $number {
            fn from_bytes(bytes: &[u8]) -> Option<Self> {
                bytes.try_into().ok().map(Self::from_le_bytes)
            }

            fn with_bytes<R>(&self, write: impl FnOnce(&[u8]) -> R) -> R {
                write(&self.to_le_bytes())
            }
        }
    )*};
}

number_values!(u8, u16, u32, u64, i8, i16, i32, i64, f32, f64);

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
///
/// `Debug` shows only the length, because there are keys and passwords in records.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Fields<'a>(&'a [u8]);

impl fmt::Debug for Fields<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fields({} bytes)", self.0.len())
    }
}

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

    /// Like [`get`](Self::get), for a field that is always written.
    pub fn need<T: FieldValue<'a>>(&self, tag: u8) -> Result<T, DecodeError> {
        self.get(tag)?.ok_or(DecodeError::Corrupt)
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

/// Newer records are good, so they must never count as damaged.
impl<T> From<Result<(T, u32), DecodeError>> for Read<T> {
    fn from(result: Result<(T, u32), DecodeError>) -> Self {
        match result {
            Ok((value, rev)) => Self::Found { value, rev },
            Err(DecodeError::Newer { .. }) => Self::Failed,
            Err(DecodeError::Corrupt) => Self::Corrupt,
        }
    }
}

/// What one kind of record has besides its fields.
struct Form {
    version: u8,
    /// Longest encoded record.
    limit: usize,
}

impl Form {
    /// `largest` is the size of a record in which every field is as long as it can be.
    const fn new(version: u8, limit: usize, largest: usize) -> Self {
        assert!(
            limit <= MAX_RECORD_SIZE,
            "no record may be longer than this"
        );
        assert!(largest <= limit, "the record can be longer than its limit");
        Self { version, limit }
    }

    fn encode<'b>(
        &self,
        buffer: &'b mut [u8],
        rev: u32,
        write: impl FnOnce(&mut Encoder<'b>) -> Result<(), EncodeError>,
    ) -> Result<&'b [u8], EncodeError> {
        let end = buffer.len().min(self.limit);
        let buffer = buffer.get_mut(..end).ok_or(EncodeError::TooLong)?;
        let mut encoder = Encoder::new(buffer, self.version, rev)?;
        write(&mut encoder)?;
        Ok(encoder.finish())
    }

    fn read<'a, T>(
        &self,
        bytes: &'a [u8],
        read: impl FnOnce(Fields<'a>) -> Result<T, DecodeError>,
    ) -> Read<T> {
        Record::decode(bytes, self.version)
            .and_then(|record| Ok((read(record.fields)?, record.rev)))
            .into()
    }
}

/// A choice that is saved as a number. The numbers never change.
trait Coded: Sized {
    fn code(self) -> u8;
    fn from_code(code: u8) -> Option<Self>;
}

macro_rules! codes {
    ($($name:ident { $($variant:ident = $code:literal),+ $(,)? })+) => {$(
        impl $crate::storage::record::Coded for $name {
            fn code(self) -> u8 {
                match self {
                    $(Self::$variant => $code,)+
                }
            }

            fn from_code(code: u8) -> Option<Self> {
                match code {
                    $($code => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    )+};
}
use codes;

/// Stops the build if a table of the core has more rows than its record can hold. Call it where
/// the tables are handed over.
///
/// ```
/// use amigo_core::CoreResources;
/// use amigo_mesh::storage::record::assert_tables_fit;
/// assert_tables_fit(&CoreResources::<200>::new());
/// assert_tables_fit(&CoreResources::<1, 33, 1, 1, 1, 1, 1, 32, 37, 1>::new());
/// ```
///
/// One channel more:
/// ```compile_fail
/// use amigo_core::CoreResources;
/// use amigo_mesh::storage::record::assert_tables_fit;
/// assert_tables_fit(&CoreResources::<1, 33, 1, 1, 1, 1, 1, 32, 38, 1>::new());
/// ```
///
/// One region more:
/// ```compile_fail
/// use amigo_core::CoreResources;
/// use amigo_mesh::storage::record::assert_tables_fit;
/// assert_tables_fit(&CoreResources::<1, 33, 1, 1, 1, 1, 1, 33, 37, 1>::new());
/// ```
///
/// One client more:
/// ```compile_fail
/// use amigo_core::CoreResources;
/// use amigo_mesh::storage::record::assert_tables_fit;
/// assert_tables_fit(&CoreResources::<1, 34, 1, 1, 1, 1, 1, 32, 37, 1>::new());
/// ```
pub const fn assert_tables_fit<
    const CONTACTS: usize,
    const CLIENTS: usize,
    const SEEN: usize,
    const TX: usize,
    const RX: usize,
    const INBOX: usize,
    const NEIGHBOURS: usize,
    const REGIONS: usize,
    const CHANNELS: usize,
    const SENT: usize,
>(
    _: &CoreResources<CONTACTS, CLIENTS, SEEN, TX, RX, INBOX, NEIGHBOURS, REGIONS, CHANNELS, SENT>,
) {
    const {
        assert!(
            CLIENTS <= MAX_CLIENTS,
            "too many clients for one record of their timestamps"
        );
        assert!(REGIONS <= MAX_REGIONS, "too many regions for one record");
        assert!(CHANNELS <= MAX_CHANNELS, "too many channels for one record");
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

    /// `Newer` as `Corrupt` would let older firmware replace a good identity after a rollback.
    #[test]
    fn newer_is_failed_and_damaged_is_corrupt() {
        const FORM: Form = Form::new(VERSION, 64, 64);
        let read = |bytes| FORM.read(bytes, |fields| fields.need::<u8>(1));
        assert_eq!(read(&[VERSION + 1, 0, 0, 0, 0, 1, 1, 0, 7]), Read::Failed);
        assert_eq!(read(&[VERSION, 0, 0, 0, 0]), Read::Corrupt);
        assert_eq!(read(&[]), Read::Corrupt);
        let found = Read::Found { value: 7, rev: 3 };
        assert_eq!(read(&[VERSION, 3, 0, 0, 0, 1, 1, 0, 7]), found);
    }

    #[test]
    fn nothing_longer_than_the_limit_is_written() {
        const FORM: Form = Form::new(VERSION, 20, 20);
        let mut buffer = [0; 64];
        assert!(FORM.encode(&mut buffer, 1, |e| e.put(1, [0; 12])).is_ok());
        let long = FORM.encode(&mut buffer, 1, |e| e.put(1, [0; 13]));
        assert_eq!(long, Err(EncodeError::TooLong));
    }

    /// The sizes that are compared with the limits when this is compiled.
    #[test]
    fn largest_records_have_the_calculated_size() {
        use amigo_core::config::{BoardLimits, Profile};
        use amigo_core::event::ContactMeta;
        use amigo_core::settings::*;
        use amigo_core::*;
        use amigo_proto::*;
        use amigo_radio::{Dbm, Duration, Hertz, LoraParams};

        let name = |length| "n".repeat(length);
        let mut buffer = [0; MAX_RECORD_SIZE];
        let b = &mut buffer;

        let mut settings = Settings::new(Rules {
            profile: Profile::Repeater,
            relay_allowed: true,
            sleeps: false,
            board: BoardLimits {
                min_frequency: Hertz(0),
                max_frequency: Hertz(u32::MAX),
                min_power: Dbm(0),
                max_power: Dbm(0),
                default_power: Dbm(0),
                fem_rx_gain: true,
                fem_tx_gain: true,
                adc_multiplier: true,
            },
            image_confirmed: true,
        });
        let radio = RadioValues {
            frequency: Some(Hertz(1)),
            lora: LoraParams {
                bandwidth: Hertz(1),
                sf: 1,
                cr: 1,
            },
        };
        let phase = TrialPhase::Running;
        settings.radio = radio;
        settings.radio_trial = Some(Trial {
            old: radio,
            new: radio,
            phase,
        });
        settings.power_trial = Some(Trial {
            old: Dbm(1),
            new: Dbm(2),
            phase,
        });
        settings.safe_mode = SafeModePolicy::Windows {
            awake: Duration::ZERO,
            asleep: Duration::ZERO,
        };
        for identity in &mut settings.identities {
            identity.name = ShortStr::new(&name(IdentitySettings::NAME)).unwrap();
            identity.owner_info = ShortStr::new(&name(IdentitySettings::OWNER_INFO)).unwrap();
        }
        let encoded = encode_settings(&settings, 1, b).unwrap().len();
        assert_eq!(encoded, super::config::SETTINGS_SIZE);

        let password = StoredPassword::new(&name(StoredPassword::MAX));
        let passwords = Passwords {
            admin: password.clone(),
            guest: password.clone(),
            read_only: password,
        };
        let access = AccessSettings {
            passwords: [passwords.clone(), passwords],
            stock_admin: true,
        };
        let encoded = encode_access(&access, 1, b).unwrap().len();
        assert_eq!(encoded, super::config::ACCESS_SIZE);

        let id = Some(RegionId(1));
        let meta = RegionMeta {
            default: id,
            trial: Some(Trial {
                old: id,
                new: id,
                phase,
            }),
            ..RegionMeta::EMPTY
        };
        let region = RegionRow {
            id: RegionId(1),
            parent: RegionId(0),
            key: RegionKey([0; 16]),
            name: ShortStr::new(&name(RegionRow::NAME)).unwrap(),
            allow_floods: true,
        };
        let mut regions = vec![Some(region); MAX_REGIONS];
        let encoded = encode_regions(&meta, &regions, 1, b).unwrap().len();
        assert_eq!(encoded, network::REGIONS_SIZE);
        regions.push(regions[0].clone());
        let too_many = encode_regions(&meta, &regions, 1, b);
        assert_eq!(too_many, Err(EncodeError::TooLong));

        let channel = ChannelRow {
            secret: SharedSecret([1; 32]),
            key_len: ChannelKeyLen::Bytes32,
            hash: ChannelHash([1]),
            name: ShortStr::new(&name(ChannelRow::NAME)).unwrap(),
        };
        let mut channels = vec![Some(channel); MAX_CHANNELS];
        let encoded = encode_channels(&channels, None, 1, b).unwrap().len();
        assert_eq!(encoded, network::CHANNELS_SIZE);
        channels.push(channels[0].clone());
        let too_many = encode_channels(&channels, None, 1, b);
        assert_eq!(too_many, Err(EncodeError::TooLong));

        let signer = SignerRow {
            key: PublicKey([1; 32]),
            source: SignerSource::Code,
            removed: true,
            last_number: 1,
            last_signature: [1; 4],
        };
        let signers = SignerList {
            rows: [Some(signer); SignerList::ROWS],
            floor: 1,
        };
        let encoded = encode_signers(&signers, 1, b).unwrap().len();
        assert_eq!(encoded, peers::SIGNERS_SIZE);

        let keys = IdentityKeys::from_private(&[0x50; 64]).unwrap();
        let identity = event::IdentityRecord {
            keys: &keys,
            created: EpochSecs(1),
        };
        let encoded = encode_identity(Some(identity), 1, b).unwrap().len();
        assert_eq!(encoded, super::identity::IDENTITY_SIZE);

        let path = PathBuf::from(PathRef::parse(0x60, &[1; 64]).unwrap());
        let client = ClientEntry {
            key: PublicKey([1; 32]),
            secret: Some(SharedSecret([1; 32])),
            path: Some(path),
            identity: IdentitySlot::Relay,
            permissions: Permissions(3),
            shared_login: false,
            pinned: true,
            failures: 0,
            failures_since: 0,
            last_command: EpochSecs(1),
            last_request: EpochSecs(1),
            last_active: EpochSecs(1),
        };
        let encoded = encode_client(Some(&client), 1, 1, b).unwrap().len();
        assert_eq!(encoded, peers::CLIENT_SIZE);

        let mut clients = vec![Some(client); MAX_CLIENTS];
        let encoded = encode_replay(&clients, 1, b).unwrap().len();
        assert_eq!(encoded, peers::REPLAY_SIZE);
        clients.push(clients[0].clone());
        let too_many = encode_replay(&clients, 1, b);
        assert_eq!(too_many, Err(EncodeError::TooLong));

        let contact = ContactEntry {
            key: PublicKey([1; 32]),
            secret: Some(SharedSecret([1; 32])),
            path: Some(path),
            node_type: NodeType::CHAT,
            flags: ContactFlags(1),
            meta: MetaDigest([1; 3]),
            last_advert: EpochSecs(1),
            last_request: EpochSecs(1),
            last_heard: EpochSecs(1),
        };
        let encoded = encode_contact(Some(&contact), 1, b).unwrap().len();
        assert_eq!(encoded, peers::CONTACT_SIZE);

        let meta = ContactMeta {
            key: contact.key,
            node_type: NodeType::CHAT,
            name: &[1; 31],
            position: Some(Position::default()),
        };
        let encoded = encode_contact_meta(&meta, 1, b).unwrap().len();
        assert_eq!(encoded, peers::CONTACT_META_SIZE);

        let encoded = encode_format(&FormatRecord::default(), 1, b).unwrap().len();
        assert_eq!(encoded, node::FORMAT_SIZE);
        let encoded = encode_clock_mark(ClockMark::default(), 1, b).unwrap().len();
        assert_eq!(encoded, node::CLOCK_MARK_SIZE);
        let boot = BootRecord {
            cleared: 1,
            ..BootRecord::default()
        };
        let encoded = encode_boot(&boot, 1, b).unwrap().len();
        assert_eq!(encoded, node::BOOT_SIZE);

        let reset = ResetRecord {
            keep_identities: true,
            erased: true,
        };
        let encoded = encode_reset(reset, 1, b).unwrap().len();
        assert_eq!(encoded, node::RESET_SIZE);

        let long = name(200);
        let crash = CrashRecord {
            kind: CrashKind::PANIC,
            version: &long,
            build_id: [1; 8],
            uptime: 1,
            boots: 1,
            location: Some((&long, 1)),
            addresses: [1; MAX_ADDRESSES].into(),
            task: Some(&long),
            radio: Some(CrashRadio::Ready),
            message: Some(&long),
        };
        let encoded = encode_crash(&crash, 1, b).unwrap().len();
        assert_eq!(encoded, node::CRASH_SIZE);

        let event = EventRecord {
            code: 1,
            time: EpochSecs(1),
            detail: 1,
        };
        let encoded = encode_event(&event, 1, b).unwrap().len();
        assert_eq!(encoded, node::EVENT_SIZE);
    }

    #[test]
    fn contents_are_not_printed() {
        let bytes = encode(|e| e.put(1, "secret"));
        let text = std::format!("{:?}", decode(&bytes));
        assert!(text.contains("9 bytes") && !text.contains("115"), "{text}");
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
