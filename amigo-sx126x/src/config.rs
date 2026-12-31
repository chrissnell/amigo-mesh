//! From the settings of a radio to those of the chip.

use amigo_radio::airtime::{low_data_rate, preamble_symbols};
use amigo_radio::{Applied, Db, Dbm, FrontEnd, FrontEndMode, Hertz, LoraParams, RadioConfig};

use crate::activity::PacketLimits;
use crate::bus::Link;
use crate::noise::NoiseFloor;
use crate::regs::{self, MAX_POWER, MIN_POWER, reg};
use crate::{Error, PowerSwitch, State, Sx126x, cmd};

/// What RadioLib accepts for an SX1262, `SX1262.cpp:179`.
const FREQUENCIES: core::ops::RangeInclusive<u32> = 150_000_000..=960_000_000;
/// A move of this many Hz needs a new image calibration. RadioLib: `SX1262.cpp:181-185`.
const IMAGE_MOVE: u32 = 20_000_000;

/// Valid settings, ready for the chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChipSettings {
    pub frequency: u32,
    pub lora: LoraParams,
    bandwidth_code: u8,
    pub preamble: u16,
    /// Whole dBm at the chip.
    pub chip_power: i8,
    /// At the antenna.
    power: Dbm,
    pub cad: bool,
    pub int_thresh: u8,
    rx_boosted: bool,
    fem_rx_gain: bool,
}

impl ChipSettings {
    pub fn new(c: &RadioConfig, front_end: &impl FrontEnd) -> Result<Self, Error> {
        let Hertz(frequency) = c.frequency;
        let bandwidth_code = regs::bandwidth_code(c.lora.bandwidth.0);
        let (Some(bandwidth_code), true, true) = (
            bandwidth_code,
            c.lora.is_valid(),
            FREQUENCIES.contains(&frequency),
        ) else {
            return Err(Error::BadSettings);
        };
        let chip_power = chip_power(front_end, c.power.min(front_end.max_output()));
        Ok(Self {
            frequency,
            lora: c.lora,
            bandwidth_code,
            preamble: preamble_symbols(c.lora.sf),
            chip_power,
            power: antenna_power(front_end, chip_power),
            cad: c.cad,
            int_thresh: c.int_thresh,
            rx_boosted: c.rx_boosted,
            fem_rx_gain: c.fem_rx_gain,
        })
    }

    pub fn is_500_khz(&self) -> bool {
        self.lora.bandwidth == Hertz(500_000)
    }

    /// Whether a noise floor measured with `other` means nothing with these.
    fn hears_differently(&self, other: &Self) -> bool {
        (
            self.frequency,
            self.lora.bandwidth,
            self.rx_boosted,
            self.fem_rx_gain,
        ) != (
            other.frequency,
            other.lora.bandwidth,
            other.rx_boosted,
            other.fem_rx_gain,
        )
    }
}

/// The power to set for a power at the antenna, in whole dBm, rounded down.
fn chip_power(front_end: &impl FrontEnd, at_antenna: Dbm) -> i8 {
    let whole = front_end.chip_power(at_antenna).0.div_euclid(4);
    whole
        .clamp(MIN_POWER.into(), MAX_POWER.into())
        .try_into()
        .unwrap_or(MIN_POWER)
}

/// The power at the antenna for a power at the chip.
///
/// The front end only answers the opposite question, so this looks for the lowest power
/// that gives `chip`. At the chip's own lowest power there is no lowest answer; there it
/// is one dB below the power that gives one dB more.
fn antenna_power(front_end: &impl FrontEnd, chip: i8) -> Dbm {
    // Enough for a chip at its lowest behind an amplifier of up to 50 dB of loss.
    const LOWEST: Dbm = Dbm::from_whole(-60);
    let highest = front_end.max_output();
    let first_with = |wanted: &dyn Fn(i8) -> bool| {
        (LOWEST.0..=highest.0)
            .map(Dbm)
            .find(|power| wanted(chip_power(front_end, *power)))
    };
    if chip_power(front_end, LOWEST) < chip {
        return first_with(&|gives| gives == chip).unwrap_or(highest);
    }
    first_with(&|gives| gives > chip).map_or(highest, |above| above - Db::from_whole(1))
}

impl<L: Link, F: FrontEnd, P: PowerSwitch> Sx126x<L, F, P> {
    /// Applies settings and receives. Cuts off whatever the radio was doing.
    pub(crate) async fn use_settings(&mut self, settings: ChipSettings) -> Result<Applied, Error> {
        if self
            .settings
            .is_none_or(|before| settings.hears_differently(&before))
        {
            self.noise = NoiseFloor::new();
        }
        // From here on `reset` restores these, also if the chip fails now.
        self.settings = Some(settings);
        if self.state == State::Asleep {
            self.up = false;
        }
        self.state = State::Faulted;
        if self.up {
            // Stock changes settings while it receives. The data sheet wants standby (9.4).
            self.link.command(&cmd::set_standby_rc()).await?;
            self.link.command(&cmd::clear_device_errors()).await?;
        } else {
            self.bring_up().await?;
        }
        let fem_rx_gain = self.front_end.set_receive_gain(settings.fem_rx_gain);
        self.front_end.set_mode(FrontEndMode::Receive).await;
        self.apply(&settings).await?;
        self.start_receive(&settings).await?;
        Ok(Applied {
            power: settings.power,
            chip_power: Dbm::from_whole(settings.chip_power.into()),
            fem_rx_gain,
        })
    }

    /// Writes every setting that is not written again for each packet. The chip is in
    /// standby.
    async fn apply(&mut self, settings: &ChipSettings) -> Result<(), Error> {
        let lora = &settings.lora;
        self.link.command(&cmd::write_sync_word()).await?;
        self.link
            .command(&cmd::set_modulation(
                lora.sf,
                settings.bandwidth_code,
                lora.cr,
                low_data_rate(lora),
            ))
            .await?;
        self.set_packet_params(settings.preamble, u8::MAX).await?;

        let moved = |at: u32| at.abs_diff(settings.frequency) >= IMAGE_MOVE;
        if self.image_at.is_none_or(moved) {
            self.calibrate_image(settings.frequency).await?;
        }
        let word = regs::frequency_word(settings.frequency);
        self.link.command(&cmd::set_frequency(word)).await?;

        self.set_power(settings).await?;
        self.improve_reception(settings).await?;
        self.activity.set_limits(PacketLimits::new(lora));
        Ok(())
    }

    pub(crate) async fn calibrate_image(&mut self, frequency: u32) -> Result<(), Error> {
        self.image_at = None;
        self.link
            .command(&cmd::calibrate_image(regs::image_band(frequency)))
            .await?;
        self.image_at = Some(frequency);
        Ok(())
    }

    pub(crate) async fn set_power(&mut self, settings: &ChipSettings) -> Result<(), Error> {
        // Data sheet 15.2.
        self.change_register(reg::TX_CLAMP, 0, reg::TX_CLAMP_BITS)
            .await?;
        let pa = regs::pa_setting(settings.chip_power);
        self.link.command(&cmd::set_pa_config(pa)).await?;
        self.link.command(&cmd::set_tx_params(pa)).await?;
        // After `SetPaConfig`, which changes the limit (data sheet 5.1).
        self.write_register(reg::CURRENT_LIMIT, reg::CURRENT_LIMIT_140_MA)
            .await
    }

    pub(crate) async fn improve_reception(&mut self, settings: &ChipSettings) -> Result<(), Error> {
        let gain = if settings.rx_boosted {
            reg::RX_GAIN_BOOSTED
        } else {
            reg::RX_GAIN_POWER_SAVING
        };
        self.write_register(reg::RX_GAIN, gain).await?;
        self.link.command(&cmd::write_retention()).await?;
        if self.wiring.reception_patch {
            self.change_register(reg::RECEPTION_PATCH, 0, reg::RECEPTION_PATCH_ON)
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use amigo_radio::NoFrontEnd;
    use amigo_radio::mock::MockFrontEnd;

    fn both(front_end: &impl FrontEnd, asked: Dbm) -> (Dbm, i8) {
        let chip = chip_power(front_end, asked.min(front_end.max_output()));
        (antenna_power(front_end, chip), chip)
    }

    #[test]
    fn power_with_no_front_end() {
        for dbm in -9..=22_i16 {
            let asked = Dbm::from_whole(dbm);
            assert_eq!(both(&NoFrontEnd, asked), (asked, dbm.try_into().unwrap()));
        }
        // Rounded down, and changed to the nearest possible.
        assert_eq!(both(&NoFrontEnd, Dbm(43)), (Dbm::from_whole(10), 10));
        assert_eq!(both(&NoFrontEnd, Dbm(-5)), (Dbm::from_whole(-2), -2));
        assert_eq!(both(&NoFrontEnd, Dbm(i16::MAX)), (Dbm::from_whole(22), 22));
        assert_eq!(both(&NoFrontEnd, Dbm(i16::MIN)), (Dbm::from_whole(-9), -9));
    }

    #[test]
    fn power_behind_an_amplifier() {
        let front_end = MockFrontEnd::new(Db(46), None);
        assert_eq!(both(&front_end, Dbm::from_whole(22)), (Dbm(86), 10));
        assert_eq!(both(&front_end, Dbm(i16::MIN)), (Dbm(10), -9));
        for quarters in i16::MIN..=i16::MAX {
            let (power, chip) = both(&front_end, Dbm(quarters));
            assert_eq!(power.0, i16::from(chip) * 4 + 46);
        }
    }

    #[test]
    fn settings_the_chip_does_not_have_are_refused() {
        let good = RadioConfig {
            frequency: Hertz(869_618_000),
            lora: LoraParams {
                bandwidth: Hertz(62_500),
                sf: 8,
                cr: 5,
            },
            power: Dbm::from_whole(10),
            cad: false,
            int_thresh: 0,
            rx_boosted: true,
            fem_rx_gain: true,
            recalibrate_every: None,
        };
        let is_ok = |c: &RadioConfig| ChipSettings::new(c, &NoFrontEnd).is_ok();
        assert!(is_ok(&good));
        for hz in [150_000_000, 960_000_000] {
            assert!(is_ok(&RadioConfig {
                frequency: Hertz(hz),
                ..good
            }));
        }
        for hz in [0, 149_999_999, 960_000_001, u32::MAX] {
            assert!(!is_ok(&RadioConfig {
                frequency: Hertz(hz),
                ..good
            }));
        }
        for bandwidth in LoraParams::BANDWIDTHS {
            assert!(is_ok(&RadioConfig {
                lora: LoraParams {
                    bandwidth,
                    ..good.lora
                },
                ..good
            }));
        }
        for lora in [
            LoraParams {
                bandwidth: Hertz(62_501),
                ..good.lora
            },
            LoraParams { sf: 4, ..good.lora },
            LoraParams {
                sf: 13,
                ..good.lora
            },
            LoraParams { cr: 4, ..good.lora },
            LoraParams { cr: 9, ..good.lora },
        ] {
            assert!(!is_ok(&RadioConfig { lora, ..good }), "{lora:?}");
        }
    }
}
