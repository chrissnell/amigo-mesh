//! Runs a MeshCore node and gives applications an interface to it.
//!
//! - An application needs only [`handle`]. The guide in `docs/guide/writing-an-app.md` begins there.
//! - A main program calls [`start::start`] with an [`AppResources`](handle::AppResources), and gives
//!   the parts of the node their priorities.
//! - Tests of applications use [`fake`].

#![no_std]
#![cfg_attr(not(feature = "esp32s3"), forbid(unsafe_code))]

pub mod apps;
pub mod boot;
pub mod console;
pub mod crash;
pub mod fake;
pub mod gate;
pub mod handle;
pub mod history;
mod kv_store;
pub mod mesh_task;
pub mod radio_task;
pub mod rng;
pub mod send;
pub mod snapshot;
pub mod start;
pub mod storage;
pub mod subscribe;
pub mod watchdog;
