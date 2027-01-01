//! Unmodified MeshCore programs ("stock"), built for a computer, one loaded copy for each node.
//!
//! Build the libraries first; this needs a C++ compiler, git and, the first time, the network:
//!
//! ```text
//! cargo run -p amigo-stock --bin build-stock
//! ```
//!
//! ```no_run
//! use amigo_stock::{Files, Program, StockLib, StockNode, Version};
//!
//! let repeater = StockLib::open(Version::Current, Program::Repeater)?;
//! let mut node = StockNode::boot(&repeater, 1, Files::new())?;
//! node.serial_in(b"ver\r");
//! node.run(1);
//! println!("{}", String::from_utf8_lossy(&node.serial_out()));
//! # Ok::<(), amigo_stock::Error>(())
//! ```

mod api;
pub mod build;
mod error;
mod functions;
#[doc(hidden)]
pub mod golden;
mod library;
#[doc(hidden)]
pub mod mini;
mod node;
#[doc(hidden)]
pub mod scenario;

pub use error::Error;
pub use functions::{
    CliNumber, Client, Functions, HopLimits, KeyPair, PacketLimits, PacketSpec, ReplyRoute,
    ReplyScope,
};
pub use library::{Program, StockLib, Version};
pub use node::{Decoded, Files, Queue, RadioFault, RadioSettings, Run, StockNode};
