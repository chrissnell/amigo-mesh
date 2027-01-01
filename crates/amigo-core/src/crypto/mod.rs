//! Encryption, signatures and identities, as MeshCore does them.
//!
//! An [`IdentityKeys`](crate::IdentityKeys) makes signatures and shared secrets, [`seal`] and
//! [`open`] use a shared secret, and the rest are checks and short hashes. Only `IdentityKeys` and
//! [`verify`] do public-key operations.

pub mod ack;
pub mod cipher;
pub mod identity;
pub mod self_check;

pub use ack::{ack_code, channel_hash, packet_hash};
pub use cipher::{Opened, open, seal};
pub use identity::{KeyError, verify};
pub use self_check::{SELF_CHECKS, SelfCheck};
