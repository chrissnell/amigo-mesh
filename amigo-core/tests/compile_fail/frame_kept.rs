//! A frame is borrowed from the tables, so it cannot be kept while they change.

use amigo_core::{CoreResources, TxSlot};

fn main() {
    let mut resources = CoreResources::<1, 1, 1, 1, 1, 1, 1, 1, 1, 1>::new();
    let tables = resources.tables();
    let slot = TxSlot::new(0, 0);
    let frame = slot.find(tables.tx).map(|row| row.bytes.as_slice());
    tables.tx[0].value = None;
    println!("{frame:?}");
}
