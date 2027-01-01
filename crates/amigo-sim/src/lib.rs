//! Simulates a mesh of many nodes with a virtual clock and a radio channel, repeatable from a seed.
//!
//! Everything that takes part is a [`SimNode`]: MeshCore's own programs ([`Stock`]), a small node made for
//! tests ([`Flooder`]), and adapters for other code. A [`World`] holds the nodes, carries their frames, and
//! checks a list of rules while it runs ([`Check`]).
//!
//! ```
//! use amigo_sim::{Flooder, World, secs};
//!
//! let mut w = World::new(1);
//! for (name, x) in [("A", 0), ("B", 1_000), ("C", 2_000)] {
//!     w.add(name, (x, 0), Flooder::new().every(secs(30)).stop_at(secs(120)));
//! }
//! w.run_for(secs(120));
//! w.finish(); // the last checks; it panics if a rule was broken
//! ```
//!
//! # Repeatable runs
//!
//! One thread, one queue ordered by time and then by order of entry, no real clock, and no iteration over
//! hash maps. Every node, link and fault schedule draws from a random stream of its own, made from the
//! seed of the run and a name, so adding a node leaves the streams of the others as they were.
//!
//! # When a run fails
//!
//! A panic while a [`World`] exists prints the seed, the path of the log, and the command that repeats the
//! run. These variables are read:
//!
//! | Variable | Effect |
//! |---|---|
//! | `AMIGO_SEED` | Tests that use [`seeds`] run with this seed only |
//! | `AMIGO_SEEDS` | How many seeds they run, from 1; one if not set |
//! | `AMIGO_STOCK` | `current`, or `current,previous`: the MeshCore versions to run with |
//! | `AMIGO_LOG` | Set to anything: write the log of runs that pass, too |
//! | `AMIGO_RECORD` | Names of nodes, separated by commas: write what they were given beside the log |

#![forbid(unsafe_code)]

pub mod app;
pub mod channel;
pub mod checks;
pub mod clock;
pub mod compare;
pub mod core_node;
mod fault;
pub mod log;
pub mod node;
pub mod replay;
mod report;
mod script;
mod stock;
mod world;

pub use app::App;
pub use channel::{Channel, Position};
pub use checks::{AirtimeRule, Check, Identity, Region, Regions, Role, Rules, Scope, Violation};
pub use clock::{Seed, Stream};
pub use fault::{Fault, FaultPlan, Planned, Player};
pub use node::{
    AirEvent, Boot, ChannelView, Disk, Link, NodeOut, SaveTag, SendTag, SimNode, TxTag,
};
pub use report::{check_repeatable, repeats, seeds, stock_versions};
pub use script::{Broken, Flooder};
pub use stock::Stock;
pub use world::{AppFrame, NodeId, NodeStats, Sent, Stats, World};

pub use amigo_radio::{Db, Dbm, Duration, Instant};

pub const fn millis(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

pub const fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}
