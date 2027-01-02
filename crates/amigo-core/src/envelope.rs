//! How an application's bytes are packed, with port and length.
//!
//! Encryption pads to 16 bytes, and a receiver never learns the true length. So each layout has the
//! length in it, and what follows after it is ignored. All numbers have their low byte first.
//!
//! | Request, in a `REQ` | Bytes |
//! |---|---|
//! | Timestamp, which is also the tag of the answer | 4 |
//! | [`APP_REQUEST_TYPE`] | 1 |
//! | Port | 2 |
//! | Flags: attempt in bits 0 and 1, signed, wants an answer, direction, and the version in bits 5 to 7 | 1 |
//! | Length of the data | 1 |
//! | Number, if signed | 4 |
//! | Data | |
//! | Signature, if signed | 64 |
//!
//! | Answer, in a `RESPONSE` or with a path | Bytes |
//! |---|---|
//! | Tag | 4 |
//! | [`Status`] in bits 0 to 3, and in bit 4 whether the data was cut | 1 |
//! | Length of the data | 1 |
//! | Data | |
//!
//! | Data to a channel, after the type and length of MeshCore | Bytes |
//! |---|---|
//! | Version, 0 | 1 |
//! | Port | 2 |
//! | Counter, so that the same data twice makes two packets | 4 |
//! | Data | |
//!
//! **The direction** is 1 if the key of the sender is greater than that of the receiver. Both
//! directions of a pair share one secret, so a request would open if somebody sent it back to its
//! sender with the two addresses exchanged. This bit is then wrong, and no memory is needed to see
//! it.

use amigo_proto::build::{MAX_DATAGRAM, MAX_GROUP_DATA};
use amigo_proto::{BuildError, PayloadType, PlainBuf, PublicKey, Signature};

use crate::jobs::Signed;
use crate::types::Port;

/// The type of all requests of applications. MeshCore uses `00` to `09`, and keeps silent about a
/// type that it does not know.
pub const APP_REQUEST_TYPE: u8 = 0xC0;
/// The type of data to a channel that has a port. MeshCore leaves `FF00` to `FFFF` free for
/// development.
pub const PORT_DATA_TYPE: u16 = 0xFF00;

const HEADER: usize = 9;
const NUMBER: usize = 4;
/// Bytes of a signature.
pub(crate) const SIGNATURE: usize = 64;
const REPLY_HEADER: usize = 6;
const CHANNEL_HEADER: usize = 7;

/// Most data in a request without a signature.
pub const MAX_DATA: usize = MAX_DATAGRAM - HEADER;
/// Most data in a signed command.
pub const MAX_SIGNED_DATA: usize = MAX_DATA - NUMBER - SIGNATURE;
/// Most data to a channel with a port.
pub const MAX_CHANNEL_DATA: usize = MAX_GROUP_DATA - CHANNEL_HEADER;

const SIGNED: u8 = 1 << 2;
const WANTS_REPLY: u8 = 1 << 3;
const FROM_GREATER: u8 = 1 << 4;
const MORE: u8 = 1 << 4;
const ATTEMPT: u8 = 0b11;

/// The most data in an answer that may have this many bytes in all.
pub(crate) const fn reply_data(max_len: usize) -> usize {
    max_len.saturating_sub(REPLY_HEADER)
}

// ---- Requests ----

/// Data for a port, or a signed command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request<'a> {
    pub tag: u32,
    pub port: Port,
    /// The sender waits for the application, and not only for a confirmation.
    pub want_reply: bool,
    /// The key of the sender is greater than that of the receiver.
    pub from_greater: bool,
    /// The number of a signed command.
    pub number: Option<u32>,
    pub data: &'a [u8],
}

/// Why a request of our type cannot be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unreadable {
    /// It is no request of our type, or its length is wrong.
    Malformed,
    /// It has another version. In all of them, the tag and the direction are in the same place.
    Version { tag: u32, from_greater: bool },
}

impl<'a> Request<'a> {
    /// Reads decrypted data. The signature is only there, and not checked.
    pub fn parse(plain: &'a [u8]) -> Result<(Self, Option<Signature>), Unreadable> {
        Self::split(plain).ok_or(Unreadable::Malformed)?
    }

    fn split(plain: &'a [u8]) -> Option<Result<(Self, Option<Signature>), Unreadable>> {
        let (tag, rest) = plain.split_first_chunk()?;
        let (&[kind, port_low, port_high, flags, len], rest) = rest.split_first_chunk()?;
        if kind != APP_REQUEST_TYPE {
            return None;
        }
        let tag = u32::from_le_bytes(*tag);
        let from_greater = flags & FROM_GREATER != 0;
        if flags >> 5 != 0 {
            return Some(Err(Unreadable::Version { tag, from_greater }));
        }
        let signed = flags & SIGNED != 0;
        let (number, rest) = if signed {
            let (number, rest) = rest.split_first_chunk()?;
            (Some(u32::from_le_bytes(*number)), rest)
        } else {
            (None, rest)
        };
        let (data, rest) = rest.split_at_checked(len.into())?;
        let signature = if signed {
            Some(Signature(*rest.first_chunk()?))
        } else {
            None
        };
        let request = Self {
            tag,
            port: Port(u16::from_le_bytes([port_low, port_high])),
            want_reply: flags & WANTS_REPLY != 0,
            from_greater,
            number,
            data,
        };
        Some(Ok((request, signature)))
    }

    /// The flags, with attempt 0.
    fn flags(&self) -> u8 {
        let flag = |is_set, flag| if is_set { flag } else { 0 };
        flag(self.number.is_some(), SIGNED)
            | flag(self.want_reply, WANTS_REPLY)
            | flag(self.from_greater, FROM_GREATER)
    }

    /// Of the first attempt, without the signature.
    pub fn encode(&self) -> Result<PlainBuf, BuildError> {
        let most = match self.number {
            Some(_) => MAX_SIGNED_DATA,
            None => MAX_DATA,
        };
        let len = short(self.data, most)?;
        let [port_low, port_high] = self.port.0.to_le_bytes();
        let mut out = PlainBuf::from_slice(&self.tag.to_le_bytes())?;
        out.extend(&[APP_REQUEST_TYPE, port_low, port_high, self.flags(), len])?;
        if let Some(number) = self.number {
            out.extend(&number.to_le_bytes())?;
        }
        out.extend(self.data)?;
        Ok(out)
    }

    /// What the signature of a command covers: everything but the timestamp, the attempt and the
    /// path, which another attempt may change. The fixed fields come first, so no two commands
    /// give the same bytes. `None` for a request without a number.
    pub fn signed_bytes(&self, to: &PublicKey, from: &PublicKey) -> Option<Signed> {
        let mut out = signed_header(*b"amigo-mesh/cmd/0", to, from, PayloadType::Req, self.port)?;
        out.extend(&[self.flags()]).ok()?;
        out.extend(&self.number?.to_le_bytes()).ok()?;
        out.extend(&[short(self.data, MAX_SIGNED_DATA).ok()?])
            .ok()?;
        out.extend(self.data).ok()?;
        Some(out)
    }
}

/// Whether the one key is greater than the other, compared byte by byte from the start.
pub fn is_greater(from: &PublicKey, to: &PublicKey) -> bool {
    from.0 > to.0
}

/// Writes the number of another attempt into a request. Nothing else changes.
pub fn set_attempt(request: &mut [u8], attempt: u8) {
    if let Some(flags) = request.get_mut(7) {
        *flags = *flags & !ATTEMPT | attempt & ATTEMPT;
    }
}

fn short(data: &[u8], most: usize) -> Result<u8, BuildError> {
    if data.len() > most {
        return Err(BuildError::TooLarge);
    }
    u8::try_from(data.len()).map_err(|_| BuildError::TooLarge)
}

fn signed_header(
    what: [u8; 16],
    first: &PublicKey,
    second: &PublicKey,
    packet: PayloadType,
    port: Port,
) -> Option<Signed> {
    let mut out = Signed::new();
    out.extend(&what).ok()?;
    out.extend(&first.0).ok()?;
    out.extend(&second.0).ok()?;
    out.extend(&[packet.bits(), APP_REQUEST_TYPE]).ok()?;
    out.extend(&port.0.to_le_bytes()).ok()?;
    Some(out)
}

// ---- Answers ----

/// What became of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    /// An application has it, and there is nothing more to say.
    Received = 0,
    /// The data is the answer of the application.
    Reply = 1,
    NoListener = 2,
    /// The port needs a signature, or the sender is not on the list.
    Refused = 3,
    /// The number of a signed command was too low. The data is a [`Stale`]. Only this status is
    /// signed.
    Stale = 4,
    /// This very command was accepted before. It is not carried out again.
    Repeat = 5,
    /// No room, or the number could not be saved. The number was not used.
    Busy = 6,
    BadVersion = 7,
}

impl Status {
    const ALL: [Self; 8] = [
        Self::Received,
        Self::Reply,
        Self::NoListener,
        Self::Refused,
        Self::Stale,
        Self::Repeat,
        Self::Busy,
        Self::BadVersion,
    ];

    fn from_number(number: u8) -> Option<Self> {
        Self::ALL.get(usize::from(number)).copied()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply<'a> {
    pub tag: u32,
    pub status: Status,
    /// The answer was longer, and was cut.
    pub more: bool,
    pub data: &'a [u8],
}

impl<'a> Reply<'a> {
    /// Reads decrypted data. `None` also for a status that we do not know.
    pub fn parse(plain: &'a [u8]) -> Option<Self> {
        let (tag, rest) = plain.split_first_chunk()?;
        let (&[status, len], rest) = rest.split_first_chunk()?;
        Some(Self {
            tag: u32::from_le_bytes(*tag),
            status: Status::from_number(status & 0x0F)?,
            more: status & MORE != 0,
            data: rest.get(..len.into())?,
        })
    }

    /// Whoever sends it checks that it fits the way it takes.
    pub fn encode(&self) -> Result<PlainBuf, BuildError> {
        let len = short(self.data, reply_data(MAX_DATAGRAM))?;
        let more = if self.more { MORE } else { 0 };
        let mut out = PlainBuf::from_slice(&self.tag.to_le_bytes())?;
        out.extend(&[self.status as u8 | more, len])?;
        out.extend(self.data)?;
        Ok(out)
    }
}

/// The data of [`Status::Stale`]: the last number that was accepted, and a signature, so that
/// nobody can make a sender use up its numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stale {
    pub last: u32,
    pub signature: Signature,
}

impl Stale {
    const LEN: usize = NUMBER + SIGNATURE;

    pub fn parse(data: &[u8]) -> Option<Self> {
        let (last, signature) = data.split_first_chunk()?;
        Some(Self {
            last: u32::from_le_bytes(*last),
            signature: Signature(*signature.first_chunk()?),
        })
    }

    /// Not signed yet. Until it is, the port stands at the start of the signature's place, as
    /// [`TxRow::bytes`](crate::TxRow::bytes) says.
    pub fn draft(last: u32, port: Port) -> [u8; Self::LEN] {
        let ([a, b, c, d], [low, high]) = (last.to_le_bytes(), port.0.to_le_bytes());
        let mut data = [0; Self::LEN];
        for (place, byte) in data.iter_mut().zip([a, b, c, d, low, high]) {
            *place = byte;
        }
        data
    }

    /// The port in a [`draft`](Self::draft).
    pub fn drafted_port(&self) -> Port {
        let [low, high, ..] = self.signature.0;
        Port(u16::from_le_bytes([low, high]))
    }

    /// What its signature covers. `node` answers the command of `signer` that had this tag.
    pub fn signed_bytes(
        node: &PublicKey,
        signer: &PublicKey,
        port: Port,
        tag: u32,
        last: u32,
    ) -> Option<Signed> {
        let what = *b"amigo-mesh/stl/0";
        let mut out = signed_header(what, node, signer, PayloadType::Response, port)?;
        out.extend(&tag.to_le_bytes()).ok()?;
        out.extend(&last.to_le_bytes()).ok()?;
        Some(out)
    }
}

// ---- Channels ----

/// Data for a port in a channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelData<'a> {
    pub port: Port,
    pub counter: u32,
    pub data: &'a [u8],
}

impl<'a> ChannelData<'a> {
    /// Reads the data that MeshCore's own length covers. `None` also for another version.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let (&[version, low, high, a, b, c, d], data) = data.split_first_chunk()?;
        (version == 0).then_some(Self {
            port: Port(u16::from_le_bytes([low, high])),
            counter: u32::from_le_bytes([a, b, c, d]),
            data,
        })
    }

    pub fn encode(&self) -> Result<PlainBuf, BuildError> {
        short(self.data, MAX_CHANNEL_DATA)?;
        let [low, high] = self.port.0.to_le_bytes();
        let mut out = PlainBuf::from_slice(&[0, low, high])?;
        out.extend(&self.counter.to_le_bytes())?;
        out.extend(self.data)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
