//! The encrypted part of a packet: AES-128 in ECB mode, and a check of 2 bytes over the ciphertext
//! (`src/Utils.cpp:111-174`).
//!
//! The check is short: a random forgery passes once in about 65,000 tries. It also does not cover
//! the type of the packet. None of this is a public-key operation.

use core::fmt;

use aes::Aes128;
use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use amigo_proto::outer::BLOCK;
use amigo_proto::{BuildError, PlainBuf, Sealed, SharedSecret};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

/// What came of trying a key on a packet.
#[derive(Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Opened<'a> {
    /// The check is right. The data ends in up to 15 zeros of padding, or more if the sender's
    /// own data ended in zeros.
    Plain(&'a [u8]),
    /// The check is wrong: another key, or a damaged or forged packet.
    BadCheck,
    /// The ciphertext is not made of 1 to 11 whole blocks, so no key opens it.
    BadLength,
}

/// Hides the contents.
impl fmt::Debug for Opened<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(plain) => write!(f, "Plain({} bytes)", plain.len()),
            Self::BadCheck => f.write_str("BadCheck"),
            Self::BadLength => f.write_str("BadLength"),
        }
    }
}

/// Encrypts `plain` into `out`, which loses what it held. A last block that is not full is padded
/// with zeros. A full one gets no padding, so the receiver cannot tell where the data ends.
///
/// More than 176 bytes are [`BuildError::TooLarge`]. No data gives an empty ciphertext, as in
/// MeshCore, which no payload can hold.
pub fn seal<'a>(
    secret: &SharedSecret,
    plain: &[u8],
    out: &'a mut PlainBuf,
) -> Result<Sealed<'a>, BuildError> {
    *out = PlainBuf::from_slice(plain)?;
    out.pad()?;
    let cipher = cipher(secret);
    for block in blocks(out) {
        cipher.encrypt_block(block.into());
    }
    let ciphertext = out.as_slice();
    let [a, b, ..] = <[u8; 32]>::from(mac(secret, ciphertext).finalize().into_bytes());
    Ok(Sealed {
        mac: [a, b],
        ciphertext,
    })
}

/// Checks a packet, and decrypts it into `out` if the check is right. Otherwise `out` is empty.
pub fn open<'a>(secret: &SharedSecret, sealed: &Sealed<'_>, out: &'a mut PlainBuf) -> Opened<'a> {
    *out = PlainBuf::new();
    if !sealed.can_open() {
        return Opened::BadLength;
    }
    // Takes the same time wherever the difference is.
    if mac(secret, sealed.ciphertext)
        .verify_truncated_left(&sealed.mac)
        .is_err()
    {
        return Opened::BadCheck;
    }
    if out.extend(sealed.ciphertext).is_err() {
        return Opened::BadLength;
    }
    let cipher = cipher(secret);
    for block in blocks(out) {
        cipher.decrypt_block(block.into());
    }
    Opened::Plain(out.as_slice())
}

fn blocks(data: &mut PlainBuf) -> &mut [[u8; BLOCK]] {
    data.as_mut_slice().as_chunks_mut().0
}

/// Its key is the first half of the secret.
fn cipher(secret: &SharedSecret) -> Aes128 {
    let key = start_of::<16>(secret);
    Aes128::new((&*key).into())
}

/// Its key is the whole secret. HMAC fills up a short key with zeros to 64 bytes.
fn mac(secret: &SharedSecret, ciphertext: &[u8]) -> Hmac<Sha256> {
    let key = start_of::<64>(secret);
    <Hmac<Sha256> as KeyInit>::new((&*key).into()).chain_update(ciphertext)
}

/// The first `N` bytes of the secret, with zeros after its end.
fn start_of<const N: usize>(secret: &SharedSecret) -> Zeroizing<[u8; N]> {
    let mut key = Zeroizing::new([0; N]);
    for (to, from) in key.iter_mut().zip(&secret.0) {
        *to = *from;
    }
    key
}
