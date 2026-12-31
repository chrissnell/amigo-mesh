//! Any bytes as a frame: nothing panics, MeshCore's own decoder reads the same, and what is
//! accepted is written back as it was.
//!
//! Needs the libraries that `make stock` builds.
#![no_main]

use amigo_proto::*;
use amigo_stock::{Decoded, Files, Program, StockLib, StockNode, Version};
use libfuzzer_sys::fuzz_target;

/// The payload is written back as it was, if it was accepted.
fn round_trip<T>(
    payload: &[u8],
    view: Result<T, ParseError>,
    write: impl Fn(&T) -> Result<PayloadBuf, BuildError>,
) {
    if let Ok(view) = view {
        assert_eq!(write(&view).unwrap().as_slice(), payload);
    }
}

fn payload(packet: &Packet<'_>) {
    let bytes = packet.payload;
    match packet.payload_type {
        PayloadType::Req | PayloadType::Response | PayloadType::TxtMsg | PayloadType::Path => {
            round_trip(bytes, Addressed::parse(bytes), Addressed::to_payload);
        }
        PayloadType::GrpTxt | PayloadType::GrpData => {
            round_trip(bytes, Group::parse(bytes), Group::to_payload);
        }
        PayloadType::AnonReq => round_trip(bytes, Anon::parse(bytes), Anon::to_payload),
        PayloadType::Ack => {
            round_trip(bytes, Ack::parse(bytes), Ack::to_payload);
            if let Ok(ack) = Ack::parse(bytes) {
                assert_eq!(ack.to_multipart(1).is_ok(), bytes.len() < MAX_PAYLOAD);
            }
        }
        PayloadType::Advert => {
            round_trip(bytes, Advert::parse(bytes), Advert::to_payload);
            if let Ok(advert) = Advert::parse(bytes) {
                hash_input::advert_message(&advert.key, advert.timestamp, advert.app_data())
                    .unwrap();
                if let Some(data) = advert.data() {
                    data.name_str();
                    let encoded = data.encode().unwrap();
                    assert!(advert.app_data().len() >= encoded.len());
                }
            }
        }
        PayloadType::Multipart => {
            round_trip(bytes, Multipart::parse(bytes), Multipart::to_payload);
            hash_input::multipart_ack(packet);
        }
        PayloadType::Trace => {
            round_trip(bytes, Trace::parse(bytes), Trace::to_payload);
            if let (Ok(trace), Some(snrs)) = (Trace::parse(bytes), packet.trace_snrs())
                && let Some(hop) = trace.next_hop(snrs.len())
            {
                assert_eq!(hop.len(), trace.hash_size().len());
            }
        }
        PayloadType::Control => {
            round_trip(bytes, Control::parse(bytes), Control::to_payload);
            for written in [
                DiscoverRequest::parse(bytes).map(|view| view.to_payload().unwrap()),
                DiscoverResponse::parse(bytes).map(|view| view.to_payload().unwrap()),
            ]
            .iter()
            .flatten()
            {
                assert!(written.len() <= bytes.len());
            }
        }
        PayloadType::RawCustom
        | PayloadType::Reserved12
        | PayloadType::Reserved13
        | PayloadType::Reserved14 => {}
    }
}

/// The payload once more, as if it had been decrypted.
fn plain(bytes: &[u8]) {
    if let Ok(text) = Text::parse(bytes) {
        assert!(bytes.starts_with(text.acknowledged()));
        assert!(text.acknowledged().ends_with(text.text()));
        text.as_str();
        text.ack_extra();
    }
    if let Ok(text) = GroupText::parse(bytes) {
        text.claimed_sender();
    }
    if let Ok(returned) = PathReturn::parse(bytes) {
        returned.ack();
        returned.response();
    }
    if let Ok(request) = Request::parse(bytes) {
        request.keep_alive_since();
    }
    let _ = GroupData::parse(bytes);
    let _ = Response::parse(bytes);
    let _ = LoginResponse::parse(bytes);
    let _ = AnonRequest::parse(bytes);
}

/// What a relay does to the path.
fn path(path: PathRef<'_>) {
    let mut grown = PathBuf::from(path);
    assert_eq!(grown.as_ref(), path);
    let hash = PublicKey([0xA5; 32]).path_hash(path.hash_size());
    if grown.push(hash).is_ok() {
        assert_eq!(grown.as_ref().count(), path.count() + 1);
        assert_eq!(grown.as_ref().hashes().next_back(), Some(hash));
    } else {
        assert_eq!(grown.as_ref(), path);
    }
    assert_eq!(path.without_first().is_some(), path.first().is_some());
}

thread_local! {
    static STOCK: StockNode = StockLib::open(Version::Current, Program::Repeater)
        .and_then(|lib| StockNode::boot(&lib, 1, Files::new()))
        .unwrap();
}

/// Our reading in the form of MeshCore's. Codes that are not there count as zeros.
fn as_decoded(packet: &Packet<'_>) -> Decoded {
    let header = Header {
        route: packet.route.route_type(),
        payload_type: packet.payload_type,
    };
    let [first, second] = packet.route.codes().unwrap_or([TransportCode([0; 2]); 2]);
    Decoded {
        header: header.to_byte(),
        path_len: packet.path.path_len().to_byte(),
        transport_codes: [first.0[0], first.0[1], second.0[0], second.0[1]],
        path: packet.path.as_bytes().to_vec(),
        payload: packet.payload.to_vec(),
    }
}

fuzz_target!(|frame: &[u8]| {
    let parsed = Packet::parse(frame);
    let stock = STOCK.with(|node| node.decode(frame));
    assert_eq!(parsed.as_ref().ok().map(as_decoded), stock);

    let Ok(packet) = parsed else {
        return;
    };
    let mut out = [0; MAX_FRAME];
    let len = packet.write(&mut out).unwrap();
    assert_eq!(&out[..len], frame);
    assert_eq!(packet.frame_len(), len);

    path(packet.path);
    payload(&packet);
    plain(packet.payload);
    hash_input::packet(&packet).parts();
});
