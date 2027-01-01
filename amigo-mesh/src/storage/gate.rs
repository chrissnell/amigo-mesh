//! Permission for each change of the flash.
//!
//! A write or an erase stops interrupts and the program for up to many milliseconds. So each
//! one first asks a gate, which knows whether the radio can spare that time now.

use core::convert::Infallible;
use core::fmt;

/// One operation of the chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FlashOp {
    /// One sector of 4 KB.
    Erase,
    /// At most 256 bytes.
    Write,
}

/// The gate does not allow it, and waiting would not help soon. For example, the supply voltage
/// is too low to write. The data must be kept and saved later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Refused;

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the flash may not be changed now")
    }
}

impl core::error::Error for Refused {}

/// Decides when the flash may be changed. Reads do not ask.
#[allow(
    async_fn_in_trait,
    reason = "used with a known type, so callers can see whether its futures are Send"
)]
pub trait QuietGate {
    /// Holds off the radio until it is dropped.
    type Permit<'a>
    where
        Self: 'a;

    /// Waits for a good moment. The permit is for a single operation, which follows at once.
    ///
    /// Several partitions may ask at the same time. Dropping the future withdraws the request.
    async fn permit(&self, op: FlashOp) -> Result<Self::Permit<'_>, Refused>;
}

impl<G: QuietGate> QuietGate for &G {
    type Permit<'a>
        = G::Permit<'a>
    where
        Self: 'a;

    async fn permit(&self, op: FlashOp) -> Result<Self::Permit<'_>, Refused> {
        G::permit(self, op).await
    }
}

/// Always permits. For tests, and for programs without a radio.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AlwaysPermit;

/// What [`AlwaysPermit`] gives. It holds nothing off.
#[derive(Debug)]
pub struct Unlimited(());

impl QuietGate for AlwaysPermit {
    type Permit<'a> = Unlimited;

    async fn permit(&self, _: FlashOp) -> Result<Unlimited, Refused> {
        Ok(Unlimited(()))
    }
}

/// Never permits, so the flash can only be read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadOnly;

impl QuietGate for ReadOnly {
    type Permit<'a> = Infallible;

    async fn permit(&self, _: FlashOp) -> Result<Infallible, Refused> {
        Err(Refused)
    }
}
