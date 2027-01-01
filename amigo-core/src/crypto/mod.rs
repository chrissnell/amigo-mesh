//! Encryption, signatures and identities, as MeshCore does them.

pub mod identity;

pub use identity::{KeyError, verify};
