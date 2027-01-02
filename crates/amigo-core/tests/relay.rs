//! The same frames for a MeshCore repeater and for our core, with the same key and settings. Both
//! must send the same bytes in the same order.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use amigo_core::config::{BoardLimits, Profile, StartKind};
use amigo_core::core::Core;
use amigo_core::settings::{RelayMode, Rules};
use amigo_core::types::{ClockMark, EpochSecs, IdentityKeys, IdentitySlot, Link, TxToken};
use amigo_core::{Action, Actions, BootState, CoreResources, Event, NodeConfig, Settings};
use amigo_radio::{Access, Db, Dbm, Hertz, Instant, LoraParams, RadioState};
use amigo_stock::{
    Files, Functions, PacketSpec, Program, RadioSettings, StockLib, StockNode, Version,
};
use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::SeedableRng;

const TRANSPORT_FLOOD: u8 = 0;
const FLOOD: u8 = 1;
const DIRECT: u8 = 2;
const TRANSPORT_DIRECT: u8 = 3;

const TEXT: u8 = 2;
const ACK: u8 = 3;
const ADVERT: u8 = 4;
const GROUP_TEXT: u8 = 5;
const TRACE: u8 = 9;
const MULTIPART: u8 = 10;

/// A frame, and the millisecond in which its transmission began.
type Sent = (u64, Vec<u8>);

// ---- The two nodes ----

/// A MeshCore program and a radio.
struct Stock {
    node: StockNode,
    now: u64,
    sending_until: Option<u64>,
    sent: Vec<Sent>,
}

impl Stock {
    fn boot(program: Program) -> Self {
        let lib = StockLib::open(Version::Current, program).unwrap();
        Self {
            node: StockNode::boot(&lib, 5, Files::new()).unwrap(),
            now: 0,
            sending_until: None,
            sent: Vec::new(),
        }
    }

    fn step(&mut self) {
        self.now += 1;
        if self.sending_until.take_if(|end| *end <= self.now).is_some() {
            self.node.send_done();
        }
        let _ = self.node.run(self.now);
        if let Some(frame) = self.node.take_frame() {
            let airtime = u64::from(self.node.airtime_us(frame.len())) / 1000;
            self.sending_until = Some(self.now + airtime + 1);
            self.sent.push((self.now, frame));
        }
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms {
            self.step();
        }
    }

    fn command(&mut self, line: &str) -> String {
        self.node.serial_out();
        self.node.serial_in(format!("{line}\r").as_bytes());
        self.run(5);
        String::from_utf8(self.node.serial_out()).unwrap()
    }

    fn hear(&mut self, frame: &[u8]) {
        assert!(self.node.receive(frame, 8.0, -80.0, true));
    }
}

/// Our core as a repeater, and a radio.
struct Ours {
    core: Core<'static>,
    actions: Actions,
    now: u64,
    clear: bool,
    sending: Option<(TxToken, u64)>,
    sent: Vec<Sent>,
}

impl Ours {
    fn boot(keys: IdentityKeys, radio: RadioSettings, options: &Options) -> Self {
        let config = NodeConfig {
            profile: Profile::Repeater,
            relay_allowed: true,
            sleeps: false,
            board: BoardLimits {
                min_frequency: Hertz(0),
                max_frequency: Hertz(u32::MAX),
                min_power: Dbm(i16::MIN),
                max_power: Dbm(i16::MAX),
                default_power: Dbm::from_whole(22),
                fem_rx_gain: false,
                fem_tx_gain: false,
                adc_multiplier: false,
            },
            settings: &[],
            channels: &[],
            signers: &[],
            contacts: &[],
            version: "",
            board_name: "",
            build_date: "",
            build_time: EpochSecs(1_800_000_000),
        };
        let mut settings = Settings::new(Rules::new(&config, true));
        settings.radio.frequency = Some(Hertz((radio.freq_mhz * 1e6) as u32));
        settings.radio.lora = LoraParams {
            bandwidth: Hertz((radio.bw_khz * 1e3) as u32),
            sf: radio.sf,
            cr: radio.cr,
        };
        settings.relay = RelayMode::On;
        settings.multi_acks = options.multi_acks;
        for identity in &mut settings.identities {
            (identity.advert_interval, identity.flood_advert_interval) = (0, 0);
        }
        if !options.delays {
            settings.tx_delay_factor = 0.0;
            settings.direct_tx_delay_factor = 0.0;
        }
        let state = BootState {
            config,
            settings,
            keys: [None, Some(keys)],
            keys_created: [EpochSecs(0); 2],
            clock_mark: ClockMark::default(),
            time: None,
            airtime: None,
            radio: RadioState::Starting,
            start: StartKind::PowerOn,
            sleep: None,
            signers_lost: false,
            random: true,
        };
        let resources: &'static mut CoreResources = Box::leak(Box::new(CoreResources::new()));
        let rng = ChaCha20Rng::from_seed([5; 32]);
        let mut node = Self {
            core: Core::new(resources, state, rng, Instant::from_micros(0)),
            actions: Actions::new(),
            now: 0,
            clear: true,
            sending: None,
            sent: Vec::new(),
        };
        node.handle(Event::Tick);
        node
    }

    fn handle(&mut self, event: Event<'_>) {
        let now = Instant::from_micros(self.now * 1000);
        self.core.handle(now, event, &mut self.actions);
        self.carry_out();
    }

    fn carry_out(&mut self) {
        let mut results = Vec::new();
        assert_eq!(self.actions.lost(), 0);
        for action in self.actions.iter() {
            match action {
                Action::Transmit {
                    token,
                    access: Access::IfClear,
                    ..
                } if !self.clear => results.push(Event::ChannelBusy(token)),
                Action::Transmit { token, slot, .. } => {
                    let frame = self.core.frame(slot).to_vec();
                    let lora = self.core.settings().radio.lora;
                    let airtime = amigo_radio::airtime::time_on_air(&lora, frame.len());
                    let end = self.now + airtime.as_micros() / 1000 + 1;
                    assert_eq!(self.sending.replace((token, end)), None);
                    self.sent.push((self.now, frame));
                }
                Action::Persist { token, .. } => results.push(Event::Persisted {
                    token,
                    result: Ok(()),
                }),
                _ => {}
            }
        }
        self.actions.clear();
        for event in results {
            self.handle(event);
        }
    }

    fn step(&mut self) {
        self.now += 1;
        let now = Instant::from_micros(self.now * 1000);
        if let Some((token, _)) = self.sending.take_if(|(_, end)| *end <= self.now) {
            self.handle(Event::TxDone(token));
        }
        if self.core.next_deadline().is_some_and(|due| due <= now) {
            self.handle(Event::Tick);
        }
        while self.core.work(now, &mut self.actions) {
            self.carry_out();
        }
        self.carry_out();
    }

    fn hear(&mut self, frame: &[u8]) {
        let lora = self.core.settings().radio.lora;
        self.handle(Event::Received {
            link: Link::LORA,
            bytes: frame,
            snr: Db::from_whole(8),
            rssi: Dbm::from_whole(-80),
            airtime: amigo_radio::airtime::time_on_air(&lora, frame.len()),
        });
    }
}

struct Options {
    delays: bool,
    multi_acks: u8,
}

/// The same node twice.
struct Pair {
    stock: Stock,
    ours: Ours,
    /// The first bytes of their key.
    hash: [u8; 3],
    functions: Functions,
}

impl Pair {
    fn new(options: &Options) -> Self {
        let mut stock = Stock::boot(Program::Repeater);
        for line in ["set advert.interval 0", "set flood.advert.interval 0"] {
            assert!(stock.command(line).contains("OK"), "{line}");
        }
        if !options.delays {
            assert!(stock.command("set txdelay 0").contains("OK"));
            assert!(stock.command("set direct.txdelay 0").contains("OK"));
        }
        let line = format!("set multi.acks {}", options.multi_acks);
        assert!(stock.command(&line).contains("OK"));
        // Past its first advert.
        stock.run(30_000);
        stock.sent.clear();

        let reply = stock.command("get prv.key");
        let digits = reply.trim().rsplit(' ').next().unwrap().as_bytes();
        let byte = |two: &[u8]| u8::from_str_radix(str::from_utf8(two).unwrap(), 16).unwrap();
        let private: Vec<u8> = digits.chunks(2).map(byte).collect();
        let keys = IdentityKeys::from_private(&private.try_into().unwrap()).unwrap();
        assert_eq!(keys.public().0, stock.node.public_key());

        let mut ours = Ours::boot(keys, stock.node.radio(), options);
        for _ in 0..30_000 {
            ours.step();
        }
        ours.sent.clear();
        let key = ours.core.public_key(IdentitySlot::Relay).unwrap().0;
        Self {
            stock,
            ours,
            hash: [key[0], key[1], key[2]],
            functions: Functions::open(Version::Current).unwrap(),
        }
    }

    fn run(&mut self, ms: u64) {
        self.stock.run(ms);
        for _ in 0..ms {
            self.ours.step();
        }
    }

    fn hear(&mut self, frame: &[u8]) {
        self.stock.hear(frame);
        self.ours.hear(frame);
    }

    /// What both have sent since the last time, with the time since now.
    fn take(&mut self) -> [Vec<Sent>; 2] {
        [&mut self.stock.sent, &mut self.ours.sent].map(std::mem::take)
    }

    /// Both hear these frames, one after the other. Returns what both have sent then.
    #[track_caller]
    fn same(&mut self, what: &str, frames: &[&[u8]]) -> Vec<Vec<u8>> {
        self.same_within(50, what, frames)
    }

    /// The same. A delay may be this long.
    #[track_caller]
    fn same_within(&mut self, ms: u64, what: &str, frames: &[&[u8]]) -> Vec<Vec<u8>> {
        for frame in frames {
            self.hear(frame);
            self.run(ms);
            while self.stock.sending_until.is_some() || self.ours.sending.is_some() {
                self.run(10);
            }
        }
        let (begin_stock, begin_ours) = (self.stock.now, self.ours.now);
        let [stock, ours] = self.take();
        let bytes = |sent: &[Sent]| -> Vec<Vec<u8>> {
            sent.iter().map(|(_, frame)| frame.clone()).collect()
        };
        assert_eq!(bytes(&ours), bytes(&stock), "{what}: {frames:02x?}");
        for ((ours, _), (stock, _)) in ours.iter().zip(&stock) {
            let (ours, stock) = (begin_ours - ours, begin_stock - stock);
            let apart = ours.abs_diff(stock);
            assert!(apart <= 20, "{what}: {apart} ms apart: {frames:02x?}");
        }
        bytes(&stock)
    }

    /// One path hash of ours, and others.
    fn path(&self, size: usize, others: usize) -> Vec<u8> {
        let mut path = self.hash[..size].to_vec();
        path.extend(other_hashes(self.hash[0], size, others));
        path
    }
}

/// Path hashes that are not ours.
fn other_hashes(ours: u8, size: usize, count: usize) -> Vec<u8> {
    (0..count * size)
        .map(|i| ours ^ (1 + (i * 7 % 250) as u8))
        .collect()
}

/// A frame as it goes on air. `route` with regions has two codes, 0 being the usual second one.
fn frame(kind: u8, route: u8, codes: [u8; 4], size: usize, path: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![kind << 2 | route];
    if route == TRANSPORT_FLOOD || route == TRANSPORT_DIRECT {
        frame.extend(codes);
    }
    frame.push((((size - 1) << 6) | (path.len() / size)) as u8);
    frame.extend(path);
    frame.extend(payload);
    frame
}

/// Contents that differ from each other.
struct Payloads(u32);

impl Payloads {
    fn next(&mut self, len: usize) -> Vec<u8> {
        self.0 += 1;
        let mut payload = vec![0x15; len];
        for (to, from) in payload.iter_mut().rev().zip(self.0.to_le_bytes()) {
            *to = from;
        }
        payload
    }
}

const NO_CODES: [u8; 4] = [0; 4];

// ---- The same ----

/// Floods and direct packets of each type, route and size of hash, on their way and at their end.
#[test]
fn same_bytes_as_stock() {
    let pair = &mut Pair::new(&Options {
        delays: false,
        multi_acks: 0,
    });
    let mut payloads = Payloads(0);
    let mut relayed: BTreeMap<(u8, u8), usize> = BTreeMap::new();
    for kind in 0..16 {
        for route in [FLOOD, TRANSPORT_FLOOD, DIRECT, TRANSPORT_DIRECT] {
            if kind == TRACE && route >= DIRECT {
                continue; // below
            }
            for (size, hops) in [(1, 0), (1, 1), (1, 5), (2, 0), (2, 3), (3, 1), (3, 8)] {
                for codes in [NO_CODES, [0x12, 0x34, 0, 0]] {
                    let path = match route {
                        FLOOD | TRANSPORT_FLOOD => other_hashes(pair.hash[0], size, hops),
                        _ if hops == 0 => Vec::new(),
                        _ => pair.path(size, hops - 1),
                    };
                    let payload = payloads.next(50);
                    let heard = frame(kind, route, codes, size, &path, &payload);
                    let sent = pair.same("each kind", &[&heard, &heard]);
                    *relayed.entry((kind, route)).or_default() += sent.len();
                }
            }
        }
    }
    // Both were busy, and not only silent together.
    for kind in [0, 1, 2, 3, 5, 6, 7, 8] {
        assert_eq!(relayed[&(kind, FLOOD)], 14, "{kind}");
        assert_eq!(relayed[&(kind, DIRECT)], 10, "{kind}");
    }
    assert_eq!(relayed[&(ADVERT, FLOOD)], 0, "its signature is wrong");
}

/// Contents that are shorter than they should be.
#[test]
fn same_for_short_contents() {
    let pair = &mut Pair::new(&Options {
        delays: false,
        multi_acks: 1,
    });
    let mut payloads = Payloads(0);
    for kind in (0..16).filter(|kind| *kind != TRACE) {
        for route in [FLOOD, DIRECT] {
            for len in [1, 2, 3, 4, 5, 6, 18, 19, 20, 35, 36, 99, 100] {
                let path = match route {
                    FLOOD => other_hashes(pair.hash[0], 1, 2),
                    _ => pair.path(1, 1),
                };
                let heard = frame(kind, route, NO_CODES, 1, &path, &payloads.next(len));
                pair.same_within(700, "short", &[&heard]);
            }
        }
    }
}

/// Packets that name our node, which cannot open them.
#[test]
fn same_for_packets_that_we_cannot_open() {
    let pair = &mut Pair::new(&Options {
        delays: false,
        multi_acks: 0,
    });
    let mut payloads = Payloads(0);
    for kind in [0, 1, TEXT, 7, 8] {
        for route in [FLOOD, DIRECT] {
            let mut payload = payloads.next(60);
            payload[0] = pair.hash[0];
            let direct = pair.path(1, 2);
            let path: &[u8] = if route == FLOOD { &[] } else { &direct };
            let heard = frame(kind, route, NO_CODES, 1, path, &payload);
            let sent = pair.same("to us", &[&heard]);
            assert_eq!(sent.len(), 1);
        }
    }
}

/// Good and forged adverts, from others and with our own key.
#[test]
fn same_for_adverts() {
    let pair = &mut Pair::new(&Options {
        delays: false,
        multi_acks: 0,
    });
    for n in 1..6 {
        let keys = pair.functions.key_pair(&[n; 32]);
        for hops in [0, 3, 8] {
            let made = pair.functions.packet(&PacketSpec {
                kind: ADVERT,
                route: FLOOD,
                hash_size: 1,
                sender: Some(&keys.private),
                plain: b"\x81Anna",
                time: 1_800_000_000 + hops as u32,
                ..PacketSpec::default()
            });
            let payload = &made.unwrap()[2..];
            let path = other_hashes(pair.hash[0], 1, hops);
            let good = frame(ADVERT, FLOOD, NO_CODES, 1, &path, payload);
            let mut forged = good.clone();
            *forged.last_mut().unwrap() ^= 1;
            let sent = pair.same_within(3000, "advert", &[&forged, &good, &good]);
            // Adverts go no further than eight hops. Ours checks one each 1.5 s.
            assert_eq!(sent.len(), usize::from(hops < 8));
        }
    }
    let mut own = [3; 110];
    own[..32].copy_from_slice(&pair.stock.node.public_key());
    let own = frame(ADVERT, FLOOD, NO_CODES, 1, &[], &own);
    assert!(pair.same("own advert", &[&own]).is_empty());
}

/// Our hash is in the path already, as often as the rules allow and more often.
#[test]
fn same_for_loops() {
    let pair = &mut Pair::new(&Options {
        delays: false,
        multi_acks: 0,
    });
    let mut payloads = Payloads(0);
    let mut relayed = 0;
    for size in 1..=3 {
        for times in 0..6 {
            let mut path = other_hashes(pair.hash[0], size, 3);
            for _ in 0..times {
                path.extend(&pair.hash[..size]);
            }
            let heard = frame(GROUP_TEXT, FLOOD, NO_CODES, size, &path, &payloads.next(40));
            relayed += pair.same("loop", &[&heard]).len();
        }
    }
    assert!((3..18).contains(&relayed), "{relayed}");
}

/// A trace gets one signal strength at each hop.
#[test]
fn same_for_traces() {
    let pair = &mut Pair::new(&Options {
        delays: false,
        multi_acks: 0,
    });
    for (flags, size) in [(0, 1), (1, 2)] {
        for hop in [0, 1, 5] {
            let mut payload = vec![hop, flags + 1, 0, 0, 1, 2, 3, 4, flags];
            let before = other_hashes(pair.hash[0], size, hop.into());
            payload.extend(&before);
            payload.extend(pair.path(size, 1));
            let snrs = vec![20; hop.into()];
            let heard = frame(TRACE, DIRECT, NO_CODES, 1, &snrs, &payload);
            let sent = pair.same("trace", &[&heard, &heard]);
            let mut expected = heard.clone();
            expected[1] += 1;
            expected.insert(2 + usize::from(hop), 32);
            assert_eq!(sent, [expected]);
            // It is at somebody else.
            payload[4] ^= 1;
            payload[9 + before.len()] ^= 0x80;
            let heard = frame(TRACE, DIRECT, NO_CODES, 1, &snrs, &payload);
            assert!(pair.same("trace for others", &[&heard]).is_empty());
        }
    }
}

/// Acknowledgements are built anew: without regions, and in two copies if the setting says so. One
/// of several parts and the plain one after it have different hashes, so both go on.
#[test]
fn same_for_acknowledgements() {
    for multi_acks in [0, 1] {
        let pair = &mut Pair::new(&Options {
            delays: false,
            multi_acks,
        });
        let copies = 1 + usize::from(multi_acks);
        let mut payloads = Payloads(0);
        for route in [DIRECT, TRANSPORT_DIRECT] {
            for (size, hops) in [(1, 0), (1, 2), (2, 1), (3, 2)] {
                let path = pair.path(size, hops);
                let code = payloads.next(4);
                let codes = [1, 2, 3, 4];
                let plain = frame(ACK, route, codes, size, &path, &code);
                let sent = pair.same_within(1000, "plain", &[&plain, &plain]);
                assert_eq!(sent.len(), copies);
                assert_eq!(sent[copies - 1][0], ACK << 2 | DIRECT);

                let code = payloads.next(4);
                let part = [&[1 << 4 | ACK], &code[..]].concat();
                let part = frame(MULTIPART, route, codes, size, &path, &part);
                let plain = frame(ACK, route, codes, size, &path, &code);
                let sent = pair.same_within(1500, "parts", &[&part, &part, &plain]);
                assert_eq!(sent.len(), 2 * copies);
            }
        }
    }
}

// ---- Order and delay ----

/// What waits for the channel goes out in the same order.
#[test]
fn same_order_as_stock() {
    let pair = &mut Pair::new(&Options {
        delays: false,
        multi_acks: 0,
    });
    let ours = pair.hash[0];
    let flood = |hops: usize, n: u8| {
        let path = other_hashes(ours, 1, hops);
        frame(GROUP_TEXT, FLOOD, NO_CODES, 1, &path, &[n; 30])
    };
    let trace = [&[7, 7, 7, 7, 1, 2, 3, 4, 0], &pair.path(1, 1)[..]].concat();
    let trace = frame(TRACE, DIRECT, NO_CODES, 1, &[], &trace);
    let text = frame(TEXT, DIRECT, NO_CODES, 1, &pair.path(1, 1), &[9; 30]);
    let frames = [
        flood(6, 1),
        flood(4, 2),
        trace,
        flood(0, 3),
        flood(4, 4),
        text,
        flood(0, 5),
    ];
    pair.stock.node.set_channel(true, true, -80.0);
    pair.ours.clear = false;
    for frame in &frames {
        pair.hear(frame);
        pair.run(20);
    }
    pair.run(1500);
    assert!(pair.ours.sent.is_empty() && pair.stock.sent.is_empty());
    pair.stock.node.set_channel(false, false, -115.0);
    pair.ours.clear = true;
    pair.run(10_000);
    let [stock, ours] = pair.take().map(|sent| {
        let frames = sent.into_iter().map(|(_, frame)| frame);
        frames.collect::<Vec<_>>()
    });
    assert_eq!(stock.len(), frames.len());
    assert_eq!(ours, stock);
    assert_eq!(ours[0][0], TEXT << 2 | DIRECT);
    assert_eq!(ours[1].last(), Some(&3), "the nearest flood first");
}

/// Each delay is picked evenly from the same range.
#[test]
fn same_delays_as_stock() {
    let pair = &mut Pair::new(&Options {
        delays: true,
        multi_acks: 0,
    });
    let mut payloads = Payloads(0);
    for (route, factor) in [(FLOOD, 0.5), (DIRECT, 0.3)] {
        let path = match route {
            FLOOD => other_hashes(pair.hash[0], 1, 2),
            _ => pair.path(1, 2),
        };
        // That of the packet as it goes on.
        let hops = if route == FLOOD { 3 } else { 2 };
        let max = pair
            .functions
            .relay_delay_max(route == DIRECT, factor, hops, 20);
        let mut delays = [Vec::new(), Vec::new()];
        for _ in 0..80 {
            let heard = frame(TEXT, route, NO_CODES, 1, &path, &payloads.next(20));
            let starts = [pair.stock.now, pair.ours.now];
            pair.hear(&heard);
            pair.run(u64::from(max) + 1000);
            for ((sent, start), delays) in pair.take().iter().zip(starts).zip(&mut delays) {
                let [(at, _)] = sent[..] else {
                    panic!("{} frames", sent.len());
                };
                delays.push(at - start);
            }
        }
        let max = u64::from(max);
        for delays in delays {
            let fits: RangeInclusive<u64> = 0..=max + 10;
            assert!(delays.iter().all(|delay| fits.contains(delay)), "{max}");
            for part in 0..4 {
                let part = max * part / 4..max * (part + 1) / 4;
                let count = delays.iter().filter(|delay| part.contains(delay)).count();
                assert!((8..=34).contains(&count), "{count} of {max} in {part:?}");
            }
        }
    }
}

// ---- Different on purpose ----

/// MeshCore's counter of hops overflows into the size of the hashes, and the path is lost. We do
/// not send such a packet.
#[test]
fn full_path_ends_here() {
    let pair = &mut Pair::new(&Options {
        delays: false,
        multi_acks: 0,
    });
    let text = frame(GROUP_TEXT, FLOOD, NO_CODES, 1, &[0x77; 63], &[1; 30]);
    let others = other_hashes(pair.hash[0], 1, 63);
    let trace = [&[1, 2, 3, 4, 5, 6, 7, 8, 0], &others[..], &pair.hash[..1]].concat();
    let trace = frame(TRACE, DIRECT, NO_CODES, 1, &[20; 63], &trace);
    for heard in [text, trace] {
        pair.hear(&heard);
        pair.run(2500);
        let [stock, ours] = pair.take();
        assert_eq!(ours, []);
        assert_eq!(stock.len(), 1, "{heard:02x?} {:?}", pair.stock.node.queue());
        assert_eq!(stock[0].1[..2], [heard[0], 0x40]);
        // One hash less is fine for both.
        let mut shorter = heard.clone();
        shorter[1] -= 1;
        shorter.remove(2);
        *shorter.last_mut().unwrap() ^= u8::from(heard[0] >> 2 != TRACE);
        if heard[0] >> 2 == TRACE {
            shorter.remove(2 + 62 + 9);
            shorter[2 + 62] ^= 1;
        }
        assert_eq!(pair.same("62 hops", &[&shorter]).len(), 1);
    }
}

/// A trace that is too short to hold its fixed fields goes nowhere.
#[test]
fn short_trace_ends_here() {
    let pair = &mut Pair::new(&Options {
        delays: false,
        multi_acks: 0,
    });
    for len in 0..9 {
        let trace = frame(TRACE, DIRECT, NO_CODES, 1, &[], &vec![pair.hash[0]; len]);
        pair.ours.hear(&trace);
        pair.run(1000);
        assert_eq!(pair.ours.sent, []);
    }
}

/// Only 32 bytes of data are signed. MeshCore relays an advert again each time that somebody
/// changes what follows them.
#[test]
fn advert_with_unsigned_data_ends_here() {
    let pair = &mut Pair::new(&Options {
        delays: false,
        multi_acks: 0,
    });
    let keys = pair.functions.key_pair(&[9; 32]);
    let made = pair.functions.packet(&PacketSpec {
        kind: ADVERT,
        route: FLOOD,
        hash_size: 1,
        sender: Some(&keys.private),
        plain: b"\x81A name with exactly 31 letters.",
        time: 1_800_000_000,
        ..PacketSpec::default()
    });
    let good = made.unwrap();
    for n in 0..3 {
        pair.hear(&[&good[..], &[n]].concat());
        pair.run(2500);
        let [stock, ours] = pair.take();
        assert_eq!((stock.len(), ours.len()), (1, 0));
    }
    assert_eq!(pair.same("the signed part", &[&good]).len(), 1);
}

/// A MeshCore companion that relays and is the next hop of an acknowledgement for itself sends on
/// a frame that nobody can read. We do not, see `t2_ack_for_us_is_not_sent_on`.
#[test]
fn stock_sends_on_an_ack_that_was_for_it() {
    let mut stock = Stock::boot(Program::Companion);
    let functions = Functions::open(Version::Current).unwrap();
    let app = |stock: &mut Stock, frame: &[u8]| {
        stock.node.serial_out();
        let len = (frame.len() as u16).to_le_bytes();
        stock.node.serial_in(&[b"<", &len[..], frame].concat());
        stock.run(10);
        stock.node.serial_out()
    };
    stock.run(1000);
    app(&mut stock, b"\x01\0\0\0\0\0\0\0test");
    let mut radio = vec![11];
    radio.extend(869_495_u32.to_le_bytes());
    radio.extend(62_500_u32.to_le_bytes());
    radio.extend([8, 5, 1]);
    assert_eq!(app(&mut stock, &radio)[3..], [0]);

    let friend = functions.key_pair(&[4; 32]).public;
    let mut contact = vec![9];
    contact.extend(friend);
    contact.extend([1, 0, 0xFF]);
    contact.extend([0; 64 + 32 + 4]);
    contact[1 + 32 + 3 + 64] = b'F';
    assert_eq!(app(&mut stock, &contact)[3..], [0]);
    let text = [&[2, 0, 0, 1, 2, 3, 4], &friend[..6], b"Hello"].concat();
    let answer = app(&mut stock, &text);
    assert_eq!(answer[3], 6);
    let code = answer[5..9].to_vec();
    stock.run(5000);
    assert_eq!(stock.sent.len(), 1);

    let path = [stock.node.public_key()[0], 0x55];
    stock.hear(&frame(ACK, DIRECT, NO_CODES, 1, &path, &code));
    stock.run(5000);
    assert_eq!(stock.sent.len(), 2);
    assert_eq!(stock.sent[1].1[0], 0xFF);
}
