//! Heltec V4-R8. Its amplifier is always a KCT8103L. Never tried on a board.

use esp_hal::delay::Delay;
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::peripherals::{GPIO2, GPIO5, GPIO7, GPIO40, GPIO46};

use super::Supply;
use super::front_end::{Amplifier, HeltecFrontEnd};

/// What the front end is connected to. Stock: `heltec_v4_r8/platformio.ini:20-26`.
pub struct FrontEndPeripherals {
    pub supply: GPIO7<'static>,
    pub enable: GPIO2<'static>,
    pub mode: GPIO5<'static>,
    /// An amplifier pin on a V4.2.
    pub led: GPIO46<'static>,
    /// Low turns on the supply for displays, which also feeds the antenna boost. The
    /// front end keeps it, so that nothing else can turn it off.
    pub vext: GPIO40<'static>,
}

/// Powers the front end and sets it to receive.
/// Stock: `heltec_v4_r8/HeltecV4R8Board.cpp:6-9`, `heltec_v4_r8/LoRaFEMControl.cpp:7-24`.
pub fn start(p: FrontEndPeripherals) -> (HeltecFrontEnd<Output<'static>>, Supply) {
    let output = OutputConfig::default();
    let vext = Output::new(p.vext, Level::Low, output);
    let supply = Supply::on(p.supply).with_vext(vext);
    Delay::new().delay_millis(1);

    let enable = Output::new(p.enable, Level::High, output);
    let mode = Output::new(p.mode, Level::High, output);
    let led = Output::new(p.led, Level::Low, output);
    let front_end = HeltecFrontEnd::new(Amplifier::Kct8103l, enable, mode, led);
    (front_end, supply)
}
