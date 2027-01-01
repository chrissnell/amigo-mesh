//! When to send which packet.

use amigo_radio::{Duration, Instant};

use crate::airtime::{Budget, HourLog};
use crate::config::{BootState, StartKind};
use crate::core::Ctx;
use crate::event::FailReason;
use crate::types::{AirtimeSnapshot, Rows, SleepSnapshot, TxRow, TxState, TxToken};

/// How the time of an outgoing packet on the radio ended. Its owner gets it, but not if somebody
/// else was sending: then it is tried again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxResult {
    Done,
    /// The radio reported a failure, or nothing in time.
    Failed,
    /// It was never sent: a more urgent packet took its place, or the limit on the time on air
    /// held it back for too long.
    Dropped(FailReason),
}

/// The table of outgoing packets, and the time on air.
///
/// There is one budget and one hour log, and they belong to [`Link::LORA`](crate::Link::LORA)
/// only, like the configuration of the radio. What goes out on another link uses no time on air
/// and must not be counted here. Each link has its own transmission that is under way.
#[derive(Debug)]
pub struct Outgoing<'r> {
    /// Packets are added by the functions in [`reply`](crate::reply). The owner of a row may
    /// change the rest of it.
    pub rows: Rows<'r, TxRow>,
    budget: Budget,
    log: HourLog,
    airtime_factor: f32,
    /// It is not known yet how long the node has slept.
    woke: bool,
}

impl<'r> Outgoing<'r> {
    pub fn new(rows: Rows<'r, TxRow>, boot: &BootState, now: Instant) -> Self {
        let airtime_factor = boot.settings.airtime_factor;
        let budget = match &boot.sleep {
            Some(sleep) => Budget::resume(
                airtime_factor,
                sleep.budget,
                sleep.budget_age,
                Duration::ZERO,
                now,
            ),
            None => Budget::full(airtime_factor, now),
        };
        let log = match &boot.airtime {
            Some(log) => HourLog::resume(log, None, now),
            None => HourLog::new(now),
        };
        Self {
            rows,
            budget,
            log,
            airtime_factor,
            woke: boot.start == StartKind::Wake,
        }
    }

    /// Counts the sleep, once. Without it, nothing that was sent before is forgotten early.
    pub fn on_woke(&mut self, slept: Duration, now: Instant) {
        if !core::mem::take(&mut self.woke) {
            return;
        }
        let (left, age) = (self.budget.left(), self.budget.age(now));
        self.budget = Budget::resume(self.airtime_factor, left, age, slept, now);
        self.log = HourLog::resume(&self.log.snapshot(now), Some(slept), now);
    }

    pub fn snapshot(&self, now: Instant, sleep: &mut SleepSnapshot, airtime: &mut AirtimeSnapshot) {
        sleep.budget = self.budget.left();
        sleep.budget_age = self.budget.age(now);
        *airtime = self.log.clone().snapshot(now);
    }

    /// Packets that are not sent yet.
    pub fn queued(&self) -> u8 {
        let rows = self.rows.values().iter().flatten();
        let waiting = rows.filter(|row| !matches!(row.state, TxState::AwaitingAck { .. }));
        u8::try_from(waiting.count()).unwrap_or(u8::MAX)
    }

    /// When a packet is due or a result is late. [`TxState::AwaitingAck`] and [`TxRow::deadline`]
    /// are not in it: they belong to [`send::next_deadline`](crate::send::next_deadline). A time
    /// that has passed if [`on_timer`] has an end to report.
    pub fn next_deadline(&self) -> Option<Instant> {
        None
    }
}

/// Gives the radio its next packet, if there is one and it may be sent. Runs after every event
/// and every piece of work. At most [`PUMP_ACTIONS`](crate::core::PUMP_ACTIONS).
///
/// It calls no other module. What it drops, it leaves for [`on_timer`].
pub fn pump(_ctx: &mut Ctx<'_, '_>) {}

/// Reports one packet that will never be sent, or whose result is missing for too long, as
/// [`on_result`] does. At most [`HOOK_ACTIONS`](crate::core::HOOK_ACTIONS) + 1.
///
/// If a full table makes [`reply`](crate::reply) throw out a packet of
/// [`TxOwner::Send`](crate::TxOwner::Send), its row is used again at once. So its token is kept
/// here, and ends with [`FailReason::QueueFull`] by [`Ctx::outcome`]. There is room for 8 tokens.
/// Without room, the new packet is refused instead.
pub fn on_timer(_ctx: &mut Ctx<'_, '_>) {}

/// The end of a transmission. By the owner of the row, it goes to
/// [`send::on_tx_result`](crate::send::on_tx_result),
/// [`advert::on_tx_result`](crate::advert::on_tx_result) or
/// [`signer::on_tx_result`](crate::signer::on_tx_result). The rows of replies and relayed packets
/// are freed here.
pub fn on_result(_ctx: &mut Ctx<'_, '_>, _token: TxToken, _result: TxResult) {}

/// Somebody else was sending. The packet keeps its place. No actions.
pub fn on_busy(_ctx: &mut Ctx<'_, '_>, _token: TxToken) {}
