//! Which bytes go into each hash and signature. The hashing itself is done elsewhere.
//!
//! The functions return slices to be hashed one after the other.

use crate::advert::MAX_ADVERT_DATA;
use crate::{Buf, BuildError, Multipart, Packet, PathLen, PayloadType, PublicKey};

/// What identifies a packet: the first 8 bytes of SHA-256 over these parts
/// (`src/Packet.cpp:41-50`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketIdentity<'a> {
    payload_type: [u8; 1],
    /// Only for a trace, which may pass the same node again on its way back.
    trace_path_len: Option<[u8; 2]>,
    payload: &'a [u8],
}

impl<'a> PacketIdentity<'a> {
    /// The parts to hash, in order. The second is empty except for a trace.
    pub fn parts(&self) -> [&[u8]; 3] {
        let path_len = self.trace_path_len.as_ref().map_or(&[][..], |len| len);
        [&self.payload_type, path_len, self.payload]
    }

    fn new(payload_type: PayloadType, path_len: PathLen, payload: &'a [u8]) -> Self {
        let trace_path_len = (payload_type == PayloadType::Trace)
            .then(|| u16::from(path_len.to_byte()).to_le_bytes());
        Self {
            payload_type: [payload_type.bits()],
            trace_path_len,
            payload,
        }
    }
}

/// What identifies this packet. The route is not part of it, so copies that arrive on different
/// ways count as one.
pub fn packet<'a>(packet: &Packet<'a>) -> PacketIdentity<'a> {
    PacketIdentity::new(packet.payload_type, packet.path.path_len(), packet.payload)
}

/// What identifies an acknowledgement inside a multipart packet: the type of the multipart
/// packet, and the payload without its first byte (`src/Mesh.cpp:306-313`).
///
/// So copies count as one even though each has another number of packets to come. The plain
/// acknowledgement has another type, and does not count as a copy. `None` if the packet is not a
/// multipart one or holds no acknowledgement.
pub fn multipart_ack<'a>(packet: &Packet<'a>) -> Option<PacketIdentity<'a>> {
    if packet.payload_type != PayloadType::Multipart {
        return None;
    }
    let multipart = Multipart::parse(packet.payload).ok()?;
    multipart.ack()?;
    Some(PacketIdentity::new(
        packet.payload_type,
        packet.path.path_len(),
        multipart.inner,
    ))
}

/// What a region's transport code covers: the payload type and the payload. The code is the first
/// 2 bytes of their HMAC-SHA256 (`src/helpers/TransportKeyStore.cpp:4-18`).
///
/// Unlike in [`packet`], there is no path length for a trace, because a trace is never flooded.
pub fn transport_code<'a>(payload_type: PayloadType, payload: &'a [u8]) -> PacketIdentity<'a> {
    PacketIdentity {
        payload_type: [payload_type.bits()],
        trace_path_len: None,
        payload,
    }
}

/// What an acknowledgement proves: the first 4 bytes of SHA-256 over these parts.
///
/// `acknowledged` comes from [`crate::Text::acknowledged`], or is the plaintext that we built, up
/// to the end of the text. `key` is that of the **sender** of the text
/// (`src/helpers/BaseChatMesh.cpp:255,474`), but for a signed text from a room server it is that
/// of the **receiver** (`src/helpers/BaseChatMesh.cpp:309`).
pub fn ack<'a>(acknowledged: &'a [u8], key: &'a PublicKey) -> [&'a [u8]; 2] {
    [acknowledged, &key.0]
}

/// The message that an advert's signature covers, in one piece (`src/Mesh.cpp:274-280,427-434`).
///
/// More than 32 bytes of data are [`BuildError::TooLarge`].
pub fn advert_message(
    key: &PublicKey,
    timestamp: u32,
    app_data: &[u8],
) -> Result<Buf<{ 32 + 4 + MAX_ADVERT_DATA }>, BuildError> {
    let mut message = Buf::from_slice(&key.0)?;
    message.extend(&timestamp.to_le_bytes())?;
    message.extend(app_data)?;
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `src/Packet.cpp:41-50`
    #[test]
    fn packet_identity_leaves_out_the_route() {
        let flood = Packet::parse(&[0x09, 0x02, 1, 2, 7, 8]).unwrap();
        let direct = Packet::parse(&[0x0B, 1, 2, 3, 4, 0x00, 7, 8]).unwrap();
        assert_eq!(packet(&flood), packet(&direct));
        assert_eq!(packet(&flood).parts(), [&[2][..], &[], &[7, 8]]);
    }

    /// `src/Packet.cpp:45-47`: `path_len` is a 16-bit number there.
    #[test]
    fn trace_identity_has_the_path_length() {
        let trace = Packet::parse(&[0x26, 0x02, 1, 2, 7]).unwrap();
        assert_eq!(packet(&trace).parts(), [&[9][..], &[2, 0], &[7]]);
        assert_eq!(
            transport_code(PayloadType::Trace, &[7]).parts(),
            [&[9][..], &[], &[7]]
        );
    }

    /// `src/Mesh.cpp:306-313,365-371`
    #[test]
    fn multipart_ack_identity_skips_first_byte() {
        let of = |frame| multipart_ack(&Packet::parse(frame).unwrap());
        let frames: [&'static [u8]; 2] = [
            &[0x2A, 0, 0x13, 1, 2, 3, 4, 5, 6],
            &[0x2A, 0, 0x03, 1, 2, 3, 4, 5, 6],
        ];
        assert_eq!(of(frames[0]), of(frames[1]));
        assert_eq!(
            of(frames[0]).unwrap().parts(),
            [&[10][..], &[], &[1, 2, 3, 4, 5, 6]]
        );
        // Not an acknowledgement, too short for one, and not multipart.
        assert_eq!(of(&[0x2A, 0, 0x12, 1, 2, 3, 4]), None);
        assert_eq!(of(&[0x2A, 0, 0x13, 1, 2, 3]), None);
        assert_eq!(of(&[0x0E, 0, 0x13, 1, 2, 3, 4]), None);
    }

    /// `src/helpers/TransportKeyStore.cpp:8-10`
    #[test]
    fn transport_code_covers_type_and_payload() {
        let input = transport_code(PayloadType::Advert, &[1, 2]);
        assert_eq!(input.parts(), [&[4][..], &[], &[1, 2]]);
    }

    /// `src/helpers/BaseChatMesh.cpp:255,309,474`
    #[test]
    fn ack_covers_text_and_key() {
        let key = PublicKey([9; 32]);
        let plain = b"\x01\0\0\0\0hi\0\x05\0\0";
        let text = crate::Text::parse(plain).unwrap();
        assert_eq!(ack(text.acknowledged(), &key), [&plain[..7], &[9; 32]]);
    }

    /// `src/Mesh.cpp:274-280`
    #[test]
    fn advert_message_layout() {
        let message = advert_message(&PublicKey([9; 32]), 0x0403_0201, &[5, 6]).unwrap();
        assert_eq!(message.as_slice()[..32], [9; 32]);
        assert_eq!(message.as_slice()[32..], [1, 2, 3, 4, 5, 6]);
        assert!(advert_message(&PublicKey([9; 32]), 0, &[0; 32]).is_ok());
        assert_eq!(
            advert_message(&PublicKey([9; 32]), 0, &[0; 33]),
            Err(BuildError::TooLarge)
        );
    }
}
