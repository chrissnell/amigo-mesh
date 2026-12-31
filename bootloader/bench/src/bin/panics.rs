//! An update that panics before it is marked valid.

#![no_std]
#![no_main]

use bootloader_bench::Bench;

esp_bootloader_esp_idf::esp_app_desc!();

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    bootloader_bench::restart_after_panic(info)
}

#[esp_hal::main]
fn main() -> ! {
    let mut bench = Bench::start("panics");
    bench.log("panicking");
    panic!("this image panics on purpose")
}
