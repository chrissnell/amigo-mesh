extern crate std;

use std::string::String;
use std::vec;
use std::vec::Vec;

use amigo_proto::PathRef;
use amigo_proto::build;
use amigo_stock::{Functions, PacketSpec, Version};
use proptest::prelude::*;

use super::*;

const TO: PublicKey = PublicKey([0x11; 32]);
const FROM: PublicKey = PublicKey([0x22; 32]);

fn request(data: &[u8]) -> Request<'_> {
    Request {
        tag: 0x6B49_D201,
        port: Port(0x1234),
        want_reply: true,
        from_greater: true,
        number: None,
        data,
    }
}

fn signed(data: &[u8]) -> Request<'_> {
    Request {
        number: Some(0x0102_0304),
        ..request(data)
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").unwrap();
        text
    })
}

#[test]
fn envelope_round_trip() {
    for len in 0..=MAX_DATA {
        let data: Vec<u8> = (0..=255).cycle().take(len).collect();
        let message = request(&data);
        let bytes = message.encode().unwrap();
        assert_eq!(bytes.as_slice().len(), 9 + len);
        assert_eq!(Request::parse(bytes.as_slice()), Ok((message, None)));
    }
    for len in 0..=MAX_SIGNED_DATA {
        let data = vec![7; len];
        let message = signed(&data);
        let mut bytes = message.encode().unwrap();
        assert_eq!(bytes.as_slice().len(), 13 + len);
        bytes.extend(&[9; 64]).unwrap();
        let read = Request::parse(bytes.as_slice());
        assert_eq!(read, Ok((message, Some(Signature([9; 64])))));
    }
    for len in 0..=MAX_CHANNEL_DATA {
        let data = vec![7; len];
        let message = ChannelData {
            port: Port(0x1234),
            counter: 77,
            data: &data,
        };
        let bytes = message.encode().unwrap();
        assert!(bytes.as_slice().len() <= MAX_GROUP_DATA);
        assert_eq!(ChannelData::parse(bytes.as_slice()), Some(message));
    }
}

#[test]
fn reply_round_trip() {
    use Status::*;
    let all = [
        Received, Reply, NoListener, Refused, Stale, Repeat, Busy, BadVersion,
    ];
    for (code, status) in (0..).zip(all) {
        for len in 0..=reply_data(MAX_DATAGRAM) {
            let data = vec![7; len];
            let reply = super::Reply {
                tag: 5,
                status,
                more: len % 2 == 0,
                data: &data,
            };
            let bytes = reply.encode().unwrap();
            assert_eq!(bytes.as_slice()[4] & 0x0F, code);
            assert_eq!(super::Reply::parse(bytes.as_slice()), Some(reply));
        }
    }
    assert_eq!(super::Reply::parse(&[1, 0, 0, 0, 8, 0]), None);
}

#[test]
fn one_byte_too_many_refused() {
    assert!(request(&[0; MAX_DATA + 1]).encode().is_err());
    assert!(signed(&[0; MAX_SIGNED_DATA + 1]).encode().is_err());
    let message = ChannelData {
        port: Port(16),
        counter: 0,
        data: &[0; MAX_CHANNEL_DATA + 1],
    };
    assert!(message.encode().is_err());
}

#[test]
fn envelope_padding_ignored() {
    for message in [request(b"abc"), signed(b"abc")] {
        let mut bytes = message.encode().unwrap();
        if message.number.is_some() {
            bytes.extend(&[9; 64]).unwrap();
        }
        bytes.extend(&[0; 15]).unwrap();
        assert_eq!(Request::parse(bytes.as_slice()).unwrap().0, message);
    }
}

#[test]
fn length_beyond_plaintext_rejected() {
    for message in [request(b"abc"), signed(b"abc")] {
        let mut bytes = message.encode().unwrap();
        if message.number.is_some() {
            bytes.extend(&[9; 64]).unwrap();
        }
        let bytes = bytes.as_slice();
        for len in 0..bytes.len() {
            assert_eq!(Request::parse(&bytes[..len]), Err(Unreadable::Malformed));
        }
    }
    assert_eq!(super::Reply::parse(&[1, 0, 0, 0, 1, 2, 0]), None);
    assert_eq!(ChannelData::parse(&[0; 6]), None);
}

#[test]
fn other_version_is_told_apart() {
    let mut bytes = request(b"abc").encode().unwrap();
    bytes.as_mut_slice()[7] |= 1 << 5;
    let expected = Unreadable::Version {
        tag: 0x6B49_D201,
        from_greater: true,
    };
    assert_eq!(Request::parse(bytes.as_slice()), Err(expected));
}

#[test]
fn attempts_differ_in_two_bits_only() {
    let first = signed(b"abc").encode().unwrap();
    for attempt in 0..8 {
        let mut next = first.clone();
        set_attempt(next.as_mut_slice(), attempt);
        let (a, b) = (first.as_slice(), next.as_slice());
        assert_eq!((&a[..7], &a[8..]), (&b[..7], &b[8..]));
        assert_eq!(a[7] ^ b[7], attempt & 3);
        // A retry is made from the one before.
        set_attempt(next.as_mut_slice(), 0);
        assert_eq!(next, first);
    }
}

/// Another implementation of this layout has to make the same bytes.
#[test]
fn signature_input_golden() {
    let command = signed(b"on").signed_bytes(&TO, &FROM).unwrap();
    let keys = ["11".repeat(32), "22".repeat(32)].concat();
    let text = hex(b"amigo-mesh/cmd/0");
    // Type, port, flags, number, length, data.
    let rest = "00c034121c04030201026f6e";
    assert_eq!(hex(command.as_slice()), [&text, &keys, rest].concat());

    let stale = Stale::signed_bytes(&TO, &FROM, Port(0x1234), 0x6B49_D201, 0x0102_0304).unwrap();
    let text = hex(b"amigo-mesh/stl/0");
    // Type, port, tag, last number.
    let rest = "01c0341201d2496b04030201";
    assert_eq!(hex(stale.as_slice()), [&text, &keys, rest].concat());
}

#[test]
fn signature_agrees_with_stock() {
    let stock = Functions::open(Version::Current).unwrap();
    let pair = stock.key_pair(&[3; 32]);
    let keys = crate::IdentityKeys::from_private(&pair.private).unwrap();
    let bytes = signed(b"on").signed_bytes(&TO, keys.public()).unwrap();
    let signature = keys.sign(&[bytes.as_slice()]);
    assert!(stock.verify(&pair.public, bytes.as_slice(), &signature.0));
    assert_eq!(stock.sign(&pair.private, bytes.as_slice()), signature.0);
}

#[test]
fn signature_covers_everything_but_attempt_and_tag() {
    let message = signed(b"on");
    let first = message.signed_bytes(&TO, &FROM);
    let others = [
        Request {
            port: Port(16),
            ..message
        },
        Request {
            want_reply: false,
            ..message
        },
        Request {
            from_greater: false,
            ..message
        },
        Request {
            number: Some(1),
            ..message
        },
        Request {
            data: b"of",
            ..message
        },
    ];
    for other in others {
        assert_ne!(other.signed_bytes(&TO, &FROM), first);
    }
    assert_ne!(message.signed_bytes(&FROM, &TO), first);
    assert_eq!(
        Request { tag: 9, ..message }.signed_bytes(&TO, &FROM),
        first
    );
}

/// The longest messages are those that the stock code still makes.
#[test]
fn limits_match_stock() {
    let stock = Functions::open(Version::Current).unwrap();
    let (ours, theirs) = (stock.key_pair(&[1; 32]), stock.key_pair(&[2; 32]));
    let spec = PacketSpec {
        kind: 0,
        route: 1,
        hash_size: 1,
        path_len: 0,
        path: &[],
        sender: Some(&ours.private),
        peer: Some(&theirs.public),
        channel: None,
        region_key: None,
        plain: &[],
        returned_path_len: 0,
        returned_path: &[],
        extra_type: 0,
        remaining: 0,
        time: 0,
        tag: 0,
        auth: 0,
        flags: 0,
        random: 0,
    };
    let plain = [1; 200];
    let accepts = |kind, len: usize| {
        let plain = &plain[..len];
        stock
            .packet(&PacketSpec {
                kind,
                plain,
                ..spec
            })
            .is_some()
    };
    let request = request(&plain[..MAX_DATA]).encode().unwrap();
    assert!(accepts(0, request.as_slice().len()));
    assert!(!accepts(0, request.as_slice().len() + 1));
    let signed = signed(&plain[..MAX_SIGNED_DATA]).encode().unwrap();
    assert!(accepts(0, signed.as_slice().len() + 64));
    assert!(!accepts(0, signed.as_slice().len() + 65));
    let reply = 6 + reply_data(MAX_DATAGRAM);
    assert!(accepts(1, reply) && !accepts(1, reply + 1));

    for hash_size in 1..=3_u8 {
        for hops in 0..=(64 / hash_size).min(63) {
            let path = &plain[..usize::from(hash_size * hops)];
            let returned = PathRef::parse((hash_size - 1) << 6 | hops, path).unwrap();
            let most = 6 + reply_data(build::MAX_PATH_AND_EXTRA - path.len());
            let accepts = |len| {
                let spec = PacketSpec {
                    kind: 8,
                    returned_path_len: returned.path_len().to_byte(),
                    returned_path: path,
                    extra_type: 1,
                    plain: &plain[..len],
                    ..spec
                };
                stock.packet(&spec).is_some()
            };
            assert!(accepts(most), "{hash_size} {hops}");
            assert!(!accepts(most + 1), "{hash_size} {hops}");
            // The answer with a signature goes with every path.
            assert!(most >= 6 + 68);
        }
    }
}

proptest! {
    #[test]
    fn any_bytes_are_safe(bytes in prop::collection::vec(any::<u8>(), 0..200)) {
        if let Ok((request, signature)) = Request::parse(&bytes) {
            prop_assert_eq!(signature.is_some(), request.number.is_some());
            // Longer ones than we send are still read.
            if let Ok(again) = request.encode() {
                prop_assert_eq!(&again.as_slice()[8..], &bytes[8..again.as_slice().len()]);
            }
        }
        let _ = super::Reply::parse(&bytes);
        let _ = ChannelData::parse(&bytes);
        let _ = Stale::parse(&bytes);
    }
}
