//! Measures the battery at GPIO1, through the divider of the board, as MeshCore does.

use embassy_time::{Duration, Timer};
use esp_hal::Blocking;
#[cfg(feature = "v4-r8")]
use esp_hal::analog::adc::AdcCalCurve;
use esp_hal::analog::adc::{Adc, AdcConfig, AdcPin, Attenuation, Error};
#[cfg(feature = "v4")]
use esp_hal::gpio::{Level, Output, OutputConfig};
#[cfg(feature = "v4")]
use esp_hal::peripherals::GPIO37;
use esp_hal::peripherals::{ADC1, GPIO1};

const READS: u16 = 8;

/// A reading without calibration, whose full scale counts as 3.3 V.
/// Stock: `heltec_v4/HeltecV4Board.cpp:43-56`, `heltec_v4/HeltecV4Board.h`.
#[cfg(feature = "v4")]
mod scale {
    pub type Calibration = ();
    pub const MILLIVOLTS: f32 = 5.42 * 3300.0 / 4096.0;
}

/// A reading in millivolts.
/// Stock: `heltec_v4_r8/HeltecV4R8Board.cpp`, `heltec_v4_r8/platformio.ini:27`.
#[cfg(feature = "v4-r8")]
mod scale {
    pub type Calibration = super::AdcCalCurve<super::ADC1<'static>>;
    pub const MILLIVOLTS: f32 = 5.0715;
}

pub struct Battery {
    adc: Adc<'static, ADC1<'static>, Blocking>,
    pin: AdcPin<GPIO1<'static>, ADC1<'static>, scale::Calibration>,
    /// Connects the divider while it is high, so that it does not drain the battery.
    #[cfg(feature = "v4")]
    divider: Output<'static>,
}

impl Battery {
    pub fn new(
        adc: ADC1<'static>,
        pin: GPIO1<'static>,
        #[cfg(feature = "v4")] divider: GPIO37<'static>,
    ) -> Result<Self, Error> {
        let mut config = AdcConfig::new();
        let pin = config.enable_pin_with_cal(pin, Attenuation::_11dB)?;
        Ok(Self {
            adc: Adc::new(adc, config)?,
            pin,
            #[cfg(feature = "v4")]
            divider: Output::new(divider, Level::Low, OutputConfig::default()),
        })
    }

    /// In millivolts. `None` if the converter does not answer.
    pub async fn read(&mut self) -> Option<u16> {
        #[cfg(feature = "v4")]
        {
            self.divider.set_high();
            Timer::after(Duration::from_millis(10)).await;
        }
        let mut sum = Some(0.0);
        for _ in 0..READS {
            let value = self.convert().await;
            sum = sum.zip(value).map(|(sum, value)| sum + f32::from(value));
        }
        #[cfg(feature = "v4")]
        self.divider.set_low();
        sum.map(|sum| (sum / f32::from(READS) * scale::MILLIVOLTS) as u16)
    }

    async fn convert(&mut self) -> Option<u16> {
        for _ in 0..5 {
            match self.adc.read_oneshot(&mut self.pin) {
                Ok(value) => return Some(value),
                // It takes much less than that.
                Err(_) => Timer::after(Duration::from_millis(1)).await,
            }
        }
        None
    }
}
