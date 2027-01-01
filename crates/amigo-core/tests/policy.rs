//! Which packets are relayed, compared with a MeshCore repeater.

use amigo_core::config::{BoardLimits, Profile};
use amigo_core::policy::{RelayDecision, RelayFacts, is_looped, over_hop_limit, relay_decision};
use amigo_core::region::{Regions, RegionsMut, code, key};
use amigo_core::settings::{LoopDetect, Rules};
use amigo_core::{DropReason, RegionId, RegionMeta, RegionRow, Settings};
use amigo_proto::{
    Header, MAX_FRAME, Packet, PathBuf, PathRef, PayloadType, PublicKey, Route, TransportCode,
};
use amigo_radio::{Dbm, Hertz};
use amigo_stock::{
    Files, Functions, HopLimits, PacketSpec, Program, Run, StockLib, StockNode, Version,
};
use proptest::prelude::*;

fn settings() -> Settings {
    Settings::new(Rules {
        profile: Profile::Repeater,
        relay_allowed: true,
        sleeps: false,
        board: BoardLimits {
            min_frequency: Hertz(863_000_000),
            max_frequency: Hertz(928_000_000),
            min_power: Dbm::from_whole(-20),
            max_power: Dbm::from_whole(28),
            default_power: Dbm::from_whole(22),
            fem_rx_gain: true,
            fem_tx_gain: true,
            adc_multiplier: true,
        },
        image_confirmed: true,
    })
}

const OWN: PublicKey = PublicKey([0xA1; 32]);
const WILDCARD: Option<RegionId> = Some(RegionId::WILDCARD);

const FACTS: RelayFacts<'_> = RelayFacts {
    own: &OWN,
    relaying: true,
    opened: false,
    region: WILDCARD,
};

fn packet(route: Route, path_len: u8, path: &[u8]) -> Packet<'_> {
    Packet {
        route,
        payload_type: PayloadType::GrpTxt,
        path: PathRef::parse(path_len, path).unwrap(),
        payload: &[1, 2, 3, 4],
    }
}

fn codes(first: [u8; 2]) -> [TransportCode; 2] {
    [TransportCode(first), TransportCode([0, 0])]
}

/// `RoutingPolicy.h:15-23`, against the function itself.
#[test]
fn hop_limits_match_stock() {
    let stock = Functions::open(Version::Current).unwrap();
    let path = [0; 64];
    let mut settings = settings();
    let routes = [
        Route::Flood,
        Route::TransportFlood(codes([0, 0])),
        Route::TransportFlood(codes([0, 1])),
        Route::TransportFlood(codes([1, 0])),
    ];
    for hops in [0, 1, 2, 7, 8, 9, 31, 62, 63] {
        for limits in [
            [64, 64, 8],
            [8, 2, 64],
            [0, 64, 64],
            [64, 0, 64],
            [64, 64, 0],
            [9, 8, 7],
        ] {
            let [all, unscoped, adverts] = limits;
            settings.flood_max = all;
            settings.flood_max_unscoped = unscoped;
            settings.flood_max_advert = adverts;
            for route in routes {
                for payload_type in [PayloadType::GrpTxt, PayloadType::Advert] {
                    let packet = Packet {
                        payload_type,
                        ..packet(route, hops, &path[..hops.into()])
                    };
                    let header = Header {
                        route: route.route_type(),
                        payload_type,
                    };
                    let code = route
                        .codes()
                        .map_or(0, |codes| u16::from_le_bytes(codes[0].0));
                    let limits = HopLimits {
                        all,
                        unscoped,
                        adverts,
                    };
                    assert_eq!(
                        over_hop_limit(&packet, &settings),
                        stock.hop_limit_exceeded(header.to_byte(), hops, code, limits),
                        "{packet:?} {limits:?}"
                    );
                }
            }
        }
    }
}

/// The reasons, where several apply.
#[test]
fn hop_limit_order() {
    let mut settings = settings();
    settings.flood_max = 2;
    settings.loop_detect = LoopDetect::Strict;
    let decide = |facts: &RelayFacts<'_>, packet: &Packet<'_>, settings: &Settings| {
        relay_decision(packet, facts, settings)
    };
    let all_wrong = RelayFacts {
        relaying: false,
        opened: true,
        region: None,
        ..FACTS
    };
    let no = RelayDecision::No;
    let full = packet(Route::Flood, 63, &[0xA1; 63]);
    let long = packet(Route::Flood, 2, &[0xA1; 2]);
    let looped = packet(Route::Flood, 1, &[0xA1]);
    let fine = packet(Route::Flood, 1, &[0xA2]);

    let mut facts = all_wrong;
    assert_eq!(decide(&facts, &full, &settings), RelayDecision::Opened);
    facts.opened = false;
    assert_eq!(decide(&facts, &full, &settings), no(DropReason::PathFull));
    assert_eq!(decide(&facts, &long, &settings), no(DropReason::RelayOff));
    facts.relaying = true;
    assert_eq!(decide(&facts, &long, &settings), no(DropReason::HopLimit));
    assert_eq!(decide(&facts, &looped, &settings), no(DropReason::Region));
    facts.region = WILDCARD;
    assert_eq!(decide(&facts, &looped, &settings), no(DropReason::Loop));
    assert_eq!(decide(&facts, &fine, &settings), RelayDecision::Relay);

    // A direct packet has neither region, nor limits.
    settings.flood_max = 0;
    let direct = |facts: &RelayFacts<'_>| {
        let path = [0xA1; 63];
        decide(facts, &packet(Route::Direct, 63, &path), &settings)
    };
    facts.region = None;
    assert_eq!(direct(&facts), RelayDecision::Relay);
    facts.relaying = false;
    assert_eq!(direct(&facts), no(DropReason::RelayOff));
    assert_eq!(direct(&all_wrong), RelayDecision::Opened);
}

/// `simple_repeater/MyMesh.cpp:524-539`
#[test]
fn loop_limits() {
    use LoopDetect::{Minimal, Moderate, Off, Strict};
    for (detect, limits) in [
        (Off, [99, 99, 99]),
        (Minimal, [4, 2, 1]),
        (Moderate, [2, 1, 1]),
        (Strict, [1, 1, 1]),
    ] {
        for (size, limit) in (1..=3_u8).zip(limits) {
            for matches in 0..=6_u8 {
                // Ours, and as many that differ only in their last byte.
                let mut path = Vec::new();
                for _ in 0..matches {
                    path.extend(vec![0xA1; size.into()]);
                    path.extend(vec![0xA1; usize::from(size) - 1]);
                    path.push(0xA2);
                }
                let path = PathRef::parse((size - 1) << 6 | (2 * matches), &path).unwrap();
                assert_eq!(
                    is_looped(path, &OWN, detect),
                    matches >= limit,
                    "{detect:?} {size} {matches}"
                );
            }
        }
    }
}

/// The count has six bits, so there is no way to add one more hop.
#[test]
fn count_63_not_relayed() {
    let mut settings = settings();
    settings.loop_detect = LoopDetect::Off;
    for (path_len, relayed) in [
        (62, true),
        (63, false),
        (0x40 | 31, true),
        (0x40 | 32, false),
        (0x80 | 20, true),
        (0x80 | 21, false),
    ] {
        let hashes = usize::from(path_len & 63) * (usize::from(path_len >> 6) + 1);
        let path = [1; 64];
        let packet = packet(Route::Flood, path_len, &path[..hashes]);
        let expected = if relayed {
            RelayDecision::Relay
        } else {
            RelayDecision::No(DropReason::PathFull)
        };
        assert_eq!(
            relay_decision(&packet, &FACTS, &settings),
            expected,
            "{path_len:#x}"
        );
    }
}

struct Repeater {
    node: StockNode,
    now: u64,
}

impl Repeater {
    fn run(&mut self, ms: u64) {
        for _ in 0..ms {
            self.now += 1;
            assert_eq!(self.node.run(self.now), Run::Running);
        }
    }

    fn command(&mut self, line: &str) {
        self.node.serial_in(format!("{line}\r").as_bytes());
        self.run(3);
        let reply = String::from_utf8(self.node.serial_out()).unwrap();
        assert!(reply.contains("OK"), "{line}: {reply}");
    }

    fn relays(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        assert!(self.node.receive(frame, 8.0, -80.0, true));
        self.run(2);
        let sent = self.node.take_frame();
        if sent.is_some() {
            self.node.send_done();
        }
        self.run(2);
        sent
    }
}

#[derive(Clone, Debug)]
struct Flood {
    /// None, an unknown one, the code 0, or one of the two.
    region: u8,
    size: u8,
    hops: u8,
    /// Which hops are our own.
    own: Vec<bool>,
    advert: bool,
}

fn flood() -> impl Strategy<Value = Flood> {
    (
        0..5_u8,
        1..=3_u8,
        0..=12_u8,
        prop::collection::vec(prop::bool::weighted(0.2), 12),
        any::<bool>(),
    )
        .prop_map(|(region, size, hops, own, advert)| Flood {
            region,
            size,
            hops,
            own,
            advert,
        })
}

/// Random floods into a repeater with random settings: the same ones are relayed.
#[test]
fn decisions_match_stock() {
    let lib = StockLib::open(Version::Current, Program::Repeater).unwrap();
    let node = StockNode::boot(&lib, 5, Files::new()).unwrap();
    let mut stock = Repeater { node, now: 0 };
    stock.run(5);
    for line in [
        "set txdelay 0",
        "region put yes",
        "region put no",
        "region denyf no",
    ] {
        stock.command(line);
    }
    let functions = Functions::open(Version::Current).unwrap();
    let sender = functions.key_pair(&[9; 32]).private;
    let own = PublicKey(stock.node.public_key());

    let mut rows: [Option<RegionRow>; 2] = [None, None];
    let mut meta = RegionMeta::EMPTY;
    let mut regions = RegionsMut::new(&mut rows, &mut meta);
    let yes = regions.put("yes", RegionId::WILDCARD).unwrap();
    regions.allow_floods(yes, true).unwrap();
    regions.put("no", RegionId::WILDCARD).unwrap();

    let state = std::cell::RefCell::new((stock, 0_u32, [0_u32; 2], meta));
    let limit = || prop::sample::select(vec![0_u8, 1, 3, 8, 64, 64, 64, 64, 64, 64]);
    let detect = prop::sample::select(vec![
        (LoopDetect::Off, "off"),
        (LoopDetect::Minimal, "minimal"),
        (LoopDetect::Moderate, "moderate"),
        (LoopDetect::Strict, "strict"),
    ]);
    let limits = [
        limit().boxed(),
        prop_oneof![limit(), Just(64)].boxed(),
        limit().boxed(),
    ];
    proptest!(ProptestConfig::with_cases(256), |(
        limits in limits, (detect, name) in detect, wildcard: bool,
        floods in prop::collection::vec(flood(), 1..12),
    )| {
        let (stock, number, counts, meta) = &mut *state.borrow_mut();
        let [all, unscoped, adverts] = limits;
        stock.command(&format!("set flood.max {all}"));
        stock.command(&format!("set flood.max.unscoped {unscoped}"));
        stock.command(&format!("set flood.max.advert {adverts}"));
        stock.command(&format!("set loop.detect {name}"));
        stock.command(if wildcard { "region allowf *" } else { "region denyf *" });
        meta.wildcard_floods = wildcard;
        let mut settings = settings();
        settings.flood_max = all;
        settings.flood_max_unscoped = unscoped;
        settings.flood_max_advert = adverts;
        settings.loop_detect = detect;

        for flood in floods {
            *number += 1;
            // No payload twice, or it is dropped as a copy.
            let (payload_type, payload) = if flood.advert {
                let advert = functions.packet(&PacketSpec {
                    kind: PayloadType::Advert.bits(),
                    route: 1,
                    hash_size: 1,
                    sender: Some(&sender),
                    plain: &[0x01],
                    time: *number,
                    ..PacketSpec::default()
                }).unwrap();
                (PayloadType::Advert, advert[2..].to_vec())
            } else {
                (PayloadType::GrpTxt, number.to_le_bytes().repeat(5))
            };
            let of = |name| code(&key(name), payload_type, &payload).0;
            let route = match flood.region {
                0 => Route::Flood,
                1 => Route::TransportFlood(codes(of("unknown"))),
                2 => Route::TransportFlood(codes([0, 0])),
                3 => Route::TransportFlood(codes(of("yes"))),
                _ => Route::TransportFlood(codes(of("no"))),
            };
            let mut path = Vec::new();
            for own_hop in &flood.own[..flood.hops.into()] {
                let first = if *own_hop { own.0[0] } else { own.0[0] ^ 1 };
                path.push(first);
                path.extend(&own.0[1..flood.size.into()]);
            }
            let packet = Packet::new(
                route,
                payload_type,
                PathRef::parse((flood.size - 1) << 6 | flood.hops, &path).unwrap(),
                &payload,
            ).unwrap();
            let facts = RelayFacts {
                own: &own,
                relaying: true,
                opened: false,
                region: Regions::new(&rows, meta).of_packet(route, payload_type, &payload),
            };
            let ours = relay_decision(&packet, &facts, &settings) == RelayDecision::Relay;

            let mut frame = [0; MAX_FRAME];
            let len = packet.write(&mut frame).unwrap();
            let theirs = stock.relays(&frame[..len]);
            prop_assert_eq!(ours, theirs.is_some(), "{:?} {:?}", flood, packet);
            if let Some(theirs) = theirs {
                let mut path = PathBuf::from(packet.path);
                path.push(own.path_hash(packet.path.hash_size())).unwrap();
                let relayed = Packet { path: path.as_ref(), ..packet };
                let len = relayed.write(&mut frame).unwrap();
                prop_assert_eq!(&theirs, &frame[..len]);
            }
            counts[usize::from(ours)] += 1;
        }
    });
    let (_, _, counts, _) = state.into_inner();
    assert!(counts.iter().all(|n| *n > 50), "{counts:?}");
}
