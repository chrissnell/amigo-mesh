//! Text commands, over USB and over the mesh.
//!
//! MeshCore's commands have its names, its replies and its way of reading numbers, because apps
//! depend on them. Where ours differ, a comment says so.
//!
//! [`Line::new`] finds the prefix of a line, [`parse`] reads the command, and a [`Reply`] holds
//! the answer. Nothing here changes a node: whoever calls it carries out the [`Command`].

pub mod number;
pub mod parse;
pub mod region;
pub mod reply;
pub mod settings;

pub use parse::{Command, Line, Refusal, parse};
pub use region::{RegionCommand, RegionLoad};
pub use reply::Reply;
pub use settings::{Set, SettingName, Shown};
