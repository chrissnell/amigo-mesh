//! What a packet says without being opened, at the level [`UsbLog::Details`].
//!
//! Only what everybody on the air can read: no text, no password, and nothing that was encrypted,
//! also if this node has the key.

use core::fmt;

use amigo_core::crypto::packet_hash;
use amigo_proto::control::DiscoveredKey;
use amigo_proto::{
    Addressed, Advert, AdvertData, Anon, DiscoverRequest, DiscoverResponse, Group, NodeType,
    Packet, PayloadType, Position, PublicKey, Trace, hash_input,
};

use super::{Field, Hex, Instant, Log, Quarters, Value};

/// Of a whole key. Enough to tell nodes apart, and more than any path has.
const KEY_BYTES: usize = 6;
/// Of the route of a trace, in bytes, and of its signal strengths. The rest is cut, which `..` shows.
const ROUTE_BYTES: usize = 40;
const SNRS: usize = 12;

impl Log {
    /// One line with the path, and one more for a type that has something to read.
    #[inline(never)]
    pub(super) fn frame(&self, now: Instant, bytes: &[u8], is_sent: bool) {
        let Ok(packet) = Packet::parse(bytes) else {
            return;
        };
        let hash = packet_hash(&hash_input::packet(&packet));
        let is_trace = packet.payload_type == PayloadType::Trace;
        self.record(
            now,
            format_args!(
                "event=path hash={} way={} payload={}{}{}",
                Hex(&hash.0),
                if is_sent { "sent" } else { "received" },
                packet.payload.len(),
                Field(
                    " region=",
                    packet
                        .route
                        .codes()
                        .map(|codes| codes.map(|code| code.0))
                        .map(Codes)
                ),
                // That of a trace holds signal strengths.
                Field(" path_size=", (!is_trace).then_some(Path(&packet))),
            ),
        );
        let hash = Hex(&hash.0);
        let payload = packet.payload;
        match packet.payload_type {
            PayloadType::Advert => {
                if let Ok(advert) = Advert::parse(payload) {
                    let data = Data(advert.data());
                    let (key, time) = (Key(&advert.key), advert.timestamp);
                    self.record(
                        now,
                        format_args!("event=advert hash={hash} key={key} time={time}{data}"),
                    );
                }
            }
            PayloadType::Req | PayloadType::Response | PayloadType::TxtMsg | PayloadType::Path => {
                if let Ok(sealed) = Addressed::parse(payload) {
                    let (to, from) = (Hex(&sealed.to.0), Hex(&sealed.from.0));
                    self.record(
                        now,
                        format_args!("event=address hash={hash} to={to} from={from}"),
                    );
                }
            }
            PayloadType::AnonReq => {
                if let Ok(request) = Anon::parse(payload) {
                    let (to, from) = (Hex(&request.to.0), Key(&request.from));
                    self.record(
                        now,
                        format_args!("event=address hash={hash} to={to} from={from}"),
                    );
                }
            }
            PayloadType::GrpTxt | PayloadType::GrpData => {
                if let Ok(group) = Group::parse(payload) {
                    let channel = Hex(&group.channel.0);
                    self.record(
                        now,
                        format_args!("event=channel hash={hash} channel={channel}"),
                    );
                }
            }
            PayloadType::Trace => {
                if let (Ok(trace), Some(snrs)) = (Trace::parse(payload), packet.trace_snrs()) {
                    let (size, route) = (trace.hash_size().len(), Cut(trace.route()));
                    let snrs = Snrs(snrs);
                    self.record(
                        now,
                        format_args!(
                            "event=trace hash={hash} route_size={size} route={route} snr={snrs}"
                        ),
                    );
                }
            }
            PayloadType::Control => {
                if let Ok(request) = DiscoverRequest::parse(payload) {
                    let types = request.types;
                    self.record(
                        now,
                        format_args!("event=search hash={hash} types={types:02X}"),
                    );
                } else if let Ok(answer) = DiscoverResponse::parse(payload) {
                    let key = match &answer.key {
                        DiscoveredKey::Full(key) => &key.0[..KEY_BYTES],
                        DiscoveredKey::Short(key) => &key[..KEY_BYTES],
                    };
                    let (key, snr) = (Hex(key), Quarters(answer.snr.into()));
                    let node = Role(answer.node_type);
                    self.record(
                        now,
                        format_args!("event=found hash={hash} key={key} type={node} snr={snr}"),
                    );
                }
            }
            // An acknowledgement is only a number, and the rest can hold anything.
            _ => {}
        }
    }
}

/// The first bytes of a key.
struct Key<'a>(&'a PublicKey);

impl fmt::Display for Key<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Hex(&self.0.0[..KEY_BYTES]).fmt(f)
    }
}

struct Codes([[u8; 2]; 2]);

impl fmt::Display for Codes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [first, second] = &self.0;
        write!(f, "{},{}", Hex(first), Hex(second))
    }
}

/// All prefixes without anything in between, so that the longest path fits in one line. They have
/// equal lengths.
struct Path<'a>(&'a Packet<'a>);

impl fmt::Display for Path<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.0.path;
        write!(
            f,
            "{} path={}",
            path.hash_size().len(),
            Hex(path.as_bytes())
        )
    }
}

struct Cut<'a>(&'a [u8]);

impl fmt::Display for Cut<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.get(..ROUTE_BYTES) {
            Some(first) if first.len() < self.0.len() => write!(f, "{}..", Hex(first)),
            _ => Hex(self.0).fmt(f),
        }
    }
}

struct Snrs<'a>(&'a [u8]);

impl fmt::Display for Snrs<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (at, snr) in self.0.iter().enumerate() {
            if at == SNRS {
                return f.write_str("..");
            }
            let comma = if at == 0 { "" } else { "," };
            write!(f, "{comma}{}", Quarters(snr.cast_signed().into()))?;
        }
        Ok(())
    }
}

struct Role(NodeType);

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            NodeType::NONE => "none",
            NodeType::CHAT => "chat",
            NodeType::REPEATER => "repeater",
            NodeType::ROOM => "room",
            NodeType::SENSOR => "sensor",
            _ => "other",
        })
    }
}

/// What an advert says about its node.
struct Data<'a>(Option<AdvertData<'a>>);

impl fmt::Display for Data<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(data) = &self.0 else {
            return Ok(());
        };
        write!(f, " type={}", Role(data.node_type))?;
        // Without a position, MeshCore sends zeros.
        let position = data.position.as_ref();
        if let Some(position) = position.filter(|at| (at.latitude, at.longitude) != (0, 0)) {
            let Position {
                latitude,
                longitude,
            } = *position;
            write!(f, " lat={} lon={}", Degrees(latitude), Degrees(longitude))?;
        }
        write!(f, "{}", Field(" name=", data.name_str().map(Value)))
    }
}

/// Millionths.
struct Degrees(i32);

impl fmt::Display for Degrees {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { "-" } else { "" };
        let all = self.0.unsigned_abs();
        write!(f, "{sign}{}.{:06}", all / 1_000_000, all % 1_000_000)
    }
}
