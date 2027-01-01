//! An update that hangs before `esp-hal` has started. Only the bootloader's watchdog is running.

#![no_std]
#![no_main]

esp_bootloader_esp_idf::esp_app_desc!();

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    bootloader_bench::restart_after_panic(info)
}

#[esp_hal::main]
fn main() -> ! {
    // `esp_hal::init` would stop that watchdog. Nothing before this line touches it, so a hang
    // earlier in the start-up code ends the same way.
    esp_println::println!("image=hangs event=hanging");
    loop {
        core::hint::spin_loop();
    }
}
