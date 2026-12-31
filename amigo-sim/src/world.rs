//! The nodes, the time, and what passes between them.

use std::any::Any;
use std::collections::BTreeMap;
use std::env;

use amigo_radio::airtime::time_on_air;
use amigo_radio::{Access, Db, Dbm, Duration, Instant, RadioConfig};

use crate::channel::{Air, Channel, Fate, OnAir, Path, Position, Receiver};
use crate::checks::{Check, Checks, Rules, Violation};
use crate::clock::{Queue, Seed, Stream};
use crate::fault::{Fault, FaultPlan, Player};
use crate::log::Log;
use crate::node::{Act, Disk, Link, NodeOut, Note, SaveTag, SimNode, Transmit, TxTag};
use crate::replay::{Input, Recording};
use crate::{millis, report, secs};

/// The time of day when a run starts, in seconds since 1970.
pub const EPOCH: u32 = 1_800_000_000;

/// The longest frame a radio sends.
const MAX_FRAME: usize = 255;
/// The time that passes until the result of a transmission is overdue: this, and 1.5 times its airtime.
const RESULT_WITHIN: Duration = secs(1);
/// How long the end of a run watches for traffic that should have died out.
const WATCH: Duration = secs(20);

/// A node in a [`World`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NodeId(pub(crate) usize);

impl NodeId {
    /// Its place in [`Stats::nodes`].
    pub fn index(self) -> usize {
        self.0
    }
}

/// A frame that a node put on a link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sent {
    pub at: Instant,
    pub node: NodeId,
    pub link: Link,
    /// The settings it was sent with.
    pub config: Option<RadioConfig>,
    pub airtime: Duration,
    pub frame: Vec<u8>,
}

/// Output of a node: [`NodeOut::app`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppFrame {
    pub at: Instant,
    pub node: NodeId,
    pub bytes: Vec<u8>,
}

/// Counts of a run. A frame that two nodes could hear counts twice, except in `frames` and `airtime`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Frames sent over the radio.
    pub frames: u64,
    pub airtime: Duration,
    pub received: u64,
    /// Lost because another frame was on air.
    pub collisions: u64,
    /// Lost at random.
    pub lost: u64,
    /// Lost because the radio was sending, off, or began to receive too late.
    pub deaf: u64,
    /// Not sent because the channel was in use. Only for nodes that leave this to the simulator.
    pub busy: u64,
    pub nodes: Vec<NodeStats>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodeStats {
    pub frames: u64,
    pub airtime: Duration,
    pub received: u64,
}

/// What is to happen later. `boot` is the start of the node that it belongs to.
enum What {
    Start(usize),
    Wake(usize),
    WakeUp {
        node: usize,
        boot: u32,
    },
    AirEnd(u64),
    Tell {
        node: usize,
        boot: u32,
        input: Input,
    },
    SaveEnds {
        node: usize,
        boot: u32,
        tag: SaveTag,
    },
    ResultDue {
        node: usize,
        boot: u32,
        tag: TxTag,
    },
    Fault(usize, Fault),
    Cut {
        from: usize,
        to: usize,
        cut: bool,
    },
}

struct Slot {
    name: String,
    position: Position,
    node: Option<Box<dyn SimNode>>, // empty only during a call
    boots: u32,
    first_seed: Seed,
    /// When a `Wake` is due.
    wake: Option<Instant>,
    asleep: bool,
    reboot_after_saves: bool,

    receiver: Receiver,
    sending: Option<(u64, TxTag)>,
    stuck: bool,
    fails: bool,
    dead: bool,
    held_busy: bool,
    scans: Stream,

    disk: Disk,
    saving: BTreeMap<SaveTag, (String, Vec<u8>)>,
    saves_fail: bool,
    recording: Option<Recording>,
}

struct Wire {
    ends: [usize; 2],
    delay: Duration,
    losses: u32,
    draws: Stream,
}

/// A simulated mesh. [`World::finish`] must end every run.
pub struct World {
    seed: Seed,
    now: Instant,
    queue: Queue<What>,
    slots: Vec<Slot>,
    /// `paths[from][to]`
    paths: Vec<Vec<Path>>,
    wires: Vec<Wire>,
    channel: Channel,
    air: Air,
    next_frame: u64,
    checks: Checks,
    log: Log,
    stats: Stats,
    sent: Vec<Sent>,
    inbox: Vec<AppFrame>,
    /// The last time something was asked of the mesh.
    last_input: Instant,
    /// Ordinary frames, without adverts, that began after `watch`.
    watch: Option<(Instant, u64)>,
    save_time: Duration,
    quiet_after: Duration,
    halted: bool,
    finished: bool,
    record: Vec<String>,
}

impl World {
    pub fn new(seed: u64) -> World {
        World::with_channel(seed, Channel::default())
    }

    pub fn with_channel(seed: u64, channel: Channel) -> World {
        let start = Instant::from_micros(0);
        let record = env::var("AMIGO_RECORD").unwrap_or_default();
        World {
            seed: Seed(seed),
            now: start,
            queue: Queue::new(),
            slots: Vec::new(),
            paths: Vec::new(),
            wires: Vec::new(),
            channel,
            air: Air::default(),
            next_frame: 1,
            checks: Checks::default(),
            log: Log::new(report::log_path(seed)),
            stats: Stats::default(),
            sent: Vec::new(),
            inbox: Vec::new(),
            last_input: start,
            watch: None,
            save_time: millis(20),
            quiet_after: secs(60),
            halted: false,
            finished: false,
            record: record.split(',').map(str::to_owned).collect(),
        }
    }

    // Building it.

    /// Adds a node and starts it. Its name must be new.
    pub fn add(&mut self, name: &str, position: Position, node: impl SimNode) -> NodeId {
        let id = self.place(name, position, Box::new(node));
        self.start(id.0);
        id
    }

    /// Adds a node that starts later. MeshCore's repeaters, for example, all advert 16 s after they start.
    pub fn add_later(
        &mut self,
        after: Duration,
        name: &str,
        position: Position,
        node: impl SimNode,
    ) -> NodeId {
        let id = self.place(name, position, Box::new(node));
        self.queue.push(self.now + after, What::Start(id.0));
        id
    }

    fn place(&mut self, name: &str, position: Position, node: Box<dyn SimNode>) -> NodeId {
        assert!(self.find(name).is_none(), "there are two nodes {name:?}");
        let i = self.slots.len();
        self.checks.add(name, node.cannot_report());
        let path = |from: (&str, Position), to: (&str, Position)| {
            Path::new(self.seed, &self.channel, from, to)
        };
        let new = (name, position);
        for (slot, paths) in self.slots.iter().zip(&mut self.paths) {
            paths.push(path((&slot.name, slot.position), new));
        }
        let mut paths: Vec<Path> = self
            .slots
            .iter()
            .map(|slot| path(new, (&slot.name, slot.position)))
            .collect();
        paths.push(path(new, new)); // to itself, never used
        self.paths.push(paths);
        self.slots.push(Slot {
            name: name.to_owned(),
            position,
            node: Some(node),
            boots: 0,
            first_seed: Seed(self.seed.stream(&format!("node {name:?}")).draw()),
            wake: None,
            asleep: false,
            reboot_after_saves: false,
            receiver: Receiver::off(),
            sending: None,
            stuck: false,
            fails: false,
            dead: false,
            held_busy: false,
            scans: self.seed.stream(&format!("scan {name:?}")),
            disk: Disk::new(),
            saving: BTreeMap::new(),
            saves_fail: false,
            recording: self
                .record
                .iter()
                .any(|r| r == name)
                .then(Recording::default),
        });
        self.stats.nodes.push(NodeStats::default());
        NodeId(i)
    }

    /// Sets the loss of a link, in both directions.
    pub fn loss(&mut self, a: NodeId, b: NodeId, loss: Db) -> &mut Self {
        self.loss_one_way(a, b, loss).loss_one_way(b, a, loss)
    }

    pub fn loss_one_way(&mut self, from: NodeId, to: NodeId, loss: Db) -> &mut Self {
        self.paths[from.0][to.0].set(loss);
        self
    }

    /// Cuts a link in both directions. What is on it now is lost.
    pub fn cut(&mut self, a: NodeId, b: NodeId) -> &mut Self {
        self.cut_one_way(a, b).cut_one_way(b, a)
    }

    pub fn cut_one_way(&mut self, from: NodeId, to: NodeId) -> &mut Self {
        self.set_cut(from.0, to.0, true);
        self
    }

    /// Ends a cut, in both directions.
    pub fn restore(&mut self, a: NodeId, b: NodeId) -> &mut Self {
        self.set_cut(a.0, b.0, false);
        self.set_cut(b.0, a.0, false);
        self
    }

    pub fn cut_in(&mut self, after: Duration, a: NodeId, b: NodeId) -> &mut Self {
        self.cut_later(after, a, b, true)
    }

    pub fn restore_in(&mut self, after: Duration, a: NodeId, b: NodeId) -> &mut Self {
        self.cut_later(after, a, b, false)
    }

    fn cut_later(&mut self, after: Duration, a: NodeId, b: NodeId, cut: bool) -> &mut Self {
        for (from, to) in [(a.0, b.0), (b.0, a.0)] {
            self.queue
                .push(self.now + after, What::Cut { from, to, cut });
        }
        self
    }

    fn set_cut(&mut self, from: usize, to: usize, cut: bool) {
        self.paths[from][to].cut = cut;
        if cut {
            self.air.cut(from, to);
        }
        let verb = if cut { "cut" } else { "restored" };
        self.say(format!(
            "link {} -> {} {verb}",
            self.slots[from].name, self.slots[to].name
        ));
    }

    /// Makes a link lose frames at random, this many in a million, in both directions.
    pub fn losses(&mut self, a: NodeId, b: NodeId, per_million: u32) -> &mut Self {
        self.paths[a.0][b.0].losses = per_million;
        self.paths[b.0][a.0].losses = per_million;
        self
    }

    /// Cuts every link but these, which get a good signal whatever the distance. A list of neighbours says
    /// more than positions when a test needs a certain shape.
    pub fn only_links(&mut self, links: &[(NodeId, NodeId)]) -> &mut Self {
        for from in 0..self.slots.len() {
            for to in 0..self.slots.len() {
                self.paths[from][to].cut = true;
            }
        }
        for (a, b) in links {
            self.loss(*a, *b, Db::from_whole(100));
        }
        self
    }

    /// Joins two nodes by a second link, [`Link::Wire`]. A frame sent on it reaches all nodes so joined to
    /// the sender. `losses` are in a million.
    pub fn wire(&mut self, a: NodeId, b: NodeId, delay: Duration, losses: u32) -> &mut Self {
        let names = [&self.slots[a.0].name, &self.slots[b.0].name];
        let draws = self.seed.stream(&format!("wire {names:?}"));
        self.wires.push(Wire {
            ends: [a.0, b.0],
            delay,
            losses,
            draws,
        });
        self
    }

    /// Switches a check off for this run. The log prints the reason.
    pub fn switch_off(&mut self, check: Check, reason: &str) -> &mut Self {
        assert!(!reason.trim().is_empty(), "say why");
        assert_ne!(check, Check::K9, "a busy loop would never end");
        self.checks.switch_off(check, reason);
        self
    }

    /// What the checks go by for a node. Change it when a test changes such a setting of a MeshCore node.
    pub fn rules(&mut self, node: NodeId) -> &mut Rules {
        self.checks.rules(node.0)
    }

    /// The key of a region, by the functions of the MeshCore version that a node goes by.
    pub fn region_key(&mut self, node: NodeId, name: &str) -> [u8; 16] {
        self.checks.region_key(node.0, name)
    }

    /// How long a save takes; 20 ms if not set.
    pub fn save_time(&mut self, time: Duration) -> &mut Self {
        self.save_time = time;
        self
    }

    /// How long after the last request traffic must have died out (K11); 60 s if not set.
    pub fn quiet_after(&mut self, time: Duration) -> &mut Self {
        self.quiet_after = time;
        self
    }

    /// Records what a node is given, from now on. Call it before the node starts to be able to replay it.
    pub fn record(&mut self, name: &str) -> &mut Self {
        assert!(self.find(name).is_none(), "{name:?} has started already");
        self.record.push(name.to_owned());
        self
    }

    // Faults.

    /// A fault now.
    pub fn fault(&mut self, node: NodeId, fault: Fault) -> &mut Self {
        self.play(node.0, fault);
        self
    }

    pub fn fault_in(&mut self, after: Duration, node: NodeId, fault: Fault) -> &mut Self {
        self.queue
            .push(self.now + after, What::Fault(node.0, fault));
        self
    }

    /// Plans faults at random times for a node, from now and for that long.
    pub fn plan_faults(&mut self, node: NodeId, plan: &FaultPlan, during: Duration) -> &mut Self {
        assert!(!plan.faults.is_empty() && plan.every > Duration::ZERO);
        let name = format!("faults {:?}", self.slots[node.0].name);
        let mut draws = self.seed.stream(&name);
        let mut after = Duration::ZERO;
        loop {
            after += Duration::from_micros(draws.below(2 * plan.every.as_micros()));
            let planned = plan.faults[draws.below(plan.faults.len() as u64) as usize];
            if after >= during {
                return self;
            }
            self.fault_in(after, node, planned.fault);
            if let Some((end, longest)) = planned.then {
                after += Duration::from_micros(draws.below(longest.as_micros().max(1)));
                self.fault_in(after, node, end);
            }
        }
    }

    // Looking at it.

    pub fn now(&self) -> Instant {
        self.now
    }

    pub fn seed(&self) -> Seed {
        self.seed
    }

    /// The time of day, in seconds since 1970.
    pub fn unix_time(&self) -> u32 {
        EPOCH + (self.now.as_micros() / 1_000_000) as u32
    }

    pub fn nodes(&self) -> impl Iterator<Item = NodeId> + use<> {
        (0..self.slots.len()).map(NodeId)
    }

    pub fn name(&self, node: NodeId) -> &str {
        &self.slots[node.0].name
    }

    pub fn find(&self, name: &str) -> Option<NodeId> {
        self.slots.iter().position(|s| s.name == name).map(NodeId)
    }

    /// The node itself. Panics if it is of another type.
    ///
    /// To make it do something, use [`Self::input`]: what is done here is not in the log or a recording.
    pub fn node<N: SimNode>(&mut self, node: NodeId) -> &mut N {
        let slot = &mut self.slots[node.0];
        let any: &mut dyn Any = slot.node.as_deref_mut().expect("it is not in a call");
        any.downcast_mut()
            .unwrap_or_else(|| panic!("{} is of another type", slot.name))
    }

    /// Whether it is saving a record.
    pub fn is_saving(&self, node: NodeId) -> bool {
        !self.slots[node.0].saving.is_empty()
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// Every frame sent so far.
    pub fn sent(&self) -> &[Sent] {
        &self.sent
    }

    /// The same, and forgets them. For runs so long that they would fill the memory.
    pub fn take_sent(&mut self) -> Vec<Sent> {
        std::mem::take(&mut self.sent)
    }

    pub fn log(&self) -> &Log {
        &self.log
    }

    pub fn recording(&self, node: NodeId) -> Option<&Recording> {
        self.slots[node.0].recording.as_ref()
    }

    /// The rules broken so far.
    pub fn violations(&self) -> &[Violation] {
        self.checks.found()
    }

    /// A line of a test's own in the log.
    pub fn say(&mut self, line: impl std::fmt::Display) {
        self.log.line(self.now, format_args!("{line}"));
    }

    // Running it.

    pub fn run_for(&mut self, time: Duration) {
        self.run_until(self.now + time);
    }

    pub fn run_until(&mut self, end: Instant) {
        while !self.halted
            && let Some((at, what)) = self.queue.pop(end)
        {
            self.now = at;
            self.happen(what);
        }
        self.now = self.now.max(end);
    }

    /// Gives bytes to a node from outside: [`SimNode::on_app`].
    pub fn input(&mut self, node: NodeId, bytes: &[u8]) {
        self.last_input = self.now;
        self.say(format!(
            "{} <- {}",
            self.slots[node.0].name,
            bytes.escape_ascii()
        ));
        self.call(node.0, Input::App(bytes.to_vec()));
    }

    /// What this node gave out since the last call: [`NodeOut::app`].
    pub fn take_app(&mut self, node: NodeId) -> Vec<AppFrame> {
        self.inbox.extract_if(.., |f| f.node == node).collect()
    }

    /// The last checks. Panics if a rule was broken in this run.
    pub fn finish(&mut self) {
        let broken = self.end();
        assert!(broken.is_empty(), "rules were broken");
        if env::var_os("AMIGO_LOG").is_some() {
            println!("log: {}", self.log.write().display());
        }
    }

    /// The last checks. Returns every rule that was broken in this run.
    pub fn end(&mut self) -> Vec<Violation> {
        if !self.finished {
            if !self.halted {
                self.wait_for_silence();
                self.checks.finish(self.now);
            }
            for line in self.checks.summary() {
                self.say(line);
            }
            let Stats {
                frames,
                airtime,
                received,
                collisions,
                ..
            } = self.stats;
            self.say(format!(
                "end: {frames} frames, {} ms on air, received {received}, collisions {collisions}",
                airtime.as_millis()
            ));
            for violation in self.checks.found().to_vec() {
                self.say(format!("BROKEN {violation}"));
            }
            self.write_recordings();
            self.finished = true;
        }
        self.checks.found().to_vec()
    }

    fn wait_for_silence(&mut self) {
        self.run_until(self.last_input + self.quiet_after);
        self.watch = Some((self.now, 0));
        self.run_for(WATCH);
        if let Some((from, count @ 1..)) = self.watch {
            let what = format!(
                "{count} frames began in the {} s after {} s, when traffic should have died out",
                WATCH.as_secs(),
                from.as_micros() / 1_000_000
            );
            self.checks.report(Check::K11, self.now, None, what);
        }
        // An advert may be waiting at this moment.
        for _ in 0..100 {
            if self.halted || self.checks.outgoing_is_empty() {
                break;
            }
            self.run_for(millis(100));
        }
    }

    fn write_recordings(&self) {
        for slot in &self.slots {
            if let Some(recording) = &slot.recording {
                let path = self
                    .log
                    .path()
                    .with_extension(format!("{}.jsonl", slot.name));
                match recording.write(&path) {
                    Ok(()) => eprintln!("recording of {}: {}", slot.name, path.display()),
                    Err(error) => eprintln!("cannot write {}: {error}", path.display()),
                }
            }
        }
    }

    // What happens.

    fn happen(&mut self, what: What) {
        match what {
            What::Start(i) => self.start(i),
            What::Wake(i) => {
                // Only if it still wants to run now.
                if self.slots[i].wake == Some(self.now) && !self.slots[i].asleep {
                    self.slots[i].wake = None;
                    self.call(i, Input::Run);
                }
            }
            What::WakeUp { node, boot } => {
                if self.slots[node].boots == boot {
                    self.play(node, Fault::Wake);
                }
            }
            What::AirEnd(id) => self.end_frame(id, false),
            What::Tell { node, boot, input } => {
                if self.slots[node].boots == boot && !self.slots[node].asleep {
                    self.call(node, input);
                }
            }
            What::SaveEnds { node, boot, tag } => {
                if self.slots[node].boots == boot {
                    self.end_save(node, tag);
                }
            }
            What::ResultDue { node, boot, tag } => {
                if self.slots[node].boots == boot && !self.slots[node].asleep {
                    self.checks.result_due(node, self.now, tag);
                }
            }
            What::Fault(i, fault) => self.play(i, fault),
            What::Cut { from, to, cut } => self.set_cut(from, to, cut),
        }
    }

    fn start(&mut self, i: usize) {
        let unix_time = self.unix_time();
        let slot = &mut self.slots[i];
        slot.boots += 1;
        slot.wake = None;
        slot.asleep = false;
        slot.reboot_after_saves = false;
        slot.receiver = Receiver::off();
        slot.stuck = false;
        slot.saving.clear();
        let boot = Input::Boot {
            name: slot.name.clone(),
            seed: slot
                .first_seed
                .stream(&format!("start {}", slot.boots))
                .draw(),
            first_seed: slot.first_seed.0,
            disk: slot.disk.clone(),
            unix_time,
        };
        let line = format!("{} starts, saved records: {}", slot.name, slot.disk.len());
        self.say(line);
        self.checks.booted(i);
        self.call(i, boot);
    }

    fn reboot(&mut self, i: usize) {
        self.stop_sending(i);
        self.start(i);
    }

    fn call(&mut self, i: usize, input: Input) -> Player {
        let slot = &mut self.slots[i];
        if slot.boots == 0 {
            panic!("{} has not started yet", slot.name);
        }
        let mut node = slot.node.take().expect("a node is not called in a call");
        let view = if self.air.is_quiet() {
            None
        } else {
            let (air, channel) = (&self.air, &self.channel);
            Some(air.view(channel, self.now, i, &slot.receiver, &mut slot.scans))
        };
        let mut view = view.unwrap_or_else(|| slot.receiver.quiet());
        view.arriving |= slot.held_busy;
        node.channel(view);

        let mut out = NodeOut::default();
        let player = input.give(node.as_mut(), self.now, &mut out);
        slot.node = Some(node);
        if let Some(recording) = &mut slot.recording {
            recording.add(self.now, input.clone(), &out);
        }
        let boot = slot.boots;
        let ran = matches!(input, Input::Run);
        self.obey(i, input, out);
        // After a reboot, that call has done this.
        if self.slots[i].boots == boot {
            self.schedule(i, ran);
        }
        player
    }

    fn schedule(&mut self, i: usize, ran: bool) {
        let slot = &mut self.slots[i];
        if slot.asleep {
            return;
        }
        let next = slot.node.as_ref().and_then(|node| node.next_wake());
        if !self.checks.called(i, self.now, next, ran) {
            self.halted = true;
            self.say("stopped, because of a busy loop");
            return;
        }
        let slot = &mut self.slots[i];
        let next = next.map(|next| next.max(self.now));
        if next != slot.wake {
            slot.wake = next;
            if let Some(next) = next {
                self.queue.push(next, What::Wake(i));
            }
        }
    }

    fn obey(&mut self, i: usize, input: Input, out: NodeOut) {
        let mut missed = false;
        let mut reboot = false;
        for act in out.acts {
            match act {
                Act::Transmit(transmit) => self.transmit(i, transmit),
                Act::Configure(config) => self.configure(i, config),
                Act::ResetRadio => {
                    self.say(format!("{} resets its radio", self.slots[i].name));
                    self.reset_radio(i);
                }
                Act::Save { tag, key, bytes } => self.save(i, tag, key, bytes),
                Act::Sleep(until) => {
                    self.play(i, Fault::Sleep);
                    if let Some(until) = until {
                        let boot = self.slots[i].boots;
                        self.queue
                            .push(until.max(self.now), What::WakeUp { node: i, boot });
                    }
                }
                Act::Reboot => reboot = true,
                Act::App(bytes) => self.inbox.push(AppFrame {
                    at: self.now,
                    node: NodeId(i),
                    bytes,
                }),
                Act::Say(line) => {
                    self.log
                        .line(self.now, format_args!("{}: {line}", self.slots[i].name));
                }
                Act::Missed(why) => {
                    missed = true;
                    self.say(format!("{} missed it: {why}", self.slots[i].name));
                }
                Act::Note(note) => {
                    if let Note::SendAccepted(_) = note {
                        self.last_input = self.now;
                    }
                    self.checks.note(i, self.now, note);
                }
            }
        }
        // Not before the node had its say, because of the last case.
        if let (Input::Received { frame, .. }, false) = (&input, missed) {
            self.stats.received += 1;
            self.stats.nodes[i].received += 1;
            self.checks.heard(i, self.now, frame);
        }
        if reboot {
            self.say(format!("{} reboots", self.slots[i].name));
            if self.slots[i].saving.is_empty() {
                self.reboot(i);
            } else {
                self.slots[i].reboot_after_saves = true;
            }
        }
    }

    fn tell(&mut self, i: usize, after: Duration, input: Input) {
        let boot = self.slots[i].boots;
        let at = self.now + after;
        self.queue.push(
            at,
            What::Tell {
                node: i,
                boot,
                input,
            },
        );
    }

    // The radio.

    fn configure(&mut self, i: usize, config: RadioConfig) {
        if self.slots[i].receiver.config == Some(config) {
            return;
        }
        assert!(
            config.lora.is_valid(),
            "{}: {:?} is not a setting",
            self.slots[i].name,
            config.lora
        );
        let lora = config.lora;
        self.say(format!(
            "{} radio: {} Hz, {} Hz wide, SF{}, 4/{}, {} dBm",
            self.slots[i].name,
            config.frequency.0,
            lora.bandwidth.0,
            lora.sf,
            lora.cr,
            f32::from(config.power.0) / 4.0
        ));
        self.stop_sending(i);
        self.slots[i].receiver.config = Some(config);
        self.slots[i].receiver.floor = self.channel.noise_floor(lora.bandwidth);
        self.listen(i);
    }

    fn listen(&mut self, i: usize) {
        let slot = &mut self.slots[i];
        slot.receiver.since = (!slot.asleep && !slot.dead).then_some(self.now);
    }

    fn reset_radio(&mut self, i: usize) {
        self.stop_sending(i);
        self.slots[i].stuck = false;
        if self.slots[i].receiver.config.is_some() {
            self.listen(i);
        }
    }

    /// Cuts off a transmission. The node is not told.
    fn stop_sending(&mut self, i: usize) {
        if let Some((id, _)) = self.slots[i].sending.take()
            && let Some(frame) = self.air.get_mut(id)
            && !frame.ended
        {
            frame.end = self.now;
            self.checks.cut_off(i, self.now);
            self.end_frame(id, true);
        }
    }

    fn transmit(&mut self, i: usize, transmit: Transmit) {
        let (link, tag) = (transmit.link, transmit.tag);
        self.checks.transmit(i, self.now, link, tag);
        if link == Link::Wire {
            self.send_on_wires(i, transmit);
            return;
        }
        let slot = &self.slots[i];
        let Some(config) = slot.receiver.config else {
            panic!("{} sends before it has set its radio", slot.name);
        };
        let airtime = time_on_air(&config.lora, transmit.frame.len());
        if let Some(claimed) = transmit.airtime {
            assert_eq!(
                claimed,
                airtime,
                "{} and the simulator differ in the airtime of {} bytes with {:?}",
                slot.name,
                transmit.frame.len(),
                config.lora
            );
        }
        if !self.checks.is_blind(i, Check::K1) {
            let boot = slot.boots;
            let due = Duration::from_micros(airtime.as_micros() * 3 / 2) + RESULT_WITHIN;
            // One microsecond more, so that a result at the last moment is in time.
            self.queue.push(
                self.now + due + Duration::from_micros(1),
                What::ResultDue { node: i, boot, tag },
            );
        }

        let slot = &self.slots[i];
        let refused = if slot.sending.is_some() {
            Some("it is sending")
        } else if slot.dead || slot.fails {
            Some("its radio has failed")
        } else if !(1..=MAX_FRAME).contains(&transmit.frame.len()) {
            Some("no radio sends this length")
        } else {
            None
        };
        if let Some(why) = refused {
            self.say(format!("{} cannot send: {why}", self.slots[i].name));
            self.tell(i, Duration::ZERO, Input::TxFailed(link, tag));
            return;
        }
        if transmit.access == Access::IfClear && self.is_busy(i, &config) {
            self.stats.busy += 1;
            self.say(format!("{} finds the channel busy", self.slots[i].name));
            self.tell(i, Duration::ZERO, Input::ChannelBusy(link, tag));
            return;
        }

        let id = self.next_frame;
        self.next_frame += 1;
        let end = self.now + airtime;
        let signal = (0..self.slots.len())
            .map(|to| {
                let loss = self.paths[i][to].loss()?;
                (to != i).then_some(config.power - loss)
            })
            .collect();
        self.log.line(
            self.now,
            format_args!(
                "{} sends #{id}, {} ms: {}",
                self.slots[i].name,
                airtime.as_millis(),
                describe(&transmit.frame)
            ),
        );
        let longest = time_on_air(&config.lora, MAX_FRAME);
        self.checks.sent(i, self.now, end, longest, &transmit);
        self.count(i, airtime, &transmit.frame);
        self.sent.push(Sent {
            at: self.now,
            node: NodeId(i),
            link,
            config: Some(config),
            airtime,
            frame: transmit.frame.clone(),
        });
        self.slots[i].sending = Some((id, tag));
        self.slots[i].receiver.since = None;
        self.air.start(OnAir {
            id,
            from: i,
            config,
            start: self.now,
            end,
            frame: transmit.frame,
            signal,
            ended: false,
        });
        self.queue.push(end, What::AirEnd(id));
    }

    fn count(&mut self, i: usize, airtime: Duration, frame: &[u8]) {
        const ADVERT: u8 = 4;
        self.stats.frames += 1;
        self.stats.airtime += airtime;
        self.stats.nodes[i].frames += 1;
        self.stats.nodes[i].airtime += airtime;
        if let Some((_, count)) = &mut self.watch
            && frame[0] >> 2 & 15 != ADVERT
        {
            *count += 1;
        }
    }

    /// Whether a node with these settings must wait before it sends.
    fn is_busy(&mut self, i: usize, config: &RadioConfig) -> bool {
        let slot = &mut self.slots[i];
        let view = self
            .air
            .view(&self.channel, self.now, i, &slot.receiver, &mut slot.scans);
        let quiet = self.channel.noise_floor(config.lora.bandwidth);
        let loud =
            config.int_thresh > 0 && view.rssi > quiet + Db::from_whole(config.int_thresh.into());
        slot.held_busy || view.arriving || loud || (config.cad && view.scan_busy)
    }

    fn end_frame(&mut self, id: u64, cut_off: bool) {
        let Some(frame) = self.air.get(id).filter(|f| !f.ended) else {
            return; // it was cut off
        };
        let (from, airtime) = (frame.from, frame.end.since(frame.start));
        let mut fates = Vec::new();
        for (to, slot) in self.slots.iter().enumerate() {
            if to != from {
                let path = &mut self.paths[from][to];
                let receiver = &slot.receiver;
                let fate = self
                    .air
                    .fate(&self.channel, frame, to, receiver, path, cut_off);
                if fate != Fate::Silence {
                    fates.push((to, fate));
                }
            }
        }
        let bytes = frame.frame.clone();
        self.air.end(id);

        let mut line = format!("#{id} {}", if cut_off { "is cut off" } else { "ends" });
        for (to, fate) in &fates {
            let name = &self.slots[*to].name;
            line += &match fate {
                Fate::Received { snr, .. } => {
                    format!("; {name} {} dB", f32::from(snr.0) / 4.0)
                }
                other => format!("; {name} {other:?}"),
            };
        }
        self.say(line);

        if !cut_off
            && let Some((sending, tag)) = self.slots[from].sending
            && sending == id
            && !self.slots[from].stuck
        {
            self.slots[from].sending = None;
            self.listen(from);
            self.call(from, Input::TxDone(Link::Radio, tag));
        }
        for (to, fate) in fates {
            let input = match fate {
                Fate::Received { snr, rssi } => Input::Received {
                    link: Link::Radio,
                    frame: bytes.clone(),
                    snr,
                    rssi,
                    airtime,
                },
                Fate::Deaf | Fate::Silence => {
                    self.stats.deaf += 1;
                    continue;
                }
                Fate::Collision => {
                    self.stats.collisions += 1;
                    Input::Damaged(Link::Radio, airtime)
                }
                Fate::Lost | Fate::CutOff => {
                    self.stats.lost += 1;
                    Input::Damaged(Link::Radio, airtime)
                }
            };
            self.call(to, input);
        }
    }

    fn send_on_wires(&mut self, i: usize, transmit: Transmit) {
        let mut to = Vec::new();
        for wire in &mut self.wires {
            let end = match wire.ends {
                [a, b] if a == i => b,
                [a, b] if b == i => a,
                _ => continue,
            };
            if !(wire.losses > 0 && wire.draws.chance(wire.losses)) {
                to.push((end, wire.delay));
            }
        }
        self.say(format!(
            "{} sends by wire: {}",
            self.slots[i].name,
            describe(&transmit.frame)
        ));
        self.checks
            .sent(i, self.now, self.now, Duration::ZERO, &transmit);
        self.sent.push(Sent {
            at: self.now,
            node: NodeId(i),
            link: Link::Wire,
            config: None,
            airtime: Duration::ZERO,
            frame: transmit.frame.clone(),
        });
        self.tell(i, Duration::ZERO, Input::TxDone(Link::Wire, transmit.tag));
        for (end, delay) in to {
            if self.slots[end].boots == 0 {
                continue;
            }
            let input = Input::Received {
                link: Link::Wire,
                frame: transmit.frame.clone(),
                snr: self.channel.best_snr,
                rssi: Dbm(0),
                airtime: Duration::ZERO,
            };
            self.tell(end, delay, input);
        }
    }

    // Saving.

    fn save(&mut self, i: usize, tag: SaveTag, key: String, bytes: Vec<u8>) {
        self.checks.saving(i, tag);
        let slot = &mut self.slots[i];
        slot.saving.insert(tag, (key, bytes));
        let boot = slot.boots;
        self.queue.push(
            self.now + self.save_time,
            What::SaveEnds { node: i, boot, tag },
        );
    }

    fn end_save(&mut self, i: usize, tag: SaveTag) {
        let slot = &mut self.slots[i];
        let Some((key, bytes)) = slot.saving.remove(&tag) else {
            return;
        };
        let ok = !slot.saves_fail;
        let result = if ok { "saved" } else { "could not save" };
        let line = format!("{} {result} {key:?}", slot.name);
        if ok {
            slot.disk.insert(key, bytes);
        }
        self.say(line);
        self.checks.saved(i, tag, ok);
        if self.slots[i].asleep {
            return;
        }
        let boot = self.slots[i].boots;
        self.call(i, Input::Saved(tag, ok));
        let slot = &self.slots[i];
        if slot.boots == boot && slot.reboot_after_saves && slot.saving.is_empty() {
            self.reboot(i);
        }
    }

    // Faults.

    fn play(&mut self, i: usize, fault: Fault) {
        if self.slots[i].boots == 0 {
            return; // it has not started
        }
        self.last_input = self.now;
        self.say(format!("{}: fault {fault:?}", self.slots[i].name));
        match fault {
            Fault::Reboot | Fault::PowerCut => {
                let pending = std::mem::take(&mut self.slots[i].saving);
                for (_, (key, bytes)) in pending {
                    let slot = &mut self.slots[i];
                    let lands = fault == Fault::Reboot || slot.scans.chance(500_000);
                    if lands && !slot.saves_fail {
                        slot.disk.insert(key, bytes);
                    }
                }
                self.reboot(i);
                return;
            }
            Fault::Sleep => {
                self.stop_sending(i);
                self.slots[i].asleep = true;
                self.slots[i].receiver.since = None;
                return;
            }
            Fault::Wake => {
                if std::mem::take(&mut self.slots[i].asleep) {
                    self.slots[i].stuck = false;
                    if self.slots[i].receiver.config.is_some() {
                        self.listen(i);
                    }
                    self.slots[i].wake = None;
                    self.call(i, Input::RadioReset);
                }
                return;
            }
            _ if self.slots[i].asleep && fault.usual_player() == Player::Nobody => return,
            _ => {}
        }
        match self.call(i, Input::Fault(fault)) {
            Player::World => {}
            Player::Node => return,
            Player::Nobody => panic!("{} cannot play {fault:?}", self.slots[i].name),
        }
        let slot = &mut self.slots[i];
        match fault {
            Fault::RadioReset => {
                self.reset_radio(i);
                self.call(i, Input::RadioReset);
            }
            Fault::SendsStuck => slot.stuck = true,
            Fault::SendsFail => slot.fails = true,
            Fault::RadioDead => {
                self.stop_sending(i);
                self.slots[i].dead = true;
                self.listen(i);
            }
            Fault::RadioWorks => {
                (slot.stuck, slot.fails, slot.dead) = (false, false, false);
                if slot.sending.is_none() && slot.receiver.config.is_some() {
                    self.listen(i);
                }
            }
            Fault::SavesFail(fail) => slot.saves_fail = fail,
            Fault::BusyHeld(held) => slot.held_busy = held,
            _ => {}
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let seed = self.seed.0;
            for violation in self.checks.found() {
                eprintln!("broken: {violation}");
            }
            eprintln!("seed: {seed}");
            eprintln!("log: {}", self.log.write().display());
            if !self.finished {
                self.write_recordings();
            }
            eprintln!("To repeat it, from the repository root:");
            eprintln!("  {}", report::command(seed));
            eprintln!("Add AMIGO_RECORD=<name of a node> to record what that node is given.");
        } else if !self.finished {
            panic!("this run ended without `finish`, which makes the last checks");
        }
    }
}

/// A frame for the log: what it is, then all of its bytes.
fn describe(frame: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut line = match amigo_proto::Packet::parse(frame) {
        Ok(packet) => format!(
            "{:?} {:?} hops {} of {} B, {} B ",
            packet.route.route_type(),
            packet.payload_type,
            packet.path.count(),
            packet.path.hash_size().len(),
            frame.len()
        ),
        Err(error) => format!("not a packet ({error:?}), {} B ", frame.len()),
    };
    for byte in frame {
        write!(line, "{byte:02x}").expect("writing to a string works");
    }
    line
}
