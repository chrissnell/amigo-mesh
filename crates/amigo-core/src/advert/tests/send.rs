//! What the tests need of [`crate::send`].

use crate::core::Ctx;
use crate::event::Outcome;
use crate::types::{TxOwner, TxSlot};

pub(crate) fn end(ctx: &mut Ctx<'_, '_>, slot: TxSlot, outcome: Outcome) {
    let row = ctx.tx.rows.take(slot).unwrap();
    let TxOwner::Send(token) = row.owner else {
        panic!("{row:?}");
    };
    ctx.outcome(token, outcome);
}
