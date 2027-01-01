//! What every run checks.
//!
//! | | Rule | Applies to |
//! |---|---|---|
//! | K1 | Every transmission has exactly one result, also when the radio is reset | nodes that report results |
//! | K2 | No packet is relayed twice | all |
//! | K3 | No message reaches one subscription twice | nodes that report deliveries |
//! | K4 | No table exceeds its bound, and the outgoing table is empty once traffic ends | nodes that report tables; a MeshCore program reports its packet pool |
//! | K5 | Nothing takes effect before it is saved, or after the save failed | nodes that report saves |
//! | K6 | Every flood, and so every flooded reply, carries the region that MeshCore would give it | all |
//! | K7 | Nothing is sent beyond the airtime limit | all |
//! | K8 | The list of actions never overflows, and operations with public keys are done only as slow work, one at a time | nodes that report calls |
//! | K9 | No busy loop | nodes that say when they need to run |
//! | K10 | Every message an application sends has exactly one final outcome | nodes that report outcomes |
//! | K11 | Traffic dies out once nobody sends | all |
//! | K12 | The same seed gives the same log | runs made with [`crate::check_repeatable`] |
//!
//! A node names the checks it cannot serve in [`crate::SimNode::cannot_report`], and the log lists them.
//! A run can switch a check off with [`crate::World::switch_off`], which asks for a reason.
//!
//! **K2.** Each link counts by itself, so a node that joins two links sends a packet once on each.
//! A transmission that failed counts too, because the frame may have been on air. A flood with a hop in its path is a relayed one. A direct packet is a relayed one if its path is
//! what is left of one that the node has heard. A trace counts as another packet after each hop, so it may
//! pass a node twice. An acknowledgement can arrive in two forms, plain and as the extra copy that
//! `multi.acks` makes; MeshCore treats these as two packets, and sends on a plain one, and its extra
//! copies, for each. A node that has a table of limited size may relay a packet again that has dropped out
//! of it ([`Rules::remembers`]).
//!
//! **K6.** The expected region comes from MeshCore's own functions, the node's [`Regions`], and the request
//! that a reply belongs to.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use amigo_proto::{Multipart, Packet, PathBuf, PayloadType, PublicKey, Route, hash_input};
use amigo_radio::{Duration, Instant};
use amigo_stock::{Functions, ReplyScope, Version};
use sha2::{Digest, Sha256};

use crate::node::{Link, Note, OUTGOING, SaveTag, SendTag, Transmit, TxTag};

/// A rule. The table above says what each means.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Check {
    K1,
    K2,
    K3,
    K4,
    K5,
    K6,
    K7,
    K8,
    K9,
    K10,
    K11,
    K12,
}

impl Check {
    pub fn rule(self) -> &'static str {
        match self {
            Check::K1 => "every transmission has exactly one result",
            Check::K2 => "no packet is relayed twice",
            Check::K3 => "no message reaches one subscription twice",
            Check::K4 => "no table exceeds its bound",
            Check::K5 => "nothing takes effect before it is saved",
            Check::K6 => "every flood carries the right region",
            Check::K7 => "nothing is sent beyond the airtime limit",
            Check::K8 => "actions fit, and key operations are kept apart",
            Check::K9 => "no busy loop",
            Check::K10 => "every message has exactly one final outcome",
            Check::K11 => "traffic dies out",
            Check::K12 => "the same seed gives the same log",
        }
    }
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?} ({})", self.rule())
    }
}

/// A rule that was broken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    pub check: Check,
    pub at: Instant,
    /// Empty if it is not about one node.
    pub node: String,
    pub what: String,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let node = if self.node.is_empty() {
            "the run"
        } else {
            &self.node
        };
        let ms = self.at.as_micros() / 1000;
        write!(f, "{} at {ms} ms, {node}: {}", self.check, self.what)
    }
}

/// What the checks go by for one node. The defaults are those of a new MeshCore node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rules {
    pub identities: Vec<Identity>,
    pub regions: Regions,
    /// The region an application has set for a chat node's messages, in place of the default region.
    pub chat_region: Option<Scope>,
    /// Extra copies of a relayed acknowledgement.
    pub multi_acks: u8,
    pub airtime: AirtimeRule,
    /// How many packets the node can tell apart from new ones. `None`: all.
    pub remembers: Option<usize>,
    /// The version whose functions say what is right.
    pub version: Version,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            identities: Vec::new(),
            regions: Regions::default(),
            chat_region: None,
            multi_acks: 0,
            airtime: AirtimeRule::default(),
            remembers: None,
            version: Version::Current,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub key: PublicKey,
    pub role: Role,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Replies in its own region.
    Chat,
    /// A repeater, sensor or room server. Replies in the region of the request, if it can.
    Server,
}

/// A region for a flood.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    None,
    /// The region's key.
    Region([u8; 16]),
}

/// A region table, as set with the `region` commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Regions {
    pub table: Vec<Region>,
    /// Whether floods without a region are relayed.
    pub wildcard: bool,
    /// The name of one of the regions in the table.
    pub default: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    pub name: String,
    /// Whether floods in this region are relayed.
    pub floods: bool,
}

impl Default for Regions {
    fn default() -> Self {
        Regions {
            table: Vec::new(),
            wildcard: true,
            default: None,
        }
    }
}

impl Regions {
    fn is_plain(&self) -> bool {
        self.table.is_empty() && self.default.is_none()
    }
}

/// How much a node may send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AirtimeRule {
    /// MeshCore's airtime factor, in thousandths: a budget of 1 / (1 + factor) of an hour, which refills at
    /// the same rate (`src/Dispatcher.cpp:39-56`). It is full after a reboot.
    pub factor: Option<u32>,
    /// The most in any hour. The count starts at zero after a reboot, because a node that lost its power
    /// cannot know what it sent. It goes on through [`crate::Fault::Sleep`].
    pub hourly: Option<Duration>,
}

impl Default for AirtimeRule {
    fn default() -> Self {
        AirtimeRule {
            factor: Some(1000),
            hourly: None,
        }
    }
}

/// The hash by which MeshCore recognises a packet (`src/Packet.cpp:41-50`).
pub fn packet_id(packet: &Packet<'_>) -> [u8; 8] {
    let mut hash = Sha256::new();
    for part in hash_input::packet(packet).parts() {
        hash.update(part);
    }
    let hash: [u8; 32] = hash.finalize().into();
    let mut id = [0; 8];
    id.copy_from_slice(&hash[..8]);
    id
}

const HOUR: Duration = Duration::from_secs(3600);
/// How long a request can be the one that a reply belongs to.
const REPLY_WITHIN: Duration = Duration::from_secs(60);
/// How long heard packets are kept, to tell a relayed direct packet from a new one.
const HEARD_FOR: Duration = Duration::from_secs(600);
/// How long relayed packets are kept.
const RELAYED_FOR: Duration = Duration::from_secs(6 * 3600);
/// How many calls a node may need at one moment.
const CALLS_AT_ONCE: u32 = 1000;
/// How many reports of one kind are kept for one node.
const REPORTS: usize = 5;

type Id = [u8; 8];

#[derive(Default)]
struct Node {
    name: String,
    blind: &'static [Check],
    rules: Rules,

    open: BTreeMap<TxTag, Link>,

    heard: BTreeMap<Id, Heard>,
    acks: BTreeMap<Vec<u8>, AckCopies>,
    relayed: BTreeMap<(Link, Id), Relayed>,
    /// Every packet heard or sent, in order, with a running number.
    log: VecDeque<(u64, Id)>,
    log_next: u64,
    tidied: Option<Instant>,

    delivered: BTreeSet<(String, Vec<u8>, Vec<u8>)>,
    tables: BTreeMap<&'static str, usize>,
    saves: BTreeMap<SaveTag, Option<bool>>,
    requests: Vec<Request>,

    /// Start and end of what was sent in the last hour.
    sent: VecDeque<(Instant, Instant)>,
    budget: Option<Budget>,

    calls: u32,
    called_at: Option<Instant>,
    more_work: bool,

    sends: BTreeSet<SendTag>,
    counts: Counts,
}

/// How much a node has reported, for the log.
#[derive(Debug, Default)]
struct Counts {
    results: u64,
    deliveries: u64,
    effects: u64,
    handled: u64,
    outcomes: u64,
}

struct Heard {
    at: Instant,
    /// When it came first, or first again after it was forgotten.
    seq: u64,
    /// The paths of the direct copies.
    direct: Vec<PathBuf>,
    /// Whether the node may relay it, if it is a flood.
    allowed: bool,
    codes: Option<[u8; 2]>,
}

#[derive(Default)]
struct AckCopies {
    at: Option<Instant>,
    seq: u64,
    paths: Vec<PathBuf>,
    heard_plain: bool,
    heard_extra: bool,
    /// Plain and extra copies sent on, by link.
    sent: BTreeMap<(Link, bool), u32>,
}

struct Relayed {
    at: Instant,
    seq: u64,
    own: bool,
}

struct Request {
    at: Instant,
    client: u8,
    kind: PayloadType,
    scope: Scope,
}

struct Budget {
    left: u64,
    at: Instant,
}

/// Which part of the region table of MeshCore's functions is loaded.
struct Stock {
    functions: Functions,
    version: Version,
    loaded: Option<Regions>,
}

#[derive(Default)]
pub(crate) struct Checks {
    nodes: Vec<Node>,
    stock: Vec<Stock>,
    off: BTreeMap<Check, String>,
    found: Vec<Violation>,
    reports: BTreeMap<(Check, String), usize>,
}

fn duty(factor: u32, time: Duration) -> u64 {
    time.as_micros() * 1000 / (1000 + u64::from(factor))
}

impl Checks {
    pub fn add(&mut self, name: &str, blind: &'static [Check]) {
        self.nodes.push(Node {
            name: name.to_owned(),
            blind,
            ..Node::default()
        });
    }

    pub fn switch_off(&mut self, check: Check, reason: &str) {
        self.off.insert(check, reason.to_owned());
    }

    pub fn rules(&mut self, i: usize) -> &mut Rules {
        &mut self.nodes[i].rules
    }

    pub fn found(&self) -> &[Violation] {
        &self.found
    }

    pub fn is_blind(&self, i: usize, check: Check) -> bool {
        self.nodes[i].blind.contains(&check)
    }

    pub fn report(&mut self, check: Check, at: Instant, node: Option<usize>, what: String) {
        if self.off.contains_key(&check) {
            return;
        }
        let node = node.map_or(String::new(), |i| self.nodes[i].name.clone());
        let reports = self.reports.entry((check, node.clone())).or_default();
        *reports += 1;
        if *reports <= REPORTS {
            self.found.push(Violation {
                check,
                at,
                node,
                what,
            });
        }
    }

    /// The node starts: what it held in memory is gone.
    pub fn booted(&mut self, i: usize) {
        let node = &mut self.nodes[i];
        *node = Node {
            name: std::mem::take(&mut node.name),
            blind: node.blind,
            rules: std::mem::take(&mut node.rules),
            counts: std::mem::take(&mut node.counts),
            // A reboot loop is a busy loop.
            calls: node.calls,
            called_at: node.called_at,
            ..Node::default()
        };
    }

    pub fn note(&mut self, i: usize, now: Instant, note: Note) {
        let node = &mut self.nodes[i];
        let wrong = match note {
            Note::Rules(rules) => {
                node.rules = *rules;
                None
            }
            Note::TxResult(tag, result) => {
                node.counts.results += 1;
                node.open.remove(&tag).is_none().then(|| {
                    (
                        Check::K1,
                        format!("{result:?} for {tag:?}, which is not under way"),
                    )
                })
            }
            Note::Delivered { to, from, id } => {
                node.counts.deliveries += 1;
                let what = format!("{to:?} got message {id:02x?} from {from:02x?} again");
                (!node.delivered.insert((to, from, id))).then_some((Check::K3, what))
            }
            Note::Table { name, used, bound } => {
                node.tables.insert(name, used);
                (used > bound).then(|| {
                    let what = format!("table {name:?} holds {used}, and has room for {bound}");
                    (Check::K4, what)
                })
            }
            Note::Effect { needs, what } => {
                node.counts.effects += 1;
                let why = match node.saves.get(&needs) {
                    Some(Some(true)) => None,
                    Some(Some(false)) => Some("although the save failed"),
                    Some(None) => Some("before it was saved"),
                    None => Some("without a save"),
                };
                why.map(|why| (Check::K5, format!("{what} took effect {why}")))
            }
            Note::Handled {
                actions,
                room,
                key_operations,
                slow,
            } => {
                node.counts.handled += 1;
                if actions > room {
                    Some((Check::K8, format!("{actions} actions, room for {room}")))
                } else if key_operations > u32::from(slow) {
                    let kind = if slow {
                        "one piece of work"
                    } else {
                        "an event"
                    };
                    Some((
                        Check::K8,
                        format!("{key_operations} key operations in {kind}"),
                    ))
                } else {
                    None
                }
            }
            Note::MoreWork => {
                node.more_work = true;
                None
            }
            Note::SendAccepted(tag) => (!node.sends.insert(tag))
                .then(|| (Check::K10, format!("{tag:?} was given to two messages"))),
            Note::SendEnded(tag, outcome) => {
                node.counts.outcomes += 1;
                (!node.sends.remove(&tag)).then(|| {
                    let what = format!("{outcome:?} for {tag:?}, which is not waiting for one");
                    (Check::K10, what)
                })
            }
        };
        if let Some((check, what)) = wrong {
            self.report(check, now, Some(i), what);
        }
    }

    // K1

    /// The node handed a frame to a link.
    pub fn transmit(&mut self, i: usize, now: Instant, link: Link, tag: TxTag) {
        if self.is_blind(i, Check::K1) {
            return;
        }
        let node = &mut self.nodes[i];
        let busy = node.open.iter().find(|(_, l)| **l == link).map(|(t, _)| *t);
        let again = node.open.insert(tag, link).is_some();
        if again {
            let what = format!("{tag:?} was used for two transmissions");
            self.report(Check::K1, now, Some(i), what);
        } else if let Some(busy) = busy {
            let what = format!("{tag:?} was sent before {busy:?} had a result");
            self.report(Check::K1, now, Some(i), what);
        }
    }

    /// The time for a result is over.
    pub fn result_due(&mut self, i: usize, now: Instant, tag: TxTag) {
        if self.nodes[i].open.remove(&tag).is_some() {
            let what = format!("{tag:?} has no result");
            self.report(Check::K1, now, Some(i), what);
        }
    }

    // K5

    pub fn saving(&mut self, i: usize, tag: SaveTag) {
        self.nodes[i].saves.insert(tag, None);
    }

    pub fn saved(&mut self, i: usize, tag: SaveTag, ok: bool) {
        self.nodes[i].saves.insert(tag, Some(ok));
    }

    // K9

    /// After each call: when the node wants to run next, and whether the call was one to `run`. After another
    /// call, a timer that is due now is fine. False if it must not be called again.
    pub fn called(&mut self, i: usize, now: Instant, next: Option<Instant>, ran: bool) -> bool {
        let node = &mut self.nodes[i];
        if node.called_at != Some(now) {
            node.called_at = Some(now);
            node.calls = 0;
        }
        node.calls += 1;
        let more_work = std::mem::take(&mut node.more_work);
        let wrong = if node.calls > CALLS_AT_ONCE {
            Some(format!("{CALLS_AT_ONCE} calls at one moment"))
        } else if ran && next.is_some_and(|next| next <= now) && !more_work {
            Some("wants to run again at once, although no work remains".to_owned())
        } else {
            None
        };
        let fine = wrong.is_none();
        if let Some(what) = wrong {
            self.report(Check::K9, now, Some(i), what);
        }
        fine
    }

    // K2, K6

    /// The node received a frame.
    pub fn heard(&mut self, i: usize, now: Instant, frame: &[u8]) {
        let Ok(packet) = Packet::parse(frame) else {
            return;
        };
        let id = packet_id(&packet);
        let (allowed, scope) = self.region_of(i, &packet);
        let node = &mut self.nodes[i];
        node.tidy(now);
        let seq = node.log(id);

        if node.heard.get(&id).is_some_and(|h| node.forgot(h.seq)) {
            node.heard.remove(&id);
        }
        let heard = node.heard.entry(id).or_insert_with(|| Heard {
            at: now,
            seq,
            direct: Vec::new(),
            allowed: false,
            codes: None,
        });
        heard.at = now;
        if packet.route.is_flood() {
            heard.allowed |= allowed;
            heard.codes = packet.route.codes().map(|c| c[0].0);
        } else if packet.payload_type != PayloadType::Trace {
            let path = PathBuf::from(packet.path);
            if !heard.direct.contains(&path) {
                heard.direct.push(path);
            }
        }
        if let Some((ack, extra)) = ack_of(&packet) {
            if node.acks.get(ack).is_some_and(|c| node.forgot(c.seq)) {
                node.acks.remove(ack);
            }
            let copies = node.acks.entry(ack.to_vec()).or_default();
            if copies.at.is_none() {
                copies.seq = seq;
            }
            copies.at = Some(now);
            if extra {
                copies.heard_extra = true;
            } else {
                copies.heard_plain = true;
            }
            copies.paths.push(PathBuf::from(packet.path));
        }

        let asks = matches!(
            packet.payload_type,
            PayloadType::Req | PayloadType::AnonReq | PayloadType::TxtMsg
        );
        if let (true, [to, client, ..]) = (asks, packet.payload)
            && node.rules.identities.iter().any(|id| id.key.0[0] == *to)
        {
            node.requests.push(Request {
                at: now,
                client: *client,
                kind: packet.payload_type,
                scope,
            });
        }
    }

    /// The node put a frame on air.
    pub fn sent(&mut self, i: usize, now: Instant, end: Instant, longest: Duration, tx: &Transmit) {
        if tx.link == Link::Radio {
            self.airtime(i, now, end, longest);
        }
        let Ok(packet) = Packet::parse(&tx.frame) else {
            return; // nothing in it to check
        };
        self.relayed(i, now, tx.link, &packet);
        if packet.route.is_flood() {
            self.region(i, now, &packet, tx.region);
        }
    }

    fn relayed(&mut self, i: usize, now: Instant, link: Link, packet: &Packet<'_>) {
        let id = packet_id(packet);
        let node = &mut self.nodes[i];
        node.tidy(now);
        let seq = node.log(id);
        let path = PathBuf::from(packet.path);

        let wrong = if let (false, Some((ack, extra))) = (packet.route.is_flood(), ack_of(packet)) {
            let forgotten = node.acks.get(ack).is_some_and(|c| node.forgot(c.seq));
            let most = u32::from(node.rules.multi_acks);
            let Some(copies) = node
                .acks
                .get_mut(ack)
                .filter(|c| rest_of_any(&c.paths, &path))
            else {
                return; // its own
            };
            let forms = u32::from(copies.heard_plain) + u32::from(copies.heard_extra);
            let most = if extra { forms * most } else { forms };
            let sent = copies.sent.entry((link, extra)).or_default();
            *sent += 1;
            let what = format!("sent {sent} copies of one acknowledgement on, {most} are right");
            (*sent > most && !forgotten).then_some(what)
        } else {
            let relays = match packet.payload_type {
                PayloadType::Trace => packet.path.count() > 0,
                _ if packet.route.is_flood() => packet.path.count() > 0,
                _ => node
                    .heard
                    .get(&id)
                    .is_some_and(|h| rest_of_any(&h.direct, &path)),
            };
            let before = node.relayed.get(&(link, id));
            let wrong = match before {
                Some(before) if relays && !node.forgot(before.seq) => Some(format!(
                    "relayed {} {:?} packet {}",
                    if before.own { "its own" } else { "a" },
                    packet.payload_type,
                    if before.own { "" } else { "twice" },
                )),
                _ => None,
            };
            if relays || packet.route.is_flood() {
                // A node remembers a packet from when it heard it.
                let seq = node.heard.get(&id).map_or(seq, |h| h.seq);
                node.relayed.insert(
                    (link, id),
                    Relayed {
                        at: now,
                        seq,
                        own: !relays,
                    },
                );
            }
            wrong
        };
        if let Some(what) = wrong {
            self.report(Check::K2, now, Some(i), what.trim_end().to_owned());
        }
    }

    /// MeshCore's functions for the version that node `i` goes by, with the node's regions loaded.
    fn functions(&mut self, i: usize) -> &Functions {
        let Checks { nodes, stock, .. } = self;
        let rules = &nodes[i].rules;
        let at = match stock.iter().position(|s| s.version == rules.version) {
            Some(at) => at,
            None => {
                let functions =
                    Functions::open(rules.version).unwrap_or_else(|error| panic!("{error}"));
                stock.push(Stock {
                    functions,
                    version: rules.version,
                    loaded: None,
                });
                stock.len() - 1
            }
        };
        let Stock {
            functions, loaded, ..
        } = &mut stock[at];
        if loaded.as_ref() != Some(&rules.regions) {
            functions.region_reset();
            for region in &rules.regions.table {
                let id = functions
                    .region_put(&region.name, 0)
                    .unwrap_or_else(|| panic!("{:?} is not a region name", region.name));
                functions.region_set_flags(id, u8::from(!region.floods));
            }
            functions.region_set_flags(0, u8::from(!rules.regions.wildcard));
            *loaded = Some(rules.regions.clone());
        }
        functions
    }

    pub fn region_key(&mut self, i: usize, name: &str) -> [u8; 16] {
        region_key(self.functions(i), name)
    }

    fn default_scope(&mut self, i: usize) -> Scope {
        match self.nodes[i].rules.regions.default.clone() {
            Some(name) => Scope::Region(region_key(self.functions(i), &name)),
            None => Scope::None,
        }
    }

    /// Whether the node may relay a flood it hears, and in which region it replies.
    fn region_of(&mut self, i: usize, packet: &Packet<'_>) -> (bool, Scope) {
        let regions = &self.nodes[i].rules.regions;
        let (plain, wildcard) = (regions.is_plain(), regions.wildcard);
        let code = match packet.route {
            Route::Flood => None,
            Route::TransportFlood([code, _]) => Some(u16::from_le_bytes(code.0)),
            Route::Direct | Route::TransportDirect(_) => return (false, self.default_scope(i)),
        };
        if plain && code != Some(0) {
            return (code.is_none() && wildcard, Scope::None);
        }
        let names: Vec<String> = regions.table.iter().map(|r| r.name.clone()).collect();
        let default = self.default_scope(i);
        let functions = self.functions(i);
        let matched = match code {
            None => wildcard.then_some(0),
            Some(code) => {
                functions.region_match(code, packet.payload_type.bits(), packet.payload, 1)
            }
        };
        let request = matched
            .filter(|id| *id != 0)
            .and_then(|id| names.iter().find(|n| functions.region_find(n) == Some(id)))
            .map(|name| region_key(functions, name));
        let reply = functions.reply_scope(
            request.is_some(),
            matched == Some(0),
            default != Scope::None,
        );
        let scope = match (reply, request) {
            (ReplyScope::Request, Some(key)) => Scope::Region(key),
            (ReplyScope::Default, _) => default,
            _ => Scope::None,
        };
        (matched.is_some(), scope)
    }

    fn region(&mut self, i: usize, now: Instant, packet: &Packet<'_>, asked: Option<Scope>) {
        let codes = packet.route.codes().map(|c| c[0].0);
        if packet.path.count() > 0 {
            let id = packet_id(packet);
            let wrong = match self.nodes[i].heard.get(&id) {
                Some(heard) if heard.codes != codes => {
                    Some("changed the region of a relayed flood")
                }
                Some(heard) if !heard.allowed => {
                    Some("relayed a flood of a region it does not allow")
                }
                _ => None,
            };
            if let Some(what) = wrong {
                self.report(Check::K6, now, Some(i), what.to_owned());
            }
            return;
        }
        let right = match asked {
            Some(scope) => BTreeSet::from([scope]),
            None => self.scopes(i, now, packet),
        };
        let fits = right
            .iter()
            .any(|scope| match (scope, packet.route.codes()) {
                (Scope::None, None) => true,
                (Scope::Region(key), Some([first, second])) => {
                    let kind = packet.payload_type.bits();
                    let code = self.functions(i).transport_code(key, kind, packet.payload);
                    first.0 == code.to_le_bytes() && second.0 == [0, 0]
                }
                _ => false,
            });
        if !fits {
            let what = format!(
                "a {:?} flood carries {codes:02x?}, which is not the code for {right:02x?}",
                packet.payload_type
            );
            self.report(Check::K6, now, Some(i), what);
        }
    }

    /// The regions that are right for a flood that starts at this node. More than one only if it could be a
    /// reply to several requests, or no reply at all.
    fn scopes(&mut self, i: usize, now: Instant, packet: &Packet<'_>) -> BTreeSet<Scope> {
        let kind = packet.payload_type;
        let default = self.default_scope(i);
        let Rules {
            identities,
            chat_region,
            ..
        } = &self.nodes[i].rules;
        let addressed = matches!(
            kind,
            PayloadType::Req | PayloadType::Response | PayloadType::TxtMsg | PayloadType::Path
        );
        let sender = match kind {
            _ if addressed => packet.payload.get(1).copied(),
            PayloadType::Advert => return BTreeSet::from([default]),
            _ => None,
        };
        let roles: Vec<Role> = identities
            .iter()
            .filter(|id| sender.is_none_or(|first| id.key.0[0] == first))
            .map(|id| id.role)
            .collect();

        let mut scopes = BTreeSet::new();
        if roles.contains(&Role::Chat) {
            scopes.insert(chat_region.unwrap_or(default));
        }
        if roles.contains(&Role::Server) {
            let client = if addressed {
                packet.payload.first().copied()
            } else {
                None
            };
            let answers = |request: PayloadType| match kind {
                PayloadType::Path => true,
                PayloadType::Response => request != PayloadType::TxtMsg,
                PayloadType::TxtMsg | PayloadType::Ack => request == PayloadType::TxtMsg,
                _ => false,
            };
            let replies = self.nodes[i].requests.iter().filter(|r| {
                now.since(r.at) <= REPLY_WITHIN
                    && client.is_none_or(|client| client == r.client)
                    && answers(r.kind)
            });
            let before = scopes.len();
            scopes.extend(replies.map(|r| r.scope));
            // A server also sends texts of its own, such as the posts of a room.
            if scopes.len() == before || kind == PayloadType::TxtMsg {
                scopes.insert(default);
            }
        }
        if scopes.is_empty() {
            scopes.insert(default);
        }
        scopes
    }

    // K7

    fn airtime(&mut self, i: usize, now: Instant, end: Instant, longest: Duration) {
        /// How much a frame can count for less with the node, which measures in milliseconds.
        const ROUNDING: u64 = 1000;
        let node = &mut self.nodes[i];
        let mut wrong = Vec::new();

        node.sent.push_back((now, end));
        let from = end - HOUR;
        while node.sent.front().is_some_and(|(_, end)| *end <= from) {
            node.sent.pop_front();
        }
        if let Some(limit) = node.rules.airtime.hourly {
            let total = node.sent.iter().fold(Duration::ZERO, |sum, (start, end)| {
                sum + end.since(*start.max(&from))
            });
            if total > limit {
                wrong.push(format!(
                    "{} ms on air within an hour, {} are allowed",
                    total.as_millis(),
                    limit.as_millis()
                ));
            }
        }

        if let Some(factor) = node.rules.airtime.factor {
            let full = duty(factor, HOUR);
            let budget = node.budget.get_or_insert(Budget {
                left: full,
                at: now,
            });
            let refilled = budget.left + duty(factor, now.since(budget.at));
            budget.left = refilled.min(full);
            budget.at = now;
            // It must hold half of the longest frame (`src/Dispatcher.cpp:270-277`).
            let needs = (longest.as_micros() / 2).saturating_sub(10 * ROUNDING);
            if budget.left < needs {
                wrong.push(format!(
                    "sent with {} ms of its airtime budget left, {} are needed",
                    budget.left / 1000,
                    needs / 1000
                ));
            }
            let used = end.since(now).as_micros().saturating_sub(ROUNDING);
            budget.left = budget.left.saturating_sub(used);
        }
        for what in wrong {
            self.report(Check::K7, now, Some(i), what);
        }
    }

    /// A frame was cut off: it was on air for less than expected.
    pub fn cut_off(&mut self, i: usize, end: Instant) {
        if let Some((_, planned)) = self.nodes[i].sent.back_mut() {
            *planned = end;
        }
    }

    // At the end.

    pub fn outgoing_is_empty(&self) -> bool {
        self.nodes
            .iter()
            .all(|n| n.tables.get(OUTGOING).is_none_or(|used| *used == 0))
    }

    pub fn finish(&mut self, now: Instant) {
        for i in 0..self.nodes.len() {
            let node = &self.nodes[i];
            if node.called_at.is_none() {
                continue; // it never started
            }
            let sees = |check| !node.blind.contains(&check);
            let mut wrong = Vec::new();
            if let Some(used @ 1..) = node.tables.get(OUTGOING) {
                let what =
                    format!("{used} packets still wait to be sent, although traffic has ended");
                wrong.push((Check::K4, what));
            }
            if sees(Check::K4) && node.tables.is_empty() {
                wrong.push((Check::K4, "reported no tables".to_owned()));
            }
            if sees(Check::K8) && node.counts.handled == 0 {
                wrong.push((Check::K8, "reported no calls".to_owned()));
            }
            for tag in &node.sends {
                wrong.push((Check::K10, format!("{tag:?} has no final outcome")));
            }
            for (check, what) in wrong {
                self.report(check, now, Some(i), what);
            }
        }
    }

    /// What was checked, for the log.
    pub fn summary(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .off
            .iter()
            .map(|(check, reason)| format!("{check}: switched off, because {reason}"))
            .collect();
        for node in &self.nodes {
            let blind: Vec<String> = node.blind.iter().map(|c| format!("{c:?}")).collect();
            if !blind.is_empty() {
                let blind = blind.join(", ");
                lines.push(format!(
                    "{}: cannot be seen from outside: {blind}",
                    node.name
                ));
            }
            if blind.len() < 5 {
                lines.push(format!("{}: reported {:?}", node.name, node.counts));
            }
        }
        for ((check, node), count) in &self.reports {
            if *count > REPORTS {
                lines.push(format!(
                    "{check}, {node}: {count} times, {REPORTS} are shown"
                ));
            }
        }
        lines
    }
}

impl Node {
    fn log(&mut self, id: Id) -> u64 {
        const LONGEST: usize = 4096;
        self.log_next += 1;
        self.log.push_back((self.log_next, id));
        if self.log.len() > LONGEST {
            self.log.pop_front();
        }
        self.log_next
    }

    /// Whether what the node saw at `seq` can have dropped out of its table since. Each packet takes one
    /// place at most, so with fewer other packets than places it cannot.
    fn forgot(&self, seq: u64) -> bool {
        let Some(places) = self.rules.remembers else {
            return false;
        };
        let since = self.log.iter().rev().take_while(|(n, _)| *n > seq);
        let others: BTreeSet<Id> = since.map(|(_, id)| *id).collect();
        others.len() >= places || self.log.front().is_none_or(|(first, _)| *first > seq)
    }

    /// Drops what is too old to matter, so that long runs do not grow without limit.
    fn tidy(&mut self, now: Instant) {
        let last = *self.tidied.get_or_insert(now);
        if now.since(last) < HEARD_FOR {
            return;
        }
        self.tidied = Some(now);
        self.heard.retain(|_, h| now.since(h.at) < HEARD_FOR);
        self.acks
            .retain(|_, c| c.at.is_some_and(|at| now.since(at) < HEARD_FOR));
        self.relayed.retain(|_, r| now.since(r.at) < RELAYED_FOR);
        self.requests.retain(|r| now.since(r.at) < REPLY_WITHIN);
    }
}

fn region_key(functions: &Functions, name: &str) -> [u8; 16] {
    let name = name.trim_start_matches('#');
    functions.region_key(&format!("#{name}"))
}

/// The acknowledgement in a packet, and whether it is an extra copy.
fn ack_of<'a>(packet: &Packet<'a>) -> Option<(&'a [u8], bool)> {
    match packet.payload_type {
        PayloadType::Ack => Some((packet.payload, false)),
        PayloadType::Multipart => {
            let multipart = Multipart::parse(packet.payload).ok()?;
            multipart.ack()?;
            Some((multipart.inner, true))
        }
        _ => None,
    }
}

fn rest_of_any(heard: &[PathBuf], sent: &PathBuf) -> bool {
    heard
        .iter()
        .any(|h| h.as_ref().without_first() == Some(sent.as_ref()))
}
