//! Asks the radio task before each flash operation.
//!
//! Until the radio runner has started, everything is granted at once: nothing can be on air yet,
//! and the node must be able to repair its storage while it starts.

use core::sync::atomic::{AtomicBool, Ordering};

use embassy_futures::yield_now;
use embassy_sync::blocking_mutex::raw::RawMutex;

use crate::radio_task::{FlashPermission, Permit};
use crate::storage::gate::{FlashOp, QuietGate, Refused};

/// Whether the supply voltage is enough to change the flash. It is, until the board says
/// otherwise.
#[derive(Debug, Default)]
pub struct Supply {
    too_low: AtomicBool,
}

impl Supply {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            too_low: AtomicBool::new(false),
        }
    }

    /// While it is too low, nothing is written. What was to be saved is kept, and tried again.
    pub fn set_too_low(&self, too_low: bool) {
        self.too_low.store(too_low, Ordering::Relaxed);
    }

    #[must_use]
    pub fn is_too_low(&self) -> bool {
        self.too_low.load(Ordering::Relaxed)
    }
}

/// The gate of a node with a radio. Each permit is for one operation, and returns when it is
/// dropped.
pub struct RadioGate<'a, M: RawMutex, T> {
    radio: FlashPermission<'a, M, T>,
    supply: &'a Supply,
}

impl<'a, M: RawMutex, T> RadioGate<'a, M, T> {
    #[must_use]
    pub const fn new(radio: FlashPermission<'a, M, T>, supply: &'a Supply) -> Self {
        Self { radio, supply }
    }

    fn check_supply(&self) -> Result<(), Refused> {
        if self.supply.is_too_low() {
            Err(Refused)
        } else {
            Ok(())
        }
    }
}

impl<'a, M: RawMutex, T> QuietGate for RadioGate<'a, M, T> {
    type Permit<'p>
        = Permit<'a, M, T>
    where
        Self: 'p;

    async fn permit(&self, _: FlashOp) -> Result<Permit<'a, M, T>, Refused> {
        self.check_supply()?;
        // With a failed radio every permit is ready at once. Without this, erasing a large
        // partition would keep the mesh task from running, and from feeding the watchdog.
        yield_now().await;
        let permit = self.radio.permit().await;
        // It may have taken a while.
        self.check_supply()?;
        Ok(permit)
    }
}
