//! Radio settings.

use crate::units::{Dbm, Duration, Hertz};

/// The settings that both ends of a link must share, apart from the frequency.
///
/// The preamble is not here: it follows from the spreading factor, see
/// [`preamble_symbols`](crate::airtime::preamble_symbols).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct LoraParams {
    /// One of [`BANDWIDTHS`](Self::BANDWIDTHS).
    pub bandwidth: Hertz,
    /// Spreading factor, 5 to 12.
    pub sf: u8,
    /// Coding rate, 5 to 8, meaning 4/5 to 4/8.
    pub cr: u8,
}

impl LoraParams {
    /// The bandwidths a LoRa chip offers, by the names in common use. The exact
    /// widths differ a little: 7.8 kHz is really 7.8125 kHz.
    pub const BANDWIDTHS: [Hertz; 10] = [
        Hertz(7_800),
        Hertz(10_400),
        Hertz(15_600),
        Hertz(20_800),
        Hertz(31_250),
        Hertz(41_700),
        Hertz(62_500),
        Hertz(125_000),
        Hertz(250_000),
        Hertz(500_000),
    ];

    /// Whether a chip can use these settings.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        Self::BANDWIDTHS.contains(&self.bandwidth)
            && (5..=12).contains(&self.sf)
            && (5..=8).contains(&self.cr)
    }
}

/// Everything a radio is told about how to work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct RadioConfig {
    /// Carrier frequency.
    pub frequency: Hertz,
    /// Modulation.
    pub lora: LoraParams,
    /// Transmit power at the antenna, not at the chip.
    pub power: Dbm,
    /// Scan the channel before sending. Off by default.
    pub cad: bool,
    /// How far above the noise floor, in dB, a signal makes the channel busy.
    /// 0 turns the check off, and is the default.
    pub int_thresh: u8,
    /// The chip's own boosted receive gain.
    pub rx_boosted: bool,
    /// The front end's receive amplifier, where there is one that can be switched.
    pub fem_rx_gain: bool,
    /// How often to call [`Radio::recalibrate`](crate::Radio::recalibrate). The
    /// owner of the radio reads this, not the driver.
    pub recalibrate_every: Option<Duration>,
}

/// What a radio really uses after [`Radio::configure`](crate::Radio::configure).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Applied {
    /// Power at the antenna. Differs from the request if that was out of range.
    pub power: Dbm,
    /// Power at the chip.
    pub chip_power: Dbm,
    /// State of the front end's receive amplifier. `None` if it cannot be switched.
    pub fem_rx_gain: Option<bool>,
}
