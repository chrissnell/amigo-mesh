//! The radio chip's connections, which are the same on every V4.
//! Stock: `heltec_v4/platformio.ini:14-21`, `heltec_v4_r8/platformio.ini:13-20`.

use amigo_radio::{Clock, Instant};
use amigo_sx126x::{Bus, Pins, TcxoVoltage, Wiring};
use embedded_hal::delay::DelayNs as BlockingDelay;
use embedded_hal::spi::SpiBus as BlockingSpiBus;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::spi::{ErrorType, SpiBus};
use embedded_hal_bus::spi::ExclusiveDevice;
use esp_hal::Blocking;
use esp_hal::delay::Delay;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig};
use esp_hal::peripherals::{GPIO8, GPIO9, GPIO10, GPIO11, GPIO12, GPIO13, GPIO14, SPI2};
use esp_hal::spi::Mode;
use esp_hal::spi::master::{Config, ConfigError, Spi};
use esp_hal::time::Rate;

/// RadioLib's clock, and so stock's. The chip allows 16 MHz.
const SPI_CLOCK: Rate = Rate::from_mhz(2);

/// Stock: `heltec_v4/platformio.ini:31-34`, `heltec_v4_r8/platformio.ini:31-34`, and
/// `CustomSX1262.h:36` for the converter.
pub const WIRING: Wiring = Wiring {
    tcxo: Some(TcxoVoltage::V1_8),
    dio2_rf_switch: true,
    dc_dc: true,
    reception_patch: true,
};

/// What the radio chip is connected to.
pub struct ChipPeripherals {
    pub spi: SPI2<'static>,
    pub nss: GPIO8<'static>,
    pub sclk: GPIO9<'static>,
    pub mosi: GPIO10<'static>,
    pub miso: GPIO11<'static>,
    pub reset: GPIO12<'static>,
    pub busy: GPIO13<'static>,
    pub dio1: GPIO14<'static>,
}

pub type ChipBus = Bus<
    ExclusiveDevice<Polled<Spi<'static, Blocking>>, Output<'static>, Polled<Delay>>,
    Output<'static>,
    Input<'static>,
    Input<'static>,
    embassy_time::Delay,
    SystemClock,
>;

/// The chip stays in reset, where it cannot send, until the driver starts it.
pub fn chip_bus(p: ChipPeripherals) -> Result<ChipBus, ConfigError> {
    let reset = Output::new(p.reset, Level::Low, OutputConfig::default());
    let nss = Output::new(p.nss, Level::High, OutputConfig::default());
    let config = Config::default()
        .with_frequency(SPI_CLOCK)
        .with_mode(Mode::_0);
    let spi = Spi::new(p.spi, config)?
        .with_sck(p.sclk)
        .with_mosi(p.mosi)
        .with_miso(p.miso);
    let Ok(device) = ExclusiveDevice::new(Polled(spi), nss, Polled(Delay::new()));
    let pins = Pins {
        reset,
        busy: Input::new(p.busy, InputConfig::default()),
        dio1: Input::new(p.dio1, InputConfig::default()),
    };
    Ok(Bus::new(device, pins, embassy_time::Delay, SystemClock))
}

/// Microseconds since the start.
#[derive(Clone, Copy, Debug)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::from_micros(embassy_time::Instant::now().as_micros())
    }
}

/// Runs a blocking driver to its end inside an async one.
///
/// The transfers are short: 4 µs for a byte, and 1 ms for the longest frame. An
/// interrupt for the end of each could be held up by whatever runs at a higher priority,
/// and an async driver cannot move to the executor that will use it.
pub struct Polled<T>(T);

impl<T: ErrorType> ErrorType for Polled<T> {
    type Error = T::Error;
}

impl<T: BlockingSpiBus> SpiBus for Polled<T> {
    async fn read(&mut self, words: &mut [u8]) -> Result<(), T::Error> {
        self.0.read(words)
    }

    async fn write(&mut self, words: &[u8]) -> Result<(), T::Error> {
        self.0.write(words)
    }

    async fn transfer(&mut self, read: &mut [u8], write: &[u8]) -> Result<(), T::Error> {
        self.0.transfer(read, write)
    }

    async fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), T::Error> {
        self.0.transfer_in_place(words)
    }

    async fn flush(&mut self) -> Result<(), T::Error> {
        self.0.flush()
    }
}

impl<T: BlockingDelay> DelayNs for Polled<T> {
    async fn delay_ns(&mut self, ns: u32) {
        self.0.delay_ns(ns);
    }
}
