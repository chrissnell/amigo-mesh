//! The radio of the Heltec V4, V4.2, V4.3 and V4-R8.

#![allow(dead_code, reason = "a program does not use every part of its board")]

pub mod front_end;
pub mod pins;
// The features are checked in `main.rs`. This keeps its message the only one.
#[cfg(not(feature = "v4-r8"))]
#[path = "v4.rs"]
mod variant;
#[cfg(feature = "v4-r8")]
#[path = "v4_r8.rs"]
mod variant;

use amigo_sx126x::{PowerSwitch, Sx126x};
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::peripherals::GPIO7;
use esp_hal::spi::master::ConfigError;

pub use front_end::HeltecFrontEnd;
pub use pins::{ChipBus, ChipPeripherals, WIRING};
pub use variant::FrontEndPeripherals;

/// The driver for this board.
pub type BoardRadio = Sx126x<ChipBus, HeltecFrontEnd<Output<'static>>, Supply>;

/// GPIO7, the front end's supply. Leave it on: stock turns it off only to power off.
pub struct Supply {
    pin: Output<'static>,
    /// Only kept, never changed.
    vext: Option<Output<'static>>,
}

impl Supply {
    fn on(pin: GPIO7<'static>) -> Self {
        Self {
            pin: Output::new(pin, Level::High, OutputConfig::default()),
            vext: None,
        }
    }

    #[cfg(feature = "v4-r8")]
    fn with_vext(self, vext: Output<'static>) -> Self {
        Self {
            vext: Some(vext),
            ..self
        }
    }

    /// For finding out what else GPIO7 feeds.
    pub fn set(&mut self, on: bool) {
        self.pin.set_level(on.into());
    }
}

/// It is not known whether GPIO7 also feeds the radio chip. Until it is, the board counts
/// as one that cannot cut the chip's power.
impl PowerSwitch for Supply {
    fn set_power(&mut self, _on: bool) -> bool {
        false
    }
}

/// The parts of the radio, powered, with the chip still in reset.
pub struct RadioParts {
    pub bus: ChipBus,
    pub front_end: HeltecFrontEnd<Output<'static>>,
    pub supply: Supply,
}

impl RadioParts {
    /// Takes about 2 ms.
    pub fn new(chip: ChipPeripherals, front_end: FrontEndPeripherals) -> Result<Self, ConfigError> {
        // The bus first, because it holds the chip in reset.
        let bus = pins::chip_bus(chip)?;
        let (front_end, supply) = variant::start(front_end);
        Ok(Self {
            bus,
            front_end,
            supply,
        })
    }

    pub fn into_radio(self) -> BoardRadio {
        Sx126x::with_power_switch(self.bus, self.front_end, WIRING, self.supply)
    }
}

// It is made in one task and used in another.
const _: () = {
    const fn is_send<T: Send>() {}
    is_send::<BoardRadio>();
};
