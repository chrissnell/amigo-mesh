//! What the meshes are made of, and the arrangements in which each of them runs.

use std::cell::RefCell;
use std::fmt::Debug;
use std::panic::{AssertUnwindSafe, catch_unwind};

use amigo_core::config::{EndpointKind, Profile};
use amigo_core::settings::{AutoAdd, RelayMode};
use amigo_core::types::{IdentitySlot, LocalOrigin, ShortStr};
use amigo_core::{Event as CoreEvent, Settings};
use amigo_proto::{Packet, PayloadType, PublicKey};
use amigo_radio::{Access, Dbm, Duration, Hertz, Instant, LoraParams, RadioConfig};
use amigo_sim::app::{console, key_of, set_regions};
use amigo_sim::core_node::{CoreNode, Said};
use amigo_sim::node::{AirEvent, Boot, Link, NodeOut, SimNode, TxTag};
use amigo_sim::{
    App, Check, NodeId, Regions, Sent, Stock, World, check_repeatable, secs, stock_versions,
};
use amigo_stock::Version;

use crate::seeds;

/// As MeshCore's programs have it here. With more, ours would win each collision.
pub const POWER: Dbm = Dbm::from_whole(10);

/// Whose node it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    Stock(Version),
    Ours,
}

/// One arrangement: who stands in each place that can be exchanged, and the version of all other nodes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mix {
    pub places: Vec<Who>,
    pub rest: Version,
}

impl Mix {
    pub fn is_ours(&self, i: usize) -> bool {
        self.places[i] == Who::Ours
    }

    /// Repeater `i`, with its name as its number. They start some seconds apart, because each of MeshCore's
    /// sends an advert soon after its start.
    pub fn repeater(&self, w: &mut World, i: usize) -> Relay {
        self.repeater_with(w, i, |_| {})
    }

    /// The same. `change` is for the settings of ours, where MeshCore's gets a command.
    pub fn repeater_with(
        &self,
        w: &mut World,
        i: usize,
        change: impl FnOnce(&mut Settings),
    ) -> Relay {
        let (start, name) = (secs(5 * i as u64), format!("R{i}"));
        let node = match self.places[i] {
            Who::Ours => {
                let ours = CoreNode::repeater().settings(|s| {
                    s.tx_power = POWER;
                    change(s);
                });
                w.add_later(start, &name, (0, 0), ours)
            }
            Who::Stock(version) => w.add_later(start, &name, (0, 0), Stock::repeater(version)),
        };
        Relay {
            node,
            ours: self.is_ours(i).then_some(IdentitySlot::Relay),
        }
    }

    pub fn repeaters<const N: usize>(&self, w: &mut World) -> [Relay; N] {
        std::array::from_fn(|i| self.repeater(w, i))
    }

    /// A sensor in place `i`.
    pub fn sensor(&self, w: &mut World, i: usize, name: &str) -> Relay {
        let start = secs(5 * i as u64);
        let node = match self.places[i] {
            Who::Ours => {
                let ours = CoreNode::new(Profile::Sensor).settings(|s| s.tx_power = POWER);
                w.add_later(start, name, (0, 0), ours)
            }
            Who::Stock(version) => w.add_later(start, name, (0, 0), Stock::sensor(version)),
        };
        Relay {
            node,
            ours: self.is_ours(i).then_some(IdentitySlot::Endpoint),
        }
    }

    /// A repeater and a sensor in place `i`: two nodes of MeshCore, or one of ours that is both.
    pub fn pair(&self, w: &mut World, i: usize) -> [Relay; 2] {
        let start = secs(5 * i as u64);
        match self.places[i] {
            Who::Ours => {
                let ours = CoreNode::new(Profile::Combined(EndpointKind::Sensor)).settings(|s| {
                    s.tx_power = POWER;
                    s.relay = RelayMode::On;
                    // MeshCore's sensor keeps none, and ours would tell its application of each.
                    s.auto_add = AutoAdd::ALL;
                    for (identity, name) in s.identities.iter_mut().zip(["Sensor", "Repeater"]) {
                        identity.name = ShortStr::new(name).unwrap();
                    }
                });
                let node = w.add_later(start, "Both", (0, 0), ours);
                [IdentitySlot::Relay, IdentitySlot::Endpoint].map(|slot| Relay {
                    node,
                    ours: Some(slot),
                })
            }
            Who::Stock(version) => {
                let relay = w.add_later(start, "Repeater", (0, 0), Stock::repeater(version));
                let later = start + secs(3);
                let sensor = w.add_later(later, "Sensor", (0, 0), Stock::sensor(version));
                [relay, sensor].map(|node| Relay { node, ours: None })
            }
        }
    }

    pub fn companion(&self, w: &mut World, name: &str) -> NodeId {
        w.add(name, (0, 0), Stock::companion(self.rest))
    }
}

/// A node with a console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Relay {
    pub node: NodeId,
    /// The identity that it is of ours.
    pub ours: Option<IdentitySlot>,
}

impl Relay {
    pub fn key(self, w: &mut World) -> PublicKey {
        match self.ours {
            Some(slot) => w.node::<CoreNode>(self.node).public_key(slot),
            None => key_of(w, self.node),
        }
    }

    /// Types a line at its USB port. Returns the reply, without the line itself.
    pub fn tell(self, w: &mut World, line: &str) -> String {
        if self.ours.is_none() {
            let answer = console(w, self.node, line);
            let reply = answer.trim().trim_start_matches(line).trim();
            return reply.trim_start_matches("->").trim().to_owned();
        }
        CoreNode::said(w, self.node);
        let from = LocalOrigin::Usb;
        CoreNode::give(w, self.node, CoreEvent::Command { from, line });
        w.run_for(secs(1));
        let said = CoreNode::said(w, self.node).into_iter();
        let replies: Vec<_> = said
            .filter_map(|(_, said)| match said {
                Said::Reply(text) => Some(text),
                _ => None,
            })
            .collect();
        let [reply] = &replies[..] else {
            panic!("{line:?} got {replies:?}");
        };
        reply.trim().to_owned()
    }

    #[track_caller]
    pub fn expect(self, w: &mut World, line: &str, expected: &str) {
        let reply = self.tell(w, line);
        assert!(reply.contains(expected), "{line:?} got {reply:?}");
    }

    /// Sends none of the adverts that a new node of MeshCore sends every two minutes.
    pub fn quiet(self, w: &mut World) {
        self.expect(w, "set advert.interval 0", "OK");
    }

    pub fn set_multi_acks(self, w: &mut World, copies: u8) {
        self.expect(w, &format!("set multi.acks {copies}"), "OK");
        if self.ours.is_none() {
            w.rules(self.node).multi_acks = copies;
        }
    }

    pub fn set_regions(self, w: &mut World, regions: &Regions) {
        if self.ours.is_none() {
            return set_regions(w, self.node, regions);
        }
        for region in &regions.table {
            let verb = if region.floods { "allowf" } else { "denyf" };
            self.expect(w, &format!("region put {}", region.name), "OK");
            self.expect(w, &format!("region {verb} {}", region.name), "OK");
        }
        let verb = if regions.wildcard { "allowf" } else { "denyf" };
        self.expect(w, &format!("region {verb} *"), "OK");
    }
}

/// Each place with MeshCore's node, then ours in one place after the other, and then in all.
pub fn swaps(places: usize) -> Vec<Vec<bool>> {
    let mut swaps = vec![vec![false; places]];
    for i in 0..places {
        swaps.push((0..places).map(|place| place == i).collect());
    }
    if places > 1 {
        swaps.push(vec![true; places]);
    }
    swaps
}

/// The arrangements, for each version that is to be tested. The first of each version is without ours.
pub fn mixes(swaps: &[Vec<bool>]) -> Vec<Vec<Mix>> {
    let of = |version| {
        let who = |ours: &bool| {
            if *ours {
                Who::Ours
            } else {
                Who::Stock(version)
            }
        };
        let mix = |swap: &Vec<bool>| Mix {
            places: swap.iter().map(who).collect(),
            rest: version,
        };
        swaps.iter().map(mix).collect()
    };
    stock_versions().into_iter().map(of).collect()
}

/// The same with MeshCore's two versions next to each other: one in the first place and every second one
/// after it, the other in the rest of the mesh. With only one version to test, these are [`mixes`].
pub fn mixes_of_versions(swaps: &[Vec<bool>]) -> Vec<Vec<Mix>> {
    let versions = stock_versions();
    let pairs = versions
        .iter()
        .flat_map(|a| versions.iter().map(|b| [*a, *b]));
    let of = |pair: [Version; 2]| {
        let mix = |swap: &Vec<bool>| Mix {
            places: swap
                .iter()
                .enumerate()
                .map(|(i, ours)| {
                    if *ours {
                        Who::Ours
                    } else {
                        Who::Stock(pair[i % 2])
                    }
                })
                .collect(),
            rest: pair[1],
        };
        swaps.iter().map(mix).collect()
    };
    pairs.map(of).collect()
}

/// Runs a mesh in all arrangements with each seed, twice each. `compare` gets what came of the first one,
/// without ours, and of another. All failures are listed at the end, so that it shows whether the first one
/// fails too.
pub fn run_all<T: Debug>(
    groups: Vec<Vec<Mix>>,
    scenario: impl Fn(&mut World, &Mix) -> T,
    compare: impl Fn(&T, &T),
) {
    let mut failures = Vec::new();
    for mixes in groups {
        for seed in seeds() {
            let mut first = None;
            for mix in &mixes {
                let run = AssertUnwindSafe(|| {
                    let result = run(seed, mix, &scenario);
                    if let Some(first) = &first {
                        compare(first, &result);
                    }
                    result
                });
                match catch_unwind(run) {
                    Ok(result) => first = first.or(Some(result)),
                    Err(why) => {
                        let text = why.downcast_ref::<String>().map(String::as_str);
                        let text = text.or(why.downcast_ref::<&str>().copied());
                        failures.push(format!("seed {seed}, {mix:?}: {}", text.unwrap_or("?")));
                    }
                }
            }
        }
    }
    let count = failures.len();
    assert!(count == 0, "{count} failures:\n{}", failures.join("\n"));
}

/// One arrangement with one seed. It must give the same log twice.
pub fn run<T>(seed: u64, mix: &Mix, scenario: impl Fn(&mut World, &Mix) -> T) -> T {
    let result = RefCell::new(None);
    check_repeatable(seed, |w| {
        w.say(format!("{mix:?}"));
        *result.borrow_mut() = Some(scenario(w, mix));
    });
    result.into_inner().expect("it has run")
}

/// Each of the nodes hears the next one, and nobody else.
pub fn line(w: &mut World, nodes: &[NodeId]) {
    let links: Vec<_> = nodes.windows(2).map(|pair| (pair[0], pair[1])).collect();
    w.only_links(&links);
}

pub fn is_of(kind: PayloadType, sent: &Sent) -> bool {
    Packet::parse(&sent.frame).unwrap().payload_type == kind
}

/// How many packets of this type each node has sent since [`World::take_sent`].
pub fn count(w: &World, kind: PayloadType, nodes: &[Relay]) -> Vec<usize> {
    let of = |relay: &Relay| {
        let sent = w.sent().iter().filter(|sent| sent.node == relay.node);
        sent.filter(|sent| is_of(kind, sent)).count()
    };
    nodes.iter().map(of).collect()
}

pub fn open_with_channel(w: &mut World, node: NodeId) -> App {
    let app = App::open(w, node);
    app.set_channel(w, 1, "test", &[7; 16]);
    app
}

/// Both adverts twice, because nobody confirms one.
pub fn meet(w: &mut World, apps: [App; 2]) {
    for _ in 0..2 {
        for app in apps {
            app.advert(w, true);
            w.run_for(secs(15));
        }
    }
}

/// Sends frames that no node of the mesh has made, one after the other.
pub struct Script {
    frames: Vec<Vec<u8>>,
    from: Duration,
    every: Duration,
    sent: usize,
}

impl Script {
    /// The first frame goes out this long after the start, and then one at each interval.
    pub fn new(frames: Vec<Vec<u8>>, from: Duration, every: Duration) -> Script {
        Script {
            frames,
            from,
            every,
            sent: 0,
        }
    }
}

impl SimNode for Script {
    fn boot(&mut self, _: Instant, _: &Boot<'_>, out: &mut NodeOut) {
        out.configure(RadioConfig {
            frequency: Hertz(869_618_000),
            lora: LoraParams {
                bandwidth: Hertz(62_500),
                sf: 8,
                cr: 5,
            },
            power: POWER,
            cad: false,
            int_thresh: 0,
            rx_boosted: false,
            fem_rx_gain: false,
            recalibrate_every: None,
        });
    }

    fn on_radio(&mut self, _: Instant, _: Link, _: AirEvent<'_>, _: &mut NodeOut) {}

    fn run(&mut self, _: Instant, out: &mut NodeOut) {
        let frame = self.frames[self.sent].clone();
        self.sent += 1;
        out.transmit(Link::Radio, TxTag(self.sent as u64), frame, Access::IfClear);
    }

    fn next_wake(&self) -> Option<Instant> {
        let due = self.every * self.sent as u32;
        (self.sent < self.frames.len()).then(|| Instant::from_micros(0) + self.from + due)
    }

    fn cannot_report(&self) -> &'static [Check] {
        &[Check::K1, Check::K4, Check::K8, Check::K10]
    }
}
