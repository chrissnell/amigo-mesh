//! Encryption, short hashes and acknowledgements, compared with MeshCore's own code.

use amigo_core::IdentityKeys;
use amigo_core::crypto::{Opened, ack_code, channel_hash, open, packet_hash, seal};
use amigo_proto::{BuildError, Packet, PlainBuf, Sealed, SharedSecret, Text, build, hash_input};
use amigo_stock::{Functions, Version};
use proptest::prelude::*;

const SECRET: SharedSecret = SharedSecret(*b"first half, AES.second half, MAC");
const PUBLIC_CHANNEL: [u8; 16] = [
    0x8B, 0x33, 0x87, 0xE9, 0xC5, 0xCD, 0xEA, 0x6A, 0xC9, 0xE5, 0xED, 0xBA, 0xA1, 0x15, 0xCD, 0x72,
];

fn stock() -> Functions {
    Functions::open(Version::Current).unwrap()
}

fn keys(stock: &Functions, seed: u8) -> IdentityKeys {
    IdentityKeys::from_private(&stock.key_pair(&[seed; 32]).private).unwrap()
}

fn short_key(key: [u8; 16]) -> SharedSecret {
    let mut secret = [0; 32];
    secret[..16].copy_from_slice(&key);
    SharedSecret(secret)
}

/// As on air: the check, then the ciphertext.
fn joined(sealed: &Sealed<'_>) -> Vec<u8> {
    [&sealed.mac, sealed.ciphertext].concat()
}

#[test]
fn seal_exact_block_has_no_padding() {
    let mut out = PlainBuf::new();
    for (len, sealed_len) in [(1, 16), (15, 16), (16, 16), (17, 32), (32, 32), (176, 176)] {
        let plain = vec![7; len];
        let sealed = seal(&SECRET, &plain, &mut out).unwrap();
        assert_eq!(sealed.ciphertext.len(), sealed_len);
        assert_eq!(joined(&sealed), stock().seal(&SECRET.0, &plain));

        let mut opened = PlainBuf::new();
        let Opened::Plain(padded) = open(&SECRET, &sealed, &mut opened) else {
            panic!("did not open");
        };
        assert_eq!(padded[..len], plain);
        assert_eq!(padded[len..], vec![0; sealed_len - len]);
    }
}

#[test]
fn seal_refuses_what_fits_no_packet() {
    let mut out = PlainBuf::new();
    assert_eq!(
        seal(&SECRET, &[0; 177], &mut out),
        Err(BuildError::TooLarge)
    );
}

#[test]
fn open_refuses_unaligned() {
    let (stock, mut out) = (stock(), PlainBuf::new());
    for len in (1..176).filter(|len| len % 16 != 0) {
        // The check is right, so only the length is wrong.
        let ciphertext = vec![5; len];
        let mac = hmac_start(&SECRET, &ciphertext);
        let sealed = Sealed {
            mac,
            ciphertext: &ciphertext,
        };
        assert_eq!(open(&SECRET, &sealed, &mut out), Opened::BadLength);
        assert_eq!(stock.open_sealed(&SECRET.0, &joined(&sealed)), None);
    }
}

fn hmac_start(secret: &SharedSecret, data: &[u8]) -> [u8; 2] {
    use hmac::{Hmac, KeyInit, Mac};
    let mac = Hmac::<sha2::Sha256>::new_from_slice(&secret.0).unwrap();
    let bytes = mac.chain_update(data).finalize().into_bytes();
    [bytes[0], bytes[1]]
}

/// Only the check, with no ciphertext. Longer than any packet is refused too.
#[test]
fn open_refuses_two_bytes() {
    for ciphertext in [&[][..], &[0; 192]] {
        let sealed = Sealed {
            mac: hmac_start(&SECRET, ciphertext),
            ciphertext,
        };
        let mut out = PlainBuf::new();
        assert_eq!(open(&SECRET, &sealed, &mut out), Opened::BadLength);
    }
}

/// Each half of the secret has its own use, and the check covers every byte.
#[test]
fn open_needs_the_whole_check() {
    let (mut buffer, mut out) = (PlainBuf::new(), PlainBuf::new());
    let sealed = seal(&SECRET, b"text", &mut buffer).unwrap();
    for bit in 0..16 {
        let mut mac = sealed.mac;
        mac[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(
            open(&SECRET, &Sealed { mac, ..sealed }, &mut out),
            Opened::BadCheck
        );
        assert!(out.is_empty());
    }
    let mut other = SECRET;
    other.0[31] ^= 1;
    assert_eq!(open(&other, &sealed, &mut out), Opened::BadCheck);
}

#[test]
fn sixteen_byte_channel_key() {
    let stock = stock();
    let short = short_key(*b"sixteen byte key");
    let mut long = short.clone();
    long.0[31] = 1;
    for secret in [&short, &long] {
        assert_eq!(channel_hash(secret).0, [stock.channel_hash(&secret.0)]);
        let mut out = PlainBuf::new();
        let sealed = seal(secret, b"text", &mut out).unwrap();
        assert_eq!(joined(&sealed), stock.seal(&secret.0, b"text"));
    }
    assert_ne!(channel_hash(&short), channel_hash(&long));
}

#[test]
fn public_channel_hash_is_11() {
    assert_eq!(channel_hash(&short_key(PUBLIC_CHANNEL)).0, [0x11]);
}

/// From attempt 4 on, the codes repeat, and only the fifth byte on air differs.
#[test]
fn ack_attempts_differ() {
    let stock = stock();
    let (ours, theirs) = (keys(&stock, 1), keys(&stock, 2));
    let code = |attempt| {
        let plain = build::text(1_800_000_000, attempt, b"hello").unwrap();
        let text = Text::parse(plain.as_slice()).unwrap();
        assert_eq!(text.ack_extra(), if attempt < 4 { 0 } else { attempt });
        let code = ack_code(text.acknowledged(), ours.public());
        let expected = stock.expected_ack(
            ours.reveal_private(),
            &theirs.public().0,
            1_800_000_000,
            attempt,
            "hello",
        );
        assert_eq!(Some(code.0), expected);
        code
    };
    let first: Vec<_> = (0..4).map(code).collect();
    for (n, one) in first.iter().enumerate() {
        assert!(!first[..n].contains(one));
    }
    assert_eq!(first, (4..8).map(code).collect::<Vec<_>>());
}

#[test]
fn ack_signed_uses_receiver_key() {
    let stock = stock();
    let (room, reader) = (keys(&stock, 1), keys(&stock, 2));
    let plain = build::signed_text(1_800_000_000, 0, [1, 2, 3, 4], b"a post").unwrap();
    let acknowledged = Text::parse(plain.as_slice()).unwrap().acknowledged();
    let code = ack_code(acknowledged, reader.public());
    let sent = stock.text_ack(reader.reveal_private(), &room.public().0, plain.as_slice());
    assert_eq!(sent, code.0);
    assert_ne!(code, ack_code(acknowledged, room.public()));
}

/// A trace passes the same node twice, with another path length. Nothing else may count twice.
#[test]
fn packet_hash_counts_the_path_only_for_a_trace() {
    let hash = |frame: &[u8]| packet_hash(&hash_input::packet(&Packet::parse(frame).unwrap()));
    assert_eq!(hash(&[0x11, 0, 7, 8]), hash(&[0x11, 2, 1, 2, 7, 8]));
    let trace = [&[0x26, 0][..], &[1, 0, 0, 0, 2, 0, 0, 0, 0, 9]].concat();
    let mut later = trace.clone();
    later[1] = 1;
    later.insert(2, 40);
    assert_ne!(hash(&trace), hash(&later));
}

#[test]
fn debug_prints_no_secret() {
    let keys = keys(&stock(), 1);
    let secret = keys.exchange(keys.public()).unwrap();
    let opened = Opened::Plain(&[0xAB; 16]);
    assert_eq!(
        format!("{keys:?} {secret:?} {opened:?}"),
        format!(
            "IdentityKeys({}, ..) SharedSecret(..) Plain(16 bytes)",
            keys.public()
        )
    );
}

proptest! {
    #[test]
    fn sealing_is_like_stock(secret: [u8; 32], plain in proptest::collection::vec(any::<u8>(), 0..=176)) {
        let mut out = PlainBuf::new();
        let sealed = seal(&SharedSecret(secret), &plain, &mut out).unwrap();
        prop_assert_eq!(joined(&sealed), stock().seal(&secret, &plain));
    }

    #[test]
    fn opening_is_like_stock(
        secret: [u8; 32],
        ciphertext in proptest::collection::vec(any::<u8>(), 1..=182),
        mac: [u8; 2],
        right: bool,
    ) {
        let secret = SharedSecret(secret);
        let mac = if right { hmac_start(&secret, &ciphertext) } else { mac };
        let sealed = Sealed { mac, ciphertext: &ciphertext };
        let mut out = PlainBuf::new();
        let ours = match open(&secret, &sealed, &mut out) {
            Opened::Plain(plain) => Some(plain.to_vec()),
            Opened::BadCheck | Opened::BadLength => None,
        };
        prop_assert_eq!(ours, stock().open_sealed(&secret.0, &joined(&sealed)));
    }
}
