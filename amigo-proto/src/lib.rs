//! Reads and writes MeshCore packets and payloads. Holds keys and hashes, but does no cryptography.
//!
//! Views borrow from the bytes they were parsed from. Nothing here panics on any input.
//! Integers on air are little-endian.
//!
//! Source references such as `src/Packet.h:79` are to MeshCore at commit `0ec9083`.

#![no_std]
#![forbid(unsafe_code)]

mod bytes;
#[cfg(feature = "record")]
mod record;

pub mod error;
pub mod header;
pub mod ids;
pub mod packet;
pub mod path;

pub use error::{BuildError, ParseError};
pub use header::{Header, PayloadType, RouteType};
pub use ids::{
    AckCode, ChannelHash, NodeHash, PacketHash, PathHash, PathHashSize, PublicKey, RegionKey,
    SharedSecret, Signature, TransportCode,
};
pub use packet::{MAX_FRAME, MAX_PAYLOAD, Packet, Route};
pub use path::{MAX_PATH, PathBuf, PathLen, PathRef};
