//! A small node made for tests of the simulator.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use amigo_proto::{
    MAX_FRAME, Packet, PathBuf, PathHashSize, PayloadType, PublicKey, Route, TransportCode,
};
use amigo_radio::airtime::time_on_air;
use amigo_radio::{Access, Dbm, Duration, Hertz, Instant, LoraParams, RadioConfig};
use amigo_stock::{Functions, Version};

use crate::checks::{AirtimeRule, Identity, Region, Regions, Role, Rules, packet_id};
use crate::clock::Stream;
use crate::node::{
    Act, AirEvent, Boot, Link, NodeOut, OUTGOING, SaveTag, SendTag, SimNode, TxResult, TxTag,
};
use crate::{millis, secs};

/// A node that floods messages of its own, relays every flood once, and reports all that the checks ask
/// for. It keeps to the rules, unless it is told to break one.
///
/// Its messages have the outer form of MeshCore's channel texts, so MeshCore's repeaters relay them.
pub struct Flooder {
    options: Options,
    state: State,
}

#[derive(Clone, Debug)]
struct Options {
    every: Option<Duration>,
    stop_at: Option<Duration>,
    relays: bool,
    wire: bool,
    region: Option<String>,
    size: usize,
    hourly: Duration,
    config: RadioConfig,
    broken: Option<Broken>,
}

/// A way in which a [`Flooder`] is broken, and the check that finds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Broken {
    /// K1: does not take in that a transmission has ended.
    DropsResults,
    /// K1: takes it in twice.
    RepeatsResults,
    /// K2, and K11 if two such nodes hear each other: relays whatever it hears, however often.
    RelaysAgain,
    /// K3: forgets that a message came by the other link already.
    DeliversPerLink,
    /// K4: its table of packets seen never drops one.
    NeverForgets,
    /// K4: a packet stays in its queue for ever.
    LeaksPacket,
    /// K5: sends before its counter is saved.
    ActsBeforeSave,
    /// K5: sends although its counter was not saved.
    IgnoresFailedSave,
    /// K6: sends its floods without their region.
    ForgetsRegion,
    /// K6: relays regions that it should not.
    RelaysAnyRegion,
    /// K7: sends without looking at its limit.
    IgnoresLimit,
    /// K8: does an operation with a public key while it handles an event.
    SignsInHandler,
    /// K8: does more at once than there is room for.
    OverflowsActions,
    /// K9: its timer is always due.
    TimerAlwaysDue,
    /// K9: always has more work.
    NeverDone,
    /// K10: does not say what became of a message that could not be sent.
    ForgetsFailure,
    /// K10: says twice what became of a message.
    RepeatsOutcome,
    /// K12: uses the real clock.
    ReadsRealClock,
}

const SEEN: usize = 256;
const QUEUE: usize = 32;
/// Room for actions in one call.
const ACTIONS: usize = 8;
/// How long it waits for a clear channel before it sends anyway.
const PATIENCE: Duration = secs(4);
const TRIES: u32 = 3;
const HOUR: Duration = secs(3600);
const COUNTER: &str = "counter";

#[derive(Default)]
struct State {
    draws: Option<Stream>,
    hash: [u8; 4],
    functions: Option<(Functions, [u8; 16])>,
    seen: VecDeque<[u8; 8]>,
    delivered: BTreeSet<(Option<Link>, Vec<u8>)>,
    queue: Vec<Waiting>,
    sending: BTreeMap<Link, (Instant, TxTag, Waiting)>,
    /// End and airtime of what it sent in the last hour.
    spent: VecDeque<(Instant, Duration)>,
    last_tag: u64,
    counter: u32,
    next_own: Option<Instant>,
    /// Messages that wait for the counter to be saved.
    saving: BTreeMap<SaveTag, SendTag>,
    /// Messages that have to be built, which is slow work.
    to_build: VecDeque<(SaveTag, SendTag)>,
    seen_ever: usize,
}

#[derive(Clone, Debug)]
struct Waiting {
    at: Instant,
    since: Instant,
    link: Link,
    frame: Vec<u8>,
    tries: u32,
    own: Option<SendTag>,
}

impl Default for Flooder {
    fn default() -> Self {
        Self::new()
    }
}

impl Flooder {
    pub fn new() -> Flooder {
        Flooder {
            options: Options {
                every: None,
                stop_at: None,
                relays: true,
                wire: false,
                region: None,
                size: 64,
                hourly: secs(360),
                config: RadioConfig {
                    frequency: Hertz(869_618_000),
                    lora: LoraParams {
                        bandwidth: Hertz(62_500),
                        sf: 8,
                        cr: 5,
                    },
                    power: Dbm::from_whole(10),
                    cad: true,
                    int_thresh: 0,
                    rx_boosted: true,
                    fem_rx_gain: true,
                    recalibrate_every: None,
                },
                broken: None,
            },
            state: State::default(),
        }
    }

    /// Sends a message this often on average.
    #[must_use]
    pub fn every(mut self, time: Duration) -> Flooder {
        self.options.every = Some(time);
        self
    }

    /// Sends no message of its own after this time of the run.
    #[must_use]
    pub fn stop_at(mut self, time: Duration) -> Flooder {
        self.options.stop_at = Some(time);
        self
    }

    /// Only hears and sends.
    #[must_use]
    pub fn no_relay(mut self) -> Flooder {
        self.options.relays = false;
        self
    }

    /// Uses the second link as well.
    #[must_use]
    pub fn on_wire(mut self) -> Flooder {
        self.options.wire = true;
        self
    }

    /// Sends in this region, and relays only it and floods without a region.
    #[must_use]
    pub fn region(mut self, name: &str) -> Flooder {
        self.options.region = Some(name.to_owned());
        self
    }

    /// Bytes of payload in its messages, 32 to 184.
    #[must_use]
    pub fn size(mut self, bytes: usize) -> Flooder {
        assert!((32..=amigo_proto::MAX_PAYLOAD).contains(&bytes));
        self.options.size = bytes;
        self
    }

    /// The most time on air within an hour. It counts from zero after a reboot.
    #[must_use]
    pub fn hourly(mut self, limit: Duration) -> Flooder {
        self.options.hourly = limit;
        self
    }

    #[must_use]
    pub fn radio(mut self, config: RadioConfig) -> Flooder {
        self.options.config = config;
        self
    }

    #[must_use]
    pub fn broken(mut self, how: Broken) -> Flooder {
        self.options.broken = Some(how);
        self
    }

    /// How many messages have reached it since it started.
    pub fn delivered(&self) -> usize {
        self.state.delivered.len()
    }

    fn is(&self, broken: Broken) -> bool {
        self.options.broken == Some(broken)
    }

    fn draw(&mut self, below: Duration) -> Duration {
        let draws = self.state.draws.as_mut().expect("it has started");
        Duration::from_micros(draws.below(below.as_micros()))
    }

    fn tag(&mut self) -> u64 {
        self.state.last_tag += 1;
        self.state.last_tag
    }

    fn plan_own(&mut self, now: Instant) {
        let Some(every) = self.options.every else {
            return;
        };
        let mut wait = every + every;
        if self.is(Broken::ReadsRealClock) {
            let real = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
            wait += Duration::from_micros(real.map_or(0, |t| u64::from(t.subsec_nanos()) / 1000));
        }
        let at = now + self.draw(wait) + millis(1);
        let stop = self
            .options
            .stop_at
            .unwrap_or(Duration::from_micros(u64::MAX));
        self.state.next_own = (at < Instant::from_micros(0) + stop).then_some(at);
    }

    /// The code of its region for this payload.
    fn code(&self, kind: PayloadType, payload: &[u8]) -> Option<[u8; 2]> {
        let (functions, key) = self.state.functions.as_ref()?;
        let code = functions.transport_code(key, kind.bits(), payload);
        Some(code.to_le_bytes())
    }

    /// Asks for a message to be sent: first the counter must be saved, because it must never repeat.
    fn start_own(&mut self, out: &mut NodeOut) {
        let (send, save) = (SendTag(self.tag()), SaveTag(self.tag()));
        out.send_accepted(send);
        self.state.counter += 1;
        out.save(save, COUNTER, self.state.counter.to_le_bytes().to_vec());
        if self.is(Broken::ActsBeforeSave) {
            self.state.to_build.push_back((save, send));
        } else {
            self.state.saving.insert(save, send);
        }
    }

    /// Builds one message, and hands it to the queue.
    fn build(&mut self, now: Instant, out: &mut NodeOut) {
        let Some((save, send)) = self.state.to_build.pop_front() else {
            return;
        };
        out.effect(save, "sending the next message");
        let (State { hash, counter, .. }, size) = (&self.state, self.options.size);
        // One byte of channel, two of checksum, and blocks of 16 bytes.
        let mut payload = vec![0xF1, 0, 0];
        payload.extend(hash);
        payload.extend((counter << 8 | send.0 as u32 & 0xFF).to_le_bytes());
        payload.resize(3 + (size - 3) / 16 * 16, 0x55);

        let kind = PayloadType::GrpTxt;
        let code = self.code(kind, &payload);
        let route = match code.filter(|_| !self.is(Broken::ForgetsRegion)) {
            Some(code) => Route::TransportFlood([TransportCode(code), TransportCode([0; 2])]),
            None => Route::Flood,
        };
        let path = PathBuf::empty(PathHashSize::One);
        let packet = Packet::new(route, kind, path.as_ref(), &payload);
        let packet = packet.expect("the size is checked");
        self.see(packet_id(&packet));
        let frame = write(&packet);
        self.send(now, now, frame, Some(send), None);
    }

    /// Queues a frame on every link but the one it came by. A radio reaches further nodes than the one it
    /// was heard from.
    fn send(
        &mut self,
        now: Instant,
        at: Instant,
        frame: Vec<u8>,
        own: Option<SendTag>,
        from: Option<Link>,
    ) {
        let mut links = vec![Link::Radio];
        if self.options.wire && from != Some(Link::Wire) {
            links.push(Link::Wire);
        }
        for link in links {
            if self.state.queue.len() < QUEUE {
                self.state.queue.push(Waiting {
                    at: if link == Link::Wire { now } else { at },
                    since: at,
                    link,
                    frame: frame.clone(),
                    tries: 0,
                    own: own.filter(|_| link == Link::Radio),
                });
            }
        }
    }

    /// Whether it is new.
    fn see(&mut self, id: [u8; 8]) -> bool {
        if self.state.seen.contains(&id) {
            return false;
        }
        self.state.seen_ever += 1;
        if self.state.seen.len() == SEEN {
            self.state.seen.pop_front();
        }
        self.state.seen.push_back(id);
        true
    }

    fn receive(
        &mut self,
        now: Instant,
        link: Link,
        frame: &[u8],
        airtime: Duration,
        out: &mut NodeOut,
    ) {
        let Ok(packet) = Packet::parse(frame) else {
            return;
        };
        if !packet.route.is_flood() {
            return;
        }
        if let (PayloadType::GrpTxt, Some(message)) =
            (packet.payload_type, packet.payload.get(3..11))
        {
            let by = self.is(Broken::DeliversPerLink).then_some(link);
            let own = message[..4] == self.state.hash;
            if !own && self.state.delivered.insert((by, message.to_vec())) {
                out.delivered("texts", &message[..4], &message[4..]);
            }
        }
        let new = self.see(packet_id(&packet));
        if !self.options.relays || !(new || self.is(Broken::RelaysAgain)) {
            return;
        }
        if let Some([code, _]) = packet.route.codes()
            && self.code(packet.payload_type, packet.payload) != Some(code.0)
            && !self.is(Broken::RelaysAnyRegion)
        {
            return;
        }
        let mut path = PathBuf::from(packet.path);
        let hash = PublicKey(self.key()).path_hash(packet.path.hash_size());
        if path.push(hash).is_err() && !self.is(Broken::RelaysAgain) {
            return; // it has gone far enough
        }
        let relayed = Packet {
            path: path.as_ref(),
            ..packet
        };
        if relayed.frame_len() > MAX_FRAME {
            return;
        }
        let frame = write(&relayed);
        let wait = self.draw(airtime * 3 + millis(10));
        self.send(now, now + wait, frame, None, Some(link));
    }

    fn key(&self) -> [u8; 32] {
        let mut key = [0x11; 32];
        key[..4].copy_from_slice(&self.state.hash);
        key
    }

    fn end(
        &mut self,
        link: Link,
        tag: TxTag,
        result: TxResult,
        out: &mut NodeOut,
    ) -> Option<Waiting> {
        if !matches!(self.state.sending.get(&link), Some((_, t, _)) if *t == tag) {
            return None; // it was given up already
        }
        if !self.is(Broken::DropsResults) {
            out.tx_result(tag, result);
        }
        if self.is(Broken::RepeatsResults) {
            out.tx_result(tag, result);
        }
        self.state
            .sending
            .remove(&link)
            .map(|(_, _, waiting)| waiting)
    }

    fn done(&mut self, waiting: &Waiting, outcome: &str, out: &mut NodeOut) {
        if let Some(send) = waiting.own {
            if outcome == "sent" || !self.is(Broken::ForgetsFailure) {
                out.send_ended(send, outcome);
            }
            if self.is(Broken::RepeatsOutcome) {
                out.send_ended(send, outcome);
            }
        }
    }

    fn failed(&mut self, now: Instant, mut waiting: Waiting, out: &mut NodeOut) {
        waiting.tries += 1;
        waiting.at = now + secs(1);
        // A relayed packet is not tried again, as with MeshCore: some or all of it may have been on air.
        if waiting.own.is_some() && waiting.tries < TRIES {
            self.state.queue.push(waiting);
        } else {
            self.done(&waiting, "the radio failed", out);
        }
    }

    fn give_up_at(started: Instant, airtime: Duration) -> Instant {
        started + airtime + Duration::from_micros(airtime.as_micros() / 2) + millis(100)
    }

    fn airtime(&self, frame: &[u8]) -> Duration {
        time_on_air(&self.options.config.lora, frame.len())
    }

    /// When there is room in the hour for this much.
    fn room_at(&mut self, now: Instant, airtime: Duration) -> Instant {
        let spent = &mut self.state.spent;
        while spent.front().is_some_and(|(end, _)| *end + HOUR <= now) {
            spent.pop_front();
        }
        let mut total = spent.iter().fold(airtime, |sum, (_, time)| sum + *time);
        for (end, time) in spent {
            if total <= self.options.hourly {
                return now;
            }
            total = Duration::from_micros(total.as_micros() - time.as_micros());
            if total <= self.options.hourly {
                return *end + HOUR;
            }
        }
        now
    }

    /// Hands over what is due, and reports. The last thing in every call.
    fn go_on(&mut self, now: Instant, out: &mut NodeOut) {
        for link in [Link::Radio, Link::Wire] {
            if self.state.sending.contains_key(&link) {
                continue;
            }
            loop {
                let due = |w: &Waiting| w.link == link && w.at <= now;
                let Some(at) = self.state.queue.iter().position(due) else {
                    break;
                };
                let airtime = self.airtime(&self.state.queue[at].frame);
                if link == Link::Radio && !self.is(Broken::IgnoresLimit) {
                    let room = self.room_at(now, airtime);
                    if room > now {
                        self.state.queue[at].at = room;
                        continue;
                    }
                }
                let waiting = self.state.queue.remove(at);
                let tag = TxTag(self.tag());
                let access = if now.since(waiting.since) >= PATIENCE {
                    Access::Force
                } else {
                    Access::IfClear
                };
                out.transmit(link, tag, waiting.frame.clone(), access);
                if link == Link::Radio {
                    out.with_airtime(airtime);
                }
                self.state.sending.insert(link, (now, tag, waiting));
                break;
            }
        }
        if !self.state.to_build.is_empty() || self.is(Broken::NeverDone) {
            out.more_work();
        }
        self.report(out);
    }

    fn report(&self, out: &mut NodeOut) {
        let State {
            seen,
            queue,
            sending,
            ..
        } = &self.state;
        let seen = if self.is(Broken::NeverForgets) {
            self.state.seen_ever
        } else {
            seen.len()
        };
        out.table("seen", seen, SEEN);
        let leaked = usize::from(self.is(Broken::LeaksPacket));
        out.table(OUTGOING, queue.len() + leaked, QUEUE);
        out.table("sending", sending.len(), 2);
    }

    fn count(&self, out: &mut NodeOut) {
        let actions = out.acts.iter();
        let actions = actions.filter(|act| !matches!(act, Act::Note(_))).count();
        let extra = if self.is(Broken::OverflowsActions) {
            ACTIONS
        } else {
            0
        };
        out.handled(
            actions + extra,
            ACTIONS,
            self.is(Broken::SignsInHandler).into(),
        );
    }
}

fn write(packet: &Packet<'_>) -> Vec<u8> {
    let mut frame = [0; MAX_FRAME];
    let len = packet
        .write(&mut frame)
        .expect("the payload is short enough");
    frame[..len].to_vec()
}

impl SimNode for Flooder {
    fn boot(&mut self, now: Instant, boot: &Boot<'_>, out: &mut NodeOut) {
        let first: [u8; 4] = boot.first_seed.stream("hash").bytes();
        self.state = State {
            draws: Some(boot.seed.stream("draws")),
            hash: first,
            counter: boot.disk.get(COUNTER).map_or(0, |bytes| {
                u32::from_le_bytes(bytes[..].try_into().expect("four bytes were saved"))
            }),
            functions: self.options.region.as_ref().map(|name| {
                let functions = Functions::open(Version::Current).unwrap_or_else(|e| panic!("{e}"));
                let key = functions.region_key(&format!("#{name}"));
                (functions, key)
            }),
            ..State::default()
        };
        let regions = Regions {
            table: self
                .options
                .region
                .iter()
                .map(|name| Region {
                    name: name.clone(),
                    floods: true,
                })
                .collect(),
            default: self.options.region.clone(),
            wildcard: true,
        };
        out.rules(Rules {
            identities: vec![Identity {
                key: PublicKey(self.key()),
                role: Role::Chat,
            }],
            regions,
            airtime: AirtimeRule {
                factor: None,
                hourly: Some(self.options.hourly),
            },
            remembers: Some(SEEN),
            ..Rules::default()
        });
        out.configure(self.options.config);
        self.plan_own(now);
        self.go_on(now, out);
        self.count(out);
    }

    fn on_radio(&mut self, now: Instant, link: Link, event: AirEvent<'_>, out: &mut NodeOut) {
        match event {
            AirEvent::Received { frame, airtime, .. } => {
                self.receive(now, link, frame, airtime, out);
            }
            AirEvent::Damaged { .. } => {}
            AirEvent::TxDone(tag) => {
                if let Some(waiting) = self.end(link, tag, TxResult::Sent, out) {
                    if link == Link::Radio {
                        self.state
                            .spent
                            .push_back((now, self.airtime(&waiting.frame)));
                    }
                    self.done(&waiting, "sent", out);
                }
            }
            AirEvent::TxFailed(tag) => {
                if let Some(waiting) = self.end(link, tag, TxResult::Failed, out) {
                    self.failed(now, waiting, out);
                }
            }
            AirEvent::ChannelBusy(tag) => {
                if let Some(mut waiting) = self.end(link, tag, TxResult::Busy, out) {
                    waiting.at = now + millis(120) + self.draw(millis(240));
                    self.state.queue.push(waiting);
                }
            }
            AirEvent::Reset => {
                if let Some((_, tag, waiting)) = self.state.sending.get(&Link::Radio) {
                    let (tag, airtime) = (*tag, self.airtime(&waiting.frame));
                    // Some of it may have been on air.
                    self.state.spent.push_back((now, airtime));
                    if let Some(waiting) = self.end(Link::Radio, tag, TxResult::Failed, out) {
                        self.failed(now, waiting, out);
                    }
                }
            }
        }
        self.go_on(now, out);
        self.count(out);
    }

    fn run(&mut self, now: Instant, out: &mut NodeOut) {
        if !self.state.to_build.is_empty() {
            self.build(now, out);
            self.go_on(now, out);
            out.worked(1, ACTIONS, 1);
            return;
        }
        if let Some((started, tag, waiting)) = self.state.sending.get(&Link::Radio) {
            let (tag, airtime) = (*tag, self.airtime(&waiting.frame));
            if Self::give_up_at(*started, airtime) <= now {
                out.reset_radio();
                self.state.spent.push_back((now, airtime));
                if let Some(waiting) = self.end(Link::Radio, tag, TxResult::Failed, out) {
                    self.failed(now, waiting, out);
                }
            }
        }
        if self.state.next_own.is_some_and(|at| at <= now) {
            self.start_own(out);
            self.plan_own(now);
        }
        self.go_on(now, out);
        self.count(out);
    }

    fn on_saved(&mut self, now: Instant, tag: SaveTag, ok: bool, out: &mut NodeOut) {
        if let Some(send) = self.state.saving.remove(&tag) {
            if ok || self.is(Broken::IgnoresFailedSave) {
                self.state.to_build.push_back((tag, send));
            } else {
                out.send_ended(send, "could not save");
            }
        }
        self.go_on(now, out);
        self.count(out);
    }

    fn next_wake(&self) -> Option<Instant> {
        let start = Instant::from_micros(0);
        if !self.state.to_build.is_empty()
            || self.is(Broken::TimerAlwaysDue)
            || self.is(Broken::NeverDone)
        {
            return Some(start);
        }
        let free = |w: &&Waiting| !self.state.sending.contains_key(&w.link);
        let queue = self.state.queue.iter().filter(free).map(|w| w.at);
        let sending = self.state.sending.get(&Link::Radio);
        let watchdog =
            sending.map(|(started, _, w)| Self::give_up_at(*started, self.airtime(&w.frame)));
        queue.chain(self.state.next_own).chain(watchdog).min()
    }
}
