//! Adverts: a node announces its key, what it is, where it is and what it is called.

use core::fmt;

use crate::bytes::Reader;
use crate::{Buf, BuildError, ParseError, PayloadBuf, PublicKey, Signature};

/// The most bytes of data that an advert's signature covers (`src/MeshCore.h:12`).
pub const MAX_ADVERT_DATA: usize = 32;

/// An advert (`src/Mesh.cpp:252-291`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Advert<'a> {
    /// The node that announces itself.
    pub key: PublicKey,
    /// When it did so, by its own clock, in Unix seconds.
    pub timestamp: u32,
    /// Covers the bytes from [`crate::hash_input::advert_message`]. Not checked here.
    pub signature: Signature,
    app_data: &'a [u8],
    excess: &'a [u8],
}

impl<'a> Advert<'a> {
    /// An advert to send. `app_data` comes from [`AdvertData::encode`], and has at most 32 bytes.
    pub fn new(
        key: PublicKey,
        timestamp: u32,
        signature: Signature,
        app_data: &'a [u8],
    ) -> Result<Self, BuildError> {
        if app_data.len() > MAX_ADVERT_DATA {
            return Err(BuildError::TooLarge);
        }
        Ok(Self {
            key,
            timestamp,
            signature,
            app_data,
            excess: &[],
        })
    }

    /// Needs 100 bytes.
    pub fn parse(payload: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(payload);
        let mut read = || {
            let key = PublicKey(from.array()?);
            let timestamp = from.u32()?;
            let signature = Signature(from.array()?);
            let (app_data, excess) = from
                .0
                .split_at_checked(MAX_ADVERT_DATA)
                .unwrap_or((from.0, &[]));
            Some(Self {
                key,
                timestamp,
                signature,
                app_data,
                excess,
            })
        };
        read().ok_or(ParseError::Malformed)
    }

    /// The signed data, at most 32 bytes (`src/Mesh.cpp:268-269`). It can be empty.
    pub const fn app_data(&self) -> &'a [u8] {
        self.app_data
    }

    /// What the data says. `None` if there is none, or if it is shorter than its flags promise.
    pub fn data(&self) -> Option<AdvertData<'a>> {
        AdvertData::parse(self.app_data).ok()
    }

    /// Whether more bytes follow the signed data. Anyone can change those without breaking the
    /// signature.
    pub const fn has_excess(&self) -> bool {
        !self.excess.is_empty()
    }

    /// The payload on air (`src/Mesh.cpp:415-425`), with any excess that was received.
    pub fn to_payload(&self) -> Result<PayloadBuf, BuildError> {
        let mut out = PayloadBuf::new();
        out.extend(&self.key.0)?;
        out.extend(&self.timestamp.to_le_bytes())?;
        out.extend(&self.signature.0)?;
        out.extend(self.app_data)?;
        out.extend(self.excess)?;
        Ok(out)
    }
}

/// What kind of node it is: a number from 0 to 15 (`src/helpers/AdvertDataHelpers.h:7-12`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "record", serde(from = "u8", into = "u8"))]
pub struct NodeType(u8);

impl NodeType {
    /// Not stated.
    pub const NONE: Self = Self(0);
    /// Someone to send messages to.
    pub const CHAT: Self = Self(1);
    /// A relay.
    pub const REPEATER: Self = Self(2);
    /// A room server.
    pub const ROOM: Self = Self(3);
    /// A sensor.
    pub const SENSOR: Self = Self(4);

    /// The type for the low four bits. The high four are ignored.
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & 0x0F)
    }

    /// The number, 0 to 15.
    pub const fn bits(self) -> u8 {
        self.0
    }
}

impl From<u8> for NodeType {
    fn from(bits: u8) -> Self {
        Self::from_bits(bits)
    }
}

impl From<NodeType> for u8 {
    fn from(node_type: NodeType) -> u8 {
        node_type.0
    }
}

impl fmt::Debug for NodeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::NONE => f.write_str("None"),
            Self::CHAT => f.write_str("Chat"),
            Self::REPEATER => f.write_str("Repeater"),
            Self::ROOM => f.write_str("Room"),
            Self::SENSOR => f.write_str("Sensor"),
            Self(other) => write!(f, "NodeType({other})"),
        }
    }
}

/// A place, in millionths of a degree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Position {
    /// Positive in the north.
    pub latitude: i32,
    /// Positive in the east.
    pub longitude: i32,
}

impl Position {
    /// From degrees. What is left after six decimals is cut off, not rounded, as in
    /// `src/helpers/AdvertDataHelpers.h:29-30`. Otherwise the bytes, and so the signature, would
    /// differ from MeshCore's.
    pub fn from_degrees(latitude: f64, longitude: f64) -> Self {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "cutting off is the rule; values out of range become the nearest i32"
        )]
        let millionths = |degrees: f64| (degrees * 1e6) as i32;
        Self {
            latitude: millionths(latitude),
            longitude: millionths(longitude),
        }
    }

    /// Latitude and longitude in degrees.
    pub fn to_degrees(self) -> (f64, f64) {
        (
            f64::from(self.latitude) / 1e6,
            f64::from(self.longitude) / 1e6,
        )
    }
}

const HAS_POSITION: u8 = 0x10;
const HAS_FEATURE_1: u8 = 0x20;
const HAS_FEATURE_2: u8 = 0x40;
const HAS_NAME: u8 = 0x80;

/// The data in an advert (`src/helpers/AdvertDataHelpers.h:7-17`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdvertData<'a> {
    /// What kind of node it is.
    pub node_type: NodeType,
    /// Where it is. MeshCore sends zeros, not nothing, for a node that was never told.
    pub position: Option<Position>,
    /// Reserved. MeshCore never sends zero here.
    pub feature_1: Option<u16>,
    /// Reserved. MeshCore never sends zero here.
    pub feature_2: Option<u16>,
    /// The name, up to its first zero byte. Empty if it has none. Not always UTF-8.
    pub name: &'a [u8],
}

impl<'a> AdvertData<'a> {
    /// Reads the data, which must have at least the fields that its flags promise
    /// (`src/helpers/AdvertDataHelpers.cpp:39-69`).
    pub fn parse(app_data: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(app_data);
        let mut read = || {
            let flags = from.u8()?;
            let mut data = Self {
                node_type: NodeType::from_bits(flags),
                position: None,
                feature_1: None,
                feature_2: None,
                name: &[],
            };
            if flags & HAS_POSITION != 0 {
                let latitude = i32::from_le_bytes(from.array()?);
                let longitude = i32::from_le_bytes(from.array()?);
                data.position = Some(Position {
                    latitude,
                    longitude,
                });
            }
            if flags & HAS_FEATURE_1 != 0 {
                data.feature_1 = Some(from.u16()?);
            }
            if flags & HAS_FEATURE_2 != 0 {
                data.feature_2 = Some(from.u16()?);
            }
            if flags & HAS_NAME != 0 {
                data.name = until_zero(from.0);
            }
            Some(data)
        };
        read().ok_or(ParseError::Malformed)
    }

    /// The name, if it has one and it is valid UTF-8.
    pub fn name_str(&self) -> Option<&'a str> {
        core::str::from_utf8(self.name)
            .ok()
            .filter(|name| !name.is_empty())
    }

    /// The bytes to sign and send (`src/helpers/AdvertDataHelpers.cpp:4-29`).
    ///
    /// The name is cut where a character ends, so that everything fits in 32 bytes. That leaves
    /// 31 bytes for it without a position and 23 with one. It also ends at a zero byte, and at
    /// anything that is not UTF-8.
    pub fn encode(&self) -> Result<Buf<MAX_ADVERT_DATA>, BuildError> {
        let mut flags = self.node_type.bits();
        let mut fields = Buf::<{ MAX_ADVERT_DATA - 1 }>::new();
        if let Some(position) = self.position {
            flags |= HAS_POSITION;
            fields.extend(&position.latitude.to_le_bytes())?;
            fields.extend(&position.longitude.to_le_bytes())?;
        }
        if let Some(feature) = self.feature_1 {
            flags |= HAS_FEATURE_1;
            fields.extend(&feature.to_le_bytes())?;
        }
        if let Some(feature) = self.feature_2 {
            flags |= HAS_FEATURE_2;
            fields.extend(&feature.to_le_bytes())?;
        }
        let name = until_zero(self.name);
        let room = MAX_ADVERT_DATA - 1 - fields.len();
        let name = name.get(..room).unwrap_or(name);
        let name = name.utf8_chunks().next().map_or("", |chunk| chunk.valid());
        if !name.is_empty() {
            flags |= HAS_NAME;
            fields.extend(name.as_bytes())?;
        }
        let mut out = Buf::new();
        out.extend(&[flags])?;
        out.extend(fields.as_slice())?;
        Ok(out)
    }
}

/// The part before the first zero byte, or everything.
pub(crate) fn until_zero(bytes: &[u8]) -> &[u8] {
    bytes.split(|&byte| byte == 0).next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::vec::Vec;

    use super::*;

    fn named(name: &[u8], position: Option<Position>) -> AdvertData<'_> {
        AdvertData {
            node_type: NodeType::REPEATER,
            position,
            feature_1: None,
            feature_2: None,
            name,
        }
    }

    /// `src/Mesh.cpp:253-259,415-423`
    #[test]
    fn advert_layout() {
        let payload: Vec<u8> = (0..110).collect();
        let advert = Advert::parse(&payload).unwrap();
        assert_eq!(advert.key.0, payload[..32]);
        assert_eq!(advert.timestamp, 0x2322_2120);
        assert_eq!(advert.signature.0, payload[36..100]);
        assert_eq!(advert.app_data(), &payload[100..]);
        assert_eq!(advert.to_payload().unwrap().as_slice(), payload);
    }

    /// `src/Mesh.cpp:261,269`, `src/MeshCore.h:12`
    #[test]
    fn advert_excess_reported() {
        let payload = [0x82; 184];
        for len in 100..=184 {
            let advert = Advert::parse(&payload[..len]).unwrap();
            assert_eq!(advert.app_data().len(), (len - 100).min(32));
            assert_eq!(advert.has_excess(), len > 132);
            assert_eq!(advert.to_payload().unwrap().as_slice(), &payload[..len]);
        }
    }

    #[test]
    fn advert_without_data_has_none() {
        let advert = Advert::parse(&[0xFF; 100]).unwrap();
        assert_eq!((advert.app_data(), advert.data()), (&[][..], None));
        assert!(!advert.has_excess());
    }

    /// `src/Mesh.cpp:405`
    #[test]
    fn new_advert_takes_32_bytes_of_data() {
        let new = |data| Advert::new(PublicKey([1; 32]), 2, Signature([3; 64]), data);
        assert_eq!(new(&[0; 32]).unwrap().to_payload().unwrap().len(), 132);
        assert_eq!(new(&[0; 33]), Err(BuildError::TooLarge));
    }

    /// `src/helpers/AdvertDataHelpers.h:7-12`
    #[test]
    fn node_type_numbers() {
        use NodeType as N;
        for (number, node_type) in (0..).zip([N::NONE, N::CHAT, N::REPEATER, N::ROOM, N::SENSOR]) {
            assert_eq!(AdvertData::parse(&[number]).unwrap().node_type, node_type);
        }
        assert_eq!(NodeType::from_bits(0xF7).bits(), 7);
    }

    /// `src/helpers/AdvertDataHelpers.h:14-17`, `src/helpers/AdvertDataHelpers.cpp:4-29,39-69`
    #[test]
    fn advert_data_layout() {
        let bytes = [
            0xF1, 0x40, 0x42, 0x0F, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0x34, 0x12, 0x78, 0x56, b'A',
            b'b',
        ];
        let data = AdvertData::parse(&bytes).unwrap();
        assert_eq!(data.node_type, NodeType::CHAT);
        assert_eq!(
            data.position,
            Some(Position {
                latitude: 1_000_000,
                longitude: -1
            })
        );
        assert_eq!(
            (data.feature_1, data.feature_2),
            (Some(0x1234), Some(0x5678))
        );
        assert_eq!((data.name, data.name_str()), (&b"Ab"[..], Some("Ab")));
        assert_eq!(data.encode().unwrap().as_slice(), bytes);
    }

    /// `src/helpers/AdvertDataHelpers.cpp:58-68`: valid from the length of the flagged fields on.
    #[test]
    fn advert_data_must_hold_its_flagged_fields() {
        let mut bytes = [1; 32];
        for flags in 0..=255u8 {
            bytes[0] = flags;
            let position = if flags & 0x10 != 0 { 8 } else { 0 };
            let features = usize::from(flags >> 5 & 1) * 2 + usize::from(flags >> 6 & 1) * 2;
            for len in 0..=32 {
                let data = AdvertData::parse(&bytes[..len]);
                assert_eq!(data.is_ok(), len > position + features, "{flags:02x} {len}");
                if let Ok(data) = data {
                    let name = if flags & 0x80 != 0 {
                        len - 1 - position - features
                    } else {
                        0
                    };
                    assert_eq!(data.name.len(), name);
                }
            }
        }
    }

    /// `src/helpers/AdvertDataHelpers.h:60,64`: the name is a C string of any bytes.
    #[test]
    fn advert_name_ends_at_zero() {
        let name = |bytes| AdvertData::parse(bytes).unwrap();
        assert_eq!(name(b"\x81ab\0cd").name, b"ab");
        assert_eq!(name(b"\x81\0cd").name, b"");
        assert_eq!(name(b"\x81").name_str(), None);
        assert_eq!(
            (name(b"\x81a\xFF").name, name(b"\x81a\xFF").name_str()),
            (&b"a\xFF"[..], None)
        );
        assert_eq!(name(b"\x01ab").name, b"");
    }

    /// `src/helpers/AdvertDataHelpers.cpp:20-27`, `src/helpers/UTF8Helpers.h:12-54`
    #[test]
    fn advert_name_cut_on_char_boundary() {
        let encoded_name = |name: &str, position| {
            let encoded = named(name.as_bytes(), position).encode().unwrap();
            let data = AdvertData::parse(encoded.as_slice()).unwrap();
            std::string::String::from(data.name_str().unwrap_or_default())
        };
        let origin = Some(Position::default());
        for (position, room) in [(None, 31), (origin, 23)] {
            for character in ["a", "é", "€", "😀"] {
                for shift in 0..4 {
                    let name = ["x".repeat(shift), character.repeat(40)].concat();
                    let whole = (room - shift) / character.len();
                    let expected = ["x".repeat(shift), character.repeat(whole)].concat();
                    assert_eq!(encoded_name(&name, position), expected);
                }
            }
        }
        assert_eq!(named(b"a\0b", None).encode().unwrap().as_slice(), b"\x82a");
        assert_eq!(
            named(b"a\xC3(", None).encode().unwrap().as_slice(),
            b"\x82a"
        );
        assert_eq!(
            named(b"a\xED\xA0\x80", None).encode().unwrap().as_slice(),
            b"\x82a"
        );
        // No name, no flag.
        assert_eq!(named(b"", None).encode().unwrap().as_slice(), [0x02]);
        assert_eq!(named(b"\xFF", None).encode().unwrap().as_slice(), [0x02]);
    }

    /// `src/helpers/CommonCLI.cpp:177-179`: a position that was never set is sent as zeros.
    #[test]
    fn zero_position_is_sent() {
        let encoded = named(b"", Some(Position::from_degrees(0.0, 0.0)))
            .encode()
            .unwrap();
        assert_eq!(encoded.as_slice(), [0x12, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    /// `src/helpers/AdvertDataHelpers.h:29-30`
    #[test]
    fn advert_position_truncates_not_rounds() {
        let position = Position::from_degrees(47.123_456_9, -122.987_654_9);
        assert_eq!(
            position,
            Position {
                latitude: 47_123_456,
                longitude: -122_987_654
            }
        );
        // In double precision, 1.1 * 1E6 is just above 1,100,000, and 8.7 * 1E6 is just below
        // its whole number. Both must come out as in C++.
        for degrees in [1.1, 8.7, 0.000_001, 0.29, 4.35, -33.3, 90.0, -180.0] {
            let expected = (degrees * 1e6f64).trunc() as i32;
            assert_eq!(Position::from_degrees(degrees, 0.0).latitude, expected);
        }
        assert_eq!(position.to_degrees(), (47.123_456, -122.987_654));
        assert_eq!(Position::from_degrees(f64::NAN, 1e9).longitude, i32::MAX);
    }
}
