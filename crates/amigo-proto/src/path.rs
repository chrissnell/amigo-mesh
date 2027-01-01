//! The list of relays in a packet, and the byte that says how long it is.

use core::fmt;

use crate::bytes::Reader;
use crate::{BuildError, ParseError, PathHash, PathHashSize};

/// The most bytes a path can have (`src/MeshCore.h:22`).
pub const MAX_PATH: usize = 64;

/// The packed length of a path: bits 0 to 5 count the entries, and bits 6 and 7 hold their size
/// minus 1 (`src/Packet.h:79-81`).
///
/// Always valid: the size is 1 to 3, and the path has at most 64 bytes (`src/Packet.cpp:13-18`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "record", serde(try_from = "u8", into = "u8"))]
pub struct PathLen(u8);

impl PathLen {
    /// The largest number that the six bits of the count can hold.
    const MAX_COUNT: usize = 63;

    /// Checks a byte from the air.
    pub const fn parse(byte: u8) -> Result<Self, ParseError> {
        // Three is the reserved size of four bytes.
        if byte >> 6 == 3 || Self(byte).byte_len() > MAX_PATH {
            return Err(ParseError::PathLen);
        }
        Ok(Self(byte))
    }

    /// No entries yet. The size is kept, and applies to those added later.
    pub const fn empty(size: PathHashSize) -> Self {
        Self(match size {
            PathHashSize::One => 0x00,
            PathHashSize::Two => 0x40,
            PathHashSize::Three => 0x80,
        })
    }

    /// The byte on air.
    pub const fn to_byte(self) -> u8 {
        self.0
    }

    /// The size of each entry.
    pub const fn hash_size(self) -> PathHashSize {
        match self.0 >> 6 {
            0 => PathHashSize::One,
            1 => PathHashSize::Two,
            _ => PathHashSize::Three,
        }
    }

    /// The number of entries.
    pub const fn count(self) -> usize {
        (self.0 & 0x3F) as usize
    }

    /// The length of the path in bytes.
    pub const fn byte_len(self) -> usize {
        self.count() * self.hash_size().len()
    }

    /// The length with one more entry.
    ///
    /// Fails when that would be more than 64 bytes, and at 63 entries, because the count has no
    /// room for 64. So a path holds at most 63, 32 or 21 entries of 1, 2 or 3 bytes.
    pub const fn push(self) -> Result<Self, BuildError> {
        if self.count() >= Self::MAX_COUNT || self.byte_len() + self.hash_size().len() > MAX_PATH {
            return Err(BuildError::PathFull);
        }
        Ok(Self(self.0 + 1))
    }

    /// The length with one entry less, and the same size. `None` if there are no entries.
    pub const fn pop(self) -> Option<Self> {
        if self.count() == 0 {
            None
        } else {
            Some(Self(self.0 - 1))
        }
    }
}

impl fmt::Debug for PathLen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PathLen({} x {})", self.count(), self.hash_size().len())
    }
}

impl TryFrom<u8> for PathLen {
    type Error = ParseError;

    fn try_from(byte: u8) -> Result<Self, ParseError> {
        Self::parse(byte)
    }
}

impl From<PathLen> for u8 {
    fn from(len: PathLen) -> u8 {
        len.0
    }
}

/// A path inside a packet.
///
/// In a flood, relays add themselves at the end. A direct packet starts with the next hop.
/// In a trace, the entries are not relays but signal strengths: see [`crate::Packet::trace_snrs`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PathRef<'a> {
    len: PathLen,
    /// Always `len.byte_len()` bytes.
    bytes: &'a [u8],
}

impl<'a> PathRef<'a> {
    /// A path without entries.
    pub const fn empty(size: PathHashSize) -> Self {
        Self {
            len: PathLen::empty(size),
            bytes: &[],
        }
    }

    /// A path from its packed length and its bytes, which must have exactly that length.
    pub fn parse(len: u8, bytes: &'a [u8]) -> Result<Self, ParseError> {
        let len = PathLen::parse(len)?;
        if bytes.len() != len.byte_len() {
            return Err(ParseError::Truncated);
        }
        Ok(Self { len, bytes })
    }

    /// Takes a length byte and the path after it.
    pub(crate) fn read(from: &mut Reader<'a>) -> Result<Self, ParseError> {
        let len = PathLen::parse(from.u8().ok_or(ParseError::Truncated)?)?;
        let bytes = from.bytes(len.byte_len()).ok_or(ParseError::Truncated)?;
        Ok(Self { len, bytes })
    }

    /// The packed length.
    pub const fn path_len(self) -> PathLen {
        self.len
    }

    /// The number of entries.
    pub const fn count(self) -> usize {
        self.len.count()
    }

    /// The size of each entry.
    pub const fn hash_size(self) -> PathHashSize {
        self.len.hash_size()
    }

    /// Whether there are no entries.
    pub const fn is_empty(self) -> bool {
        self.count() == 0
    }

    /// The entries as they are on air, without the length.
    pub const fn as_bytes(self) -> &'a [u8] {
        self.bytes
    }

    /// The entries in order.
    pub fn hashes(self) -> impl ExactSizeIterator<Item = PathHash> + DoubleEndedIterator + 'a {
        let size = self.hash_size();
        self.bytes
            .chunks_exact(size.len())
            .map(move |entry| match *entry {
                [a, b, c] => PathHash::from_parts(size, [a, b, c]),
                [a, b] => PathHash::from_parts(size, [a, b, 0]),
                [a, ..] => PathHash::from_parts(size, [a, 0, 0]),
                [] => PathHash::from_parts(size, [0; 3]),
            })
    }

    /// The first entry. In a direct packet, this is the next hop.
    pub fn first(self) -> Option<PathHash> {
        self.hashes().next()
    }

    /// The path without its first entry, as a relay passes on a direct packet
    /// (`src/Mesh.cpp:334-342`). `None` if there is no entry.
    pub fn without_first(self) -> Option<Self> {
        let bytes = self.bytes.get(self.hash_size().len()..)?;
        Some(Self {
            len: self.len.pop()?,
            bytes,
        })
    }
}

impl fmt::Debug for PathRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.hashes()).finish()
    }
}

/// A path with its own memory.
#[derive(Clone, Copy)]
pub struct PathBuf {
    len: PathLen,
    bytes: [u8; MAX_PATH],
}

impl PathBuf {
    /// A path without entries.
    pub const fn empty(size: PathHashSize) -> Self {
        Self {
            len: PathLen::empty(size),
            bytes: [0; MAX_PATH],
        }
    }

    /// The path as a view.
    pub fn as_ref(&self) -> PathRef<'_> {
        PathRef {
            len: self.len,
            bytes: self.bytes.get(..self.len.byte_len()).unwrap_or_default(),
        }
    }

    /// Adds an entry at the end, as a relay does to a flood (`src/Mesh.cpp:345-350`).
    ///
    /// Fails if the path is full (see [`PathLen::push`]) or if its entries have another size.
    pub fn push(&mut self, hash: PathHash) -> Result<(), BuildError> {
        if hash.size() != self.len.hash_size() {
            return Err(BuildError::Invalid);
        }
        let len = self.len.push()?;
        let start = self.len.byte_len();
        let entry = self
            .bytes
            .get_mut(start..len.byte_len())
            .ok_or(BuildError::PathFull)?;
        entry.copy_from_slice(hash.as_bytes());
        self.len = len;
        Ok(())
    }

    /// Adds a signal strength in quarters of a dB, as a relay does to a trace
    /// (`src/Mesh.cpp:61`). Fails as [`PathBuf::push`] does.
    pub fn push_snr(&mut self, quarter_db: i8) -> Result<(), BuildError> {
        let [byte] = quarter_db.to_le_bytes();
        self.push(PathHash::from_parts(PathHashSize::One, [byte, 0, 0]))
    }
}

impl From<PathRef<'_>> for PathBuf {
    fn from(path: PathRef<'_>) -> Self {
        let mut bytes = [0; MAX_PATH];
        for (to, from) in bytes.iter_mut().zip(path.bytes) {
            *to = *from;
        }
        Self {
            len: path.len,
            bytes,
        }
    }
}

impl PartialEq for PathBuf {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}

impl Eq for PathBuf {}

impl fmt::Debug for PathBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_ref().fmt(f)
    }
}

#[cfg(feature = "record")]
mod record {
    use serde::{
        Deserialize, Deserializer, Serialize, Serializer, de::Error, ser::SerializeStruct,
    };

    use super::*;

    struct Hashes<'a>(PathRef<'a>);

    impl fmt::Display for Hashes<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.hashes().try_for_each(|hash| hash.fmt(f))
        }
    }

    impl Serialize for Hashes<'_> {
        fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
            to.collect_str(self)
        }
    }

    impl Serialize for PathBuf {
        fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
            let mut to = to.serialize_struct("PathBuf", 2)?;
            to.serialize_field("len", &self.len)?;
            to.serialize_field("hashes", &Hashes(self.as_ref()))?;
            to.end()
        }
    }

    #[derive(Deserialize)]
    struct Saved {
        len: PathLen,
        #[serde(deserialize_with = "crate::record::up_to_from_hex")]
        hashes: ([u8; MAX_PATH], usize),
    }

    impl<'de> Deserialize<'de> for PathBuf {
        fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
            let Saved {
                len,
                hashes: (bytes, count),
            } = Saved::deserialize(from)?;
            if len.byte_len() != count {
                return Err(D::Error::custom(ParseError::PathLen));
            }
            Ok(Self { len, bytes })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: [PathHashSize; 3] = [PathHashSize::One, PathHashSize::Two, PathHashSize::Three];

    /// `src/Packet.h:79-81`, `src/Packet.cpp:13-18`
    #[test]
    fn path_len_fields() {
        for byte in 0..=255u8 {
            let (size, count) = (usize::from(byte >> 6) + 1, usize::from(byte & 63));
            let valid = size != 4 && size * count <= 64;
            assert_eq!(PathLen::parse(byte).is_ok(), valid, "{byte:#04x}");
            if let Ok(len) = PathLen::parse(byte) {
                assert_eq!(len.to_byte(), byte);
                assert_eq!(len.hash_size().len(), size);
                assert_eq!(len.count(), count);
                assert_eq!(len.byte_len(), size * count);
            }
        }
    }

    /// `src/Dispatcher.cpp:166-170`
    #[test]
    fn path_size_4_refused() {
        for count in 0..64 {
            assert_eq!(PathLen::parse(0xC0 | count), Err(ParseError::PathLen));
        }
    }

    /// `src/Mesh.cpp:347-350`: an entry is added only while the path stays within 64 bytes.
    /// The count itself ends at 63 (`src/Packet.h:80`).
    #[test]
    fn path_push_refuses_63() {
        for (size, most) in SIZES.into_iter().zip([63, 32, 21]) {
            let mut len = PathLen::empty(size);
            for count in 0..most {
                assert_eq!(len.count(), count);
                len = len.push().unwrap();
                assert_eq!(len.hash_size(), size);
            }
            assert_eq!(len.count(), most);
            assert_eq!(len.push(), Err(BuildError::PathFull));
        }
    }

    /// `src/Mesh.cpp:334-342`
    #[test]
    fn path_pop_keeps_size() {
        for size in SIZES {
            let empty = PathLen::empty(size);
            assert_eq!(empty.push().unwrap().pop(), Some(empty));
            assert_eq!(empty.pop(), None);
        }
    }

    #[test]
    fn path_buf_appends_and_relays_remove_the_first() {
        let mut path = PathBuf::empty(PathHashSize::Two);
        let entries = [[1, 2], [3, 4], [5, 6]].map(|entry| PathHash::new(&entry).unwrap());
        for entry in entries {
            path.push(entry).unwrap();
        }
        assert_eq!(path.as_ref().as_bytes(), [1, 2, 3, 4, 5, 6]);
        assert_eq!(path.as_ref().path_len().to_byte(), 0x43);
        assert!(path.as_ref().hashes().eq(entries));
        assert_eq!(
            path.push(PathHash::new(&[7]).unwrap()),
            Err(BuildError::Invalid)
        );

        let rest = path.as_ref().without_first().unwrap();
        assert_eq!(path.as_ref().first(), Some(entries[0]));
        assert_eq!(
            (rest.path_len().to_byte(), rest.as_bytes()),
            (0x42, &[3, 4, 5, 6][..])
        );
        let last = rest.without_first().unwrap().without_first().unwrap();
        assert_eq!(last, PathRef::empty(PathHashSize::Two));
        assert_eq!((last.first(), last.without_first()), (None, None));
    }

    #[test]
    fn full_path_is_unchanged_by_push() {
        let mut path = PathBuf::empty(PathHashSize::One);
        for quarter_db in 0..63 {
            path.push_snr(-quarter_db).unwrap();
        }
        let before = path;
        assert_eq!(path.push_snr(1), Err(BuildError::PathFull));
        assert_eq!(path, before);
        assert_eq!(path.as_ref().as_bytes()[..3], [0, 0xFF, 0xFE]);
    }

    #[test]
    fn path_ref_needs_exact_length() {
        assert!(PathRef::parse(0x42, &[0; 4]).is_ok());
        assert_eq!(PathRef::parse(0x42, &[0; 3]), Err(ParseError::Truncated));
        assert_eq!(PathRef::parse(0x42, &[0; 5]), Err(ParseError::Truncated));
    }
}
