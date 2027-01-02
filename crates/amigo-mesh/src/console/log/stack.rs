//! How much of a stack was never used.
//!
//! The free part of a stack is filled with a pattern before it is used. Later, what still has the
//! pattern at the low end was never written. Code that reserves memory on the stack and does not
//! write it is not seen, so leave a margin.

use core::cell::RefCell;
use core::ptr;

use amigo_radio::Instant;
use embassy_sync::blocking_mutex::Mutex;
use esp_hal::xtensa_lx::get_stack_pointer;
use esp_rtos::thread::Stack;
use heapless::Vec;

use super::{Log, STACKS};
use crate::start::Raw;

const PATTERN: u32 = 0xC5C5_A3A3;
const WORD: usize = size_of::<u32>();
/// What `esp-rtos` keeps free at the low end of a thread's stack. Its last word is the mark that
/// shows an overflow, 60 bytes from the end, as `ESP_HAL_CONFIG_STACK_GUARD_OFFSET` says.
const GUARD: usize = 64;
/// Left alone below the stack pointer. Registers of the calling functions are saved there.
const MARGIN: usize = 512;

/// Memory of a stack that got the pattern. Addresses, because the stack belongs to its thread.
#[derive(Clone, Copy)]
struct Area {
    task: &'static str,
    low: usize,
    words: usize,
}

impl Area {
    /// # Safety
    ///
    /// The memory from `low` to `high` belongs to one stack that exists for ever, both are
    /// multiples of 4, and nothing in between is in use.
    unsafe fn paint(task: &'static str, low: usize, high: usize) -> Self {
        let words = high.saturating_sub(low) / WORD;
        let first = ptr::with_exposed_provenance_mut::<u32>(low);
        for at in 0..words {
            // SAFETY: inside the memory that the caller names. An interrupt that uses some of it
            // meanwhile has ended before this goes on.
            unsafe { first.add(at).write_volatile(PATTERN) };
        }
        Self { task, low, words }
    }

    /// In bytes. Nothing stops meanwhile: what a thread writes is seen now or the next time.
    fn free(&self) -> usize {
        let first = ptr::with_exposed_provenance::<u32>(self.low);
        // SAFETY: `paint` has written all of these words, and the memory stays a stack.
        let word = |at: &usize| unsafe { first.add(*at).read_volatile() };
        let free = (0..self.words).take_while(|at| word(at) == PATTERN);
        free.count() * WORD
    }
}

pub(super) struct Painted(Mutex<Raw, RefCell<Vec<Area, STACKS>>>);

impl Painted {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(RefCell::new(Vec::new())))
    }

    fn add(&self, area: Area) {
        // Of more than there is room for, the first count, as for `Log::set_free_stack`.
        let _ = self.0.lock(|areas| areas.borrow_mut().push(area));
    }
}

impl Log {
    /// Prepares the stack of a thread for [`measure_stacks`](Self::measure_stacks). Give it to the
    /// thread afterwards.
    pub fn watch_stack<const SIZE: usize>(
        &self,
        task: &'static str,
        stack: &'static mut Stack<SIZE>,
    ) -> &'static mut Stack<SIZE> {
        const { assert!(GUARD + SIZE <= size_of::<Stack<SIZE>>()) };
        let low = (&raw mut *stack).expose_provenance();
        // SAFETY: the stack is borrowed for ever and no thread runs on it yet. It has no contents
        // that count, and the pattern stays inside it. It is aligned to 16 bytes.
        let area = unsafe { Area::paint(task, low + GUARD, low + GUARD + SIZE) };
        self.painted.add(area);
        stack
    }

    /// The same for the main stack of the first processor core. Does nothing in code that runs on
    /// another stack.
    ///
    /// Call it early: what was used before does not count.
    #[inline(never)]
    pub fn watch_main_stack(&self, task: &'static str) {
        unsafe extern "C" {
            static _stack_start_cpu0: u32;
            /// The mark that shows an overflow. Writing it stops the chip.
            static __stack_chk_guard: u32;
        }

        let low = (&raw const __stack_chk_guard).expose_provenance() + WORD;
        let top = (&raw const _stack_start_cpu0).expose_provenance();
        let here = get_stack_pointer().addr();
        if !(low..=top).contains(&here) {
            return;
        }
        // SAFETY: this runs on that stack, so only what is above the stack pointer is in use, and
        // the registers that are saved just below it.
        let area = unsafe { Area::paint(task, low, here.saturating_sub(MARGIN)) };
        self.painted.add(area);
    }

    /// Looks at all stacks that are watched, for [`set_free_stack`](Self::set_free_stack), and logs
    /// it. It reads them word by word, which can take a millisecond, and stops no interrupts
    /// meanwhile. So call it seldom, and in the thread of the lowest priority.
    pub fn measure_stacks(&self, now: Instant) {
        let areas = self.painted.0.lock(|areas| areas.borrow().clone());
        for area in &areas {
            self.set_free_stack(area.task, area.free());
        }
        self.show_free_stacks(now);
    }
}
