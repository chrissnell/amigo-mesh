//! Traits for LoRa radios and front ends, the units they use, and time on air.
//!
//! A driver for a chip implements [`Radio`]. A board implements [`FrontEnd`], or
//! uses [`NoFrontEnd`].

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod airtime;
mod config;
mod front_end;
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
