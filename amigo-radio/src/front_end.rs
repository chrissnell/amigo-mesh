//! The parts between a radio chip and its antenna.

use crate::units::{Db, Dbm};

/// What a front end is set up for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum FrontEndMode {
    /// The transmit path, with its amplifier.
    Transmit,
    /// The receive path.
    Receive,
    /// As little current as possible.
    Off,
}

/// A board's amplifiers and antenna switch.
///
/// The board brings its front end up before it creates the radio driver.
#[allow(
    async_fn_in_trait,
    reason = "one task owns the radio, so its futures need not be Send"
)]
pub trait FrontEnd {
    /// The most the hardware can give at the antenna.
    fn max_output(&self) -> Dbm;

    /// The power to set at the chip for a power at the antenna.
    fn chip_power(&self, at_antenna: Dbm) -> Dbm;

    /// Gain between the antenna and the chip, to be subtracted from signal strength.
    ///
    /// Follows [`set_receive_gain`](Self::set_receive_gain).
    fn receive_gain(&self) -> Db;

    /// Switches the external receive amplifier on or off.
    ///
    /// Returns the state after the call, or `None` if the board has no such switch.
    /// The setting lasts through every change of mode. In
    /// [`FrontEndMode::Receive`] it takes effect at once, otherwise with the next
    /// change to that mode: the transmit path must not be touched while it is in use.
    fn set_receive_gain(&mut self, on: bool) -> Option<bool>;

    /// Switches to transmit, receive or off.
    async fn set_mode(&mut self, mode: FrontEndMode);
}

/// For boards where the chip drives the antenna directly.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoFrontEnd;

impl FrontEnd for NoFrontEnd {
    /// 22 dBm, the most any SX126x chip gives. The driver applies its chip's own limit.
    fn max_output(&self) -> Dbm {
        Dbm::from_whole(22)
    }

    fn chip_power(&self, at_antenna: Dbm) -> Dbm {
        at_antenna.min(self.max_output())
    }

    fn receive_gain(&self) -> Db {
        Db(0)
    }

    fn set_receive_gain(&mut self, _on: bool) -> Option<bool> {
        None
    }

    async fn set_mode(&mut self, _mode: FrontEndMode) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_front_end_changes_nothing_within_its_limit() {
        for quarters in i16::MIN..=i16::MAX {
            let asked = Dbm(quarters);
            assert_eq!(NoFrontEnd.chip_power(asked), asked.min(Dbm(88)));
        }
        assert_eq!(NoFrontEnd.receive_gain(), Db(0));
        assert_eq!(
            [true, false].map(|on| NoFrontEnd.set_receive_gain(on)),
            [None, None]
        );
    }
}
