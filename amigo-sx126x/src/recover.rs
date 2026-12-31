//! Start-up, health check, recalibration, reset and sleep.

use amigo_radio::{Dbm, Duration, FrontEnd, FrontEndMode, Health, Verdict};

use crate::bus::{Link, Mode};
use crate::noise::NoiseFloor;
use crate::regs::{SYNC_WORD, VERSION_TEXT, irq, reg};
use crate::{Error, State, Sx126x, TcxoVoltage, cmd};

/// RadioLib: `SX126x.cpp:181-211`.
const RESET_PULSE_US: u32 = 1_000;
const START_RETRY_US: u32 = 10_000;
const START_LIMIT: Duration = Duration::from_millis(1_000);
/// RadioLib: `SX126x_config.cpp:839`, and `SX126xReset.h:14`.
const CALIBRATION_US: u32 = 5_000;
/// Long enough for the supply to fall, and then to be steady.
const POWER_OFF_US: u32 = 100_000;
const POWER_ON_US: u32 = 10_000;

/// A switch for the chip's power.
pub trait PowerSwitch {
    /// Turns the power on or off. Returns false if the board cannot do that.
    fn set_power(&mut self, on: bool) -> bool;
}

/// For boards that cannot cut the chip's power.
#[derive(Clone, Copy, Debug, Default)]
pub struct AlwaysOn;

impl PowerSwitch for AlwaysOn {
    fn set_power(&mut self, _on: bool) -> bool {
        false
    }
}

impl<L: Link, F: FrontEnd, P: PowerSwitch> Sx126x<L, F, P> {
    /// After an error: no more events, and no more transmission.
    pub(crate) async fn stop(&mut self) {
        if self.state == State::Asleep {
            return;
        }
        // It holds a chip that does not obey in reset, so nothing is left to do here.
        let _ = self.end_transmission().await;
    }

    /// Takes the chip from any state to standby, ready for settings.
    ///
    /// The end state is that of stock, which gets there in a slightly different order
    /// (RadioLib: `SX126x.cpp:23-67,1404-1467`; `CustomSX1262.h:56-96`).
    pub(crate) async fn bring_up(&mut self) -> Result<(), Error> {
        let mut result = self.start_with(self.wiring.tcxo).await;
        // With no oscillator on DIO3 the chip fails to calibrate. `CustomSX1262.h:57-62`.
        if self.wiring.tcxo.is_some()
            && matches!(result, Err(Error::Refused { .. } | Error::Device(_)))
        {
            result = self.start_with(None).await;
        }
        result
    }

    async fn start_with(&mut self, tcxo: Option<TcxoVoltage>) -> Result<(), Error> {
        self.restart_chip().await?;

        // The oscillator's error is set after every power-on, and is no fault then
        // (data sheet 13.3.6).
        self.link.command(&cmd::clear_device_errors()).await?;
        if let Some(voltage) = tcxo {
            self.link.command(&cmd::set_tcxo(voltage)).await?;
        }
        self.link.command(&cmd::set_buffer_base()).await?;
        self.link.command(&cmd::set_packet_type_lora()).await?;
        self.link.command(&cmd::set_fallback_standby_rc()).await?;
        self.link.command(&cmd::clear_irq(irq::ALL)).await?;
        self.calibrate().await?;
        self.link
            .command(&cmd::set_regulator(self.wiring.dc_dc))
            .await?;
        self.use_rf_switch().await?;
        self.up = true;
        Ok(())
    }

    /// Resets the chip and waits until it says its name.
    async fn restart_chip(&mut self) -> Result<(), Error> {
        self.up = false;
        self.image_at = None;
        self.link.hold_in_reset()?;
        self.link.pause(RESET_PULSE_US).await;
        // The chip is silent now, whatever it was doing.
        self.front_end.set_mode(FrontEndMode::Receive).await;
        self.link.release_reset()?;

        let start = self.link.now();
        loop {
            let late = self.link.now().since(start) > START_LIMIT;
            match self.greet().await {
                Err(e) if late => return Err(e),
                Err(_) => self.link.pause(START_RETRY_US).await,
                Ok(()) => return Ok(()),
            }
        }
    }

    async fn greet(&mut self) -> Result<(), Error> {
        self.link.command(&cmd::set_standby_rc()).await?;
        let [_, _, _, _, text @ ..] = self.link.read(cmd::read_version()).await?;
        if text == VERSION_TEXT {
            Ok(())
        } else {
            Err(Error::NoChip)
        }
    }

    /// Everything but the image, which must follow.
    async fn calibrate(&mut self) -> Result<(), Error> {
        self.image_at = None;
        self.link.command(&cmd::calibrate_all()).await?;
        self.link.pause(CALIBRATION_US).await;
        match self.device_errors().await? {
            0 => Ok(()),
            errors => Err(Error::Device(errors)),
        }
    }

    async fn device_errors(&mut self) -> Result<u16, Error> {
        let [_, _, high, low] = self.link.read(cmd::get_device_errors()).await?;
        Ok(u16::from_be_bytes([high, low]))
    }

    async fn use_rf_switch(&mut self) -> Result<(), Error> {
        if self.wiring.dio2_rf_switch {
            self.link.command(&cmd::set_dio2_rf_switch()).await?;
        }
        Ok(())
    }

    /// Reads, and changes nothing. No answer is a verdict here, not an error.
    pub(crate) async fn examine(&mut self) -> Health {
        let gain = self.front_end.receive_gain();
        let mut health = Health {
            verdict: Verdict::NotReceiving,
            noise_floor: self
                .noise
                .measured()
                .map(|floor| Dbm::from_whole(floor.into()) - gain),
            device_errors: 0,
        };
        if self.state != State::Asleep {
            health.verdict = match self.verdict(&mut health.device_errors).await {
                Ok(verdict) => verdict,
                Err(_) => Verdict::NoAnswer,
            };
        }
        health
    }

    async fn verdict(&mut self, device_errors: &mut u16) -> Result<Verdict, Error> {
        let status = self.link.status().await?;
        *device_errors = self.device_errors().await?;
        let [.., high, low] = self.link.read(cmd::read_sync_word()).await?;
        // The sync word is also the one after a reset (data sheet table 12-1), so it does
        // not show that the chip has restarted by itself. These bits do.
        let clamp = self.read_register(reg::TX_CLAMP).await? & reg::TX_CLAMP_BITS;
        Ok(if [high, low] != SYNC_WORD || clamp != reg::TX_CLAMP_BITS {
            Verdict::ConfigLost
        } else if self.state != State::Receiving
            || status.mode() != Mode::Receive
            || *device_errors != 0
        {
            Verdict::NotReceiving
        } else {
            Verdict::Ok
        })
    }

    /// Stock's reset of the analogue parts, `SX126xReset.h:8-36` and
    /// `RadioLibWrappers.cpp:74-88`.
    pub(crate) async fn recalibrate_if_idle(&mut self) -> Result<(), Error> {
        let (State::Receiving, Some(settings)) = (self.state, self.settings) else {
            return Ok(());
        };
        let flags = self.flags().await?;
        if flags & irq::RX_DONE != 0 || self.packet_arriving(flags).await? {
            return Ok(());
        }

        self.state = State::Faulted;
        self.link.command(&cmd::set_standby_rc()).await?;
        self.link.sleep(true).await?;
        self.link.wake().await?;
        self.link.command(&cmd::set_standby_rc()).await?;
        self.link.command(&cmd::clear_device_errors()).await?;
        self.calibrate().await?;
        self.calibrate_image(settings.frequency).await?;
        self.use_rf_switch().await?;
        // Stock takes the gain from the chip; a failed read would lower it for good. It
        // also leaves the power settings alone. Nobody says whether sleep keeps them.
        self.set_power(&settings).await?;
        self.improve_reception(&settings).await?;
        self.noise = NoiseFloor::new();
        self.start_receive(&settings).await
    }

    pub(crate) async fn reset_chip(&mut self) -> Result<(), Error> {
        let cut_power = core::mem::replace(&mut self.reset_unconfirmed, true);
        self.state = State::Faulted;
        self.up = false;
        self.noise = NoiseFloor::new();
        if cut_power {
            // In reset first, so that the chip is not sending when its supply returns.
            self.link.hold_in_reset()?;
            if self.power.set_power(false) {
                self.link.pause(POWER_OFF_US).await;
                self.power.set_power(true);
                self.link.pause(POWER_ON_US).await;
            }
        }
        match self.settings {
            Some(settings) => self.use_settings(settings).await.map(|_| ()),
            None => self.bring_up().await,
        }
    }

    /// Cold sleep, as stock's power-off (`CustomSX1262Wrapper.h:45-47`). The chip loses
    /// its settings, and the next `configure` or `reset` restarts it.
    pub(crate) async fn fall_asleep(&mut self) -> Result<(), Error> {
        if self.state == State::Asleep {
            return Ok(());
        }
        self.state = State::Faulted;
        if !self.up {
            // It may be held in reset, where it needs more than asleep.
            self.restart_chip().await?;
        }
        self.link.command(&cmd::set_standby_rc()).await?;
        self.front_end.set_mode(FrontEndMode::Off).await;
        self.up = false;
        self.link.sleep(false).await?;
        self.state = State::Asleep;
        Ok(())
    }
}
