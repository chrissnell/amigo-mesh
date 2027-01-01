//! Packets that MeshCore's own code made (`testdata/golden/`).

use std::{fs, path::Path};

use amigo_proto::*;
use serde_json::Value;

fn rows(file: &str) -> Vec<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/golden")
        .join(file);
    let text = fs::read_to_string(path).unwrap();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn hex(text: &str) -> Vec<u8> {
    let digits = |i| u8::from_str_radix(&text[i..i + 2], 16).unwrap();
    (0..text.len()).step_by(2).map(digits).collect()
}

fn bytes(row: &Value, field: &str) -> Vec<u8> {
    hex(row[field].as_str().unwrap())
}

fn number(row: &Value, field: &str) -> u8 {
    row[field].as_u64().unwrap().try_into().unwrap()
}

/// Reads the payload with the view for its type, and writes it again.
fn rewrite_payload(packet: &Packet<'_>) -> PayloadBuf {
    use PayloadType as T;
    let bytes = packet.payload;
    let opens = |sealed: Sealed<'_>| assert!(sealed.can_open());
    let written = match packet.payload_type {
        T::Req | T::Response | T::TxtMsg | T::Path => {
            let view = Addressed::parse(bytes).unwrap();
            opens(view.sealed);
            view.to_payload()
        }
        T::GrpTxt | T::GrpData => {
            let view = Group::parse(bytes).unwrap();
            opens(view.sealed);
            view.to_payload()
        }
        T::AnonReq => {
            let view = Anon::parse(bytes).unwrap();
            opens(view.sealed);
            view.to_payload()
        }
        T::Ack => Ack::parse(bytes).unwrap().to_payload(),
        T::Advert => {
            let view = Advert::parse(bytes).unwrap();
            assert!(!view.has_excess());
            Advert::new(view.key, view.timestamp, view.signature, view.app_data())
                .unwrap()
                .to_payload()
        }
        T::Multipart => Multipart::parse(bytes)
            .unwrap()
            .ack()
            .unwrap()
            .to_multipart(bytes[0] >> 4),
        T::Trace => Trace::parse(bytes).unwrap().to_payload(),
        T::Control => match Control::parse(bytes).unwrap() {
            view if view.subtype() == control::DISCOVER_REQUEST => {
                DiscoverRequest::parse(bytes).unwrap().to_payload()
            }
            view if view.subtype() == control::DISCOVER_RESPONSE => {
                DiscoverResponse::parse(bytes).unwrap().to_payload()
            }
            view => view.to_payload(),
        },
        T::RawCustom | T::Reserved12 | T::Reserved13 | T::Reserved14 => {
            PayloadBuf::from_slice(bytes)
        }
    };
    written.unwrap()
}

/// Reads a frame, and writes it again from the parts that were read.
fn round_trip(frame: &[u8]) {
    let packet = Packet::parse(frame).unwrap();
    let payload = rewrite_payload(&packet);
    let again = Packet::new(
        packet.route,
        packet.payload_type,
        packet.path,
        payload.as_slice(),
    )
    .unwrap();
    let mut out = [0; MAX_FRAME];
    let len = again.write(&mut out).unwrap();
    assert_eq!(&out[..len], frame);
}

#[test]
fn golden_round_trip() {
    let mut made = 0;
    for row in rows("packets.jsonl") {
        if row["wire"].is_null() {
            continue;
        }
        let wire = bytes(&row, "wire");
        round_trip(&wire);

        let packet = Packet::parse(&wire).unwrap();
        assert_eq!(
            packet.payload_type.bits(),
            number(&row, "type"),
            "{}",
            row["name"]
        );
        assert_eq!(
            packet.route.route_type() as u8,
            number(&row, "route"),
            "{}",
            row["name"]
        );
        made += 1;
    }
    assert_eq!(made, 55);
}

/// Every frame of the recorded runs, from nodes that use the whole protocol.
#[test]
fn captured_frames_round_trip() {
    for file in [
        "capture-admin.jsonl",
        "capture-room.jsonl",
        "capture-region.jsonl",
    ] {
        let frames: Vec<_> = rows(file)
            .iter()
            .filter(|row| row.get("frame").is_some())
            .map(|row| bytes(row, "frame"))
            .collect();
        assert!(!frames.is_empty());
        for frame in &frames {
            round_trip(frame);
            let packet = Packet::parse(frame).unwrap();
            if packet.payload_type == PayloadType::Advert {
                let advert = Advert::parse(packet.payload).unwrap();
                let encoded = advert.data().unwrap().encode().unwrap();
                assert_eq!(encoded.as_slice(), advert.app_data());
            }
        }
    }
}

/// Builds the packet of a row with data of the same length. Texts cannot hold the zeros in the
/// rows, so the data itself is another.
fn build(row: &Value) -> Result<(), BuildError> {
    let plain = vec![b'a'; row["plain"].as_str().unwrap().len() / 2];
    let path = PathRef::empty(PathHashSize::One);
    let after = |fixed: usize| &plain[fixed..];
    match PayloadType::from_bits(number(row, "type")) {
        PayloadType::Req => build::request(0, 0, after(5)).map(drop),
        PayloadType::Response => build::response(0, after(4)).map(drop),
        // Of the texts, the reply to a command can be the longest.
        PayloadType::TxtMsg => build::cli_reply(0, after(5)).map(drop),
        PayloadType::GrpTxt => build::group_text(0, b"", after(7)).map(drop),
        PayloadType::GrpData => build::group_data(0, after(3)).map(drop),
        PayloadType::AnonReq => build::anonymous(0, after(4)).map(drop),
        PayloadType::Path => {
            let returned = bytes(row, "returned_path");
            let path = PathRef::parse(number(row, "returned_path_len"), &returned).unwrap();
            build::path_return(path, build::PathExtra::Response(&plain)).map(drop)
        }
        PayloadType::Advert => {
            Advert::new(PublicKey([1; 32]), 0, Signature([2; 64]), &plain).map(drop)
        }
        PayloadType::Control => Control {
            first: plain[0],
            data: after(1),
        }
        .to_payload()
        .map(drop),
        PayloadType::Trace => {
            let payload = Trace::new(1, 2, 0, &plain).unwrap().to_payload()?;
            Packet::new(Route::Flood, PayloadType::Trace, path, payload.as_slice()).map(drop)
        }
        kind => Packet::new(Route::Flood, kind, path, &plain).map(drop),
    }
}

#[test]
fn golden_refusals() {
    let (mut refused, mut largest) = (0, 0);
    for row in rows("packets.jsonl") {
        let name = row["name"].as_str().unwrap();
        if row["wire"].is_null() {
            let expected = if name == "trace as a flood" {
                BuildError::Invalid
            } else {
                BuildError::TooLarge
            };
            assert_eq!(build(&row), Err(expected), "{name}");
            refused += 1;
        } else if name.ends_with(", largest") && name != "channel text, largest" {
            // A channel text ends earlier, at the 160 bytes that a chat node allows.
            assert_eq!(build(&row), Ok(()), "{name}");
            largest += 1;
        }
    }
    assert_eq!((refused, largest), (11, 9));
}
