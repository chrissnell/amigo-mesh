//! What a slot names can be read only until the core is called again.

use amigo_core::core::Core;
use amigo_core::{Actions, Event, TxSlot};
use amigo_radio::Instant;

fn keep(core: &mut Core<'_>, now: Instant, slot: TxSlot, out: &mut Actions) {
    let frame = core.frame(slot);
    core.handle(now, Event::Tick, out);
    println!("{frame:?}");
}

fn main() {}
