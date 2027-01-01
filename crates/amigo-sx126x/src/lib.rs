//! Driver for the Semtech SX1262, set up as stock MeshCore sets it up.
//!
//! Make a [`Bus`] from the SPI device and the pins, and an [`Sx126x`] from the bus and
//! the board's front end. Then use it through [`amigo_radio::Radio`]. Nothing is sent
//! to the chip before the first `configure`.
//!
//! The driver does not depend on how tasks are scheduled. Short waits for the chip poll
//! its BUSY pin; only waits of more than half a millisecond use the delay it was given,
//! and a delay that ends late does no harm.
//!
//! Comments name the source of what is copied from stock: files of MeshCore, or of
//! RadioLib 7.8.1 (`RadioLib:`), which stock uses. "Data sheet" is Semtech's
//! DS.SX1261-2.W.APP, Rev 1.2.

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[cfg(test)]
extern crate std;

mod activity;
mod bus;
mod cad;
mod cmd;
mod config;
mod noise;
mod recover;
mod regs;

use amigo_radio::airtime::time_on_air;
use amigo_radio::{
    Access, Applied, Db, Dbm, Duration, Frame, FrontEnd, FrontEndMode, Health, Instant, MAX_FRAME,
    Radio, RadioConfig, RadioEvent, TxStart,
};

use activity::ActivityTracker;
pub use bus::{Bus, Pins};
use bus::{Link, Mode};
use cad::Scan;
use config::ChipSettings;
use noise::NoiseFloor;
pub use recover::{AlwaysOn, PowerSwitch};
use regs::{irq, reg};

/// What can go wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The SPI bus reported an error.
    Spi,
    /// A pin could not be read or set.
    Pin,
    /// The chip stayed busy for too long.
    Busy,
    /// Nothing answers, or not an SX1262.
    NoChip,
    /// The chip did not carry out a command.
    Refused {
        /// The command's first byte.
        opcode: u8,
        /// The chip's status byte afterwards.
        status: u8,
    },
    /// The chip reports faults of its own, as in its `GetDeviceErrors`.
    Device(u16),
    /// Settings that the chip does not have.
    BadSettings,
    /// A frame of 0 bytes, or of more than [`MAX_FRAME`].
    BadLength,
    /// The radio is not receiving, so it cannot start to send.
    NotReceiving,
}

/// Voltage of an oscillator that the chip supplies from its DIO3 pin. The chip's own
/// supply must be at least 0.2 V higher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TcxoVoltage {
    /// 1.6 V
    V1_6 = 0,
    /// 1.7 V
    V1_7 = 1,
    /// 1.8 V
    V1_8 = 2,
    /// 2.2 V
    V2_2 = 3,
    /// 2.4 V
    V2_4 = 4,
    /// 2.7 V
    V2_7 = 5,
    /// 3.0 V
    V3_0 = 6,
    /// 3.3 V
    V3_3 = 7,
}

/// How a board has wired the chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wiring {
    /// The oscillator on DIO3, or `None` for a crystal. If the chip does not start with
    /// the oscillator, the driver tries once more with a crystal, as stock does.
    pub tcxo: Option<TcxoVoltage>,
    /// Whether DIO2 drives the antenna switch.
    pub dio2_rf_switch: bool,
    /// Whether the board has the inductor for the chip's DC-DC converter.
    pub dc_dc: bool,
    /// Sets bit 0 of register `0x08B5`, as stock does on some boards for better
    /// reception. Semtech does not document it.
    pub reception_patch: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// DIO1 means that a packet has ended.
    Receiving,
    /// DIO1 means that the scan has ended.
    Scanning,
    /// DIO1 means that the frame has gone out.
    Transmitting { since: Instant, limit: Duration },
    /// Not configured, or stopped by an error. DIO1 is ignored.
    Faulted,
    /// DIO1 is ignored, and any transfer would wake the chip.
    Asleep,
}

/// An SX1262 on a bus `L`, behind a front end `F`. `P` can cut its power, if the board
/// has a switch for that.
pub struct Sx126x<L, F, P = AlwaysOn> {
    link: L,
    front_end: F,
    power: P,
    wiring: Wiring,
    state: State,
    /// The last settings that were valid.
    settings: Option<ChipSettings>,
    /// Whether the chip has been through [`bring_up`](Self::bring_up) since it last
    /// lost its settings.
    up: bool,
    /// Where the image calibration was last made.
    image_at: Option<u32>,
    activity: ActivityTracker,
    noise: NoiseFloor,
    /// An error that came after an event, for the next `service` to report.
    late_error: Option<Error>,
    /// Set by `reset`, cleared by a good `check`.
    reset_unconfirmed: bool,
}

impl<L: Link, F: FrontEnd> Sx126x<L, F> {
    /// A driver for a board that cannot cut the chip's power. The front end must be
    /// powered already.
    pub fn new(link: L, front_end: F, wiring: Wiring) -> Self {
        Self::with_power_switch(link, front_end, wiring, AlwaysOn)
    }
}

impl<L: Link, F: FrontEnd, P: PowerSwitch> Sx126x<L, F, P> {
    /// A driver for a board that can cut the chip's power. The power must be on.
    pub fn with_power_switch(link: L, front_end: F, wiring: Wiring, power: P) -> Self {
        Self {
            link,
            front_end,
            power,
            wiring,
            state: State::Faulted,
            settings: None,
            up: false,
            image_at: None,
            activity: ActivityTracker::new(),
            noise: NoiseFloor::new(),
            late_error: None,
            reset_unconfirmed: false,
        }
    }

    async fn flags(&mut self) -> Result<u16, Error> {
        let [_, _, high, low] = self.link.read(cmd::get_irq_status()).await?;
        Ok(u16::from_be_bytes([high, low]))
    }

    async fn write_register(&mut self, address: u16, value: u8) -> Result<(), Error> {
        self.link
            .command(&cmd::write_register(address, value))
            .await
    }

    async fn read_register(&mut self, address: u16) -> Result<u8, Error> {
        let [.., value] = self.link.read(cmd::read_register(address)).await?;
        Ok(value)
    }

    /// Reads a register, clears and sets bits, and writes it back.
    async fn change_register(&mut self, address: u16, clear: u8, set: u8) -> Result<(), Error> {
        let value = self.read_register(address).await?;
        self.write_register(address, value & !clear | set).await
    }

    /// Packet settings for a frame of `len` bytes, and the data sheet's correction for
    /// standard IQ (15.4), which goes after the command.
    async fn set_packet_params(&mut self, preamble: u16, len: u8) -> Result<(), Error> {
        self.link
            .command(&cmd::set_packet_params(preamble, len))
            .await?;
        self.change_register(reg::IQ_POLARITY, 0, reg::IQ_STANDARD)
            .await
    }

    /// Starts to receive, from any mode but sleep, with nothing left of earlier flags.
    ///
    /// Stock restarts like this after every packet (`RadioLibWrappers.cpp:147-161`,
    /// `CustomSX1262.h:103-106`, RadioLib: `SX126x.cpp:959-981`). As in stock, the
    /// activity tracker keeps its state.
    async fn start_receive(&mut self, settings: &ChipSettings) -> Result<(), Error> {
        self.state = State::Faulted;
        self.link.command(&cmd::set_standby_rc()).await?;
        self.link
            .command(&cmd::set_dio_irq(irq::RECEIVE, irq::RX_DONE))
            .await?;
        self.link.command(&cmd::set_buffer_base()).await?;
        self.link.command(&cmd::clear_irq(irq::ALL)).await?;
        self.set_packet_params(settings.preamble, u8::MAX).await?;
        let start = cmd::set_rx_continuous();
        self.link.command(&start).await?;
        let status = self.link.status().await?;
        if status.mode() != Mode::Receive {
            return Err(Error::Refused {
                opcode: start[0],
                status: status.0,
            });
        }
        self.state = State::Receiving;
        Ok(())
    }

    /// Receives again after an event that must still be reported. An error waits for the
    /// next `service`.
    async fn receive_again(&mut self) {
        let result = match self.settings {
            Some(settings) => self.start_receive(&settings).await,
            None => Err(Error::NotReceiving),
        };
        self.late_error = result.err();
    }

    /// Stock's `isReceiving`, which also clears flags that are too old.
    async fn packet_arriving(&mut self, flags: u16) -> Result<bool, Error> {
        let (arriving, clear) = self.activity.poll(flags, self.link.now());
        if clear != 0 {
            self.link.command(&cmd::clear_irq(clear)).await?;
        }
        Ok(arriving)
    }

    /// Reads the packet that has ended. `None` is a packet of no length, which stock
    /// ignores (`RadioLibWrappers.cpp:131-132`).
    async fn read_packet(
        &mut self,
        flags: u16,
        settings: &ChipSettings,
        buf: &mut Frame,
    ) -> Result<Option<RadioEvent>, Error> {
        let [_, _, len, start] = self.link.read(cmd::get_rx_buffer_status()).await?;
        if len == 0 {
            return Ok(None);
        }
        let airtime = time_on_air(&settings.lora, len.into());

        // RadioLib: `SX126x.cpp:549-554,571-572`.
        let damaged = flags & irq::CRC_ERROR != 0
            || (flags & irq::HEADER_ERROR != 0 && flags & irq::HEADER_VALID == 0);
        // The header said that there is no checksum, so nothing has checked the bytes.
        // `RadioLibWrappers.cpp:135-137`.
        if damaged || self.read_register(reg::RX_HEADER).await? & reg::HEADER_HAS_CRC == 0 {
            return Ok(Some(RadioEvent::Damaged { airtime }));
        }

        // In two parts where the frame passes the end of the chip's buffer, because the
        // data sheet does not say that reading goes on at its start.
        let before_end = 256 - usize::from(start);
        let bytes = buf.data.get_mut(..len.into()).unwrap_or_default();
        let (first, rest) = bytes.split_at_mut(before_end.min(len.into()));
        self.link.read_buffer(start, first).await?;
        if !rest.is_empty() {
            self.link.read_buffer(0, rest).await?;
        }

        // Stock reports the last value, the strength of the LoRa signal itself, and not
        // the first (RadioLib: `SX126x.cpp:641-646`).
        let [_, _, _, snr, signal] = self.link.read(cmd::get_packet_status()).await?;
        buf.len = len;
        buf.snr = Db(snr.cast_signed().into());
        buf.rssi = half_dbm(signal) - self.front_end.receive_gain();
        Ok(Some(RadioEvent::Received { airtime }))
    }

    async fn service_receiving(&mut self, buf: &mut Frame) -> Result<RadioEvent, Error> {
        let flags = self.flags().await?;
        if flags & irq::RX_DONE == 0 {
            self.sample_noise().await?;
            return Ok(RadioEvent::Idle);
        }
        let Some(settings) = self.settings else {
            return Err(Error::NotReceiving);
        };
        let event = self.read_packet(flags, &settings, buf).await?;
        self.receive_again().await;
        Ok(event.unwrap_or(RadioEvent::Idle))
    }

    async fn service_transmitting(
        &mut self,
        since: Instant,
        limit: Duration,
    ) -> Result<RadioEvent, Error> {
        // The time before the flags, or a frame that ends in between would count as late.
        let late = self.link.now().since(since) > limit;
        let event = if self.flags().await? & irq::TX_DONE != 0 {
            RadioEvent::TxDone
        } else if late {
            RadioEvent::TxFailed
        } else {
            return Ok(RadioEvent::Idle);
        };
        self.end_transmission().await?;
        self.receive_again().await;
        Ok(event)
    }

    /// Stops the chip, and only then turns the front end round: a chip that still sends
    /// must not send into the receive amplifier. A chip that does not obey is held in
    /// reset, where it cannot send.
    async fn end_transmission(&mut self) -> Result<(), Error> {
        self.state = State::Faulted;
        let stopped = self.link.command(&cmd::set_standby_rc()).await;
        if stopped.is_err() {
            self.up = false;
            self.link.hold_in_reset()?;
        }
        self.front_end.set_mode(FrontEndMode::Receive).await;
        stopped
    }

    /// Stock's checks, in its order: `RadioLibWrappers.h:48-52`,
    /// `RadioLibWrappers.cpp:201-217`.
    async fn channel_busy(&mut self, settings: &ChipSettings) -> Result<bool, Error> {
        let flags = self.flags().await?;
        // A packet that waits to be read counts as busy, as in stock, where its header
        // flag is still up. Sending would destroy it.
        if flags & irq::RX_DONE != 0 || self.packet_arriving(flags).await? {
            return Ok(true);
        }
        if settings.int_thresh != 0 {
            let rssi = self.rssi_now().await?;
            if self.noise.is_exceeded(rssi, settings.int_thresh) {
                return Ok(true);
            }
        }
        if settings.cad && self.scan(settings).await? != Scan::Free {
            self.start_receive(settings).await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Loads the frame and starts. The order is stock's (`RadioLibWrappers.cpp:169-180`,
    /// RadioLib: `SX126x.cpp:1008-1124`), after a standby that stock does not have: a
    /// packet that arrives meanwhile could otherwise overwrite the frame.
    async fn start_transmit(
        &mut self,
        frame: &[u8],
        len: u8,
        settings: &ChipSettings,
    ) -> Result<(), Error> {
        self.link.command(&cmd::set_standby_rc()).await?;
        self.front_end.set_mode(FrontEndMode::Transmit).await;
        self.set_packet_params(settings.preamble, len).await?;
        self.link
            .command(&cmd::set_dio_irq(irq::TRANSMIT, irq::TX_DONE))
            .await?;
        self.link.command(&cmd::set_buffer_base()).await?;
        self.link.write_buffer(frame).await?;
        self.link.command(&cmd::clear_irq(irq::ALL)).await?;
        // Data sheet 15.1.
        let (clear, set) = if settings.is_500_khz() {
            (reg::TX_MODULATION_NOT_500, 0)
        } else {
            (0, reg::TX_MODULATION_NOT_500)
        };
        self.change_register(reg::TX_MODULATION, clear, set).await?;
        self.link.command(&cmd::set_tx()).await
    }
}

/// Signal strength as the chip gives it: half dBm, without the sign.
fn half_dbm(raw: u8) -> Dbm {
    Dbm(-2 * i16::from(raw))
}

impl<L: Link, F: FrontEnd, P: PowerSwitch> Radio for Sx126x<L, F, P> {
    type Error = Error;

    async fn wait(&mut self) {
        if self.late_error.is_some() {
            return;
        }
        match self.state {
            State::Receiving | State::Scanning | State::Transmitting { .. } => {
                // The level, not the edge, so none is missed.
                if let Err(e) = self.link.wait_dio1().await {
                    self.late_error = Some(e);
                }
            }
            State::Faulted | State::Asleep => core::future::pending().await,
        }
    }

    /// Call it at least four times a second while receiving, even with nothing to wait
    /// for: it also measures the noise floor. While sending, call it once the frame
    /// must have ended: it gives up after 1.5 times the airtime and 50 ms.
    async fn service(&mut self, buf: &mut Frame) -> Result<RadioEvent, Error> {
        let result = match self.late_error.take() {
            Some(e) => Err(e),
            None => match self.state {
                State::Receiving => self.service_receiving(buf).await,
                State::Transmitting { since, limit } => {
                    self.service_transmitting(since, limit).await
                }
                State::Scanning | State::Faulted | State::Asleep => Ok(RadioEvent::Idle),
            },
        };
        if result.is_err() {
            // Otherwise DIO1 could stay high, and the caller would spin.
            self.stop().await;
        }
        result
    }

    async fn configure(&mut self, c: &RadioConfig) -> Result<Applied, Error> {
        self.late_error = None;
        let result = match ChipSettings::new(c, &self.front_end) {
            Ok(settings) => self.use_settings(settings).await,
            Err(e) => Err(e),
        };
        if result.is_err() {
            self.stop().await;
        }
        result
    }

    async fn transmit(&mut self, frame: &[u8], access: Access) -> Result<TxStart, Error> {
        let len = match u8::try_from(frame.len()) {
            Ok(len @ 1..) => len,
            _ => return Err(Error::BadLength),
        };
        let (State::Receiving, Some(settings)) = (self.state, self.settings) else {
            return Err(Error::NotReceiving);
        };
        if access == Access::IfClear {
            match self.channel_busy(&settings).await {
                Ok(false) => {}
                Ok(true) => return Ok(TxStart::Busy),
                Err(e) => {
                    self.stop().await;
                    return Err(e);
                }
            }
        }

        self.state = State::Faulted;
        if let Err(e) = self.start_transmit(frame, len, &settings).await {
            // Stock too goes back to receiving, `RadioLibWrappers.cpp:176-179`.
            if self.end_transmission().await.is_ok() {
                self.receive_again().await;
            }
            return Err(e);
        }
        let airtime = time_on_air(&settings.lora, len.into());
        self.state = State::Transmitting {
            since: self.link.now(),
            limit: Duration::from_micros(airtime.as_micros() * 3 / 2) + TX_MARGIN,
        };
        Ok(TxStart::Started { airtime })
    }

    async fn arriving(&mut self) -> Result<bool, Error> {
        if self.state != State::Receiving {
            return Ok(false);
        }
        let flags = self.flags().await?;
        // The header flag stays up after the packet has ended.
        if flags & irq::RX_DONE != 0 {
            return Ok(false);
        }
        self.packet_arriving(flags).await
    }

    async fn check(&mut self) -> Result<Health, Error> {
        let health = self.examine().await;
        if health.verdict == amigo_radio::Verdict::Ok {
            self.reset_unconfirmed = false;
        }
        Ok(health)
    }

    async fn recalibrate(&mut self) -> Result<(), Error> {
        let result = self.recalibrate_if_idle().await;
        if result.is_err() {
            self.stop().await;
        }
        result
    }

    async fn reset(&mut self) -> Result<(), Error> {
        self.late_error = None;
        let result = self.reset_chip().await;
        if result.is_err() {
            self.stop().await;
        }
        result
    }

    async fn sleep(&mut self) -> Result<(), Error> {
        self.late_error = None;
        let result = self.fall_asleep().await;
        if result.is_err() {
            self.stop().await;
        }
        result
    }
}

/// Stock allows 1.5 times the airtime (`Dispatcher.cpp:327`). That leaves almost
/// nothing for a short frame at a fast setting.
const TX_MARGIN: Duration = Duration::from_millis(50);

const _: () = assert!(MAX_FRAME == u8::MAX as usize);
