//! The image in the first slot, which must come back when the second one fails.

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
    let mut bench = Bench::start("stable");
    // It asks at every start, as real firmware does. After a rollback it must be refused.
    bench.confirm();
    idle()
}
