//! Delays and priorities, compared with MeshCore.

use amigo_core::config::{BoardLimits, Profile};
use amigo_core::settings::Rules;
use amigo_core::timing::{
    ACK_GAP, BUSY_LIMIT, DelayRange, ack_copies, busy_retry, direct_priority, discovery_delay,
    flood_priority, multipart_ack_delay, relay_delay, relay_priority, rx_delay, score,
};
use amigo_core::{Settings, timing};
use amigo_proto::{Packet, PathRef, PayloadType, Route, TransportCode};
use amigo_radio::{Db, Dbm, Duration, Hertz, LoraParams};
use amigo_stock::{Files, Functions, Program, Run, StockLib, StockNode, Version};
use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::SeedableRng;

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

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

fn rng() -> ChaCha20Rng {
    ChaCha20Rng::from_seed([7; 32])
}

/// `RadioLibWrappers.cpp:226-245`, bit for bit.
#[test]
fn score_table() {
    let mut stock = Functions::open(Version::Current).unwrap();
    for sf in 5..=12 {
        stock.set_radio(62.5, sf, 5);
        for quarters in -128..=127_i16 {
            for len in [1, 2, 20, 100, 200, 254, 255] {
                let ours = score(Db(quarters), sf, len);
                let theirs = stock.packet_score(f32::from(quarters) / 4.0, len);
                assert_eq!(ours.to_bits(), theirs.to_bits(), "{quarters} SF{sf} {len}");
            }
        }
    }
    assert_eq!(score(Db::from_whole(-10), 8, 20), 0.0, "at the threshold");
    assert_eq!(score(Db::from_whole(0), 8, 128), 0.5);
    assert_eq!(score(Db::from_whole(20), 8, 20), 1.0);
}

/// `simple_repeater/MyMesh.cpp:670-673`, `Dispatcher.cpp:243-253`
#[test]
fn rx_delay_matches_stock() {
    let stock = Functions::open(Version::Current).unwrap();
    let mut waits = 0;
    for base in [0.0, 0.5, 1.0, 1.5, 2.0, 5.3, 10.0, 20.0] {
        for score in (0..=100).map(|n| n as f32 / 100.0) {
            for airtime in [1, 30, 163, 714, 1513, 9_000, 28_590] {
                let ours = rx_delay(base, score, ms(airtime)).as_millis();
                let raw = stock.rx_delay(base, score, airtime as u32);
                let theirs = if raw < 50 { 0 } else { raw.min(32_000) };
                // The two calculate the power with different libraries.
                assert!(
                    ours.abs_diff(theirs as u64) <= 1 || raw.abs_diff(50) <= 1,
                    "{base} {score} {airtime}: {ours} {raw}"
                );
                waits += u32::from(ours > 0);
            }
        }
    }
    assert!(waits > 1000);
}

#[test]
fn rx_delay_threshold_50() {
    // 10 to the power of 0.85 - 0, less 1, is 6.0795.
    assert_eq!(rx_delay(10.0, 0.0, ms(8)), Duration::ZERO, "48 ms");
    assert_eq!(rx_delay(10.0, 0.0, ms(9)), ms(54));
    assert_eq!(rx_delay(10.0, 0.85, ms(30_000)), Duration::ZERO);
    assert_eq!(rx_delay(10.0, 1.0, ms(30_000)), Duration::ZERO, "negative");
    assert_eq!(rx_delay(0.0, 0.0, ms(30_000)), Duration::ZERO, "off");
    // Exactly at the border: 2 to the power of 1, less 1.
    assert_eq!(rx_delay(2.0, 0.85 - 1.0, ms(49)), Duration::ZERO);
    assert_eq!(rx_delay(2.0, 0.85 - 1.0, ms(50)), ms(50));
}

#[test]
fn rx_delay_cap() {
    assert_eq!(rx_delay(2.0, 0.85 - 1.0, ms(31_999)), ms(31_999));
    assert_eq!(rx_delay(2.0, 0.85 - 1.0, ms(32_001)), ms(32_000));
    assert_eq!(rx_delay(20.0, 0.0, ms(1 << 40)), ms(32_000));
}

/// `simple_repeater/MyMesh.cpp:675-682`
#[test]
fn relay_delay_matches_stock() {
    let mut stock = Functions::open(Version::Current).unwrap();
    let bytes = [0; 184];
    let codes = [TransportCode([1, 2]), TransportCode([0, 0])];
    let mut settings = settings();
    for (khz, sf, cr) in [
        (62.5_f32, 8, 5),
        (62.5, 12, 8),
        (250.0, 10, 5),
        (500.0, 7, 5),
    ] {
        stock.set_radio(khz, sf, cr);
        let lora = LoraParams {
            bandwidth: Hertz((khz * 1000.0) as u32),
            sf,
            cr,
        };
        for factor in [0.0, 0.2, 0.3, 0.5, 1.0, 1.7, 2.0] {
            for path_len in [0, 1, 7, 63, 0x41, 0x60, 0x81, 0x95] {
                for payload in [0, 1, 20, 184] {
                    let packet = |route| {
                        let hashes = usize::from(path_len & 63) * (usize::from(path_len >> 6) + 1);
                        Packet {
                            route,
                            payload_type: PayloadType::TxtMsg,
                            path: PathRef::parse(path_len, &bytes[..hashes]).unwrap(),
                            payload: &bytes[..payload],
                        }
                    };
                    for (route, direct) in [
                        (Route::Flood, false),
                        (Route::TransportFlood(codes), false),
                        (Route::Direct, true),
                        (Route::TransportDirect(codes), true),
                    ] {
                        // The other factor must have no effect.
                        settings.tx_delay_factor = if direct { 1.3 } else { factor };
                        settings.direct_tx_delay_factor = if direct { factor } else { 1.3 };
                        let ours = relay_delay(&packet(route), &lora, &settings).longest();
                        let theirs = stock.relay_delay_max(direct, factor, path_len, payload);
                        assert_eq!(ours, ms(theirs.into()), "{lora:?} {factor} {path_len}");
                    }
                }
            }
        }
    }
}

fn small_range(factor: f32) -> [DelayRange; 2] {
    let lora = LoraParams {
        bandwidth: Hertz(500_000),
        sf: 5,
        cr: 5,
    };
    let packet = Packet {
        route: Route::Flood,
        payload_type: PayloadType::Control,
        path: PathRef::parse(0, &[]).unwrap(),
        payload: &[0; 40],
    };
    let mut settings = settings();
    settings.tx_delay_factor = factor;
    [
        relay_delay(&packet, &lora, &settings),
        discovery_delay(&packet, &lora, &settings),
    ]
}

#[test]
fn tx_delay_range_inclusive() {
    for (range, step) in small_range(0.2).into_iter().zip([1, 4]) {
        // `trunc(8 * 0.2)` is 1 ms, and five times that is the most.
        assert_eq!(range.longest(), ms(5 * step));
        let mut rng = rng();
        let mut counts = [0_u32; 6];
        for _ in 0..6_000 {
            let picked = range.pick(&mut rng).as_millis();
            assert_eq!(picked % step, 0);
            counts[(picked / step) as usize] += 1;
        }
        for count in counts {
            assert!((850..1_150).contains(&count), "{counts:?}");
        }
    }
    let [none, _] = small_range(0.0);
    assert_eq!(none.pick(&mut rng()), Duration::ZERO);
}

/// A remainder would pick the lower half of these twice as often.
#[test]
fn long_delays_are_picked_evenly() {
    let [range, _] = small_range(80_000_000.0);
    let longest = range.longest().as_millis();
    assert!(
        (3_000_000_000..3_500_000_000).contains(&longest),
        "{longest}"
    );
    let mut rng = rng();
    let low = (0..10_000)
        .filter(|_| range.pick(&mut rng).as_millis() <= longest / 2)
        .count();
    assert!((4_800..5_200).contains(&low), "{low}");
}

/// `Mesh.cpp:373,379-402`
#[test]
fn acknowledgement_delays() {
    assert_eq!(multipart_ack_delay(ms(70), 0), ms(370));
    assert_eq!(multipart_ack_delay(ms(70), 1), ms(670));
    assert_eq!(multipart_ack_delay(ms(0), 15), ms(4_800));
    let copies = |extra| ack_copies(extra, ms(70)).collect::<Vec<_>>();
    assert_eq!(copies(0), [(0, ms(70))]);
    assert_eq!(copies(1), [(1, ms(70)), (0, ms(370))]);
    assert_eq!(copies(2)[2], (0, ms(70) + ACK_GAP * 2));
}

struct Repeater {
    node: StockNode,
    now: u64,
}

impl Repeater {
    fn new(seed: u64) -> Self {
        let lib = StockLib::open(Version::Current, Program::Repeater).unwrap();
        let node = StockNode::boot(&lib, seed, Files::new()).unwrap();
        let mut new = Self { node, now: 0 };
        new.run(5);
        for line in ["set txdelay 0", "set direct.txdelay 0"] {
            new.command(line);
        }
        new
    }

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

    fn receive(&mut self, frame: &[u8]) {
        assert!(self.node.receive(frame, 8.0, -80.0, true));
        self.run(1);
    }
}

/// `Mesh.cpp:29-31`, `Dispatcher.cpp:287-305`
#[test]
fn busy_channel_matches_stock() {
    assert_eq!(BUSY_LIMIT, ms(4000));
    let mut rng = rng();
    let mut counts = [0; 3];
    for _ in 0..3_000 {
        let wait = busy_retry(&mut rng).as_millis();
        assert_eq!(wait % 120, 0);
        counts[usize::try_from(wait / 120).unwrap() - 1] += 1;
    }
    assert!(
        counts.iter().all(|n| (850..1_150).contains(n)),
        "{counts:?}"
    );

    // A repeater asks one millisecond after each of its waits is over. So the time until it sends
    // anyway shows how often it asked, and that every wait was a multiple of 120 ms.
    for seed in 1..=8 {
        let mut stock = Repeater::new(seed);
        stock.node.set_channel(true, false, -80.0);
        stock.receive(&[0x15, 0, 1, 2, 3, 4, 5]);
        let since = stock.now;
        while stock.node.take_frame().is_none() {
            stock.run(1);
        }
        let waited = stock.now - since;
        assert!(waited > 4_000 && waited <= 4_361, "{waited}");
        let asked = waited % 120;
        let steps = (waited - asked) / 120;
        assert!((asked..=3 * asked).contains(&steps), "{waited}");
    }
}

/// `Mesh.cpp:64,106,354,637-739`. Packets that wait for a channel, and then go out by priority.
#[test]
fn priorities_match_stock() {
    let mut stock = Repeater::new(3);
    let own = stock.node.public_key()[0];
    stock.node.set_channel(true, false, -80.0);

    // Our own advert, which waits for 1.5 s before it counts.
    stock.command("advert");
    stock.run(1_000);
    let flood = |hops: u8, mark| {
        let mut frame = vec![0x15, hops];
        frame.extend((0..hops).map(|n| own ^ (n + 1)));
        frame.extend([mark; 8]);
        frame
    };
    let mut trace = vec![0x26, 0, 1, 2, 3, 4, 5, 6, 7, 8, 0, own];
    trace.push(own ^ 1);
    let direct = [0x0A, 2, own, own ^ 1, 1, 2, 3, 4, 5, 6, 7, 8, 9];
    for frame in [
        &flood(5, 1),
        &trace,
        &flood(3, 2),
        &flood(1, 3),
        &flood(3, 4),
    ] {
        stock.receive(frame);
    }
    stock.receive(&direct);
    stock.run(600);
    // With the advert that it sends some time after its start.
    assert_eq!(stock.node.queue().waiting, 8);
    stock.node.set_channel(false, false, -120.0);

    let mut sent = Vec::new();
    while sent.len() < 7 {
        stock.run(1);
        if let Some(frame) = stock.node.take_frame() {
            stock.run(1);
            stock.node.send_done();
            sent.push(frame);
        }
    }
    let priority = |frame: &Vec<u8>| {
        let packet = Packet::parse(frame).unwrap();
        if packet.payload_type == PayloadType::Advert {
            flood_priority(PayloadType::Advert)
        } else {
            relay_priority(&packet)
        }
    };
    let order: Vec<u8> = sent.iter().map(priority).collect();
    assert_eq!(order, [0, 2, 3, 4, 4, 5, 6]);
}

/// `Mesh.cpp:637-739`
#[test]
fn own_priorities() {
    use PayloadType::{Ack, Advert, Path, Trace, TxtMsg};
    assert_eq!(
        [TxtMsg, Ack, Path, Advert].map(flood_priority),
        [1, 1, 2, 3]
    );
    assert_eq!(
        [TxtMsg, Ack, Path, Advert, Trace].map(direct_priority),
        [0, 0, 1, 0, 5]
    );
    assert_eq!(timing::ZERO_HOP_PRIORITY, 0);
}
