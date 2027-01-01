//! The logic of a MeshCore node: events in, actions out.
//!
//! No heap, no async, no clock and no hardware. The caller passes in each [`Event`] with the
//! time, carries out each [`Action`], and lends the memory for all tables, [`CoreResources`].
//!
//! Source references such as `CommonCLI.cpp:116` are to MeshCore at commit `0ec9083`.

#![no_std]
#![forbid(unsafe_code)]

// Only for the owned form of events, which hosts save and replay.
#[cfg(feature = "record")]
extern crate alloc;

pub mod config;
pub mod event;
pub mod limits;
pub mod settings;
pub mod types;

pub mod airtime;
pub mod crypto;
pub mod policy;
pub mod region;
pub mod tables;
pub mod timing;

pub mod change;
pub mod core;
pub mod jobs;
pub mod pipeline;
pub mod relay;
pub mod reply;
pub mod sched;

pub mod ack;
pub mod path;
pub mod send;

pub mod app;
pub mod envelope;
pub mod signer;

pub mod advert;
pub mod command;
pub mod neighbour;
pub mod server;
pub mod trace;

pub mod mailbox;
pub mod roles;
pub mod trial;

pub use config::{BootState, NodeConfig};
pub use event::{Action, Actions, Event};
pub use limits::CoreResources;
pub use settings::{Setting, Settings, SettingsChange};
pub use types::*;
