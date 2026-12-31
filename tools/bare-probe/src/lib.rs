//! Links the library crates for a bare-metal target with no global allocator.
//!
//! If any crate in the tree links `alloc`, the compiler stops with "no global
//! memory allocator found". If any needs `std`, it does not compile for the target.

#![no_std]

use amigo_core as _;
use amigo_outbox as _;
use amigo_proto as _;
use amigo_radio as _;
use amigo_sx126x as _;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {}
}
