//! Keys, signatures and shared secrets, compared with MeshCore's own code.

use amigo_core::IdentityKeys;
use amigo_core::crypto::{KeyError, verify};
use amigo_proto::{NodeHash, PublicKey, Signature};
use amigo_stock::{Functions, Version};
use curve25519_dalek::constants::EIGHT_TORSION;
use curve25519_dalek::edwards::CompressedEdwardsY;
use proptest::prelude::*;
use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::{Rng, SeedableRng};

/// The order of the base point, lowest byte first.
const GROUP_ORDER: [u8; 32] = [
    0xED, 0xD3, 0xF5, 0x5C, 0x1A, 0x63, 0x12, 0x58, 0xD6, 0x9C, 0xF7, 0xA2, 0xDE, 0xF9, 0xDE, 0x14,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
];

fn stock() -> Functions {
    Functions::open(Version::Current).unwrap()
}

fn rng(seed: u64) -> ChaCha20Rng {
    ChaCha20Rng::seed_from_u64(seed)
}

fn new_keys(rng: &mut ChaCha20Rng) -> IdentityKeys {
    (0..64)
        .find_map(|_| IdentityKeys::try_create(rng, None))
        .unwrap()
}

/// The key pair that stock makes from the numbers that `try_create` takes next.
fn stock_pair(stock: &Functions, rng: &ChaCha20Rng) -> amigo_stock::KeyPair {
    let mut seed = [0; 32];
    rng.clone().fill_bytes(&mut seed);
    stock.key_pair(&seed)
}

/// Also shows that the public key in use is the one of the private key.
#[test]
fn created_keys_signatures_and_secrets_match_stock() {
    let (stock, mut rng) = (stock(), rng(1));
    let other = new_keys(&mut rng);
    for n in 0..=255_u8 {
        let pair = stock_pair(&stock, &rng);
        let Some(keys) = IdentityKeys::try_create(&mut rng, None) else {
            assert!(matches!(pair.public[0], 0x00 | 0xFF));
            continue;
        };
        assert_eq!(*keys.reveal_private(), pair.private);
        assert_eq!(keys.public().0, pair.public);
        assert!(stock.key_valid(keys.reveal_private()));

        let secret = keys.exchange(other.public()).unwrap();
        assert_eq!(
            secret.0,
            stock.shared_secret(&pair.private, &other.public().0)
        );

        let message = vec![n; usize::from(n)];
        let signature = keys.sign(&[&message]);
        assert_eq!(signature.0, stock.sign(&pair.private, &message));
        assert!(stock.verify(&pair.public, &message, &signature.0));
        assert!(verify(keys.public(), &[&message], &signature));
    }
}

#[test]
fn parts_of_a_message_count_as_one_piece() {
    let keys = new_keys(&mut rng(2));
    let whole = keys.sign(&[b"one message"]);
    assert_eq!(keys.sign(&[b"one", b"", b" message"]), whole);
    assert!(verify(keys.public(), &[b"one mess", b"age"], &whole));
    assert!(!verify(keys.public(), &[b"one mess"], &whole));
    assert!(!verify(keys.public(), &[], &whole));
}

#[test]
fn try_create_refuses_reserved_keys() {
    let (stock, mut rng) = (stock(), rng(3));
    let mut refused = [0; 2];
    for _ in 0..2000 {
        let first = stock_pair(&stock, &rng).public[0];
        let made = IdentityKeys::try_create(&mut rng, None);
        assert_eq!(made.is_none(), matches!(first, 0x00 | 0xFF));
        match first {
            0x00 => refused[0] += 1,
            0xFF => refused[1] += 1,
            _ => {}
        }
    }
    assert!(refused.iter().all(|&n| n > 0), "{refused:?}");
}

#[test]
fn try_create_avoids_other_identity() {
    let start = rng(4);
    let keys = new_keys(&mut start.clone());
    let same = keys.public().node_hash();
    let other = NodeHash([same.0[0] ^ 1]);
    assert_eq!(
        IdentityKeys::try_create(&mut start.clone(), Some(other)),
        Some(keys)
    );
    assert_eq!(
        IdentityKeys::try_create(&mut start.clone(), Some(same)),
        None
    );
}

#[test]
fn import_restores_a_saved_key() {
    let keys = new_keys(&mut rng(5));
    let loaded = IdentityKeys::from_private(keys.reveal_private()).unwrap();
    assert_eq!(loaded, keys);
}

#[test]
fn import_refuses_unclamped() {
    let good = *new_keys(&mut rng(6)).reveal_private();
    for (byte, bit) in [(0, 0), (0, 1), (0, 2), (31, 6), (31, 7)] {
        let mut private = good;
        private[byte] ^= 1 << bit;
        assert_eq!(
            IdentityKeys::from_private(&private),
            Err(KeyError::NotClamped),
            "byte {byte}, bit {bit}"
        );
    }
    // The second half has no rules.
    let mut private = good;
    private[32] ^= 1;
    private[63] ^= 0x80;
    assert!(IdentityKeys::from_private(&private).is_ok());
}

#[test]
fn import_refuses_reserved() {
    let (stock, mut rng) = (stock(), rng(7));
    for reserved in [0x00, 0xFF] {
        let pair = loop {
            let mut seed = [0; 32];
            rng.fill_bytes(&mut seed);
            let pair = stock.key_pair(&seed);
            if pair.public[0] == reserved {
                break pair;
            }
        };
        assert!(!stock.key_valid(&pair.private));
        assert_eq!(
            IdentityKeys::from_private(&pair.private),
            Err(KeyError::Reserved)
        );
    }
}

/// Such a key has a part of small order. A clamped scalar removes that part, because it is a
/// multiple of 8. The scalar reduced for signing is not.
#[test]
fn exchange_uses_raw_scalar() {
    let (stock, mut rng) = (stock(), rng(8));
    for _ in 0..10 {
        let (ours, theirs) = (new_keys(&mut rng), new_keys(&mut rng));
        let plain = ours.exchange(theirs.public()).unwrap();
        assert_eq!(theirs.exchange(ours.public()).unwrap(), plain);
        let point = CompressedEdwardsY(theirs.public().0).decompress().unwrap();
        for small in EIGHT_TORSION {
            let other = PublicKey((point + small).compress().0);
            let secret = ours.exchange(&other).unwrap();
            assert_eq!(
                secret.0,
                stock.shared_secret(ours.reveal_private(), &other.0)
            );
            assert_eq!(secret, plain);
        }
    }
}

#[test]
fn exchange_refuses_zero_secret() {
    let (stock, keys) = (stock(), new_keys(&mut rng(9)));
    for small in EIGHT_TORSION {
        let other = PublicKey(small.compress().0);
        assert_eq!(
            stock.shared_secret(keys.reveal_private(), &other.0),
            [0; 32]
        );
        assert_eq!(keys.exchange(&other), Err(KeyError::ZeroSecret));
    }
}

#[test]
fn exchange_refuses_non_point() {
    let keys = new_keys(&mut rng(10));
    let mut other = [0; 32];
    other[0] = 2;
    assert_eq!(keys.exchange(&PublicKey(other)), Err(KeyError::BadKey));
    assert!(!verify(
        &PublicKey(other),
        &[b"text"],
        &keys.sign(&[b"text"])
    ));
}

/// Other nodes' keys may start with `00` or `FF`.
#[test]
fn reserved_keys_of_others_work() {
    let (stock, mut rng) = (stock(), rng(11));
    let keys = new_keys(&mut rng);
    let other = loop {
        let mut seed = [0; 32];
        rng.fill_bytes(&mut seed);
        let pair = stock.key_pair(&seed);
        if matches!(pair.public[0], 0x00 | 0xFF) {
            break pair;
        }
    };
    let secret = keys.exchange(&PublicKey(other.public)).unwrap();
    assert_eq!(
        secret.0,
        stock.shared_secret(&other.private, &keys.public().0)
    );
    let signature = Signature(stock.sign(&other.private, b"text"));
    assert!(verify(&PublicKey(other.public), &[b"text"], &signature));
}

#[test]
fn verify_refuses_high_s() {
    let (stock, keys) = (stock(), new_keys(&mut rng(12)));
    let good = keys.sign(&[b"text"]);
    let mut high = good;
    let mut carry = 0;
    for (byte, order) in high.0[32..].iter_mut().zip(GROUP_ORDER) {
        let sum = u16::from(*byte) + u16::from(order) + carry;
        *byte = sum as u8;
        carry = sum >> 8;
    }
    assert_eq!(carry, 0);
    assert!(stock.verify(&keys.public().0, b"text", &high.0));
    assert!(!verify(keys.public(), &[b"text"], &high));
    assert!(verify(keys.public(), &[b"text"], &good));
}

/// MeshCore multiplies with the low 255 bits only (`Ed25519.cpp:370` in arduinolibs), so it takes
/// a second form of every signature. It is above the group order, and we refuse it.
#[test]
fn verify_refuses_top_bit() {
    let (stock, keys) = (stock(), new_keys(&mut rng(13)));
    let mut signature = keys.sign(&[b"text"]);
    signature.0[63] |= 0x80;
    assert!(stock.verify(&keys.public().0, b"text", &signature.0));
    assert!(!verify(keys.public(), &[b"text"], &signature));
}

#[test]
fn errors_say_what_is_wrong() {
    assert_eq!(
        KeyError::Reserved.to_string(),
        "the public key starts with 00 or FF"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Any bytes: no panic, and the same answer as stock for everything that we accept.
    #[test]
    fn any_key_is_like_stock_or_refused(
        seed: u64,
        other: [u8; 32],
        private_start: [u8; 32],
        private_end: [u8; 32],
    ) {
        let (stock, keys) = (stock(), new_keys(&mut rng(seed)));
        match keys.exchange(&PublicKey(other)) {
            Ok(secret) => {
                prop_assert_eq!(secret.0, stock.shared_secret(keys.reveal_private(), &other));
            }
            Err(error) => prop_assert_eq!(error, KeyError::BadKey),
        }
        let mut private = [0; 64];
        private[..32].copy_from_slice(&private_start);
        private[32..].copy_from_slice(&private_end);
        private[0] &= 0xF8;
        private[31] = private[31] & 0x3F | 0x40;
        match IdentityKeys::from_private(&private) {
            Ok(keys) => {
                prop_assert!(stock.key_valid(&private));
                prop_assert_eq!(keys.public().0, stock.public_key(&private));
            }
            Err(error) => {
                prop_assert_eq!(error, KeyError::Reserved);
                prop_assert!(!stock.key_valid(&private));
            }
        }
    }

    /// Stock refuses them too, except for the top bit, which it ignores.
    #[test]
    fn changed_signatures_are_refused(seed: u64, at in 0_usize..64, bit in 0_u32..8) {
        let (stock, keys) = (stock(), new_keys(&mut rng(seed)));
        let mut signature = keys.sign(&[b"text"]);
        signature.0[at] ^= 1 << bit;
        prop_assert!(!verify(keys.public(), &[b"text"], &signature));
        prop_assert_eq!(
            stock.verify(&keys.public().0, b"text", &signature.0),
            (at, bit) == (63, 7)
        );
    }
}
