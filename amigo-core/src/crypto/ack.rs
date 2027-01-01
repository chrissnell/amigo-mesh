//! Short hashes that stand for packets, texts and channels. All are the start of a SHA-256.

use amigo_proto::hash_input::{self, PacketIdentity};
use amigo_proto::{AckCode, ChannelHash, PacketHash, PublicKey, SharedSecret};
use sha2::{Digest, Sha256};

/// Identifies a packet, so that copies can be recognised (`src/Packet.cpp:41-50`).
///
/// The input comes from [`hash_input::packet`] or [`hash_input::multipart_ack`].
pub fn packet_hash(identity: &PacketIdentity<'_>) -> PacketHash {
    PacketHash(sha256(&identity.parts()))
}

/// Proves that a text was received.
///
/// `acknowledged` is the plaintext from the timestamp to the end of the text, as in
/// [`Text::acknowledged`](amigo_proto::Text::acknowledged). `key` is that of the **sender** of
/// the text (`src/helpers/BaseChatMesh.cpp:255,474`). Only for a signed text, from a room server,
/// it is that of the **receiver** (`src/helpers/BaseChatMesh.cpp:309`).
///
/// Attempts 0 to 3 of a text have different codes. From then on the codes repeat.
pub fn ack_code(acknowledged: &[u8], key: &PublicKey) -> AckCode {
    AckCode(sha256(&hash_input::ack(acknowledged, key)))
}

/// The byte in front of each packet of a channel (`src/helpers/BaseChatMesh.cpp:952-960`).
///
/// A key of 16 bytes has 16 zeros after it, and then only the first 16 are hashed. As in
/// MeshCore, the zeros alone decide this.
pub fn channel_hash(secret: &SharedSecret) -> ChannelHash {
    let key = match secret.0.split_last_chunk::<16>() {
        Some((short, [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])) => short,
        _ => &secret.0,
    };
    ChannelHash(sha256(&[key]))
}

/// The first `N` bytes of the hash, at most 32.
fn sha256<const N: usize>(parts: &[&[u8]]) -> [u8; N] {
    const { assert!(N <= 32) };
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part);
    }
    let mut start = [0; N];
    for (to, from) in start.iter_mut().zip(hash.finalize()) {
        *to = from;
    }
    start
}
