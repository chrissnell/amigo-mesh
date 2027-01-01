//! The radio trait and its types.

use crate::config::{Applied, RadioConfig};
use crate::units::{Db, Dbm, Duration};

/// The most bytes in one LoRa frame.
pub const MAX_FRAME: usize = 255;

/// A received frame and how well it was heard.
#[derive(Clone, Debug)]
pub struct Frame {
    /// The bytes. Only the first `len` belong to the frame.
    pub data: [u8; MAX_FRAME],
    /// Number of bytes received.
    pub len: u8,
    /// Signal-to-noise ratio.
    pub snr: Db,
    /// Signal strength at the antenna.
    pub rssi: Dbm,
}

impl Frame {
    /// An empty frame, to be filled by [`Radio::service`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            data: [0; MAX_FRAME],
            len: 0,
            snr: Db(0),
            rssi: Dbm(0),
        }
    }

    /// A frame with these bytes, or `None` if there are more than [`MAX_FRAME`].
    #[must_use]
    pub fn from_bytes(bytes: &[u8], snr: Db, rssi: Dbm) -> Option<Self> {
        let mut data = [0; MAX_FRAME];
        data.get_mut(..bytes.len())?.copy_from_slice(bytes);
        Some(Self {
            data,
            len: u8::try_from(bytes.len()).ok()?,
            snr,
            rssi,
        })
    }

    /// The bytes received.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.data.get(..self.len.into()).unwrap_or_default()
    }
}

impl Default for Frame {
    fn default() -> Self {
        Self::new()
    }
}

/// What [`Radio::service`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum RadioEvent {
    /// Nothing to report.
    Idle,
    /// A frame is in the buffer.
    Received {
        /// How long the frame was on air.
        airtime: Duration,
    },
    /// A frame arrived with errors. The buffer holds nothing useful.
    Damaged {
        /// How long the frame was on air, as far as its header can be trusted.
        airtime: Duration,
    },
    /// The frame has been sent, and the radio is receiving again.
    TxDone,
    /// The frame was not sent, or not to its end.
    TxFailed,
}

/// Whether to respect a busy channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Access {
    /// Send only if the channel is clear.
    IfClear,
    /// Send without checking.
    Force,
}

/// The answer to [`Radio::transmit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum TxStart {
    /// The frame is going out. [`Radio::service`] reports its end.
    Started {
        /// How long the frame will be on air.
        airtime: Duration,
    },
    /// The channel is busy, and nothing was sent.
    Busy,
}

/// The answer to [`Radio::check`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Health {
    /// The conclusion.
    pub verdict: Verdict,
    /// Noise floor, once it has been measured.
    pub noise_floor: Option<Dbm>,
    /// The chip's own error flags. 0 is no error.
    pub device_errors: u16,
}

/// Whether a radio works. Hearing no frames is not a fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Verdict {
    /// Receiving, with the right settings.
    Ok,
    /// The chip answers but is not receiving.
    NotReceiving,
    /// The chip has lost its settings.
    ConfigLost,
    /// The chip does not answer.
    NoAnswer,
}

/// The state of a radio as the rest of a node sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum RadioState {
    /// Not yet configured.
    Starting,
    /// Working.
    Ready {
        /// Power at the antenna.
        power: Dbm,
        /// Power at the chip.
        chip_power: Dbm,
        /// Noise floor, once it has been measured.
        noise_floor: Option<Dbm>,
        /// False while power and signal strength are nominal and not measured.
        calibrated: bool,
    },
    /// Being repaired. It may work again soon.
    Recovering,
    /// Given up, apart from an occasional try.
    Failed,
}

/// A LoRa radio.
///
/// # Rules for callers
///
/// Only the future of [`wait`](Self::wait) may be dropped before it finishes. Run
/// every other call to its end: a transfer that is cut off leaves the chip in an
/// unknown state.
///
/// # Rules for drivers
///
/// - The preamble follows from the spreading factor, see
///   [`preamble_symbols`](crate::airtime::preamble_symbols).
/// - No call waits without a limit, except `wait`.
#[allow(
    async_fn_in_trait,
    reason = "one task owns the radio, so its futures need not be Send"
)]
pub trait Radio {
    /// What can go wrong.
    type Error: core::fmt::Debug;

    /// Waits until there is something for [`service`](Self::service) to do. May be
    /// dropped at any time without losing an event.
    async fn wait(&mut self);

    /// Handles what the chip reports, and puts a received frame in `buf`.
    ///
    /// Returns [`RadioEvent::Idle`], and does no harm, if there is nothing to report.
    async fn service(&mut self, buf: &mut Frame) -> Result<RadioEvent, Self::Error>;

    /// Applies all settings and starts to receive.
    ///
    /// A bandwidth the chip does not have is an error. A power out of range is
    /// changed to the nearest possible, as [`Applied`] shows. After an error the
    /// radio does nothing until `configure` or [`reset`](Self::reset) succeeds; it
    /// never works with half of the settings.
    async fn configure(&mut self, c: &RadioConfig) -> Result<Applied, Self::Error>;

    /// Starts to send a frame of 1 to [`MAX_FRAME`] bytes.
    ///
    /// Returns when the chip has started, not when the frame has gone out: that can
    /// take more than 28 seconds. `service` reports the end.
    async fn transmit(&mut self, frame: &[u8], access: Access) -> Result<TxStart, Self::Error>;

    /// Whether a packet is being received right now: its preamble or header has been
    /// detected, and it has not ended.
    ///
    /// Ask this before something that would destroy the packet, such as a flash write
    /// that stops the processor. Reception goes on undisturbed, and a packet that has
    /// ended stays, with its event, for [`service`](Self::service). It does not count
    /// as arriving.
    ///
    /// A radio that is not receiving, because it is sending, asleep, not configured or
    /// stopped by an error, answers `false`. It is not woken for this. `false` therefore
    /// does not mean that the radio is idle.
    ///
    /// Noise can look like a preamble, so the answer can be `true` with no packet, for
    /// as long as one preamble or one longest packet takes. Limit how long you wait.
    ///
    /// Like every call but [`wait`](Self::wait), it must run to its end: it reads from
    /// the chip.
    async fn arriving(&mut self) -> Result<bool, Self::Error>;

    /// Asks the chip whether it works. Changes nothing and does not disturb reception.
    async fn check(&mut self) -> Result<Health, Self::Error>;

    /// Calibrates again, unless a frame is arriving or waiting to be read.
    async fn recalibrate(&mut self) -> Result<(), Self::Error>;

    /// Resets the chip, applies the last settings and starts to receive.
    ///
    /// If the last reset was not followed by a [`check`](Self::check) with
    /// [`Verdict::Ok`], this one also cuts the chip's power, where the board can.
    async fn reset(&mut self) -> Result<(), Self::Error>;

    /// Puts the chip to sleep. `configure` or `reset` wakes it.
    async fn sleep(&mut self) -> Result<(), Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_holds_what_it_was_given() {
        let bytes: [u8; MAX_FRAME] = core::array::from_fn(|i| i as u8);
        for len in 0..=MAX_FRAME {
            let frame = Frame::from_bytes(&bytes[..len], Db(-30), Dbm(-400)).unwrap();
            assert_eq!(frame.bytes(), &bytes[..len]);
        }
        assert!(Frame::from_bytes(&[0; MAX_FRAME + 1], Db(0), Dbm(0)).is_none());
        assert!(Frame::new().bytes().is_empty());
    }
}
