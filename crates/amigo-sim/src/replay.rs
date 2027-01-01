//! Recording what a node was given, and giving it to a node again.
//!
//! A recording holds every call the simulator made to one node. Given to a new node of the same kind, it
//! leads to the same actions, without the rest of the mesh. So a fault found in a large run becomes a small
//! test. [`crate::World::record`] or the variable `AMIGO_RECORD` starts one.
//!
//! What a radio reported about the channel ([`crate::SimNode::channel`]) is not recorded. Nodes that use it,
//! as MeshCore's programs do, cannot be replayed.

use std::fs;
use std::path::Path;

use amigo_radio::{Db, Dbm, Duration, Instant};
use serde::{Deserialize, Serialize};

use crate::clock::Seed;
use crate::fault::{Fault, Player};
use crate::node::{AirEvent, Boot, Disk, Link, NodeOut, SaveTag, SimNode, TxTag};

/// One call to a node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Input {
    Boot {
        name: String,
        seed: u64,
        first_seed: u64,
        disk: Disk,
        unix_time: u32,
    },
    Run,
    Received {
        link: Link,
        frame: Vec<u8>,
        snr: Db,
        rssi: Dbm,
        airtime: Duration,
    },
    Damaged(Link, Duration),
    TxDone(Link, TxTag),
    TxFailed(Link, TxTag),
    ChannelBusy(Link, TxTag),
    RadioReset,
    App(Vec<u8>),
    Saved(SaveTag, bool),
    Fault(Fault),
}

impl Input {
    /// Makes the call.
    pub(crate) fn give(&self, node: &mut dyn SimNode, now: Instant, out: &mut NodeOut) -> Player {
        let mut air = |link, event| node.on_radio(now, link, event, out);
        match self {
            Input::Boot {
                name,
                seed,
                first_seed,
                disk,
                unix_time,
            } => {
                let boot = Boot {
                    name,
                    seed: Seed(*seed),
                    first_seed: Seed(*first_seed),
                    disk,
                    unix_time: *unix_time,
                };
                node.boot(now, &boot, out);
            }
            Input::Run => node.run(now, out),
            Input::Received {
                link,
                frame,
                snr,
                rssi,
                airtime,
            } => {
                let (snr, rssi, airtime) = (*snr, *rssi, *airtime);
                air(
                    *link,
                    AirEvent::Received {
                        frame,
                        snr,
                        rssi,
                        airtime,
                    },
                );
            }
            Input::Damaged(link, airtime) => air(*link, AirEvent::Damaged { airtime: *airtime }),
            Input::TxDone(link, tag) => air(*link, AirEvent::TxDone(*tag)),
            Input::TxFailed(link, tag) => air(*link, AirEvent::TxFailed(*tag)),
            Input::ChannelBusy(link, tag) => air(*link, AirEvent::ChannelBusy(*tag)),
            Input::RadioReset => air(Link::Radio, AirEvent::Reset),
            Input::App(bytes) => node.on_app(now, bytes, out),
            Input::Saved(tag, ok) => node.on_saved(now, *tag, *ok, out),
            Input::Fault(fault) => return node.on_fault(now, fault, out),
        }
        Player::World
    }
}

/// A call, and what the node did in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub at: Instant,
    pub input: Input,
    /// Its actions and reports, in order.
    pub did: Vec<String>,
}

/// All calls to one node, from its first start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recording {
    pub steps: Vec<Step>,
}

impl Recording {
    pub(crate) fn add(&mut self, at: Instant, input: Input, out: &NodeOut) {
        let did = out.acts.iter().map(|act| format!("{act:?}")).collect();
        self.steps.push(Step { at, input, did });
    }

    /// Gives the same calls to another node, and records what that one does.
    pub fn replay(&self, node: &mut dyn SimNode) -> Recording {
        let mut again = Recording::default();
        for step in &self.steps {
            let mut out = NodeOut::default();
            step.input.give(node, step.at, &mut out);
            again.add(step.at, step.input.clone(), &out);
        }
        again
    }

    /// The first call in which two nodes did not do the same.
    pub fn first_difference(&self, other: &Recording) -> Option<String> {
        let steps = self.steps.iter().zip(&other.steps);
        for (a, b) in steps {
            if a != b {
                let (at, input) = (a.at.as_micros(), &a.input);
                return Some(format!(
                    "at {at} us, {input:?}:\n  {:?}\n  {:?}",
                    a.did, b.did
                ));
            }
        }
        (self.steps.len() != other.steps.len()).then(|| "one is longer".to_owned())
    }

    /// One JSON object on each line.
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        let mut text = String::new();
        for step in &self.steps {
            text += &serde_json::to_string(step)?;
            text.push('\n');
        }
        if let Some(directory) = path.parent() {
            fs::create_dir_all(directory)?;
        }
        fs::write(path, text)
    }

    pub fn read(path: &Path) -> std::io::Result<Recording> {
        let text = fs::read_to_string(path)?;
        let steps = text.lines().map(serde_json::from_str);
        Ok(Recording {
            steps: steps.collect::<Result<_, _>>()?,
        })
    }
}
