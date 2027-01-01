//! Every stored result of MeshCore's cryptographic functions.

use amigo_core::IdentityKeys;
use amigo_core::crypto::{
    KeyError, Opened, SELF_CHECKS, ack_code, channel_hash, open, packet_hash, seal, verify,
};
use amigo_proto::{
    Packet, PathRef, PayloadType, PlainBuf, PublicKey, Route, Sealed, SharedSecret, Signature,
    Text, build, hash_input,
};
use serde_json::Value;

struct Row(Value);

impl Row {
    fn bytes(&self, name: &str) -> Vec<u8> {
        let hex = self.0[name].as_str().unwrap().as_bytes();
        hex.chunks(2)
            .map(|two| u8::from_str_radix(std::str::from_utf8(two).unwrap(), 16).unwrap())
            .collect()
    }

    fn array<const N: usize>(&self, name: &str) -> [u8; N] {
        self.bytes(name).try_into().unwrap()
    }

    fn number(&self, name: &str) -> u64 {
        self.0[name].as_u64().unwrap()
    }

    fn flag(&self, name: &str) -> bool {
        self.0[name].as_bool().unwrap()
    }
}

fn rows(function: &str) -> impl Iterator<Item = Row> {
    include_str!("../../../testdata/golden/functions.jsonl")
        .lines()
        .map(|line| Row(serde_json::from_str(line).unwrap()))
        .filter(move |row| row.0["fn"] == function)
}

/// Runs `check` on all rows of a function, of which there must be 200.
fn each(function: &str, mut check: impl FnMut(&Row)) {
    let count = rows(function).inspect(|row| check(row)).count();
    assert_eq!(count, 200, "rows for {function}");
}

/// The keys of a row. `None` for the few whose public key is reserved: MeshCore can calculate with
/// them, but we refuse to load them.
fn own_keys(row: &Row, name: &str) -> Option<IdentityKeys> {
    match IdentityKeys::from_private(&row.array(name)) {
        Ok(keys) => Some(keys),
        Err(error) => {
            assert_eq!(error, KeyError::Reserved);
            assert!(matches!(public_of(row.array(name))[0], 0x00 | 0xFF));
            None
        }
    }
}

/// The public key that MeshCore gives for a private key of the rows.
fn public_of(private: [u8; 64]) -> [u8; 32] {
    rows("key_pair")
        .find(|row| row.array("private") == private)
        .unwrap()
        .array("public")
}

/// In MeshCore's order: the check, then the ciphertext.
fn split(bytes: &[u8]) -> Sealed<'_> {
    let (mac, ciphertext) = bytes.split_first_chunk().unwrap();
    Sealed {
        mac: *mac,
        ciphertext,
    }
}

#[test]
fn packet_hash_vectors() {
    each("packet_hash", |row| {
        let header = row.number("header") as u8;
        let (payload, path_len) = (row.bytes("payload"), row.number("path_len") as u8);
        let payload_type = PayloadType::from_bits(header >> 2 & 0x0F);
        let path = [0; 64];
        let size = usize::from(path_len >> 6) + 1;
        let path = &path[..size * usize::from(path_len & 0x3F)];
        let packet = Packet {
            payload_type,
            route: Route::Flood,
            path: PathRef::parse(path_len, path).unwrap(),
            payload: &payload,
        };
        let hash = packet_hash(&hash_input::packet(&packet));
        assert_eq!(hash.0, row.array("hash"), "{:?}", row.0);
    });
}

#[test]
fn key_valid_vectors() {
    each("key_valid", |row| {
        let keys = IdentityKeys::from_private(&row.array("private"));
        assert_eq!(keys.is_ok(), row.flag("valid"), "{:?}", row.0);
    });
}

#[test]
fn key_pair_vectors() {
    each("key_pair", |row| {
        let public = row.array::<32>("public");
        if let Some(keys) = own_keys(row, "private") {
            assert_eq!(keys.public().0, public);
        }
    });
}

#[test]
fn shared_secret_vectors() {
    let mut compared = 0;
    each("shared_secret", |row| {
        let Some(keys) = own_keys(row, "private") else {
            return;
        };
        compared += 1;
        let secret = keys
            .exchange(&PublicKey(row.array("other_public")))
            .unwrap();
        assert_eq!(secret.0, row.array("secret"));
    });
    assert_eq!(compared, 198);
}

#[test]
fn sign_vectors() {
    let mut compared = 0;
    each("sign", |row| {
        let Some(keys) = own_keys(row, "private") else {
            return;
        };
        compared += 1;
        let signature = keys.sign(&[&row.bytes("message")]);
        assert_eq!(signature.0, row.array("signature"));
    });
    assert_eq!(compared, 198);
}

#[test]
fn verify_vectors() {
    each("verify", |row| {
        let key = PublicKey(row.array("public"));
        let signature = Signature(row.array("signature"));
        let valid = verify(&key, &[&row.bytes("message")], &signature);
        assert_eq!(valid, row.flag("valid"));
    });
}

#[test]
fn seal_vectors() {
    each("seal", |row| {
        let (secret, expected) = (SharedSecret(row.array("secret")), row.bytes("sealed"));
        let mut out = PlainBuf::new();
        let sealed = seal(&secret, &row.bytes("plain"), &mut out).unwrap();
        assert_eq!(sealed, split(&expected));
    });
}

#[test]
fn open_vectors() {
    each("open", |row| {
        let (secret, sealed) = (SharedSecret(row.array("secret")), row.bytes("sealed"));
        let mut out = PlainBuf::new();
        let opened = open(&secret, &split(&sealed), &mut out);
        if row.0["plain"].is_null() {
            assert!(!matches!(opened, Opened::Plain(_)));
        } else {
            assert_eq!(opened, Opened::Plain(&row.bytes("plain")));
        }
    });
}

#[test]
fn channel_hash_vectors() {
    each("channel_hash", |row| {
        let hash = channel_hash(&SharedSecret(row.array("key")));
        assert_eq!(u64::from(hash.0[0]), row.number("hash"));
    });
}

/// The code a sender waits for, from the text that we build.
#[test]
fn expected_ack_vectors() {
    each("expected_ack", |row| {
        let text = row.0["text"].as_str().unwrap();
        let (time, attempt) = (row.number("time") as u32, row.number("attempt") as u8);
        let plain = build::text(time, attempt, text.as_bytes()).unwrap();
        let sender = PublicKey(public_of(row.array("sender_private")));
        let code = ack_code(&plain.as_slice()[..5 + text.len()], &sender);
        assert_eq!(code.0, row.array("ack"));
    });
}

/// The acknowledgement a receiver sends. Its sixth byte is random.
#[test]
fn text_ack_vectors() {
    each("text_ack", |row| {
        let (data, ack) = (row.bytes("data"), row.bytes("ack"));
        let text = Text::parse(&data).unwrap();
        let code = ack_code(text.acknowledged(), &PublicKey(row.array("sender_public")));
        assert_eq!(code.0, ack[..4]);
        assert_eq!(text.ack_extra(), ack[4]);
    });
}

#[test]
fn self_checks_pass() {
    for check in SELF_CHECKS {
        assert!((check.run)(), "{}", check.name);
    }
}
