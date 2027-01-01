//! The first byte of every packet (`src/Packet.h:8-12`).

use crate::ParseError;

/// Bits 0 and 1 of the header: how a packet travels (`src/Packet.h:14-17`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum RouteType {
    /// A flood that carries two transport codes.
    TransportFlood = 0,
    /// Relayed by every node that allows it. The path grows on the way.
    Flood = 1,
    /// Follows a given path, which shrinks on the way.
    Direct = 2,
    /// Like `Direct`, with two transport codes.
    TransportDirect = 3,
}

/// Bits 2 to 5 of the header: what the payload is (`src/Packet.h:19-32`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum PayloadType {
    /// A request to a node that knows us.
    Req = 0,
    /// The answer to a request.
    Response = 1,
    /// A text to one node.
    TxtMsg = 2,
    /// An acknowledgement.
    Ack = 3,
    /// A node announces itself.
    Advert = 4,
    /// A text to a channel.
    GrpTxt = 5,
    /// Data to a channel.
    GrpData = 6,
    /// A request that carries the sender's whole key, such as a login.
    AnonReq = 7,
    /// Tells a node which path leads to the sender.
    Path = 8,
    /// Collects the signal strength at each hop of a route.
    Trace = 9,
    /// One of a set of packets.
    Multipart = 10,
    /// Control data, such as neighbour discovery. Not encrypted.
    Control = 11,
    /// Not assigned.
    Reserved12 = 12,
    /// Not assigned.
    Reserved13 = 13,
    /// Not assigned.
    Reserved14 = 14,
    /// Any bytes, for applications.
    RawCustom = 15,
}

impl PayloadType {
    /// The type for the low four bits. The high four are ignored.
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0x0F {
            0 => Self::Req,
            1 => Self::Response,
            2 => Self::TxtMsg,
            3 => Self::Ack,
            4 => Self::Advert,
            5 => Self::GrpTxt,
            6 => Self::GrpData,
            7 => Self::AnonReq,
            8 => Self::Path,
            9 => Self::Trace,
            10 => Self::Multipart,
            11 => Self::Control,
            12 => Self::Reserved12,
            13 => Self::Reserved13,
            14 => Self::Reserved14,
            _ => Self::RawCustom,
        }
    }

    /// The number, 0 to 15.
    pub const fn bits(self) -> u8 {
        self as u8
    }

    /// Whether the number is not assigned. Direct packets of such a type are still relayed.
    pub const fn is_reserved(self) -> bool {
        matches!(self, Self::Reserved12 | Self::Reserved13 | Self::Reserved14)
    }
}

/// The header of a packet of the first version, the only one there is so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Header {
    /// How the packet travels.
    pub route: RouteType,
    /// What the payload is.
    pub payload_type: PayloadType,
}

impl Header {
    /// Splits the byte. A version other than 0 in bits 6 and 7 is refused (`src/Dispatcher.cpp:153`).
    pub const fn parse(byte: u8) -> Result<Self, ParseError> {
        if byte >> 6 != 0 {
            return Err(ParseError::Version);
        }
        let route = match byte & 0x03 {
            0 => RouteType::TransportFlood,
            1 => RouteType::Flood,
            2 => RouteType::Direct,
            _ => RouteType::TransportDirect,
        };
        Ok(Self {
            route,
            payload_type: PayloadType::from_bits(byte >> 2),
        })
    }

    /// The byte on air.
    pub const fn to_byte(self) -> u8 {
        self.payload_type.bits() << 2 | self.route as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `src/Packet.h:8-12`
    #[test]
    fn header_round_trip() {
        for byte in 0..=255 {
            match Header::parse(byte) {
                Ok(header) => {
                    assert!(byte < 0x40);
                    assert_eq!(header.to_byte(), byte);
                    assert_eq!(header.route as u8, byte & 3);
                    assert_eq!(header.payload_type.bits(), byte >> 2);
                }
                Err(error) => {
                    assert!(byte >= 0x40);
                    assert_eq!(error, ParseError::Version);
                }
            }
        }
    }

    /// `src/Packet.h:14-17`
    #[test]
    fn route_numbers() {
        let route = |byte| Header::parse(byte).unwrap().route;
        assert_eq!(route(0), RouteType::TransportFlood);
        assert_eq!(route(1), RouteType::Flood);
        assert_eq!(route(2), RouteType::Direct);
        assert_eq!(route(3), RouteType::TransportDirect);
    }

    /// `src/Packet.h:19-32`
    #[test]
    fn payload_type_numbers() {
        use PayloadType::*;
        let types = [
            Req, Response, TxtMsg, Ack, Advert, GrpTxt, GrpData, AnonReq, Path, Trace, Multipart,
            Control, Reserved12, Reserved13, Reserved14, RawCustom,
        ];
        for (number, kind) in (0..).zip(types) {
            assert_eq!(kind.bits(), number);
            assert_eq!(PayloadType::from_bits(number | 0xF0), kind);
            assert_eq!(kind.is_reserved(), (12..=14).contains(&number));
        }
    }
}
