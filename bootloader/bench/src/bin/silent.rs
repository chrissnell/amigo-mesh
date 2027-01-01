//! An update that starts, and then never answers its watchdog.

#![no_std]
#![no_main]

use bootloader_bench::{Bench, idle};
use esp_hal::time::Duration;

esp_bootloader_esp_idf::esp_app_desc!();

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    bootloader_bench::restart_after_panic(info)
}

#[esp_hal::main]
fn main() -> ! {
    let mut bench = Bench::start("silent");
    bench.arm_watchdog(Duration::from_secs(5));
    bench.log("silent");
    idle()
}
