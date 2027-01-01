//! What happens to a received packet, step by step.
//!
//! For a packet that one of our keys opens, in this order:
//!
//! 1. [`mailbox::on_heard`](crate::mailbox::on_heard).
//! 2. It is learned from: [`path::on_path`](crate::path::on_path) for a path to a contact and
//!    [`server::on_path`](crate::server::on_path) for one to a client.
//! 3. It is delivered. [`server`](crate::server) is always asked first. What it does not take
//!    goes on to [`app`](crate::app): a request to the endpoint, or from a client of either
//!    identity, and a text only to the endpoint. A text to the relay identity that
//!    [`server`](crate::server) leaves is neither confirmed nor delivered, as in MeshCore.
//! 4. It is relayed, if it still has to be.
//!
//! An advert goes to [`advert::on_advert`](crate::advert::on_advert) instead of 2 and 3.

use amigo_radio::{Db, Dbm, Duration};

use crate::core::Ctx;
use crate::jobs::HeldId;
use crate::types::Link;

/// A packet from the radio. At most [`RECEIVE_ACTIONS`](crate::core::RECEIVE_ACTIONS).
pub fn admit(
    _ctx: &mut Ctx<'_, '_>,
    _link: Link,
    _bytes: &[u8],
    _signal: (Db, Dbm),
    _airtime: Duration,
) {
}

/// A packet whose checksum is wrong. It is counted, and the log can get a note.
pub fn on_damaged(_ctx: &mut Ctx<'_, '_>, _link: Link, _airtime: Duration) {}

/// Goes on with a held packet, after its delay or its job. Frees its row.
pub fn resume(_ctx: &mut Ctx<'_, '_>, _held: HeldId) {}
