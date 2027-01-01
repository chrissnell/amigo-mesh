//! Control packets, which are not encrypted. The only known ones find the repeaters nearby.

use crate::bytes::Reader;
use crate::{BuildError, NodeType, ParseError, PayloadBuf, PublicKey};

/// The high four bits of a discovery request (`examples/simple_repeater/MyMesh.cpp:921`).
pub const DISCOVER_REQUEST: u8 = 0x80;
/// The high four bits of the answer (`examples/simple_repeater/MyMesh.cpp:922`).
pub const DISCOVER_RESPONSE: u8 = 0x90;

/// Any control payload (`src/Mesh.cpp:70-76`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Control<'a> {
    /// The high four bits are the subtype, the low four belong to it.
    pub first: u8,
    /// The rest.
    pub data: &'a [u8],
}

impl<'a> Control<'a> {
    /// Needs 1 byte.
    pub fn parse(payload: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(payload);
        let first = from.u8().ok_or(ParseError::Malformed)?;
        Ok(Self {
            first,
            data: from.0,
        })
    }

    /// The subtype in its place in the byte, such as [`DISCOVER_REQUEST`].
    pub const fn subtype(&self) -> u8 {
        self.first & 0xF0
    }

    /// The low four bits.
    pub const fn flags(&self) -> u8 {
        self.first & 0x0F
    }

    /// Whether it is only for nodes that hear the sender itself, and is never relayed.
    pub const fn is_zero_hop(&self) -> bool {
        self.first & 0x80 != 0
    }

    /// The payload on air (`src/Mesh.cpp:621-635`).
    pub fn to_payload(&self) -> Result<PayloadBuf, BuildError> {
        let mut out = PayloadBuf::new();
        out.extend(&[self.first])?;
        out.extend(self.data)?;
        Ok(out)
    }
}

/// Asks who is nearby (`examples/simple_repeater/MyMesh.cpp:926-941`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoverRequest {
    /// Asks for only the first 8 bytes of each key.
    pub short_key: bool,
    /// One bit for each [`NodeType`] that should answer. See [`DiscoverRequest::asks`].
    pub types: u8,
    /// Repeated in each answer.
    pub tag: u32,
    /// Asks only nodes that have changed since then, in Unix seconds.
    pub since: Option<u32>,
}

impl DiscoverRequest {
    /// Reads a control payload of this subtype. Needs 6 bytes, or 10 with `since`.
    pub fn parse(payload: &[u8]) -> Result<Self, ParseError> {
        let control = Control::parse(payload)?;
        if control.subtype() != DISCOVER_REQUEST {
            return Err(ParseError::Malformed);
        }
        let mut from = Reader(control.data);
        let mut fixed = || Some((from.u8()?, from.u32()?));
        let (types, tag) = fixed().ok_or(ParseError::Malformed)?;
        Ok(Self {
            short_key: control.flags() & 1 != 0,
            types,
            tag,
            since: from.u32(),
        })
    }

    /// Whether nodes of this type should answer.
    pub fn asks(&self, node_type: NodeType) -> bool {
        1u8.checked_shl(node_type.bits().into())
            .is_some_and(|bit| self.types & bit != 0)
    }

    /// The payload on air.
    pub fn to_payload(&self) -> Result<PayloadBuf, BuildError> {
        let mut out = PayloadBuf::new();
        out.extend(&[DISCOVER_REQUEST | u8::from(self.short_key), self.types])?;
        out.extend(&self.tag.to_le_bytes())?;
        if let Some(since) = self.since {
            out.extend(&since.to_le_bytes())?;
        }
        Ok(out)
    }
}

/// Answers a [`DiscoverRequest`] (`examples/simple_repeater/MyMesh.cpp:943-948`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoverResponse {
    /// What the answering node is.
    pub node_type: NodeType,
    /// How well it heard the request, in quarters of a dB.
    pub snr: i8,
    /// The tag of the request.
    pub tag: u32,
    /// The key of the answering node.
    pub key: DiscoveredKey,
}

/// The key in a [`DiscoverResponse`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoveredKey {
    /// All of it.
    Full(PublicKey),
    /// Its first 8 bytes.
    Short([u8; 8]),
}

impl DiscoverResponse {
    /// Reads a control payload of this subtype.
    ///
    /// Needs 14 bytes. The key is whole if there are at least 38.
    pub fn parse(payload: &[u8]) -> Result<Self, ParseError> {
        let control = Control::parse(payload)?;
        if control.subtype() != DISCOVER_RESPONSE {
            return Err(ParseError::Malformed);
        }
        let mut from = Reader(control.data);
        let mut read = || {
            let snr = i8::from_le_bytes(from.array()?);
            let tag = from.u32()?;
            let key = match from.array() {
                Some(key) => DiscoveredKey::Full(PublicKey(key)),
                None => DiscoveredKey::Short(from.array()?),
            };
            Some(Self {
                node_type: NodeType::from_bits(control.first),
                snr,
                tag,
                key,
            })
        };
        read().ok_or(ParseError::Malformed)
    }

    /// The payload on air.
    pub fn to_payload(&self) -> Result<PayloadBuf, BuildError> {
        let mut out = PayloadBuf::new();
        out.extend(&[DISCOVER_RESPONSE | self.node_type.bits()])?;
        out.extend(&self.snr.to_le_bytes())?;
        out.extend(&self.tag.to_le_bytes())?;
        match &self.key {
            DiscoveredKey::Full(key) => out.extend(&key.0)?,
            DiscoveredKey::Short(key) => out.extend(key)?,
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `src/Mesh.cpp:70,621-635`
    #[test]
    fn control_layout() {
        let view = Control::parse(&[0xA5, 1, 2]).unwrap();
        assert_eq!(
            (view.subtype(), view.flags(), view.data),
            (0xA0, 0x05, &[1, 2][..])
        );
        assert_eq!(view.to_payload().unwrap().as_slice(), [0xA5, 1, 2]);
        assert!(view.is_zero_hop());
        assert!(!Control::parse(&[0x7F]).unwrap().is_zero_hop());
    }

    #[test]
    fn empty_control_refused() {
        assert_eq!(Control::parse(&[]), Err(ParseError::Malformed));
    }

    /// `examples/simple_repeater/MyMesh.cpp:926-942`
    #[test]
    fn discover_request_layout() {
        let payload = [0x81, 0x04, 1, 0, 0, 0, 2, 0, 0, 0];
        let request = DiscoverRequest::parse(&payload).unwrap();
        let expected = DiscoverRequest {
            short_key: true,
            types: 4,
            tag: 1,
            since: Some(2),
        };
        assert_eq!(request, expected);
        assert_eq!(request.to_payload().unwrap().as_slice(), payload);
        assert!(request.asks(NodeType::REPEATER));
        assert!(!request.asks(NodeType::CHAT));
        assert!(
            !DiscoverRequest {
                types: 0xFF,
                ..request
            }
            .asks(NodeType::from_bits(8))
        );

        for len in 6..10 {
            assert_eq!(DiscoverRequest::parse(&payload[..len]).unwrap().since, None);
        }
        let short = DiscoverRequest {
            since: None,
            ..request
        };
        assert_eq!(short.to_payload().unwrap().as_slice(), &payload[..6]);
        assert_eq!(
            DiscoverRequest::parse(&payload[..5]),
            Err(ParseError::Malformed)
        );
        assert_eq!(
            DiscoverRequest::parse(&[0x90; 10]),
            Err(ParseError::Malformed)
        );
    }

    /// `examples/simple_repeater/MyMesh.cpp:943-961`
    #[test]
    fn discover_response_layout() {
        let mut payload = [7; 38];
        payload[..6].copy_from_slice(&[0x92, 0xF8, 1, 0, 0, 0]);
        let response = DiscoverResponse::parse(&payload).unwrap();
        assert_eq!(
            (response.node_type, response.snr, response.tag),
            (NodeType::REPEATER, -8, 1)
        );
        assert_eq!(response.key, DiscoveredKey::Full(PublicKey([7; 32])));
        assert_eq!(response.to_payload().unwrap().as_slice(), payload);

        let response = DiscoverResponse::parse(&payload[..14]).unwrap();
        assert_eq!(response.key, DiscoveredKey::Short([7; 8]));
        assert_eq!(response.to_payload().unwrap().as_slice(), &payload[..14]);
        assert_eq!(
            DiscoverResponse::parse(&payload[..37]).unwrap().key,
            response.key
        );
        assert_eq!(
            DiscoverResponse::parse(&payload[..13]),
            Err(ParseError::Malformed)
        );
        assert_eq!(
            DiscoverResponse::parse(&[0x80; 38]),
            Err(ParseError::Malformed)
        );
    }
}
