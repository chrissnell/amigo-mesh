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

pub mod advert;
pub mod anon;
pub mod build;
pub mod control;
pub mod error;
pub mod hash_input;
pub mod header;
pub mod ids;
pub mod outer;
pub mod packet;
pub mod path;
pub mod plain;
pub mod request;
pub mod text;

pub use advert::{Advert, AdvertData, MAX_ADVERT_DATA, NodeType, Position};
pub use anon::{Anon, AnonBody, AnonQuery, AnonRequest, Password};
pub use bytes::{Buf, PayloadBuf, PlainBuf};
pub use control::{Control, DiscoverRequest, DiscoverResponse, DiscoveredKey};
pub use error::{BuildError, ParseError};
pub use header::{Header, PayloadType, RouteType};
pub use ids::{
    AckCode, ChannelHash, NodeHash, PacketHash, PathHash, PathHashSize, PublicKey, RegionKey,
    SharedSecret, Signature, TransportCode,
};
pub use outer::{Ack, Addressed, Group, Multipart, Sealed, Trace, TraceHashSize};
pub use packet::{MAX_FRAME, MAX_PAYLOAD, Packet, Route};
pub use path::{MAX_PATH, PathBuf, PathLen, PathRef};
pub use plain::{GroupData, GroupText, PathReturn};
pub use request::{LoginResponse, Request, Response};
pub use text::{Text, TextKind};
