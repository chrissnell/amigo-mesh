//! An update that runs, but is not marked valid. The power is cut while it waits.

#![no_std]
#![no_main]

use bootloader_bench::{Bench, idle};

esp_bootloader_esp_idf::esp_app_desc!();

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    bootloader_bench::restart_after_panic(info)
}

#[esp_hal::main]
fn main() -> ! {
    let mut bench = Bench::start("waits");
    bench.log("waiting");
    idle()
}
