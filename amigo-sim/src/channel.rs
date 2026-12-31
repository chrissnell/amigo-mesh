//! The radio channel.
//!
//! It is meant to bring about the situations that routing has to survive, not to predict how far a radio
//! reaches:
//!
//! | Aspect | Model |
//! |---|---|
//! | Loss on the way | Grows with the logarithm of the distance, plus a fixed random part for each pair of nodes. Any link can be set or cut, in one direction or both. |
//! | Reception | The signal must reach the threshold MeshCore assumes, -7.5 dB at SF7 and 2.5 dB lower for each step (`src/helpers/radiolib/RadioLibWrappers.cpp:227-234`). Links can lose frames at random. |
//! | Collision | Frames with the same settings that overlap: one survives only if it is 6 dB stronger than each of the others. |
//! | Damaged frames | A lost frame above the threshold arrives with a wrong checksum, not as silence. |
//! | Half duplex | A node that sends hears nothing, not even the rest of a frame that began before it had finished. Starting to send ends a reception. |
//! | Busy | From a few symbols into the preamble to the end of the frame, at nodes above the threshold. So nodes can be hidden from each other. |
//! | Channel scan, signal strength | From the frames on air at the node. A scan can miss. |
//! | Other settings | Frames with another frequency, bandwidth or spreading factor are not heard and do not collide, but raise the signal strength. |

use amigo_radio::airtime::{preamble_symbols, symbol_time};
use amigo_radio::{Db, Dbm, Duration, Hertz, Instant, LoraParams, RadioConfig};

use crate::clock::{Seed, Stream};
use crate::node::ChannelView;

/// Metres east and north of a common point.
pub type Position = (i32, i32);

/// The numbers of the model. The defaults are our choice.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Channel {
    /// Loss over the first metre.
    pub first_metre: Db,
    /// How much further loss ten times the distance gives.
    pub per_decade: Db,
    /// Standard deviation of the fixed random part of each link.
    pub shadowing: Db,
    /// Noise of the receiver itself.
    pub noise_figure: Db,
    /// How much stronger a frame must be to survive another.
    pub capture: Db,
    /// How many symbols of preamble a receiver needs to notice a frame.
    pub detect_symbols: u32,
    /// How often a channel scan misses a frame, in a million.
    pub scan_misses: u32,
    /// The highest signal-to-noise ratio a radio reports.
    pub best_snr: Db,
}

impl Default for Channel {
    fn default() -> Self {
        Channel {
            first_metre: Db::from_whole(32),
            per_decade: Db::from_whole(30),
            shadowing: Db::from_whole(4),
            noise_figure: Db::from_whole(6),
            capture: Db::from_whole(6),
            detect_symbols: 4,
            scan_misses: 10_000,
            best_snr: Db::from_whole(12),
        }
    }
}

impl Channel {
    pub fn noise_floor(&self, bandwidth: Hertz) -> Dbm {
        let thermal = -174.0 + 10.0 * log10(f64::from(bandwidth.0.max(1)));
        Dbm(quarters(thermal)) + self.noise_figure
    }

    fn loss_over(&self, a: Position, b: Position) -> Db {
        let square = |a: i32, b: i32| (f64::from(a) - f64::from(b)) * (f64::from(a) - f64::from(b));
        let metres = (square(a.0, b.0) + square(a.1, b.1)).sqrt().max(1.0);
        self.first_metre + Db((f64::from(self.per_decade.0) * log10(metres)).round() as i16)
    }

    /// The time from the start of a frame until a receiver notices it.
    fn detect_time(&self, lora: &LoraParams) -> Duration {
        symbol_time(lora) * self.detect_symbols
    }
}

/// The lowest signal-to-noise ratio at which a frame is received.
pub fn threshold(sf: u8) -> Db {
    // In quarters of a dB. Below SF7, where MeshCore has no value, the steps go on.
    Db(-30 - 10 * (i16::from(sf.clamp(5, 12)) - 7))
}

/// Whether radios with these settings hear each other. The header of a frame states its coding rate, so
/// that may differ, and a receiver follows a sender that is off by up to a quarter of the bandwidth.
pub fn hears(a: &RadioConfig, b: &RadioConfig) -> bool {
    a.lora.bandwidth == b.lora.bandwidth
        && a.lora.sf == b.lora.sf
        && a.frequency.0.abs_diff(b.frequency.0) <= a.lora.bandwidth.0 / 4
}

fn quarters(db: f64) -> i16 {
    (db * 4.0).round() as i16
}

/// The logarithm from plain arithmetic. That of the system's library differs between computers in the last
/// digit, and then so could a run.
fn log10(mut x: f64) -> f64 {
    let mut whole = 0.0;
    while x >= 10.0 {
        x /= 10.0;
        whole += 1.0;
    }
    while x < 1.0 {
        x *= 10.0;
        whole -= 1.0;
    }
    let root = x.sqrt().sqrt(); // below 1.78, where the series needs few terms
    let y = (root - 1.0) / (root + 1.0);
    let (mut power, mut sum) = (y, 0.0);
    for n in 0..14 {
        sum += power / f64::from(2 * n + 1);
        power *= y * y;
    }
    whole + 4.0 * 2.0 * sum / std::f64::consts::LN_10
}

/// One direction between two nodes.
pub(crate) struct Path {
    from_position: Db,
    set: Option<Db>,
    pub cut: bool,
    /// Frames lost at random, in a million.
    pub losses: u32,
    draws: Stream,
}

impl Path {
    pub fn new(
        seed: Seed,
        channel: &Channel,
        from: (&str, Position),
        to: (&str, Position),
    ) -> Path {
        // The same in both directions, as on a real path.
        let (first, second) = if from.0 < to.0 {
            (from.0, to.0)
        } else {
            (to.0, from.0)
        };
        let shadow = seed
            .stream(&format!("shadow {first:?} {second:?}"))
            .normal(channel.shadowing.0.into());
        Path {
            from_position: channel.loss_over(from.1, to.1) + Db(shadow as i16),
            set: None,
            cut: false,
            losses: 0,
            draws: seed.stream(&format!("link {:?} {:?}", from.0, to.0)),
        }
    }

    pub fn set(&mut self, loss: Db) {
        self.set = Some(loss);
        self.cut = false;
    }

    pub fn loss(&self) -> Option<Db> {
        (!self.cut).then(|| self.set.unwrap_or(self.from_position))
    }

    fn loses_this_one(&mut self) -> bool {
        self.losses > 0 && self.draws.chance(self.losses)
    }
}

/// A frame on air, or one that ended while another was on air that it may have disturbed.
pub(crate) struct OnAir {
    pub id: u64,
    pub from: usize,
    pub config: RadioConfig,
    pub start: Instant,
    pub end: Instant,
    pub frame: Vec<u8>,
    /// Its strength at each node, as when it began. `None` where nothing arrives.
    pub signal: Vec<Option<Dbm>>,
    pub ended: bool,
}

/// What a frame came to at one node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fate {
    /// Nothing, not even a wrong checksum.
    Silence,
    /// The radio was sending, off, or not yet receiving when the frame began.
    Deaf,
    Collision,
    /// Lost at random.
    Lost,
    /// The sender stopped before its end.
    CutOff,
    Received {
        snr: Db,
        rssi: Dbm,
    },
}

/// What a node's radio is doing.
#[derive(Clone, Debug)]
pub(crate) struct Receiver {
    pub config: Option<RadioConfig>,
    /// The noise floor with these settings.
    pub floor: Dbm,
    /// Since when it has been receiving, if it is.
    pub since: Option<Instant>,
}

impl Receiver {
    /// With its radio off.
    pub fn off() -> Receiver {
        Receiver {
            config: None,
            floor: Dbm::from_whole(-120),
            since: None,
        }
    }

    /// What a radio reports while nobody sends.
    pub fn quiet(&self) -> ChannelView {
        ChannelView {
            arriving: false,
            scan_busy: false,
            rssi: self.floor,
        }
    }
}

/// All frames on air.
#[derive(Default)]
pub(crate) struct Air {
    frames: Vec<OnAir>,
}

impl Air {
    pub fn start(&mut self, frame: OnAir) {
        self.frames.push(frame);
    }

    pub fn is_quiet(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn get(&self, id: u64) -> Option<&OnAir> {
        self.frames.iter().find(|f| f.id == id)
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut OnAir> {
        self.frames.iter_mut().find(|f| f.id == id)
    }

    /// A link was cut: what is on it now does not arrive.
    pub fn cut(&mut self, from: usize, to: usize) {
        for frame in self.frames.iter_mut().filter(|f| f.from == from) {
            if let Some(signal) = frame.signal.get_mut(to) {
                *signal = None;
            }
        }
    }

    /// Ends a frame. It stays for as long as others that it overlapped are on air.
    pub fn end(&mut self, id: u64) {
        if let Some(frame) = self.get_mut(id) {
            frame.ended = true;
        }
        let oldest = self.frames.iter().filter(|f| !f.ended).map(|f| f.start);
        match oldest.min() {
            Some(oldest) => self.frames.retain(|f| !f.ended || f.end > oldest),
            None => self.frames.clear(),
        }
    }

    /// What became of a frame that ends now, at one node. `cut_off` if its sender stopped early.
    pub fn fate(
        &self,
        channel: &Channel,
        frame: &OnAir,
        at: usize,
        receiver: &Receiver,
        path: &mut Path,
        cut_off: bool,
    ) -> Fate {
        let Some(rssi) = frame.signal.get(at).copied().flatten() else {
            return Fate::Silence;
        };
        let Some(config) = &receiver.config else {
            return Fate::Silence;
        };
        if !hears(&frame.config, config) {
            return Fate::Silence;
        }
        let lora = &frame.config.lora;
        let snr = rssi - channel.noise_floor(lora.bandwidth);
        if snr < threshold(lora.sf) {
            return Fate::Silence;
        }
        if receiver.since.is_none_or(|since| since > frame.start) {
            return Fate::Deaf;
        }
        if cut_off {
            // Too short to notice.
            return if frame.end < frame.start + channel.detect_time(lora) {
                Fate::Silence
            } else {
                Fate::CutOff
            };
        }
        let disturbed = self.frames.iter().any(|other| {
            other.id != frame.id
                && other.start < frame.end
                && frame.start < other.end
                && hears(&other.config, &frame.config)
                && matches!(other.signal.get(at), Some(Some(o)) if rssi < *o + channel.capture)
        });
        if disturbed {
            Fate::Collision
        } else if path.loses_this_one() {
            Fate::Lost
        } else {
            Fate::Received {
                snr: snr.min(channel.best_snr),
                rssi,
            }
        }
    }

    pub fn view(
        &self,
        channel: &Channel,
        now: Instant,
        at: usize,
        receiver: &Receiver,
        draws: &mut Stream,
    ) -> ChannelView {
        let mut view = receiver.quiet();
        let floor = view.rssi;
        for frame in self.frames.iter().filter(|f| !f.ended) {
            let Some(Some(rssi)) = frame.signal.get(at).copied() else {
                continue;
            };
            view.rssi = view.rssi.max(rssi);
            let lora = &frame.config.lora;
            let heard = matches!(&receiver.config, Some(config) if hears(config, &frame.config))
                && rssi - floor >= threshold(lora.sf);
            let (true, Some(since)) = (heard, receiver.since) else {
                continue;
            };
            view.scan_busy = true;
            let noticed = frame.start.max(since) + channel.detect_time(lora);
            let preamble = symbol_time(lora) * u32::from(preamble_symbols(lora.sf));
            view.arriving |= noticed <= now && noticed <= frame.start + preamble;
        }
        if view.scan_busy && channel.scan_misses > 0 {
            view.scan_busy = !draws.chance(channel.scan_misses);
        }
        view
    }
}

#[cfg(test)]
mod tests {
    use amigo_radio::airtime::time_on_air;

    use super::*;

    const A: usize = 0;
    const B: usize = 1;
    const C: usize = 2;

    fn at(ms: u64) -> Instant {
        Instant::from_micros(ms * 1000)
    }

    fn config() -> RadioConfig {
        RadioConfig {
            frequency: Hertz(869_618_000),
            lora: LoraParams {
                bandwidth: Hertz(62_500),
                sf: 8,
                cr: 5,
            },
            power: Dbm::from_whole(10),
            cad: false,
            int_thresh: 0,
            rx_boosted: true,
            fem_rx_gain: true,
            recalibrate_every: None,
        }
    }

    /// A channel with three nodes; frames are 100 bytes, 714 ms.
    struct Test {
        channel: Channel,
        air: Air,
        receiver: Receiver,
        draws: Stream,
    }

    fn test() -> Test {
        Test {
            channel: Channel {
                scan_misses: 0,
                ..Channel::default()
            },
            air: Air::default(),
            receiver: Receiver {
                config: Some(config()),
                floor: Channel::default().noise_floor(Hertz(62_500)),
                since: Some(at(0)),
            },
            draws: Seed(1).stream("draws"),
        }
    }

    impl Test {
        /// `snr` is that at C.
        fn send(&mut self, from: usize, start: u64, snr: i16, config: RadioConfig) -> u64 {
            let id = self.air.frames.len() as u64;
            let floor = self.channel.noise_floor(Hertz(62_500));
            let mut signal = vec![None; 3];
            signal[C] = Some(floor + Db::from_whole(snr));
            self.air.start(OnAir {
                id,
                from,
                config,
                start: at(start),
                end: at(start) + time_on_air(&config.lora, 100),
                frame: vec![0; 100],
                signal,
                ended: false,
            });
            id
        }

        fn fate(&self, id: u64) -> Fate {
            self.fate_with(id, 0, false)
        }

        fn fate_with(&self, id: u64, losses: u32, cut_off: bool) -> Fate {
            let mut path = Path::new(Seed(1), &self.channel, ("A", (0, 0)), ("C", (9, 9)));
            path.losses = losses;
            let frame = self.air.get(id).unwrap();
            self.air
                .fate(&self.channel, frame, C, &self.receiver, &mut path, cut_off)
        }

        fn view(&mut self, ms: u64) -> ChannelView {
            self.air
                .view(&self.channel, at(ms), C, &self.receiver, &mut self.draws)
        }
    }

    fn received(fate: Fate) -> bool {
        matches!(fate, Fate::Received { .. })
    }

    #[test]
    fn logarithm() {
        for x in [1.0, 1.5, 2.0, 9.999, 10.0, 62_500.0, 0.001, 123_456.789] {
            assert!((log10(x) - x.log10()).abs() < 1e-12, "{x}");
        }
    }

    #[test]
    fn loss_grows_with_distance() {
        let channel = Channel {
            shadowing: Db(0),
            ..Channel::default()
        };
        let loss = |metres| {
            Path::new(Seed(1), &channel, ("A", (0, 0)), ("B", (metres, 0)))
                .loss()
                .unwrap()
        };
        assert_eq!(loss(0), Db::from_whole(32));
        assert_eq!(loss(1), Db::from_whole(32));
        assert_eq!(loss(100), Db::from_whole(92));
        assert_eq!(loss(1000), Db::from_whole(122));
    }

    #[test]
    fn shadowing_is_fixed_and_the_same_both_ways() {
        let channel = Channel::default();
        let loss = |seed, a, b| {
            Path::new(Seed(seed), &channel, (a, (0, 0)), (b, (500, 0)))
                .loss()
                .unwrap()
        };
        assert_eq!(loss(1, "A", "B"), loss(1, "B", "A"));
        assert_eq!(loss(1, "A", "B"), loss(1, "A", "B"));
        assert_ne!(loss(1, "A", "B"), loss(2, "A", "B"));
        assert_ne!(loss(1, "A", "B"), loss(1, "A", "C"));
    }

    #[test]
    fn links_can_be_set_and_cut() {
        let mut path = Path::new(Seed(1), &Channel::default(), ("A", (0, 0)), ("B", (100, 0)));
        path.set(Db::from_whole(130));
        assert_eq!(path.loss(), Some(Db::from_whole(130)));
        path.cut = true;
        assert_eq!(path.loss(), None);
    }

    /// `src/helpers/radiolib/RadioLibWrappers.cpp:227-234`
    #[test]
    fn thresholds_are_those_of_stock() {
        for (sf, db) in [
            (7, -7.5),
            (8, -10.0),
            (9, -12.5),
            (10, -15.0),
            (11, -17.5),
            (12, -20.0),
        ] {
            assert_eq!(f64::from(threshold(sf).0) / 4.0, db);
        }
    }

    #[test]
    fn received_from_the_threshold_up() {
        let mut t = test();
        let weak = t.send(A, 0, -11, config());
        assert_eq!(t.fate(weak), Fate::Silence);
        assert_eq!(
            t.view(100),
            ChannelView {
                arriving: false,
                scan_busy: false,
                rssi: t.channel.noise_floor(Hertz(62_500)),
            }
        );
        let mut t = test();
        let enough = t.send(A, 0, -10, config());
        assert!(received(t.fate(enough)));
        let strong = t.send(A, 5000, 40, config());
        let Fate::Received { snr, .. } = t.fate(strong) else {
            panic!()
        };
        assert_eq!(snr, t.channel.best_snr);
    }

    #[test]
    fn random_losses() {
        let mut t = test();
        let id = t.send(A, 0, 0, config());
        assert_eq!(t.fate_with(id, 1_000_000, false), Fate::Lost);
        assert!(received(t.fate_with(id, 0, false)));
    }

    #[test]
    fn stronger_frame_survives_a_collision() {
        for (strong, expected) in [(5, [false, false]), (6, [true, false])] {
            let mut t = test();
            let ids = [t.send(A, 0, strong, config()), t.send(B, 300, 0, config())];
            assert_eq!(ids.map(|id| received(t.fate(id))), expected);
        }
    }

    #[test]
    fn collision_needs_an_overlap() {
        let mut t = test();
        let first = t.send(A, 0, 0, config());
        let end = t.air.get(first).unwrap().end;
        let second = t.send(B, 0, 0, config());
        t.air.get_mut(second).unwrap().start = end;
        t.air.get_mut(second).unwrap().end = end + Duration::from_millis(714);
        assert!(received(t.fate(first)) && received(t.fate(second)));
        t.air.get_mut(second).unwrap().start = end - Duration::from_micros(1);
        assert_eq!([first, second].map(|id| t.fate(id)), [Fate::Collision; 2]);
    }

    #[test]
    fn a_frame_that_ended_can_still_have_disturbed_another() {
        let mut t = test();
        let first = t.send(A, 0, 0, config());
        let second = t.send(B, 300, 0, config());
        t.air.end(first);
        assert_eq!(t.fate(second), Fate::Collision);
        t.air.end(second);
        assert!(t.air.is_quiet());
    }

    #[test]
    fn half_duplex() {
        let mut t = test();
        let id = t.send(A, 100, 0, config());
        t.receiver.since = None; // sending
        assert_eq!(t.fate(id), Fate::Deaf);
        t.receiver.since = Some(at(101)); // finished after the frame began
        assert_eq!(t.fate(id), Fate::Deaf);
        t.receiver.since = Some(at(100));
        assert!(received(t.fate(id)));
    }

    #[test]
    fn busy_from_preamble_to_end() {
        let mut t = test();
        let id = t.send(A, 100, 0, config());
        assert!(!t.view(100).arriving);
        assert!(t.view(100).scan_busy);
        // A symbol takes 4.096 ms.
        assert!(!t.view(116).arriving);
        assert!(t.view(117).arriving);
        assert!(t.view(800).arriving);
        // A radio that starts to listen late sees the rest of the preamble, but not the middle of a frame.
        t.receiver.since = Some(at(200));
        assert!(t.view(300).arriving);
        t.receiver.since = Some(at(250));
        assert!(!t.view(300).arriving);
        t.air.end(id);
        assert!(!t.view(815).arriving);
    }

    #[test]
    fn scan_can_miss() {
        let mut t = test();
        t.channel.scan_misses = 500_000;
        t.send(A, 0, 0, config());
        let hits = (0..1000).filter(|_| t.view(300).scan_busy).count();
        assert!((400..600).contains(&hits), "{hits}");
    }

    #[test]
    fn other_settings_only_raise_the_signal_strength() {
        let floor = test().channel.noise_floor(Hertz(62_500));
        let other = |change: fn(&mut RadioConfig)| {
            let mut config = config();
            change(&mut config);
            config
        };
        for config in [
            other(|c| c.frequency = Hertz(869_700_000)),
            other(|c| c.lora.bandwidth = Hertz(125_000)),
            other(|c| c.lora.sf = 9),
        ] {
            let mut t = test();
            let id = t.send(A, 0, 10, config);
            let ours = t.send(B, 0, 0, super::tests::config());
            assert_eq!(t.fate(id), Fate::Silence);
            assert!(received(t.fate(ours)), "{config:?} disturbs");
            t.air.end(ours);
            let view = t.view(300);
            assert!(!view.arriving && !view.scan_busy);
            assert_eq!(view.rssi, floor + Db::from_whole(10));
        }
        // Coding rate, and what `float` megahertz make of a frequency.
        for config in [
            other(|c| c.lora.cr = 8),
            other(|c| c.frequency = Hertz(869_617_981)),
        ] {
            let mut t = test();
            let id = t.send(A, 0, 0, config);
            assert!(received(t.fate(id)));
        }
    }

    #[test]
    fn frame_cut_off_by_its_sender() {
        let mut t = test();
        let id = t.send(A, 0, 0, config());
        t.air.get_mut(id).unwrap().end = at(10);
        assert_eq!(t.fate_with(id, 0, true), Fate::Silence);
        t.air.get_mut(id).unwrap().end = at(300);
        assert_eq!(t.fate_with(id, 0, true), Fate::CutOff);
    }

    #[test]
    fn cut_link_loses_the_frame_on_it() {
        let mut t = test();
        let id = t.send(A, 0, 0, config());
        t.air.cut(A, C);
        assert_eq!(t.fate(id), Fate::Silence);
    }
}
