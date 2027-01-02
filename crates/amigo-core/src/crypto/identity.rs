//! Key pairs, signatures and shared secrets.
//!
//! On the chip, one public-key operation takes about 10 to 40 ms. Each function here says whether
//! it does one. None does more.

use core::fmt;

use amigo_proto::{NodeHash, PublicKey, SharedSecret, Signature};
use curve25519_dalek::edwards::CompressedEdwardsY;
use curve25519_dalek::scalar::clamp_integer;
use ed25519_dalek::VerifyingKey;
use ed25519_dalek::hazmat::{ExpandedSecretKey, raw_sign_byupdate};
use rand_chacha::rand_core::CryptoRng;
use sha2::{Digest, Sha512};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::types::IdentityKeys;

/// Why a key was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyError {
    /// The private key has bits set that a clamped key does not have, or the other way round.
    /// MeshCore signs with such a key as it is, but clamps it for shared secrets, so the two
    /// would belong to different public keys.
    NotClamped,
    /// The public key starts with `00` or `FF`. Our own keys may not.
    Reserved,
    /// The other node's public key is not a point on the curve.
    BadKey,
    /// The shared secret is zero, so everyone knows it. The other node's key has a small order.
    ZeroSecret,
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotClamped => "the private key is not clamped",
            Self::Reserved => "the public key starts with 00 or FF",
            Self::BadKey => "the public key is not a point on the curve",
            Self::ZeroSecret => "the shared secret is zero",
        })
    }
}

impl core::error::Error for KeyError {}

/// No function takes a public key from the caller, because a signature made with the wrong one
/// can give away the private key. To check a stored public key, compare it with
/// [`public`](Self::public).
impl IdentityKeys {
    /// Makes one new key. `None` if its public key starts with `00` or `FF`, or with `avoid`, the
    /// first byte of this device's other identity. Then try again, but not without a limit: about
    /// 1 key in 85 is refused, so many failures in a row mean that `rng` is broken.
    ///
    /// The key is only as secret as the seed of `rng`.
    ///
    /// Does one public-key operation.
    #[allow(
        clippy::disallowed_methods,
        reason = "callers of this are checked themselves"
    )]
    pub fn try_create(rng: &mut impl CryptoRng, avoid: Option<NodeHash>) -> Option<Self> {
        let mut seed = Zeroizing::new([0; 32]);
        rng.fill_bytes(seed.as_mut_slice());
        let keys = Self::from_private(&private_from_seed(&seed)).ok()?;
        (Some(keys.public.node_hash()) != avoid).then_some(keys)
    }

    /// Takes a private key in MeshCore's form: the clamped scalar, then the 32 bytes from which
    /// the nonces of signatures are made. The public key is calculated.
    ///
    /// Does one public-key operation.
    pub fn from_private(raw: &[u8; 64]) -> Result<Self, KeyError> {
        let [first, .., last] = scalar_bytes(raw);
        if first & 0x07 != 0 || last & 0xC0 != 0x40 {
            return Err(KeyError::NotClamped);
        }
        let public = VerifyingKey::from(&ExpandedSecretKey::from_bytes(raw)).to_bytes();
        if let [0x00 | 0xFF, ..] = public {
            return Err(KeyError::Reserved);
        }
        Ok(Self {
            private: *raw,
            public: PublicKey(public),
        })
    }

    /// Signs the parts of a message as if they were one piece (`lib/ed25519/sign.c:14-30`).
    /// The same message always gets the same signature.
    ///
    /// Does one public-key operation.
    pub fn sign(&self, message: &[&[u8]]) -> Signature {
        let private = ExpandedSecretKey::from_bytes(&self.private);
        // Ours is always a point. If it were not, the right one costs a second operation.
        let public = VerifyingKey::from_bytes(&self.public.0).unwrap_or_else(|_| (&private).into());
        let hash_message = |hash: &mut Sha512| {
            message.iter().for_each(|part| hash.update(part));
            Ok(())
        };
        raw_sign_byupdate(&private, hash_message, &public)
            .map(|signature| Signature(signature.to_bytes()))
            // Only `hash_message` can fail, and it does not.
            .unwrap_or(Signature([0; 64]))
    }

    /// The secret shared with another node (`lib/ed25519/key_exchange.c:20-78`). Both sides get
    /// the same one. It is the same each time, so keep it for nodes that are heard often.
    ///
    /// Does one public-key operation.
    pub fn exchange(&self, other: &PublicKey) -> Result<SharedSecret, KeyError> {
        let point = CompressedEdwardsY(other.0)
            .decompress()
            .ok_or(KeyError::BadKey)?;
        // Not with the scalar for signing. That one is reduced by the group order, and gives
        // another result if the other key has a part of small order.
        let scalar = Zeroizing::new(scalar_bytes(&self.private));
        let shared = Zeroizing::new(point.to_montgomery().mul_clamped(*scalar));
        if shared.0 == [0; 32] {
            return Err(KeyError::ZeroSecret);
        }
        Ok(SharedSecret(shared.0))
    }

    fn erase(&mut self) {
        self.private.zeroize();
    }
}

impl Drop for IdentityKeys {
    fn drop(&mut self) {
        self.erase();
    }
}

impl ZeroizeOnDrop for IdentityKeys {}

/// Whether the parts of a message, as one piece, were signed with the private key of `key`.
///
/// Unlike MeshCore, it refuses a signature whose second half is not below the group order
/// (`src/Identity.cpp:49`). Otherwise anyone could make a second valid signature from the first.
///
/// As in MeshCore, a `key` of small order is not refused, and anyone can sign for such a key. So
/// a valid signature says nothing about a key that is not already trusted.
///
/// Does one public-key operation.
pub fn verify(key: &PublicKey, message: &[&[u8]], signature: &Signature) -> bool {
    let signature = ed25519_dalek::Signature::from_bytes(&signature.0);
    let check = || {
        let mut verifier = VerifyingKey::from_bytes(&key.0)?.verify_stream(&signature)?;
        message.iter().for_each(|part| verifier.update(part));
        verifier.finalize_and_verify()
    };
    check().is_ok()
}

/// `lib/ed25519/keypair.c:6-16`
fn private_from_seed(seed: &[u8; 32]) -> Zeroizing<[u8; 64]> {
    let mut private = Zeroizing::new([0; 64]);
    Sha512::new()
        .chain_update(seed)
        .finalize_into((&mut *private).into());
    let clamped = Zeroizing::new(clamp_integer(scalar_bytes(&private)));
    for (to, from) in private.iter_mut().zip(clamped.iter()) {
        *to = *from;
    }
    private
}

/// The first half of a private key.
fn scalar_bytes(private: &[u8; 64]) -> [u8; 32] {
    let mut scalar = [0; 32];
    for (to, from) in scalar.iter_mut().zip(private) {
        *to = *from;
    }
    scalar
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reading the memory of a dropped value needs `unsafe`, so this looks at the two halves.
    #[test]
    fn private_key_is_erased_on_drop() {
        let mut keys = IdentityKeys {
            private: [0xAB; 64],
            public: PublicKey([0x11; 32]),
        };
        assert!(core::mem::needs_drop::<IdentityKeys>());
        keys.erase();
        assert_eq!(*keys.reveal_private(), [0; 64]);
    }
}
