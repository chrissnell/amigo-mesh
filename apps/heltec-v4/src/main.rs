//! Firmware for the Heltec WiFi LoRa 32 V4.

#![no_std]
#![no_main]

#[cfg(not(any(feature = "v4", feature = "v4-r8")))]
compile_error!("choose the board: enable the feature `v4` or `v4-r8`");
#[cfg(all(feature = "v4", feature = "v4-r8"))]
compile_error!("the features `v4` and `v4-r8` cannot be used together: some pins differ");

mod board;

use core::panic::PanicInfo;

use amigo_mesh::start::after_panic;
use embassy_executor::Spawner;
use embassy_time::{Duration, Ticker};
use esp_backtrace::Backtrace;
use esp_hal::clock::CpuClock;
use esp_hal::timer::timg::TimerGroup;
use esp_println::println;

esp_bootloader_esp_idf::esp_app_desc!();

const BOARD: &str = if cfg!(feature = "v4-r8") {
    "Heltec V4-R8"
} else {
    "Heltec V4"
};

/// Restarts, so that a new image that fails is not kept.
#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    after_panic(|| {
        println!("\n{info}");
        for frame in Backtrace::capture().frames() {
            println!("  called from {:#x}", frame.program_counter());
        }
    })
}

#[esp_rtos::main]
async fn main(_spawner: Spawner) {
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    let timers = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timers.timer0);

    println!("amigo-mesh {} on {BOARD}", env!("CARGO_PKG_VERSION"));

    let mut ticker = Ticker::every(Duration::from_secs(10));
    let mut seconds = 0_u32;
    loop {
        ticker.next().await;
        seconds = seconds.wrapping_add(10);
        println!("up {seconds} s");
    }
}
