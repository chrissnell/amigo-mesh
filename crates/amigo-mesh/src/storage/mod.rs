//! What is kept in flash, where, and in which format.
//!
//! [`saver::Saver`] is what a node uses. It loads everything when the node starts, and then saves
//! what the core asks for. The other modules are its parts.

pub mod boot;
pub mod decide;
pub mod driver;
pub mod flash;
pub mod gate;
pub mod layout;
pub mod names;
pub mod probe;
pub mod queue;
pub mod reading;
pub mod record;
pub mod reset;
pub mod saver;
pub mod store;
pub mod stores;
