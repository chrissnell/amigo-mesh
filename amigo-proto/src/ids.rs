//! Keys, hashes and codes. They are bytes in the order they have on air, never numbers.

use core::fmt;

use crate::BuildError;

struct Hex<'a>(&'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

macro_rules! byte_type {
    ($(#[$doc:meta])* $name:ident, $len:literal) => {
        $(#[$doc])*
        #[derive(Clone, PartialEq, Eq, Hash)]
        pub struct $name(pub [u8; $len]);

        impl $name {
            /// Length in bytes.
            pub const LEN: usize = $len;

            /// The bytes, in the order they have on air.
            pub const fn as_bytes(&self) -> &[u8; $len] {
                &self.0
            }
        }

        impl From<[u8; $len]> for $name {
            fn from(bytes: [u8; $len]) -> Self {
                Self(bytes)
            }
        }

        impl AsRef<[u8]> for $name {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }

        #[cfg(feature = "record")]
        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
                to.collect_str(&Hex(&self.0))
            }
        }

        #[cfg(feature = "record")]
        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
                crate::record::bytes_from_hex(from).map(Self)
            }
        }
    };
}

macro_rules! public_type {
    ($(#[$doc:meta])* $name:ident, $len:literal) => {
        byte_type!($(#[$doc])* #[derive(Copy, PartialOrd, Ord)] $name, $len);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                Hex(&self.0).fmt(f)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self)
            }
        }
    };
}

/// Not `Copy`, so that copies are visible in the code. No `Display`, and `Debug` hides the bytes.
/// Only the `record` feature, for tests, writes them out.
macro_rules! secret_type {
    ($(#[$doc:meta])* $name:ident, $len:literal) => {
        byte_type!($(#[$doc])* $name, $len);

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }
    };
}

public_type!(
    /// A node's Ed25519 public key. It is not checked here to be a point on the curve.
    PublicKey,
    32
);
public_type!(
    /// The first byte of a channel's hash, in front of each group packet.
    ChannelHash,
    1
);
public_type!(
    /// The first byte of a node's public key, as source or destination of an addressed packet.
    NodeHash,
    1
);
public_type!(
    /// Identifies a packet, so that copies can be recognised. See [`crate::hash_input`].
    PacketHash,
    8
);
public_type!(
    /// Proves that a text was received.
    AckCode,
    4
);
public_type!(
    /// An Ed25519 signature.
    Signature,
    64
);
public_type!(
    /// Says which region a flood belongs to.
    ///
    /// MeshCore copies it to and from the air as it is in memory (`src/Dispatcher.cpp:159`).
    TransportCode,
    2
);
secret_type!(
    /// The key that two nodes, or the members of a channel, share.
    SharedSecret,
    32
);
secret_type!(
    /// The key from which a region's transport codes are calculated.
    RegionKey,
    16
);

impl PublicKey {
    /// The first byte, which stands for this node in addressed packets (`src/Mesh.cpp:503`).
    pub const fn node_hash(&self) -> NodeHash {
        let [first, ..] = self.0;
        NodeHash([first])
    }

    /// The first bytes, which stand for this node in a path (`src/Mesh.cpp:349`).
    pub const fn path_hash(&self, size: PathHashSize) -> PathHash {
        let [a, b, c, ..] = self.0;
        let bytes = match size {
            PathHashSize::One => [a, 0, 0],
            PathHashSize::Two => [a, b, 0],
            PathHashSize::Three => [a, b, c],
        };
        PathHash { size, bytes }
    }

    /// Whether the key starts with these bytes, such as an entry of a trace route.
    /// Nothing starts with an empty prefix.
    pub fn starts_with(&self, prefix: &[u8]) -> bool {
        !prefix.is_empty() && self.0.starts_with(prefix)
    }
}

/// How many bytes of a key stand for a node in a path. All entries of a path have the same size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum PathHashSize {
    /// One byte, the default.
    #[default]
    One,
    /// Two bytes.
    Two,
    /// Three bytes.
    Three,
}

impl PathHashSize {
    /// The size for a number of bytes, 1 to 3.
    pub const fn from_len(len: usize) -> Option<Self> {
        match len {
            1 => Some(Self::One),
            2 => Some(Self::Two),
            3 => Some(Self::Three),
            _ => None,
        }
    }

    /// The number of bytes.
    #[expect(clippy::len_without_is_empty, reason = "a size is never empty")]
    pub const fn len(self) -> usize {
        match self {
            Self::One => 1,
            Self::Two => 2,
            Self::Three => 3,
        }
    }
}

/// One entry of a path: the first one to three bytes of a relay's public key.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PathHash {
    size: PathHashSize,
    /// Zero after `size` bytes, so that equality works.
    bytes: [u8; 3],
}

impl PathHash {
    /// An entry of one to three bytes. Any other length is [`BuildError::Invalid`].
    pub fn new(hash: &[u8]) -> Result<Self, BuildError> {
        let (size, bytes) = match *hash {
            [a] => (PathHashSize::One, [a, 0, 0]),
            [a, b] => (PathHashSize::Two, [a, b, 0]),
            [a, b, c] => (PathHashSize::Three, [a, b, c]),
            _ => return Err(BuildError::Invalid),
        };
        Ok(Self { size, bytes })
    }

    /// `bytes` must be zero after `size` bytes.
    pub(crate) const fn from_parts(size: PathHashSize, bytes: [u8; 3]) -> Self {
        Self { size, bytes }
    }

    /// The bytes on air, one to three.
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.size.len()).unwrap_or_default()
    }

    /// How many bytes it has.
    pub const fn size(&self) -> PathHashSize {
        self.size
    }

    /// Whether it stands for this key. Different keys can match the same entry.
    pub fn matches(&self, key: &PublicKey) -> bool {
        key.starts_with(self.as_bytes())
    }
}

impl fmt::Display for PathHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Hex(self.as_bytes()).fmt(f)
    }
}

impl fmt::Debug for PathHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PathHash({self})")
    }
}

#[cfg(feature = "record")]
impl serde::Serialize for PathHash {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.collect_str(self)
    }
}

#[cfg(feature = "record")]
impl<'de> serde::Deserialize<'de> for PathHash {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let (bytes, len) = crate::record::up_to_from_hex::<3, D>(from)?;
        Self::new(bytes.get(..len).unwrap_or_default()).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::format;

    use super::*;

    fn key() -> PublicKey {
        PublicKey(core::array::from_fn(|i| i as u8 + 0xA1))
    }

    #[test]
    fn secrets_print_no_bytes() {
        assert_eq!(
            format!("{:?}", SharedSecret([0xAB; 32])),
            "SharedSecret(..)"
        );
        assert_eq!(format!("{:#?}", RegionKey([0xAB; 16])), "RegionKey(..)");
    }

    #[test]
    fn public_values_print_as_hex() {
        assert_eq!(format!("{}", AckCode([0, 1, 0xAB, 0xFF])), "0001abff");
        assert_eq!(format!("{:?}", NodeHash([7])), "NodeHash(07)");
        assert_eq!(
            format!("{:?}", key().path_hash(PathHashSize::Two)),
            "PathHash(a1a2)"
        );
    }

    /// `src/Identity.h` copies the first bytes of the key.
    #[test]
    fn hashes_are_the_start_of_the_key() {
        assert_eq!(key().node_hash(), NodeHash([0xA1]));
        for (len, bytes) in [
            (1, &[0xA1][..]),
            (2, &[0xA1, 0xA2]),
            (3, &[0xA1, 0xA2, 0xA3]),
        ] {
            let hash = key().path_hash(PathHashSize::from_len(len).unwrap());
            assert_eq!(hash.as_bytes(), bytes);
            assert_eq!(hash, PathHash::new(bytes).unwrap());
            assert!(hash.matches(&key()));
            assert!(!hash.matches(&PublicKey([0xA1; 32])) || len == 1);
        }
        assert!(!key().starts_with(&[]));
    }

    #[test]
    fn path_hash_has_one_to_three_bytes() {
        assert_eq!(PathHash::new(&[]), Err(BuildError::Invalid));
        assert_eq!(PathHash::new(&[1; 4]), Err(BuildError::Invalid));
        assert_ne!(PathHash::new(&[1]), PathHash::new(&[1, 0]));
        assert_eq!(PathHashSize::from_len(0), None);
        assert_eq!(PathHashSize::from_len(4), None);
    }
}
