//! The outer packet: everything in one LoRa frame.

use crate::bytes::{Reader, Writer};
use crate::{BuildError, Header, ParseError, PathRef, PayloadType, RouteType, TransportCode};

/// The most bytes in one frame (`src/MeshCore.h:23`).
pub const MAX_FRAME: usize = 255;
/// The most bytes of payload in one packet (`src/MeshCore.h:20`).
pub const MAX_PAYLOAD: usize = 184;

/// How a packet travels, with its transport codes if it has any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Route {
    /// A flood in a region. The first code names the region, the second is sent as zero.
    TransportFlood([TransportCode; 2]),
    /// A flood without a region.
    Flood,
    /// Along the path in the packet.
    Direct,
    /// Along the path in the packet, with codes.
    TransportDirect([TransportCode; 2]),
}

impl Route {
    /// The route bits of the header.
    pub const fn route_type(self) -> RouteType {
        match self {
            Self::TransportFlood(_) => RouteType::TransportFlood,
            Self::Flood => RouteType::Flood,
            Self::Direct => RouteType::Direct,
            Self::TransportDirect(_) => RouteType::TransportDirect,
        }
    }

    /// Whether it is a flood, with or without codes. If not, it is direct.
    pub const fn is_flood(self) -> bool {
        matches!(self, Self::TransportFlood(_) | Self::Flood)
    }

    /// The transport codes, if there are any.
    pub const fn codes(self) -> Option<[TransportCode; 2]> {
        match self {
            Self::TransportFlood(codes) | Self::TransportDirect(codes) => Some(codes),
            Self::Flood | Self::Direct => None,
        }
    }
}

/// A packet, as a view of a received frame or of the parts of one to be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    /// How it travels.
    pub route: Route,
    /// What the payload is.
    pub payload_type: PayloadType,
    /// The relays it passed, or has still to pass.
    pub path: PathRef<'a>,
    /// The payload. It can be empty.
    pub payload: &'a [u8],
}

impl<'a> Packet<'a> {
    /// A packet of our own to send.
    ///
    /// Refuses more than 184 bytes of payload, and a trace as a flood, because a trace names its
    /// own route (`src/Mesh.cpp:638-641`). [`Packet::parse`] does accept a flooded trace.
    pub fn new(
        route: Route,
        payload_type: PayloadType,
        path: PathRef<'a>,
        payload: &'a [u8],
    ) -> Result<Self, BuildError> {
        if payload.len() > MAX_PAYLOAD {
            return Err(BuildError::TooLarge);
        }
        if route.is_flood() && payload_type == PayloadType::Trace {
            return Err(BuildError::Invalid);
        }
        Ok(Self {
            route,
            payload_type,
            path,
            payload,
        })
    }

    /// Reads a frame, by the same rule as `Dispatcher::tryParsePacket` (`src/Dispatcher.cpp:149-189`).
    ///
    /// The payload is not looked at, so a packet of any type is accepted, even with no payload.
    pub fn parse(frame: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(frame);
        let header = Header::parse(from.u8().ok_or(ParseError::Truncated)?)?;
        let mut codes = || {
            let mut code = || from.array().map(TransportCode).ok_or(ParseError::Truncated);
            Ok([code()?, code()?])
        };
        let route = match header.route {
            RouteType::TransportFlood => Route::TransportFlood(codes()?),
            RouteType::Flood => Route::Flood,
            RouteType::Direct => Route::Direct,
            RouteType::TransportDirect => Route::TransportDirect(codes()?),
        };
        let path = PathRef::read(&mut from)?;
        if from.0.len() > MAX_PAYLOAD {
            return Err(ParseError::PayloadTooLarge);
        }
        Ok(Self {
            route,
            payload_type: header.payload_type,
            path,
            payload: from.0,
        })
    }

    /// Writes the frame and returns its length (`src/Packet.cpp:52-63`).
    ///
    /// Fails only if the payload has more than 184 bytes. `out` is then unchanged.
    pub fn write(&self, out: &mut [u8; MAX_FRAME]) -> Result<usize, BuildError> {
        if self.payload.len() > MAX_PAYLOAD {
            return Err(BuildError::TooLarge);
        }
        let mut to = Writer { out, len: 0 };
        let header = Header {
            route: self.route.route_type(),
            payload_type: self.payload_type,
        };
        to.put(&[header.to_byte()])?;
        for code in self.route.codes().iter().flatten() {
            to.put(&code.0)?;
        }
        to.put(&[self.path.path_len().to_byte()])?;
        to.put(self.path.as_bytes())?;
        to.put(self.payload)?;
        Ok(to.len)
    }

    /// The length of the frame (`src/Packet.cpp:37-39`).
    pub const fn frame_len(&self) -> usize {
        let codes = if self.route.codes().is_some() { 4 } else { 0 };
        2 + codes + self.path.as_bytes().len() + self.payload.len()
    }

    /// The signal strengths that a trace has collected, one signed byte for each hop so far, in
    /// quarters of a dB.
    ///
    /// A trace keeps these where other packets have their path, so its path length is a plain
    /// count. `None` for other packets, and for a trace whose length byte is 64 or more, which
    /// must be ignored (`src/Mesh.cpp:43`).
    pub fn trace_snrs(&self) -> Option<&'a [u8]> {
        let plain_count = self.path.path_len().to_byte() < 64;
        (self.payload_type == PayloadType::Trace && plain_count).then(|| self.path.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::PathHashSize;

    /// The accept rule in one line of arithmetic (`src/Dispatcher.cpp:149-189`).
    fn accepted(header: u8, path_len: u8, len: usize) -> bool {
        let path_len_at = if matches!(header & 3, 0 | 3) { 5 } else { 1 };
        let (size, count) = (usize::from(path_len >> 6) + 1, usize::from(path_len & 63));
        let payload_at = path_len_at + 1 + size * count;
        header >> 6 == 0
            && len > path_len_at
            && size != 4
            && size * count <= 64
            && payload_at <= len
            && len - payload_at <= 184
    }

    /// `src/Dispatcher.cpp:149-189`
    #[test]
    fn outer_accept_matches_rule() {
        let mut out = [0; MAX_FRAME];
        for fill in [0x00, 0xFF] {
            for header in 0..=255u8 {
                for path_len in 0..=255u8 {
                    let mut frame = [fill; MAX_FRAME];
                    frame[0] = header;
                    let at = if matches!(header & 3, 0 | 3) { 5 } else { 1 };
                    frame[at] = path_len;
                    for len in 1..=MAX_FRAME {
                        // At `len <= at`, the length byte is not in the frame.
                        let packet = Packet::parse(&frame[..len]);
                        let expected = accepted(header, path_len, len);
                        assert_eq!(
                            packet.is_ok(),
                            expected,
                            "{header:02x} {path_len:02x} {len}"
                        );
                        // Writing is checked for each length that differs in kind.
                        if let Ok(packet) = packet
                            && (len % 61 == 0 || packet.payload.is_empty())
                        {
                            assert_eq!(packet.write(&mut out), Ok(len));
                            assert_eq!(out[..len], frame[..len]);
                        }
                    }
                }
            }
        }
        assert_eq!(Packet::parse(&[]), Err(ParseError::Truncated));
    }

    /// `src/Dispatcher.cpp:152-187`
    #[test]
    fn fields_are_where_they_belong() {
        let frame = [0x14, 1, 2, 3, 4, 0x42, 5, 6, 7, 8, 9, 10, 11];
        let packet = Packet::parse(&frame).unwrap();
        let codes = [TransportCode([1, 2]), TransportCode([3, 4])];
        assert_eq!(packet.route, Route::TransportFlood(codes));
        assert!(packet.route.is_flood());
        assert_eq!(packet.payload_type, PayloadType::GrpTxt);
        assert_eq!(packet.path.hash_size(), PathHashSize::Two);
        assert_eq!(packet.path.as_bytes(), [5, 6, 7, 8]);
        assert_eq!(packet.payload, [9, 10, 11]);
        assert_eq!(packet.frame_len(), frame.len());

        let packet = Packet::parse(&[0x02, 0x01, 5]).unwrap();
        assert_eq!((packet.route, packet.route.codes()), (Route::Direct, None));
        assert!(!packet.route.is_flood());
        assert_eq!(
            (packet.payload_type, packet.payload),
            (PayloadType::Req, &[][..])
        );
    }

    #[test]
    fn outer_errors() {
        let refused = |frame: &[u8]| Packet::parse(frame).unwrap_err();
        assert_eq!(refused(&[0x41, 0]), ParseError::Version);
        assert_eq!(refused(&[0x01]), ParseError::Truncated);
        assert_eq!(refused(&[0x00, 1, 2, 3, 4]), ParseError::Truncated);
        assert_eq!(refused(&[0x01, 0xC0]), ParseError::PathLen);
        assert_eq!(refused(&[0x01, 0x02, 1]), ParseError::Truncated);
        assert_eq!(
            refused(&[&[0x01, 0x00][..], &[0; 185]].concat()),
            ParseError::PayloadTooLarge
        );
    }

    /// `src/Mesh.cpp:292-299,589-603`: raw data has no layout of its own.
    #[test]
    fn largest_packet_fits() {
        let path = PathRef::parse(0x60, &[1; 64]).unwrap();
        let route = Route::TransportDirect([TransportCode([1, 2]); 2]);
        let mut packet = Packet {
            route,
            payload_type: PayloadType::RawCustom,
            path,
            payload: &[7; 184],
        };
        let mut out = [0; MAX_FRAME];
        assert_eq!(packet.write(&mut out), Ok(254));
        assert_eq!(packet.frame_len(), 254);
        assert_eq!(Packet::parse(&out[..254]), Ok(packet));

        packet.payload = &[7; 185];
        let mut out = [0; MAX_FRAME];
        assert_eq!(packet.write(&mut out), Err(BuildError::TooLarge));
        assert_eq!(out, [0; MAX_FRAME]);
    }

    /// `src/Mesh.cpp:590,638-641`
    #[test]
    fn new_packet_limits() {
        let path = PathRef::empty(PathHashSize::One);
        let new = |route, kind, payload| Packet::new(route, kind, path, payload).err();
        assert_eq!(new(Route::Flood, PayloadType::RawCustom, &[0; 184]), None);
        let too_large = Some(BuildError::TooLarge);
        assert_eq!(
            new(Route::Flood, PayloadType::RawCustom, &[0; 185]),
            too_large
        );
        assert_eq!(new(Route::Direct, PayloadType::Trace, &[0; 9]), None);
        let invalid = Some(BuildError::Invalid);
        assert_eq!(new(Route::Flood, PayloadType::Trace, &[0; 9]), invalid);
        let region = Route::TransportFlood([TransportCode([1, 0]), TransportCode([0, 0])]);
        assert_eq!(new(region, PayloadType::Trace, &[0; 9]), invalid);
    }

    /// `src/Mesh.cpp:43`
    #[test]
    fn trace_path_is_a_plain_count() {
        let mut frame = [0; 80];
        frame[..3].copy_from_slice(&[0x26, 63, 0xF8]);
        let snrs = Packet::parse(&frame).unwrap().trace_snrs().unwrap();
        assert_eq!((snrs.len(), snrs[0]), (63, 0xF8));
        frame[1] = 64;
        assert_eq!(Packet::parse(&frame).unwrap().trace_snrs(), None);
        frame[..2].copy_from_slice(&[0x02, 1]);
        assert_eq!(Packet::parse(&frame).unwrap().trace_snrs(), None);
    }

    proptest! {
        #[test]
        fn accepted_frames_are_written_back(
            frame in proptest::collection::vec(any::<u8>(), 0..=MAX_FRAME),
        ) {
            if let Ok(packet) = Packet::parse(&frame) {
                let mut out = [0; MAX_FRAME];
                prop_assert_eq!(packet.write(&mut out), Ok(frame.len()));
                prop_assert_eq!(&out[..frame.len()], &frame[..]);
                prop_assert_eq!(packet.frame_len(), frame.len());
            }
        }
    }
}
