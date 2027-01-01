//! What each type of payload looks like before decryption.
//!
//! Each view has two minimum lengths. `parse` accepts the shortest payload that a relay treats as
//! a packet of that type and may pass on. [`Sealed::can_open`] says whether it can also be
//! decrypted.

use crate::bytes::Reader;
use crate::{
    AckCode, BuildError, ChannelHash, MAX_PAYLOAD, NodeHash, ParseError, PayloadBuf, PayloadType,
};

/// Bytes in each block of the cipher (`src/MeshCore.h:14`).
pub const BLOCK: usize = 16;

/// The encrypted part of a payload: a check over the ciphertext, then the ciphertext
/// (`src/Utils.cpp:127-145`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sealed<'a> {
    /// The first two bytes of the HMAC.
    pub mac: [u8; 2],
    /// At least one byte. See [`Sealed::can_open`].
    pub ciphertext: &'a [u8],
}

impl<'a> Sealed<'a> {
    pub(crate) fn read(mut from: Reader<'a>) -> Option<Self> {
        let mac = from.array()?;
        (!from.0.is_empty()).then_some(Self {
            mac,
            ciphertext: from.0,
        })
    }

    /// Whether the ciphertext is made of whole blocks (`src/Utils.cpp:147-151`). If not, the
    /// packet can only be relayed.
    pub const fn can_open(&self) -> bool {
        !self.ciphertext.is_empty() && self.ciphertext.len().is_multiple_of(BLOCK)
    }

    pub(crate) fn put(&self, out: &mut PayloadBuf) -> Result<(), BuildError> {
        if self.ciphertext.is_empty() {
            return Err(BuildError::Invalid);
        }
        out.extend(&self.mac)?;
        out.extend(self.ciphertext)
    }
}

/// A request, response, text or returned path: from one node to another that knows it
/// (`src/Mesh.cpp:130-195`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Addressed<'a> {
    /// The destination. Several nodes can have the same one.
    pub to: NodeHash,
    /// The sender. Several nodes can have the same one.
    pub from: NodeHash,
    /// The encrypted part.
    pub sealed: Sealed<'a>,
}

impl<'a> Addressed<'a> {
    /// Needs 5 bytes. Can be opened from 20.
    pub fn parse(payload: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(payload);
        let mut read = || {
            let to = NodeHash(from.array()?);
            let source = NodeHash(from.array()?);
            Some(Self {
                to,
                from: source,
                sealed: Sealed::read(from)?,
            })
        };
        read().ok_or(ParseError::Malformed)
    }

    /// The payload on air.
    pub fn to_payload(&self) -> Result<PayloadBuf, BuildError> {
        let mut out = PayloadBuf::new();
        out.extend(&self.to.0)?;
        out.extend(&self.from.0)?;
        self.sealed.put(&mut out)?;
        Ok(out)
    }
}

/// A text or data for everyone who has a channel's key (`src/Mesh.cpp:225-251`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group<'a> {
    /// The channel. Several channels can have the same hash.
    pub channel: ChannelHash,
    /// The encrypted part.
    pub sealed: Sealed<'a>,
}

impl<'a> Group<'a> {
    /// Needs 4 bytes. Can be opened from 19.
    pub fn parse(payload: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(payload);
        let mut read = || {
            Some(Self {
                channel: ChannelHash(from.array()?),
                sealed: Sealed::read(from)?,
            })
        };
        read().ok_or(ParseError::Malformed)
    }

    /// The payload on air.
    pub fn to_payload(&self) -> Result<PayloadBuf, BuildError> {
        let mut out = PayloadBuf::new();
        out.extend(&self.channel.0)?;
        self.sealed.put(&mut out)?;
        Ok(out)
    }
}

/// An acknowledgement (`src/Mesh.cpp:117-129`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ack<'a> {
    /// Says which text was received. Only this is compared.
    pub code: AckCode,
    /// Usually nothing, or two bytes that make copies differ. They are passed on unchanged.
    pub extra: &'a [u8],
}

impl<'a> Ack<'a> {
    /// Needs 4 bytes.
    pub fn parse(payload: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(payload);
        let code = from.array().map(AckCode).ok_or(ParseError::Malformed)?;
        Ok(Self {
            code,
            extra: from.0,
        })
    }

    /// The payload on air (`src/Mesh.cpp:560-572`).
    pub fn to_payload(&self) -> Result<PayloadBuf, BuildError> {
        let mut out = PayloadBuf::new();
        out.extend(&self.code.0)?;
        out.extend(self.extra)?;
        Ok(out)
    }

    /// The payload of an extra copy, sent as a multipart packet with `remaining` more to come
    /// (`src/Mesh.cpp:574-587`).
    ///
    /// It is one byte longer than the acknowledgement. If that does not fit, the result is
    /// [`BuildError::TooLarge`], and only the plain acknowledgement can be sent.
    pub fn to_multipart(&self, remaining: u8) -> Result<PayloadBuf, BuildError> {
        let plain = self.to_payload()?;
        Multipart {
            remaining,
            inner_type: PayloadType::Ack,
            inner: plain.as_slice(),
        }
        .to_payload()
    }
}

/// One of a set of packets (`src/Mesh.cpp:300-324`). Never flooded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Multipart<'a> {
    /// How many are still to come, 0 to 15.
    pub remaining: u8,
    /// What the inner payload is. Only acknowledgements are in use.
    pub inner_type: PayloadType,
    /// The inner payload.
    pub inner: &'a [u8],
}

impl<'a> Multipart<'a> {
    /// Needs 1 byte.
    pub fn parse(payload: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(payload);
        let first = from.u8().ok_or(ParseError::Malformed)?;
        let inner_type = PayloadType::from_bits(first);
        Ok(Self {
            remaining: first >> 4,
            inner_type,
            inner: from.0,
        })
    }

    /// The acknowledgement inside, if that is what it is. The whole payload then has at least
    /// 5 bytes.
    pub fn ack(&self) -> Option<Ack<'a>> {
        if self.inner_type != PayloadType::Ack {
            return None;
        }
        Ack::parse(self.inner).ok()
    }

    /// The payload on air. More than 15 `remaining` is [`BuildError::Invalid`].
    pub fn to_payload(&self) -> Result<PayloadBuf, BuildError> {
        if self.remaining > 15 {
            return Err(BuildError::Invalid);
        }
        let mut out = PayloadBuf::new();
        out.extend(&[self.remaining << 4 | self.inner_type.bits()])?;
        out.extend(self.inner)?;
        Ok(out)
    }
}

/// The size of each entry in the route of a trace. Not the same choice as for paths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum TraceHashSize {
    /// One byte.
    #[default]
    One = 0,
    /// Two bytes.
    Two = 1,
    /// Four bytes.
    Four = 2,
    /// Eight bytes.
    Eight = 3,
}

impl TraceHashSize {
    /// The size for bits 0 and 1 of the flags. The other bits are ignored (`src/Mesh.cpp:50`).
    pub const fn from_flags(flags: u8) -> Self {
        match flags & 0x03 {
            0 => Self::One,
            1 => Self::Two,
            2 => Self::Four,
            _ => Self::Eight,
        }
    }

    /// The flags of a trace with this size.
    pub const fn flags(self) -> u8 {
        self as u8
    }

    /// The number of bytes.
    #[expect(clippy::len_without_is_empty, reason = "a size is never empty")]
    pub const fn len(self) -> usize {
        1 << self as u8
    }
}

/// A trace: a route to follow, and room for the signal strength at each hop
/// (`src/Mesh.cpp:42-68`).
///
/// The signal strengths are not here. They take the place of the path:
/// see [`crate::Packet::trace_snrs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trace<'a> {
    /// Chosen by the sender, to recognise its own trace.
    pub tag: u32,
    /// Chosen by the sender. Not checked by anyone.
    pub auth: u32,
    flags: u8,
    /// The first bytes of the key of each relay, in order. Always whole entries.
    route: &'a [u8],
}

impl<'a> Trace<'a> {
    /// Bytes before the route.
    const FIXED: usize = 9;

    /// A trace along `route`, whose length must be a multiple of the size in `flags`.
    ///
    /// That is [`BuildError::Invalid`] otherwise, and more than 175 bytes are
    /// [`BuildError::TooLarge`].
    pub fn new(tag: u32, auth: u32, flags: u8, route: &'a [u8]) -> Result<Self, BuildError> {
        if route.len() > MAX_PAYLOAD - Self::FIXED {
            return Err(BuildError::TooLarge);
        }
        if !route
            .len()
            .is_multiple_of(TraceHashSize::from_flags(flags).len())
        {
            return Err(BuildError::Invalid);
        }
        Ok(Self {
            tag,
            auth,
            flags,
            route,
        })
    }

    /// Needs 9 bytes, and a route of whole entries.
    ///
    /// A route that ends inside an entry is refused as a whole, because that entry could not be
    /// compared with a key.
    pub fn parse(payload: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(payload);
        let mut fixed = || Some((from.u32()?, from.u32()?, from.u8()?));
        let (tag, auth, flags) = fixed().ok_or(ParseError::Malformed)?;
        Self::new(tag, auth, flags, from.0).map_err(|_| ParseError::Malformed)
    }

    /// Bits 0 and 1 hold the [`TraceHashSize`]. The others have no meaning yet.
    pub const fn flags(&self) -> u8 {
        self.flags
    }

    /// The size of each entry.
    pub const fn hash_size(&self) -> TraceHashSize {
        TraceHashSize::from_flags(self.flags)
    }

    /// All entries, as they are on air.
    pub const fn route(&self) -> &'a [u8] {
        self.route
    }

    /// The entry of the relay that has to pass the trace on after `hops` relays have done so.
    /// `hops` is the number of signal strengths collected.
    ///
    /// `None` when the trace has reached the end of its route (`src/Mesh.cpp:55-58`).
    pub fn next_hop(&self, hops: usize) -> Option<&'a [u8]> {
        self.route.chunks_exact(self.hash_size().len()).nth(hops)
    }

    /// The payload on air (`src/Mesh.cpp:605-619`).
    pub fn to_payload(&self) -> Result<PayloadBuf, BuildError> {
        let mut out = PayloadBuf::new();
        out.extend(&self.tag.to_le_bytes())?;
        out.extend(&self.auth.to_le_bytes())?;
        out.extend(&[self.flags])?;
        out.extend(self.route)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::vec::Vec;

    use super::*;
    use crate::{Advert, Anon, Control};

    fn numbered(len: usize) -> Vec<u8> {
        (0..len).map(|i| i as u8).collect()
    }

    /// The smallest payload that may be relayed, and the smallest that can be opened.
    #[test]
    fn seen_and_opens_minimums() {
        // `src/Mesh.cpp:139`, `src/Utils.cpp:147-151`
        minimums(5, 4, |p| Addressed::parse(p).map(|view| view.sealed));
        // `src/Mesh.cpp:203`, `src/Utils.cpp:147-151`
        minimums(36, 35, |p| Anon::parse(p).map(|view| view.sealed));
        // `src/Mesh.cpp:231`, `src/Utils.cpp:147-151`
        minimums(4, 3, |p| Group::parse(p).map(|view| view.sealed));

        fn minimums(
            seen: usize,
            before_ciphertext: usize,
            parse: impl Fn(&[u8]) -> Result<Sealed<'_>, ParseError>,
        ) {
            for len in 0..=MAX_PAYLOAD {
                let payload = numbered(len);
                let sealed = parse(&payload);
                assert_eq!(sealed.is_ok(), len >= seen, "{len}");
                let opens = len > before_ciphertext && (len - before_ciphertext) % 16 == 0;
                assert_eq!(sealed.is_ok_and(|sealed| sealed.can_open()), opens, "{len}");
            }
        }

        for len in 0..=MAX_PAYLOAD {
            let payload = numbered(len);
            // `src/Mesh.cpp:121`
            assert_eq!(Ack::parse(&payload).is_ok(), len >= 4);
            // `src/Mesh.cpp:261`
            assert_eq!(Advert::parse(&payload).is_ok(), len >= 100);
            // The first byte says what the rest is.
            assert_eq!(Multipart::parse(&payload).is_ok(), len >= 1);
            let mut multipart = payload.clone();
            multipart.iter_mut().take(1).for_each(|first| *first = 0x13);
            // `src/Mesh.cpp:305`
            let ack = Multipart::parse(&multipart)
                .ok()
                .and_then(|view| view.ack());
            assert_eq!(ack.is_some(), len >= 5);
            // Long enough for the fixed fields. Byte 8 is 8 here, so the entries have one byte.
            assert_eq!(Trace::parse(&payload).is_ok(), len >= 9);
            // Long enough for the subtype.
            assert_eq!(Control::parse(&payload).is_ok(), len >= 1);
        }
    }

    /// `src/Mesh.cpp:134-138`
    #[test]
    fn addressed_layout() {
        let payload = numbered(20);
        let view = Addressed::parse(&payload).unwrap();
        assert_eq!((view.to, view.from), (NodeHash([0]), NodeHash([1])));
        assert_eq!(
            (view.sealed.mac, view.sealed.ciphertext),
            ([2, 3], &payload[4..])
        );
        assert_eq!(view.to_payload().unwrap().as_slice(), payload);
    }

    /// `src/Mesh.cpp:227-230`
    #[test]
    fn group_layout() {
        let payload = numbered(19);
        let view = Group::parse(&payload).unwrap();
        assert_eq!(view.channel, ChannelHash([0]));
        assert_eq!(
            (view.sealed.mac, view.sealed.ciphertext),
            ([1, 2], &payload[3..])
        );
        assert_eq!(view.to_payload().unwrap().as_slice(), payload);
    }

    /// `src/Mesh.cpp:117-129,560-572`
    #[test]
    fn ack_layout() {
        for len in [4, 6, 184] {
            let payload = numbered(len);
            let view = Ack::parse(&payload).unwrap();
            assert_eq!(
                (view.code, view.extra),
                (AckCode([0, 1, 2, 3]), &payload[4..])
            );
            assert_eq!(view.to_payload().unwrap().as_slice(), payload);
        }
    }

    /// `src/Mesh.cpp:302-303,574-587`
    #[test]
    fn multipart_layout() {
        let payload = [0x23, 1, 2, 3, 4, 5, 6];
        let view = Multipart::parse(&payload).unwrap();
        assert_eq!((view.remaining, view.inner_type), (2, PayloadType::Ack));
        let ack = view.ack().unwrap();
        assert_eq!((ack.code, ack.extra), (AckCode([1, 2, 3, 4]), &[5, 6][..]));
        assert_eq!(view.to_payload().unwrap().as_slice(), payload);
        assert_eq!(ack.to_multipart(2).unwrap().as_slice(), payload);
        assert_eq!(ack.to_multipart(16), Err(BuildError::Invalid));

        assert_eq!(Multipart::parse(&[0x22, 1, 2, 3, 4]).unwrap().ack(), None);
    }

    #[test]
    fn empty_multipart_refused() {
        assert_eq!(Multipart::parse(&[]), Err(ParseError::Malformed));
    }

    #[test]
    fn full_size_ack_has_no_multipart_copy() {
        let payload = numbered(184);
        assert!(Ack::parse(&payload[..183]).unwrap().to_multipart(1).is_ok());
        let ack = Ack::parse(&payload).unwrap();
        assert_eq!(ack.to_multipart(1), Err(BuildError::TooLarge));
        assert!(ack.to_payload().is_ok());
    }

    /// `src/Mesh.cpp:44-58,605-619`
    #[test]
    fn trace_layout() {
        let payload = [1, 0, 0, 0, 2, 0, 0, 0, 0xF5, 10, 11, 12, 13];
        let trace = Trace::parse(&payload).unwrap();
        assert_eq!((trace.tag, trace.auth, trace.flags()), (1, 2, 0xF5));
        assert_eq!(trace.hash_size(), TraceHashSize::Two);
        assert_eq!(trace.route(), [10, 11, 12, 13]);
        assert_eq!(trace.next_hop(0), Some(&[10, 11][..]));
        assert_eq!(trace.next_hop(1), Some(&[12, 13][..]));
        assert_eq!(trace.next_hop(2), None);
        assert_eq!(trace.next_hop(63), None);
        assert_eq!(trace.to_payload().unwrap().as_slice(), payload);
        assert_eq!(Trace::parse(&payload[..9]).unwrap().next_hop(0), None);
    }

    /// `src/Mesh.cpp:50,58`
    #[test]
    fn trace_hash_sizes() {
        for (flags, len) in [(0, 1), (1, 2), (2, 4), (3, 8)] {
            let size = TraceHashSize::from_flags(flags | 0xFC);
            assert_eq!((size.len(), size.flags()), (len, flags));
        }
    }

    #[test]
    fn trace_short_refused() {
        for len in 0..9 {
            assert_eq!(Trace::parse(&numbered(len)), Err(ParseError::Malformed));
        }
    }

    #[test]
    fn trace_cut_hash_refused() {
        for (flags, size) in [(1, 2), (2, 4), (3, 8)] {
            for route in 0..=175 {
                let mut payload = numbered(9 + route);
                payload[8] = flags;
                assert_eq!(
                    Trace::parse(&payload).is_ok(),
                    route % size == 0,
                    "{size} {route}"
                );
            }
            // A payload of the full 184 bytes always ends inside an entry.
            let mut payload = numbered(MAX_PAYLOAD);
            payload[8] = flags;
            assert_eq!(Trace::parse(&payload), Err(ParseError::Malformed));
            assert_eq!(Trace::new(0, 0, flags, &[0; 9]), Err(BuildError::Invalid));
        }
        assert!(Trace::new(0, 0, 0, &[0; 175]).is_ok());
        assert_eq!(Trace::new(0, 0, 0, &[0; 176]), Err(BuildError::TooLarge));
    }

    #[test]
    fn sealed_part_is_never_empty() {
        let sealed = Sealed {
            mac: [0; 2],
            ciphertext: &[],
        };
        assert!(!sealed.can_open());
        let view = Group {
            channel: ChannelHash([0]),
            sealed,
        };
        assert_eq!(view.to_payload(), Err(BuildError::Invalid));
    }
}
