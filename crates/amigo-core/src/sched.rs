//! When to send which packet.
//!
//! Of the packets that are due, the one with the lowest priority number goes first, and of equal
//! ones the one that was queued first (`StaticPoolPacketManager.cpp:22-44`). This is decided anew
//! at every try, so a more urgent packet can overtake while the channel is busy.

mod trail;

use amigo_proto::{MAX_FRAME, Packet, hash_input};
use amigo_radio::airtime::time_on_air;
use amigo_radio::{Access, Duration, Instant};

use crate::airtime::{Budget, HourLog, Permit, legal_limit};
use crate::config::{BootState, StartKind};
use crate::core::{Ctx, FEW_ACTIONS, HOOK_ACTIONS, hook};
use crate::crypto::packet_hash;
use crate::event::{Action, FailReason, Fate, Note, Outcome, PowerState};
use crate::jobs;
use crate::settings::UsbLog;
use crate::timing::{BUSY_LIMIT, busy_retry};
use crate::types::{
    AirtimeSnapshot, DropReason, IdentitySlot, Link, PeerId, Rows, SendToken, ShortBytes,
    SleepSnapshot, TxExpects, TxOwner, TxRow, TxSlot, TxState, TxToken, Uptime,
};
use crate::{advert, reply, send, signer};
use trail::Trail;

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

/// The links that a node can have: the radio, and one more.
pub const LINKS: usize = 2;
/// Sends thrown out of the full table that have no outcome yet.
const EVICTED: usize = 8;
/// A result that comes later than this after one and a half times the airtime is lost. The radio
/// task always answers sooner, also while it repairs the radio.
const RESULT_TIME: Duration = Duration::from_secs(10);
/// How long the legal limit may hold back a packet of our own, in seconds.
const BLOCKED: u32 = 60;
/// Just after a time at which nothing may be sent yet.
const TICK: Duration = Duration::from_micros(1);

/// MeshCore's flags in [`Counters::errors`](crate::types::Counters::errors)
/// (`Dispatcher.h:110-111`).
const ERROR_FULL: u16 = 1;
const ERROR_BUSY: u16 = 2;

/// The table of outgoing packets, and the time on air.
///
/// There is one budget and one hour log, and they belong to [`Link::LORA`](crate::Link::LORA)
/// only, like the configuration of the radio. What goes out on another link uses no time on air
/// and must not be counted here. Each link has its own transmission that is under way.
///
/// A packet to our own other identity is here too, until it is due. Then it goes to the received
/// ones, and counts as sent.
#[derive(Debug)]
pub struct Outgoing<'r> {
    /// Packets are added by the functions in [`reply`](crate::reply). The owner of a row may
    /// change the rest of it.
    pub rows: Rows<'r, TxRow>,
    budget: Budget,
    log: HourLog,
    /// Only at the start. Later, the settings count.
    airtime_factor: f32,
    /// It is not known yet how long the node has slept.
    woke: bool,
    links: [LinkState; LINKS],
    order: u32,
    evicted: [Option<SendToken>; EVICTED],
    /// The relay identity was disabled, and its packets are still here.
    disabled: bool,
    pub(crate) trail: Trail,
}

#[derive(Clone, Copy, Debug, Default)]
struct LinkState {
    on_air: Option<OnAir>,
    /// Nothing is sent before this has **passed** (`Dispatcher.cpp:288`).
    next_tx: Option<Instant>,
    busy_since: Option<Instant>,
    /// When the legal limit allows the first of the packets that it holds back. `None` if it was
    /// not asked for all of them since something has changed.
    allowed_at: Option<Instant>,
    /// Why nothing at all may be sent.
    closed: Option<FailReason>,
}

#[derive(Clone, Copy, Debug)]
struct OnAir {
    token: TxToken,
    /// When the radio got it.
    since: Instant,
    airtime: Duration,
    give_up: Instant,
    flood: bool,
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
            None if boot.start == StartKind::Wake => half_used(boot, now),
            None => HourLog::new(now),
        };
        Self {
            rows,
            budget,
            log,
            airtime_factor,
            woke: boot.start == StartKind::Wake,
            links: [LinkState::default(); LINKS],
            order: 0,
            evicted: [None; EVICTED],
            disabled: false,
            trail: Trail::new(),
        }
    }

    /// Ends what the relay identity wants to send, and what is relayed. [`on_timer`] does it, and
    /// until then nothing is sent.
    pub(crate) const fn drop_disabled(&mut self) {
        self.disabled = true;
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
        if self.disabled || self.evicted.iter().any(Option::is_some) {
            return Some(Instant::from_micros(0));
        }
        let results = self.links.iter().filter_map(|link| link.on_air);
        let results = results.map(|on_air| on_air.give_up);
        let rows = self.rows.values().iter().flatten();
        results.chain(rows.filter_map(|row| self.due(row))).min()
    }

    /// When something has to be done for a packet that waits.
    fn due(&self, row: &TxRow) -> Option<Instant> {
        let TxState::Waiting {
            not_before,
            blocked_since,
        } = row.state
        else {
            return None;
        };
        if is_own(row) {
            return Some(not_before);
        }
        let link = self.link(row.link)?;
        if link.on_air.is_some() {
            return None;
        }
        if link.closed.is_some() {
            return Some(not_before);
        }
        // Also for a packet that the legal limit holds back. Otherwise it would not be asked again
        // after a transmission, or after a wait for the budget.
        let at = link
            .next_tx
            .map_or(not_before, |at| not_before.max(at + TICK));
        let Some(since) = blocked_since else {
            return Some(at);
        };
        let at = link.allowed_at.map_or(at, |allowed| at.max(allowed));
        Some(at.min(blocked_until(since)).max(not_before))
    }

    fn link(&self, link: Link) -> Option<&LinkState> {
        self.links.get(usize::from(link.0))
    }

    fn link_mut(&mut self, link: Link) -> Option<&mut LinkState> {
        self.links.get_mut(usize::from(link.0))
    }

    /// The packet to send next on a link, of those after `after` in the order of sending.
    fn next(&self, link: Link, now: Instant, after: Option<(u8, u32)>) -> Option<TxSlot> {
        let rows = self.rows.iter().filter(|(_, row)| {
            row.link == link
                && !is_own(row)
                && matches!(row.state, TxState::Waiting { not_before, .. } if not_before <= now)
                && after.is_none_or(|after| (row.priority, row.order) > after)
        });
        rows.min_by_key(|(_, row)| (row.priority, row.order))
            .map(|(slot, _)| slot)
    }
}

/// The log of a node that does not know what it sent before it slept: half of what is allowed in
/// an hour, evenly over that hour.
fn half_used(boot: &BootState, now: Instant) -> HourLog {
    const MINUTES: u32 = 60;
    /// Units of 4 ms in a minute, for each thousandth.
    const UNITS: u32 = 15;
    let radio = boot.settings.radio;
    let limit = radio.frequency.and_then(|frequency| {
        legal_limit(boot.settings.legal_limit, frequency, radio.lora.bandwidth)
    });
    let each = u32::from(limit.unwrap_or(0)) * UNITS * MINUTES / 2 / MINUTES;
    let each = u16::try_from(each).unwrap_or(u16::MAX);
    let mut snapshot = AirtimeSnapshot {
        bins: [0; AirtimeSnapshot::BINS],
        position: 0,
        minute_age: 0,
    };
    for bin in snapshot.bins.iter_mut().skip(1) {
        *bin = each;
    }
    HourLog::resume(&snapshot, None, now)
}

fn is_own(row: &TxRow) -> bool {
    matches!(row.peer, Some(PeerId::Own(_)))
}

fn blocked_until(since: Uptime) -> Instant {
    Instant::from_micros(0) + Duration::from_secs((since.as_secs().saturating_add(BLOCKED)).into())
}

/// Counts a received packet, or one to relay, with which nothing more is done.
pub(crate) fn count_drop(ctx: &mut Ctx<'_, '_>, reason: DropReason) {
    if let Some(count) = ctx.health.counters.dropped.get_mut(reason as usize) {
        *count = count.saturating_add(1);
    }
}

// ---- A new packet ----

/// Puts a packet in the table, and decides its place in the order.
///
/// A full table throws out the waiting packet with the highest priority number, if the new one
/// has a lower one, and of equal ones the last. MeshCore always drops the new one
/// (`StaticPoolPacketManager.cpp:89-95`). Packets that wait for an answer or for work with keys
/// get half of the rows at most, so that they cannot stop the relaying.
pub(crate) fn queue(ctx: &mut Ctx<'_, '_>, mut row: TxRow) -> Result<TxSlot, FailReason> {
    if ctx.tx.link(row.link).is_none() {
        return Err(FailReason::NotAllowed);
    }
    let rows = ctx.tx.rows.values();
    if stays(&row) && rows.iter().flatten().filter(|row| stays(row)).count() >= rows.len() / 2 {
        return Err(FailReason::QueueFull);
    }
    let free = (0..=u8::MAX)
        .zip(rows)
        .find_map(|(index, row)| row.is_none().then_some(index));
    let index = match free {
        Some(index) => index,
        None => make_room(ctx, row.priority).ok_or_else(|| {
            ctx.health.counters.errors |= ERROR_FULL;
            FailReason::QueueFull
        })?,
    };
    ctx.tx.order = ctx.tx.order.wrapping_add(1);
    row.order = ctx.tx.order;
    ctx.tx.rows.put(index, row).ok_or(FailReason::QueueFull)
}

/// The bytes of a packet for [`TxRow::bytes`].
pub(crate) fn write(packet: &Packet<'_>) -> Option<ShortBytes<MAX_FRAME>> {
    let mut frame = [0; MAX_FRAME];
    let len = packet.write(&mut frame).ok()?;
    ShortBytes::new(frame.get(..len)?)
}

fn stays(row: &TxRow) -> bool {
    matches!(
        row.state,
        TxState::Preparing { .. } | TxState::AwaitingAck { .. }
    ) || matches!(row.expects, TxExpects::Ack | TxExpects::Reply)
}

fn make_room(ctx: &mut Ctx<'_, '_>, priority: u8) -> Option<u8> {
    let waiting =
        ctx.tx.rows.iter().filter(|(_, row)| {
            matches!(row.state, TxState::Waiting { .. }) && row.priority > priority
        });
    let (slot, row) = waiting.max_by_key(|(_, row)| (row.priority, row.order))?;
    match row.owner {
        TxOwner::Send(token) => {
            let place = ctx.tx.evicted.iter_mut().find(|place| place.is_none())?;
            *place = Some(token);
        }
        TxOwner::Relay => count_drop(ctx, DropReason::QueueFull),
        TxOwner::Reply | TxOwner::Advert(_) => {}
    }
    ctx.health.counters.errors |= ERROR_FULL;
    ctx.tx.rows.take(slot);
    Some(slot.index())
}

// ---- Sending ----

/// Why nothing may be sent on a link now, and not soon either.
fn closed(ctx: &Ctx<'_, '_>, link: Link) -> Option<FailReason> {
    match ctx.health.power {
        PowerState::NoTransmit => return Some(FailReason::LowPower),
        PowerState::PrepareSleep { .. } => return Some(FailReason::ShuttingDown),
        PowerState::Normal | PowerState::NoRelay | PowerState::Woke { .. } => {}
    }
    if !ctx.cfg.has_random() {
        return Some(FailReason::NoRandom);
    }
    (link == Link::LORA && ctx.cfg.radio().frequency.is_none()).then_some(FailReason::NoFrequency)
}

/// Gives the radio its next packet, if there is one and it may be sent. Runs after every event
/// and every piece of work. At most [`PUMP_ACTIONS`](crate::core::PUMP_ACTIONS).
///
/// It calls no other module. What it drops, it leaves for [`on_timer`].
pub fn pump(ctx: &mut Ctx<'_, '_>) {
    const _: () = assert!(LINKS <= crate::core::PUMP_ACTIONS);
    if ctx.tx.disabled {
        return;
    }
    for (link, _) in (0..).map(Link).zip([(); LINKS]) {
        pump_link(ctx, link);
    }
}

fn pump_link(ctx: &mut Ctx<'_, '_>, link: Link) {
    let now = ctx.now;
    let closed = closed(ctx, link);
    let any = ctx.tx.next(link, now, None).is_some();
    let Some(state) = ctx.tx.link_mut(link) else {
        return;
    };
    state.closed = closed;
    state.allowed_at = None;
    if state.on_air.is_some() {
        return;
    }
    if closed.is_some() || !any {
        // Without this, a packet minutes later would be forced. MeshCore cannot take back a
        // packet, so it does not need it.
        state.busy_since = None;
        return;
    }
    if link == Link::LORA {
        let (factor, lora) = (ctx.cfg.settings().airtime_factor, ctx.cfg.radio().lora);
        let wait = ctx.tx.budget.wait(factor, &lora, now);
        if wait > Duration::ZERO {
            if let Some(state) = ctx.tx.link_mut(link) {
                state.next_tx = Some(now + wait);
            }
            return;
        }
    }
    let state = ctx.tx.link(link).copied().unwrap_or_default();
    if state.next_tx.is_some_and(|at| now <= at) {
        return;
    }
    let mut after = None;
    while let Some(slot) = ctx.tx.next(link, now, after) {
        let Some(row) = ctx.tx.rows.get(slot) else {
            return;
        };
        after = Some((row.priority, row.order));
        if is_allowed(ctx, slot) {
            transmit(ctx, slot, state.busy_since);
            return;
        }
    }
}

/// Asks the legal limit about a packet of this many bytes.
fn permit(ctx: &mut Ctx<'_, '_>, link: Link, len: usize) -> Permit {
    let radio = ctx.cfg.radio();
    let limit = radio.frequency.and_then(|frequency| {
        legal_limit(
            ctx.cfg.settings().legal_limit,
            frequency,
            radio.lora.bandwidth,
        )
    });
    match limit {
        Some(limit) if link == Link::LORA => {
            let airtime = time_on_air(&radio.lora, len);
            ctx.tx.log.check(limit, airtime, ctx.now)
        }
        _ => Permit::Now,
    }
}

/// If the legal limit says no, a packet to relay is dropped, because others will have relayed it
/// by then. One of our own waits.
fn is_allowed(ctx: &mut Ctx<'_, '_>, slot: TxSlot) -> bool {
    let now = ctx.now;
    let Some(row) = ctx.tx.rows.get(slot) else {
        return false;
    };
    let (link, owner) = (row.link, row.owner);
    let allowed_at = match permit(ctx, link, row.bytes.as_slice().len()) {
        Permit::Now => return true,
        Permit::At(at) => at,
        // It is not asked about this packet again.
        Permit::Never => now + Duration::from_secs(BLOCKED.into()),
    };
    if owner == TxOwner::Relay {
        ctx.tx.rows.take(slot);
        count_drop(ctx, DropReason::Airtime);
        return false;
    }
    if let Some(row) = ctx.tx.rows.get_mut(slot)
        && let TxState::Waiting { blocked_since, .. } = &mut row.state
    {
        blocked_since.get_or_insert(Uptime::at(now));
    }
    if let Some(state) = ctx.tx.link_mut(link) {
        let first = state.allowed_at.map_or(allowed_at, |at| at.min(allowed_at));
        state.allowed_at = Some(first);
    }
    false
}

fn transmit(ctx: &mut Ctx<'_, '_>, slot: TxSlot, busy_since: Option<Instant>) {
    let (now, lora) = (ctx.now, ctx.cfg.radio().lora);
    let token = TxToken(ctx.number());
    let Some(row) = ctx.tx.rows.get_mut(slot) else {
        return;
    };
    let link = row.link;
    let airtime = match link {
        Link::LORA => time_on_air(&lora, row.bytes.as_slice().len()),
        _ => Duration::ZERO,
    };
    let half = Duration::from_micros(airtime.as_micros() / 2);
    let give_up = now + airtime + half + RESULT_TIME;
    row.state = TxState::Transmitting { token, give_up };
    let flood = Packet::parse(row.bytes.as_slice()).is_ok_and(|packet| packet.route.is_flood());
    if let Some(state) = ctx.tx.link_mut(link) {
        state.on_air = Some(OnAir {
            token,
            since: now,
            airtime,
            give_up,
            flood,
        });
    }
    let access = if busy_since.is_some_and(|since| now.since(since) > BUSY_LIMIT) {
        ctx.health.counters.forced = ctx.health.counters.forced.saturating_add(1);
        ctx.health.counters.errors |= ERROR_BUSY;
        Access::Force
    } else {
        Access::IfClear
    };
    ctx.out.push(Action::Transmit {
        link,
        token,
        slot,
        access,
    });
}

// ---- Ends ----

/// Reports one packet that will never be sent, or whose result is missing for too long, as
/// [`on_result`] does. At most [`HOOK_ACTIONS`](crate::core::HOOK_ACTIONS) + 1.
///
/// If a full table makes [`reply`](crate::reply) throw out a packet of
/// [`TxOwner::Send`](crate::TxOwner::Send), its row is used again at once. So its token is kept
/// here, and ends with [`FailReason::QueueFull`] by [`Ctx::outcome`]. There is room for 8 tokens.
/// Without room, the new packet is refused instead.
pub fn on_timer(ctx: &mut Ctx<'_, '_>) {
    if let Some(token) = ctx.tx.evicted.iter_mut().find_map(Option::take) {
        ctx.outcome(token, Outcome::Failed(FailReason::QueueFull));
        return;
    }
    if ctx.tx.disabled && end_disabled(ctx) {
        return;
    }
    let now = ctx.now;
    let late = (0..)
        .map(Link)
        .zip(&ctx.tx.links)
        .find_map(|(link, state)| {
            let on_air = state.on_air.filter(|on_air| on_air.give_up <= now)?;
            Some((link, on_air))
        });
    if let Some((link, on_air)) = late {
        let counters = &mut ctx.health.counters;
        counters.lost_results = counters.lost_results.saturating_add(1);
        end_transmission(ctx, link, on_air, TxResult::Failed);
        return;
    }
    let ended = ctx.tx.rows.iter().find_map(|(slot, row)| {
        let TxState::Waiting {
            not_before,
            blocked_since,
        } = row.state
        else {
            return None;
        };
        if not_before > now {
            None
        } else if is_own(row) {
            Some((slot, None))
        } else if let Some(why) = closed(ctx, row.link) {
            Some((slot, Some(why)))
        } else {
            let over = blocked_since.is_some_and(|since| blocked_until(since) <= now);
            over.then_some((slot, Some(FailReason::AirtimeLimit)))
        }
    });
    match ended {
        Some((slot, Some(FailReason::AirtimeLimit))) => end_blocked(ctx, slot),
        Some((slot, Some(why))) => finish(ctx, slot, TxResult::Dropped(why)),
        Some((slot, None)) => {
            let result = match jobs::deliver_to_own(ctx, slot) {
                Ok(()) => TxResult::Done,
                Err(_) => TxResult::Failed,
            };
            finish(ctx, slot, result);
        }
        None => {}
    }
}

/// Ends packets of a relay identity that is disabled, until one of them may have taken actions.
/// False if none did.
///
/// The row of an answer to a stranger, of a search and of a trace does not say which identity sends
/// it. If one of those waits already, it still goes out.
fn end_disabled(ctx: &mut Ctx<'_, '_>) -> bool {
    let waits = |ctx: &Ctx<'_, '_>| {
        let mut rows = ctx.tx.rows.iter();
        rows.find_map(|(slot, row)| {
            let on_air = matches!(row.state, TxState::Transmitting { .. });
            (!on_air && is_of_relay(ctx, row)).then_some((slot, row.owner))
        })
    };
    while let Some((slot, owner)) = waits(ctx) {
        match owner {
            TxOwner::Relay => {
                ctx.tx.rows.take(slot);
                count_drop(ctx, DropReason::RelayOff);
            }
            TxOwner::Send(token) => {
                ctx.tx.rows.take(slot);
                ctx.outcome(token, Outcome::Failed(FailReason::NotAllowed));
                return true;
            }
            TxOwner::Reply | TxOwner::Advert(_) => {
                finish(ctx, slot, TxResult::Dropped(FailReason::NotAllowed));
                return true;
            }
        }
    }
    // One on air cannot be taken back, but it is not tried again.
    let tries_again = |ctx: &Ctx<'_, '_>| {
        let mut rows = ctx.tx.rows.iter();
        rows.find_map(|(slot, row)| {
            (row.attempts_left > 0 && is_of_relay(ctx, row)).then_some(slot)
        })
    };
    while let Some(row) = tries_again(ctx).and_then(|slot| ctx.tx.rows.get_mut(slot)) {
        row.attempts_left = 0;
    }
    ctx.tx.disabled = false;
    false
}

fn is_of_relay(ctx: &Ctx<'_, '_>, row: &TxRow) -> bool {
    match row.owner {
        TxOwner::Relay => true,
        TxOwner::Advert(slot) => slot == IdentitySlot::Relay,
        TxOwner::Reply | TxOwner::Send(_) => row.peer.is_some_and(|peer| {
            matches!(peer, PeerId::Own(_)) || reply::sender(ctx, peer) == Some(IdentitySlot::Relay)
        }),
    }
}

/// Ends a packet that the legal limit has held back for too long. If the limit would allow it by
/// now, something else holds it back, such as the budget. Then it goes on waiting.
fn end_blocked(ctx: &mut Ctx<'_, '_>, slot: TxSlot) {
    let Some(row) = ctx.tx.rows.get(slot) else {
        return;
    };
    let (link, len) = (row.link, row.bytes.as_slice().len());
    if permit(ctx, link, len) != Permit::Now {
        finish(ctx, slot, TxResult::Dropped(FailReason::AirtimeLimit));
    } else if let Some(row) = ctx.tx.rows.get_mut(slot)
        && let TxState::Waiting { blocked_since, .. } = &mut row.state
    {
        *blocked_since = None;
    }
}

/// The end of a transmission. By the owner of the row, it goes to
/// [`send::on_tx_result`](crate::send::on_tx_result),
/// [`advert::on_tx_result`](crate::advert::on_tx_result) or
/// [`signer::on_tx_result`](crate::signer::on_tx_result). The rows of replies and relayed packets
/// are freed here.
pub fn on_result(ctx: &mut Ctx<'_, '_>, token: TxToken, result: TxResult) {
    match on_air(ctx, token) {
        Some((link, on_air)) => end_transmission(ctx, link, on_air, result),
        None => count_late(ctx),
    }
}

/// Somebody else was sending. The packet keeps its place. No actions.
pub fn on_busy(ctx: &mut Ctx<'_, '_>, token: TxToken) {
    let Some((link, _)) = on_air(ctx, token) else {
        count_late(ctx);
        return;
    };
    let now = ctx.now;
    let next_tx = now + busy_retry(ctx.rng);
    if let Some(state) = ctx.tx.link_mut(link) {
        state.on_air = None;
        state.busy_since.get_or_insert(now);
        state.next_tx = Some(next_tx);
    }
    if let Some(slot) = transmitting(ctx, token)
        && let Some(row) = ctx.tx.rows.get_mut(slot)
    {
        row.state = TxState::Waiting {
            not_before: now,
            blocked_since: None,
        };
    }
}

fn on_air(ctx: &Ctx<'_, '_>, token: TxToken) -> Option<(Link, OnAir)> {
    let mut links = (0..).map(Link).zip(&ctx.tx.links);
    links.find_map(|(link, state)| {
        let on_air = state.on_air.filter(|on_air| on_air.token == token)?;
        Some((link, on_air))
    })
}

fn transmitting(ctx: &Ctx<'_, '_>, wanted: TxToken) -> Option<TxSlot> {
    ctx.tx.rows.iter().find_map(|(slot, row)| {
        let is_it = matches!(row.state, TxState::Transmitting { token, .. } if token == wanted);
        is_it.then_some(slot)
    })
}

fn count_late(ctx: &mut Ctx<'_, '_>) {
    let counters = &mut ctx.health.counters;
    counters.late_tokens = counters.late_tokens.saturating_add(1);
}

fn end_transmission(ctx: &mut Ctx<'_, '_>, link: Link, on_air: OnAir, result: TxResult) {
    let now = ctx.now;
    let done = result == TxResult::Done;
    let mut next_tx = ctx.tx.link(link).and_then(|state| state.next_tx);
    if link == Link::LORA {
        // Part of a failed one may have been on air.
        ctx.tx.log.record(on_air.airtime, now);
        if done {
            let factor = ctx.cfg.settings().airtime_factor;
            next_tx = Some(now + ctx.tx.budget.spend(factor, on_air.airtime, now));
            ctx.health.counters.tx_airtime += on_air.airtime;
        }
    }
    if let Some(state) = ctx.tx.link_mut(link) {
        *state = LinkState {
            next_tx,
            ..LinkState::default()
        };
    }
    if done {
        let counters = &mut ctx.health.counters;
        let sent = match on_air.flood {
            true => &mut counters.sent_flood,
            false => &mut counters.sent_direct,
        };
        *sent = sent.saturating_add(1);
    }
    let Some(slot) = transmitting(ctx, on_air.token) else {
        return;
    };
    if done {
        on_sent(ctx, slot, on_air);
    }
    finish(ctx, slot, result);
}

/// Counts a packet that was relayed, and tells the log. At most 2 actions.
fn on_sent(ctx: &mut Ctx<'_, '_>, slot: TxSlot, on_air: OnAir) {
    let level = ctx.cfg.settings().usb_log;
    let Some(row) = ctx.tx.rows.get(slot) else {
        return;
    };
    let is_relayed = row.owner == TxOwner::Relay;
    if is_relayed {
        let counters = &mut ctx.health.counters;
        counters.relayed = counters.relayed.saturating_add(1);
        if on_air.flood {
            counters.relayed_flood = counters.relayed_flood.saturating_add(1);
        }
    }
    if level < UsbLog::Info {
        return;
    }
    let bytes = row.bytes.as_slice();
    let (Some(header), Ok(packet)) = (bytes.first(), Packet::parse(bytes)) else {
        return;
    };
    let hash = packet_hash(&hash_input::packet(&packet));
    if is_relayed && on_air.flood {
        ctx.tx.trail.on_relayed(hash, packet.path);
    }
    if level >= UsbLog::Packets {
        ctx.out.push(Action::Note(Note::Packet {
            hash,
            header: *header,
            hops: u8::try_from(packet.path.count()).unwrap_or(u8::MAX),
            snr: None,
            rssi: None,
            airtime: on_air.airtime,
            fate: Fate::Sent,
        }));
    }
    if level >= UsbLog::Details
        && is_relayed
        && let Some(waited) = ctx.tx.trail.waited(row.order, on_air.since)
    {
        ctx.out.push(Action::Note(Note::Waited { hash, waited }));
    }
}

/// Tells the owner of a packet how it went. The row is free afterwards, unless the owner has
/// other plans for it. At most [`HOOK_ACTIONS`](crate::core::HOOK_ACTIONS).
fn finish(ctx: &mut Ctx<'_, '_>, slot: TxSlot, result: TxResult) {
    let Some(row) = ctx.tx.rows.get(slot) else {
        return;
    };
    let before = row.state;
    match row.owner {
        TxOwner::Relay => match result {
            TxResult::Done => {}
            TxResult::Failed | TxResult::Dropped(_) => count_drop(ctx, DropReason::RadioFailed),
        },
        TxOwner::Reply => hook!(ctx, FEW_ACTIONS, signer::on_tx_result(slot, result)),
        TxOwner::Advert(_) => hook!(ctx, HOOK_ACTIONS, advert::on_tx_result(slot, result)),
        TxOwner::Send(_) => hook!(ctx, HOOK_ACTIONS, send::on_tx_result(slot, result)),
    }
    let left = ctx.tx.rows.get(slot);
    if left.is_some_and(|row| row.state == before) {
        ctx.tx.rows.take(slot);
    }
}

#[cfg(test)]
mod tests;
