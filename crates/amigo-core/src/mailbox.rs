//! Messages held until their receiver is heard.
//!
//! A message leaves through [`send::on_release`], which takes its timestamp and number only then.
//! A server refuses a request that is not newer than the last one, so an old time would make a held
//! request look like a repeat.
//!
//! If nobody answers, it goes again the next time, and the receiver must know it then: it may have
//! come through, and only the answer was lost. So a text and data keep their time, and a signed
//! command keeps its number. See [`Release`].
//!
//! **Messages to one contact go one after the other**, in the order in which they came. If one
//! fails, it waits until the contact is heard again, and the others wait behind it. Messages to
//! other contacts go on.
//!
//! A message that is let go has its packet in the table of [`send`](crate::send), and keeps its
//! place here until that send ends. They are in memory only, so a restart loses them.

use core::fmt;

use amigo_proto::build::{MAX_DATAGRAM, MAX_TEXT};
use amigo_proto::{MAX_PATH, PathLen, PathRef, PublicKey};
use amigo_radio::{Duration, Instant, RadioState};

use crate::config::BootState;
use crate::core::{Ctx, FEW_ACTIONS, HOOK_ACTIONS, Handled, hook};
use crate::envelope;
use crate::event::{
    Area, Body, Destination, FailReason, Hidden, Outcome, PowerState, RouteChoice, SendOptions,
    SendRequest,
};
use crate::limits::HELD_MESSAGES;
use crate::pipeline;
use crate::send::{self, Release};
use crate::types::{ContactId, IdentitySlot, Port, RegionChoice, SendToken, ShortBytes, Uptime};

/// Before the next try, if there was no room to send.
const AGAIN: Duration = Duration::from_secs(1);

/// The contents of all held messages together: four of the longest texts, or eight of 80 bytes.
/// Places for eight of the longest would take 640 bytes more.
const CONTENTS: usize = 4 * MAX_TEXT;

/// The longest contents, with a path that the sender has chosen.
const MAX_CONTENTS: usize = MAX_PATH + MAX_DATAGRAM;

/// The longest data for a port. A later release needs one byte more than the first.
const MAX_HELD_DATA: usize = envelope::MAX_DATA - 1;

/// What this module keeps.
#[derive(Debug)]
pub struct State {
    /// Oldest first, without gaps.
    rows: [Option<Held>; HELD_MESSAGES],
    contents: Contents,
    /// Nothing is let go before.
    not_before: Instant,
    /// The node prepares for sleep.
    closing: bool,
}

/// A message, without its contents.
#[derive(Clone, Copy, Debug)]
struct Held {
    token: SendToken,
    to: ContactId,
    /// The end of its time.
    until: Option<Uptime>,
    region: RegionChoice,
    kind: Kind,
    route: Route,
    /// The next one.
    release: Release,
    /// In [`Contents`], with the path in front.
    len: u8,
    attempts: u8,
    confirm: bool,
    stage: Stage,
    /// The receiver was heard since the last message to it was let go.
    heard: bool,
}

/// A [`Body`] without its bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Text,
    Command,
    Port { port: Port, want_reply: bool },
    Signed { port: Port, want_reply: bool },
    Request(u8),
    Login,
}

/// A [`RouteChoice`] without the path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Auto,
    Flood,
    Direct(PathLen),
    ZeroHop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Waiting,
    /// While [`send::on_release`] runs. What fails now was never on air.
    Starting,
    /// Its packet is in the table of [`send`](crate::send).
    Sending,
}

/// The bytes of all messages, in the order of the rows and without gaps.
struct Contents {
    bytes: [u8; CONTENTS],
    used: usize,
}

impl fmt::Debug for Contents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Hidden(self.used).fmt(f)
    }
}

impl Contents {
    fn push(&mut self, parts: [&[u8]; 2]) -> Option<()> {
        let end = parts.iter().map(|part| part.len()).sum::<usize>() + self.used;
        let free = self.bytes.get_mut(self.used..end)?;
        let new = parts.into_iter().flatten();
        free.iter_mut().zip(new).for_each(|(to, from)| *to = *from);
        self.used = end;
        Some(())
    }

    fn remove(&mut self, start: usize, len: usize) {
        let Some(rest) = self.bytes.get_mut(start..self.used) else {
            return;
        };
        if len <= rest.len() {
            rest.rotate_left(len);
            // It can be a password.
            rest.iter_mut().rev().take(len).for_each(|byte| *byte = 0);
            self.used -= len;
        }
    }
}

impl State {
    pub fn new(_boot: &BootState, _now: Instant) -> Self {
        Self {
            rows: [None; HELD_MESSAGES],
            contents: Contents {
                bytes: [0; CONTENTS],
                used: 0,
            },
            not_before: Instant::from_micros(0),
            closing: false,
        }
    }

    fn rows(&self) -> impl Iterator<Item = &Held> {
        self.rows.iter().flatten()
    }

    fn add(&mut self, row: Held, parts: [&[u8]; 2]) -> Option<()> {
        let free = self.rows.iter_mut().find(|place| place.is_none())?;
        self.contents.push(parts)?;
        *free = Some(row);
        Some(())
    }

    /// Where the contents of this row are.
    fn start(&self, index: usize) -> usize {
        let before = self.rows().take(index);
        before.map(|row| usize::from(row.len)).sum()
    }

    fn remove(&mut self, index: usize) -> Option<Held> {
        let start = self.start(index);
        let row = self.rows.get_mut(index)?.take()?;
        self.contents.remove(start, row.len.into());
        // The empty place goes to the end.
        if let Some(rest @ [_, ..]) = self.rows.get_mut(index..) {
            rest.rotate_left(1);
        }
        Some(row)
    }

    /// The first message that waits and may go. One that is behind another to the same contact
    /// may not, whatever the other is doing.
    fn next(&self) -> Option<usize> {
        let first = |index, to| self.rows().take(index).all(|row| row.to != to);
        self.rows().enumerate().find_map(|(index, row)| {
            (row.stage == Stage::Waiting && row.heard && first(index, row.to)).then_some(index)
        })
    }

    fn position(&self, is_it: impl Fn(&Held) -> bool) -> Option<usize> {
        self.rows().position(is_it)
    }

    fn set_heard(&mut self, to: ContactId, heard: bool) {
        let rows = self.rows.iter_mut().flatten();
        rows.filter(|row| row.to == to)
            .for_each(|row| row.heard = heard);
    }
}

fn instant(uptime: Uptime) -> Instant {
    Instant::from_micros(0) + Duration::from_secs(uptime.as_secs().into())
}

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(state: &State) -> Option<Instant> {
    let mut waiting = state
        .rows()
        .filter(|row| row.stage == Stage::Waiting)
        .peekable();
    if state.closing {
        return waiting.peek().map(|_| Instant::from_micros(0));
    }
    let next = state.next().map(|_| state.not_before);
    waiting
        .filter_map(|row| row.until.map(instant))
        .chain(next)
        .min()
}

/// Does one thing that is due.
pub fn on_timer(ctx: &mut Ctx<'_, '_>) {
    if ctx.m.mailbox.closing {
        close_one(ctx);
        return;
    }
    let now = ctx.now;
    let over = |row: &Held| {
        row.stage == Stage::Waiting && row.until.is_some_and(|until| instant(until) <= now)
    };
    if let Some(index) = ctx.m.mailbox.position(over) {
        end(ctx, index, FailReason::Expired);
    } else if ctx.m.mailbox.not_before <= now
        && let Some(index) = ctx.m.mailbox.next()
    {
        let_go(ctx, index);
    }
}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(_ctx: &mut Ctx<'_, '_>, _area: Area) {}

// ---- Holding ----

/// Every message is offered here first. `Yes` keeps it for later, or refuses it with an outcome.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
///
/// [`SendOptions::hold`] asks for it. What cannot be sent at all now, such as a message to an
/// unknown contact, is left to [`send::on_send`], which says why.
pub fn offer(ctx: &mut Ctx<'_, '_>, request: &SendRequest<'_>) -> Handled {
    let refused = if ctx.m.mailbox.rows().any(|row| row.token == request.token) {
        Err(FailReason::Duplicate)
    } else if !request.options.hold {
        return Handled::No;
    } else if let Destination::Contact(key) = request.to {
        match receiver(ctx, request, &key) {
            Some(to) => hold(ctx, request, to),
            None => return Handled::No,
        }
    } else {
        // Nobody can say when everybody is awake.
        Err(FailReason::NotAllowed)
    };
    if let Err(why) = refused {
        ctx.outcome(request.token, Outcome::Failed(why));
    }
    Handled::Yes
}

/// `None` if [`send::on_send`] would refuse the message at once. Our own other identity never
/// sleeps, and is no contact.
fn receiver(ctx: &Ctx<'_, '_>, request: &SendRequest<'_>, key: &PublicKey) -> Option<ContactId> {
    let can_send = !send::in_use(ctx, request.token)
        && !ctx.m.mailbox.closing
        && ctx.health.power != PowerState::NoTransmit
        && ctx.health.radio != RadioState::Failed
        && request.from == IdentitySlot::Endpoint
        && pipeline::identity(ctx, request.from).is_some()
        && ctx.cfg.radio().frequency.is_some();
    can_send.then(|| ctx.contacts.find(key)).flatten()
}

fn hold(ctx: &mut Ctx<'_, '_>, request: &SendRequest<'_>, to: ContactId) -> Result<(), FailReason> {
    let options = &request.options;
    let (kind, bytes, most) = match request.body {
        Body::Text(text) if !amigo_proto::text::is_valid_text(text) => {
            return Err(FailReason::NotAllowed);
        }
        Body::Text(text) => (Kind::Text, text, MAX_TEXT),
        Body::Command(line) => (Kind::Command, line, MAX_TEXT),
        Body::Port {
            port,
            bytes,
            want_reply,
        } => (Kind::Port { port, want_reply }, bytes, MAX_HELD_DATA),
        Body::Signed {
            port,
            bytes,
            want_reply,
        } => (Kind::Signed { port, want_reply }, bytes, MAX_DATAGRAM),
        Body::Request { kind, bytes } => (Kind::Request(kind), bytes, MAX_DATAGRAM),
        Body::Login { password } => (Kind::Login, password, MAX_DATAGRAM),
        Body::ChannelData { .. } | Body::Advert | Body::Discover { .. } | Body::Trace { .. } => {
            return Err(FailReason::NotAllowed);
        }
    };
    if bytes.len() > most {
        return Err(FailReason::TooLarge);
    }
    let (route, path) = match options.route {
        RouteChoice::Auto => (Route::Auto, &[][..]),
        RouteChoice::Flood => (Route::Flood, &[][..]),
        RouteChoice::ZeroHop => (Route::ZeroHop, &[][..]),
        RouteChoice::Direct(path) => (Route::Direct(path.path_len()), path.as_bytes()),
    };
    let len = path.len().saturating_add(bytes.len());
    let row = Held {
        token: request.token,
        to,
        until: options.deadline.map(|time| Uptime::at(ctx.now + time)),
        region: options.region,
        kind,
        route,
        release: Release::default(),
        len: u8::try_from(len).map_err(|_| FailReason::TooLarge)?,
        attempts: options.attempts,
        confirm: options.confirm,
        stage: Stage::Waiting,
        heard: false,
    };
    let added = ctx.m.mailbox.add(row, [path, bytes]);
    added.ok_or(FailReason::QueueFull)
}

/// Whether a message with this token waits here. For [`send::in_use`], which knows those that were
/// let go.
pub fn in_use(state: &State, token: SendToken) -> bool {
    let mut rows = state.rows();
    rows.any(|row| row.token == token && row.stage == Stage::Waiting)
}

/// `Yes` if the message was held, and has its outcome now. `No` for one that was let go: then
/// [`send::on_cancel`](crate::send::on_cancel) ends it.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_cancel(ctx: &mut Ctx<'_, '_>, token: SendToken) -> Handled {
    let is_it = |row: &Held| row.token == token && row.stage == Stage::Waiting;
    let Some(index) = ctx.m.mailbox.position(is_it) else {
        return Handled::No;
    };
    end(ctx, index, FailReason::Cancelled);
    Handled::Yes
}

/// Ends a message that waits. One action.
fn end(ctx: &mut Ctx<'_, '_>, index: usize, why: FailReason) {
    if let Some(row) = ctx.m.mailbox.remove(index) {
        ctx.outcome(row.token, Outcome::Failed(why));
    }
}

// ---- Letting go ----

/// This node is awake. Called by [`advert::on_advert`](crate::advert::on_advert) for a valid
/// advert that is newer than the last one, because anybody can send an old one again, and by the
/// pipeline for a packet that the node's key opened. Only marks what is held for it. [`on_timer`]
/// lets it go, one message in each call. No actions.
///
/// An old packet that somebody sends again can open too. Then a message is sent to a node that
/// sleeps, which costs time on air, and waits again.
pub fn on_heard(ctx: &mut Ctx<'_, '_>, key: &PublicKey) {
    for row in ctx.m.mailbox.rows.iter_mut().flatten() {
        // If the contact has lost its place to another one, `send` says so.
        if ctx.contacts.get(row.to).is_none_or(|to| to.key == *key) {
            row.heard = true;
        }
    }
}

/// Sends a message with a new timestamp. At most [`HOOK_ACTIONS`](crate::core::HOOK_ACTIONS).
fn let_go(ctx: &mut Ctx<'_, '_>, index: usize) {
    let state = &mut ctx.m.mailbox;
    let Some(row) = state.rows.get(index).copied().flatten() else {
        return;
    };
    let Some(to) = ctx.contacts.get(row.to).map(|contact| contact.key) else {
        end(ctx, index, FailReason::UnknownContact);
        return;
    };
    let start = state.start(index);
    let place = start..start + usize::from(row.len);
    let contents = state.contents.bytes.get(place).unwrap_or_default();
    // A copy, because the message may end while it is sent.
    let Some(contents) = ShortBytes::<MAX_CONTENTS>::new(contents) else {
        end(ctx, index, FailReason::TooLarge);
        return;
    };
    let contents = contents.as_slice();
    let (route, bytes) = match row.route {
        Route::Auto => (RouteChoice::Auto, contents),
        Route::Flood => (RouteChoice::Flood, contents),
        Route::ZeroHop => (RouteChoice::ZeroHop, contents),
        Route::Direct(len) => {
            let split = contents.split_at_checked(len.byte_len());
            let (path, bytes) = split.unwrap_or_default();
            match PathRef::parse(len.to_byte(), path) {
                Ok(path) => (RouteChoice::Direct(path), bytes),
                Err(_) => {
                    end(ctx, index, FailReason::NoPath);
                    return;
                }
            }
        }
    };
    let body = match row.kind {
        Kind::Text => Body::Text(bytes),
        Kind::Command => Body::Command(bytes),
        Kind::Port { port, want_reply } => Body::Port {
            port,
            bytes,
            want_reply,
        },
        Kind::Signed { port, want_reply } => Body::Signed {
            port,
            bytes,
            want_reply,
        },
        Kind::Request(kind) => Body::Request { kind, bytes },
        Kind::Login => Body::Login { password: bytes },
    };
    let left = |until| {
        instant(until)
            .as_micros()
            .saturating_sub(ctx.now.as_micros())
    };
    let request = SendRequest {
        token: row.token,
        from: IdentitySlot::Endpoint,
        to: Destination::Contact(to),
        body,
        options: SendOptions {
            region: row.region,
            route,
            attempts: row.attempts,
            deadline: row.until.map(|until| Duration::from_micros(left(until))),
            hold: false,
            confirm: row.confirm,
        },
    };
    // What was heard so far counts for this message. If it fails, only what is heard from now on
    // counts for the next one.
    ctx.m.mailbox.set_heard(row.to, false);
    if let Some(row) = ctx.m.mailbox.rows.get_mut(index).and_then(Option::as_mut) {
        row.stage = Stage::Starting;
    }
    let mut release = row.release;
    hook!(ctx, HOOK_ACTIONS, send::on_release(&request, &mut release));
    // Else it has ended, or waits again and was never on air. Then the old one still counts.
    let is_it = |row: &&mut Held| row.token == request.token && row.stage == Stage::Starting;
    let mut rows = ctx.m.mailbox.rows.iter_mut().flatten();
    if let Some(row) = rows.find(is_it) {
        row.stage = Stage::Sending;
        // After the last number, the first packets are long forgotten.
        release.number = release.number % Release::LAST + 1;
        row.release = release;
    }
}

/// How any send ended, before the application is told. `Yes` if the message is held again, for
/// another try, and then the application is not told.
///
/// Called by [`Ctx::outcome`], so also while this module calls
/// [`send::on_release`](crate::send::on_release). `Duplicate` is about another message with the same
/// token. No actions.
pub fn on_outcome(ctx: &mut Ctx<'_, '_>, token: SendToken, outcome: Outcome) -> Handled {
    if outcome == Outcome::Failed(FailReason::Duplicate) {
        return Handled::No;
    }
    let state = &mut ctx.m.mailbox;
    let is_it = |row: &Held| row.token == token && row.stage != Stage::Waiting;
    let Some(index) = state.position(is_it) else {
        return Handled::No;
    };
    let Some(row) = state.rows.get_mut(index).and_then(Option::as_mut) else {
        return Handled::No;
    };
    if let Outcome::Failed(why) = outcome
        && waits_again(why)
    {
        row.stage = Stage::Waiting;
        if why == FailReason::QueueFull {
            // The receiver is not to blame, and is still awake.
            row.heard = true;
            state.not_before = ctx.now + AGAIN;
        }
        return Handled::Yes;
    }
    let to = row.to;
    state.remove(index);
    // It has answered, or this one failed for a reason of its own. So the next one may go.
    state.set_heard(to, true);
    Handled::No
}

/// Whether the same message can succeed later.
///
/// `Stale` is final. It says that the receiver has taken a later command of ours. Whether it has
/// carried out this one before, after an earlier release, nobody can say.
const fn waits_again(why: FailReason) -> bool {
    matches!(
        why,
        FailReason::NoAck
            | FailReason::NoReply
            | FailReason::QueueFull
            | FailReason::AirtimeLimit
            | FailReason::RadioFailed
            | FailReason::LowPower
            | FailReason::TimeUnknown
    )
}

// ---- Power ----

/// Before sleep, held messages end with `ShuttingDown`. Those that do not fit in this call follow
/// in [`on_timer`]. One that was let go is ended by [`send::on_power`].
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_power(ctx: &mut Ctx<'_, '_>, state: PowerState) {
    ctx.m.mailbox.closing = matches!(state, PowerState::PrepareSleep { .. });
    if ctx.m.mailbox.closing {
        for _ in 0..FEW_ACTIONS {
            close_one(ctx);
        }
    }
}

fn close_one(ctx: &mut Ctx<'_, '_>) {
    let waits = |row: &Held| row.stage == Stage::Waiting;
    if let Some(index) = ctx.m.mailbox.position(waits) {
        end(ctx, index, FailReason::ShuttingDown);
    }
}

#[cfg(test)]
mod tests;
