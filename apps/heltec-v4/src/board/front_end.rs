//! The amplifiers of the Heltec V4, and the power they are given.
//!
//! This file uses nothing of the ESP32, so that its tests run on a computer: they are in
//! `crates/amigo-sx126x/tests/front_end.rs`.

use core::convert::Infallible;

use amigo_radio::{Db, Dbm, FrontEnd, FrontEndMode};
use embedded_hal::digital::{OutputPin, PinState};

/// The amplifier chip of a board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Amplifier {
    /// V4.2. Its receive amplifier cannot be switched by itself. Never tried on a board.
    Gc1109,
    /// V4.3 and V4-R8.
    Kct8103l,
}

impl Amplifier {
    /// The chips pull their enable pin to different levels while nothing drives it.
    /// Stock: `heltec_v4/LoRaFEMControl.cpp:19-25`.
    pub fn from_enable_pin(is_high: bool) -> Self {
        if is_high {
            Self::Kct8103l
        } else {
            Self::Gc1109
        }
    }
}

/// Stock's default setting on the V4, and the most the amplifiers are known to take.
const MAX_AT_CHIP: i16 = 10;
/// The least the radio chip gives.
const MIN_AT_CHIP: i16 = -9;
/// Nominal, not measured. The only source is a comment in stock: 10 at the chip gives
/// 22 dBm at the antenna (`heltec_v4/platformio.ini:29`).
const TRANSMIT_GAIN: Db = Db::from_whole(12);
const MAX_OUTPUT: Dbm = Dbm::from_whole(22);

/// A front end that is powered. `Pin` is an output.
pub struct HeltecFrontEnd<Pin> {
    amplifier: Amplifier,
    /// High to work.
    enable: Pin,
    /// High to transmit. While receiving, high on a KCT8103L goes round its receive
    /// amplifier.
    mode_pin: Pin,
    led: Pin,
    mode: FrontEndMode,
    /// Off until the settings say otherwise, as in stock.
    receive_amplifier: bool,
}

impl<Pin: OutputPin<Error = Infallible>> HeltecFrontEnd<Pin> {
    /// Sets the front end to receive.
    pub fn new(amplifier: Amplifier, enable: Pin, mode_pin: Pin, led: Pin) -> Self {
        let mut front_end = Self {
            amplifier,
            enable,
            mode_pin,
            led,
            mode: FrontEndMode::Receive,
            receive_amplifier: false,
        };
        front_end.set_pins();
        front_end
    }

    pub fn amplifier(&self) -> Amplifier {
        self.amplifier
    }

    /// Stock: `heltec_v4/LoRaFEMControl.cpp:44-83`, `heltec_v4_r8/LoRaFEMControl.cpp:26-38`,
    /// and for the LED `HeltecV4Board.cpp:25-33`.
    fn set_pins(&mut self) {
        let transmits = self.mode == FrontEndMode::Transmit;
        let bypasses = self.amplifier == Amplifier::Kct8103l && !self.receive_amplifier;
        let Ok(()) = self.led.set_state(transmits.into());
        let Ok(()) = self
            .enable
            .set_state((self.mode != FrontEndMode::Off).into());
        let mode_level = match (self.mode, self.amplifier) {
            (FrontEndMode::Transmit, _) => PinState::High,
            (FrontEndMode::Receive, _) => bypasses.into(),
            (FrontEndMode::Off, Amplifier::Gc1109) => PinState::Low,
            // Stock leaves it as it is.
            (FrontEndMode::Off, Amplifier::Kct8103l) => return,
        };
        let Ok(()) = self.mode_pin.set_state(mode_level);
    }
}

impl<Pin: OutputPin<Error = Infallible>> FrontEnd for HeltecFrontEnd<Pin> {
    fn max_output(&self) -> Dbm {
        MAX_OUTPUT
    }

    /// In whole dBm, rounded down.
    fn chip_power(&self, at_antenna: Dbm) -> Dbm {
        let Dbm(quarters) = at_antenna - TRANSMIT_GAIN;
        Dbm::from_whole(quarters.div_euclid(4).clamp(MIN_AT_CHIP, MAX_AT_CHIP))
    }

    /// Unknown, so signal strength is not corrected. Stock does not either.
    fn receive_gain(&self) -> Db {
        Db(0)
    }

    fn set_receive_gain(&mut self, on: bool) -> Option<bool> {
        if self.amplifier == Amplifier::Gc1109 {
            return None;
        }
        self.receive_amplifier = on;
        // The same pin selects the transmit path, so it must not change while sending.
        if self.mode == FrontEndMode::Receive {
            self.set_pins();
        }
        Some(on)
    }

    async fn set_mode(&mut self, mode: FrontEndMode) {
        self.mode = mode;
        self.set_pins();
    }
}
