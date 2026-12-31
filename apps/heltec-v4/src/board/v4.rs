//! Heltec V4.2 and V4.3. The amplifier is detected.

use esp_hal::delay::Delay;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::peripherals::{GPIO2, GPIO5, GPIO7, GPIO35, GPIO46};

use super::Supply;
use super::front_end::{Amplifier, HeltecFrontEnd};

/// What the front end is connected to. Stock: `heltec_v4/platformio.ini:13,21-25`.
pub struct FrontEndPeripherals {
    pub supply: GPIO7<'static>,
    pub enable: GPIO2<'static>,
    /// Not connected to a GC1109.
    pub kct8103l_mode: GPIO5<'static>,
    /// Not connected to a KCT8103L.
    pub gc1109_mode: GPIO46<'static>,
    pub led: GPIO35<'static>,
}

/// Powers the front end, finds out which one it is, and sets it to receive.
/// Stock: `heltec_v4/LoRaFEMControl.cpp:6-42`.
pub fn start(mut p: FrontEndPeripherals) -> (HeltecFrontEnd<Output<'static>>, Supply) {
    let delay = Delay::new();
    let supply = Supply::on(p.supply);
    // Stock does not wait after deep sleep, when the supply was held on. Here the hold
    // ends a moment before the pin is driven again, so the wait is always needed.
    delay.delay_millis(1);
    // With a pull of our own, it would read that and not the amplifier's.
    let no_pull = InputConfig::default().with_pull(Pull::None);
    let detect = Input::new(p.enable.reborrow(), no_pull);
    delay.delay_millis(1);
    let amplifier = Amplifier::from_enable_pin(detect.is_high());

    let output = OutputConfig::default();
    let enable = Output::new(p.enable, Level::High, output);
    let mode = match amplifier {
        Amplifier::Gc1109 => Output::new(p.gc1109_mode, Level::Low, output),
        Amplifier::Kct8103l => Output::new(p.kct8103l_mode, Level::High, output),
    };
    let led = Output::new(p.led, Level::Low, output);
    (HeltecFrontEnd::new(amplifier, enable, mode, led), supply)
}
