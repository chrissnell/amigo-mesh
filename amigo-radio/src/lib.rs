//! Traits for LoRa radios and front ends, the units they use, and time on air.
//!
//! A driver for a chip implements [`Radio`]. A board implements [`FrontEnd`], or
//! uses [`NoFrontEnd`]. With the feature `mock`, the module `mock` has a scripted
//! radio and a manual clock for tests.

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

// Only the mock uses it, which also keeps the mock out of firmware.
#[cfg(feature = "mock")]
extern crate std;

pub mod airtime;
mod config;
mod front_end;
#[cfg(feature = "mock")]
pub mod mock;
mod radio;
mod units;

pub use config::{Applied, LoraParams, RadioConfig};
/// The delay that drivers take in their constructor, beside a [`Clock`].
pub use embedded_hal_async::delay::DelayNs;
pub use front_end::{FrontEnd, FrontEndMode, NoFrontEnd};
pub use radio::{
    Access, Frame, Health, MAX_FRAME, Radio, RadioEvent, RadioState, TxStart, Verdict,
};
pub use units::{Clock, Db, Dbm, Duration, Hertz, Instant};
