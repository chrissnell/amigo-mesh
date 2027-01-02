//! Text commands, over USB and over the mesh.
//!
//! MeshCore's commands have its names, its replies and its way of reading numbers, because apps
//! depend on them. Where ours differ, a comment says so.
//!
//! [`on_line`] takes a line from anywhere. [`Line::new`] finds the prefix of a line, [`parse()`]
//! reads the command, and a [`Reply`] holds the answer.

mod access;
mod clock;
mod info;
mod nearby;
pub mod number;
pub mod parse;
pub mod region;
pub mod reply;
pub mod settings;
mod trial;

use amigo_proto::PublicKey;
use amigo_radio::{Duration, Instant};

use crate::airtime::legal_limit;
use crate::change;
use crate::config::BootState;
use crate::core::Ctx;
use crate::crypto::KeyError;
use crate::event::{
    Action, Area, ChangeError, PersistError, Question, RebootReason, RegionEdit, SystemRequest,
};
use crate::limits::{ANSWER_TIME, COMMAND_PREFIX, ERASE_TIME, MAX_COMMAND_REPLY};
use crate::region::OldDefault;
use crate::roles;
use crate::settings::{Applied, RadioValues, RelayMode, SettingOf, SettingsChange, SettingsError};
use crate::types::{
    ChangeId, Counters, EpochSecs, IdentityKeys, IdentitySlot, LocalOrigin, Origin, PersistToken,
    QuestionId, RegionChoice, RegionId, ShortStr,
};
use access::{List, Rest};
use parse::TypedKey;
use region::{LoadStep, RegionStep};

pub use parse::{Command, Line, Refusal, parse};
pub use region::{RegionCommand, RegionLoad};
pub use reply::Reply;
pub use settings::{Set, SettingName, Shown};

/// Names a command whose reply comes later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandId(pub u32);

/// Why another module did not carry out a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandError {
    /// Another command of this kind waits, or the queue for slow work is full.
    Busy,
    /// The list or table is full.
    Full,
    NotFound,
    /// The start of a key fits more than one.
    Ambiguous,
    /// The application's code has set it, or the node cannot do this at all.
    NotAllowed,
    /// A signer has to be removed before its row can be cleared.
    NotRemoved,
    Key(KeyError),
    Save(PersistError),
    Change(ChangeError),
    Unsupported,
}

/// How a reply is shown at the node itself. Over the mesh it does not matter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    /// See [`CommandReply::framed`](crate::event::CommandReply::framed).
    pub framed: bool,
    /// See [`CommandReply::more`](crate::event::CommandReply::more).
    pub more: bool,
}

/// What became of a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Answered {
    /// The reply is written. If it is empty, nothing is sent.
    Now(Style),
    /// Something has to be saved or asked first. Then
    /// [`Ctx::command_done`](crate::core::Ctx::command_done) gives the reply, always once.
    Later(CommandId),
}

const FRAMED: Style = Style {
    framed: true,
    more: false,
};

const BUSY: &str = "Err - busy";
const UNSUPPORTED: &str = "Error: unsupported";

/// For a reply to go out before the radio changes or the node restarts (`MyMesh.cpp:1011`).
const TIME_TO_REPLY: Duration = Duration::from_secs(2);
/// Commands that wait at the same time, each from somebody else.
const WAITING: usize = 4;

/// What this module keeps.
#[derive(Debug)]
pub struct State {
    /// One for the whole node, because it needs a second table.
    load: RegionLoad,
    waiting: [Option<Waiting>; WAITING],
    temporary_radio: Option<TemporaryRadio>,
    /// After `clock reset`, until the time is set.
    may_go_back: bool,
    usb: Console,
    application: Console,
}

/// Who gives commands at the node itself.
#[derive(Debug)]
struct Console {
    /// Set by `use`, for a node with two identities.
    identity: IdentitySlot,
    rest: Option<Rest>,
}

/// A command whose reply comes later.
#[derive(Clone, Copy, Debug)]
struct Waiting {
    /// Also the number of the change or question that it waits for.
    id: u32,
    origin: Origin,
    prefix: ShortStr<COMMAND_PREFIX>,
    what: Awaited,
    until: Option<Instant>,
}

/// What a command waits for, and so what its reply will be.
#[derive(Clone, Copy, Debug)]
enum Awaited {
    /// A `set` by a command to this identity.
    Setting(SettingName, IdentitySlot),
    Regions,
    DefaultRegion(Option<RegionId>),
    /// A new key for this identity.
    Key(IdentitySlot),
    Answer(Question),
    Access(access::Change),
    /// The end of all trials.
    Trial,
}

/// Radio settings of `tempradio`.
#[derive(Clone, Copy, Debug)]
struct TemporaryRadio {
    /// Until they are in use.
    next: Option<(Instant, RadioValues)>,
    until: Instant,
}

impl State {
    pub fn new(boot: &BootState, _now: Instant) -> Self {
        let console = || Console {
            identity: match boot.config.profile.endpoint() {
                Some(_) => IdentitySlot::Endpoint,
                None => IdentitySlot::Relay,
            },
            rest: None,
        };
        Self {
            load: RegionLoad::new(),
            waiting: [None; WAITING],
            temporary_radio: None,
            may_go_back: false,
            usb: console(),
            application: console(),
        }
    }

    const fn console_mut(&mut self, from: LocalOrigin) -> &mut Console {
        match from {
            LocalOrigin::Usb => &mut self.usb,
            LocalOrigin::Application => &mut self.application,
        }
    }

    /// Takes out the command that waits under this number.
    fn take(&mut self, id: u32) -> Option<Waiting> {
        let mut rows = self.waiting.iter_mut();
        rows.find_map(|row| row.take_if(|waiting| waiting.id == id))
    }
}

impl TemporaryRadio {
    fn due(&self) -> Instant {
        self.next.map_or(self.until, |(at, _)| at)
    }
}

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(state: &State) -> Option<Instant> {
    let waiting = state.waiting.iter().flatten();
    let radio = state.temporary_radio.as_ref().map(TemporaryRadio::due);
    waiting.filter_map(|row| row.until).chain(radio).min()
}

/// Does one thing that is due.
pub fn on_timer(ctx: &mut Ctx<'_, '_>) {
    let now = ctx.now;
    let late = |row: &mut Waiting| row.until.is_some_and(|until| until <= now);
    let mut rows = ctx.m.command.waiting.iter_mut();
    if let Some(waiting) = rows.find_map(|row| row.take_if(late)) {
        return answer(ctx, &waiting, Err(()));
    }

    let Some(radio) = ctx.m.command.temporary_radio.as_mut() else {
        return;
    };
    if radio.due() > now {
        return;
    }
    let values = radio.next.take().map(|(_, values)| values);
    // Values that the radio cannot use were refused before.
    if change::set_temporary_radio(ctx, values).is_err() || values.is_none() {
        ctx.m.command.temporary_radio = None;
    }
}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(_ctx: &mut Ctx<'_, '_>, _area: Area) {}

/// A line from USB, from the application, from an admin through [`server`](crate::server), or from
/// a signer through [`signer`](crate::signer). Whoever calls this has checked that `origin` may
/// give commands, and that the line is no repeat.
///
/// `sent_at` is the sender's clock, which `clock sync` takes over. `None` at the node itself.
pub fn on_line(
    ctx: &mut Ctx<'_, '_>,
    origin: Origin,
    sent_at: Option<EpochSecs>,
    line: &str,
    reply: &mut Reply,
) -> Answered {
    let load = &mut ctx.m.command.load;
    if let Some(step) = load.line(line, origin, ctx.now, &ctx.cfg.regions()) {
        if let LoadStep::Replace(default) = step {
            replace_regions(ctx, default, reply);
        }
        return Answered::Now(FRAMED);
    }

    let Line { prefix, command } = Line::new(line);
    *reply = Reply::new(prefix);
    let rows = &ctx.m.command.waiting;
    let waits = rows.iter().flatten().any(|row| row.origin == origin);
    let free = rows.iter().position(Option::is_none);
    let Some(free) = free.filter(|_| !waits) else {
        reply.push(BUSY);
        return Answered::Now(FRAMED);
    };

    let to = addressed(ctx, origin);
    let pending = match parse(command, origin, to) {
        Ok(Command::AccessList) => {
            return Answered::Now(List::Clients(to).show(ctx, origin, reply));
        }
        Ok(Command::Signers) => return Answered::Now(List::Signers.show(ctx, origin, reply)),
        Ok(command) => run(ctx, origin, to, sent_at, command, reply),
        Err(refusal) => {
            refusal.write(origin, reply);
            None
        }
    };
    let Some((id, what)) = pending else {
        return Answered::Now(FRAMED);
    };
    let limit = match what {
        Awaited::Answer(Question::FactoryReset) => Some(ERASE_TIME),
        Awaited::Answer(_) => Some(ANSWER_TIME),
        // Each save has a result, and so has each command that another module carries out.
        _ => None,
    };
    if let Some(row) = ctx.m.command.waiting.get_mut(free) {
        *row = Some(Waiting {
            id,
            origin,
            prefix: ShortStr::new(prefix).unwrap_or_default(),
            what,
            until: limit.map(|limit| ctx.now + limit),
        });
    }
    Answered::Later(CommandId(id))
}

/// The identity that a command is for.
const fn addressed(ctx: &Ctx<'_, '_>, origin: Origin) -> IdentitySlot {
    match origin {
        Origin::StockAdmin { identity, .. } | Origin::Signed { identity, .. } => identity,
        Origin::Usb | Origin::TrialRevert => ctx.m.command.usb.identity,
        Origin::Application => ctx.m.command.application.identity,
    }
}

/// The end of a `region load`. Not part of [`on_line`], because it needs stack for a whole table.
#[inline(never)]
fn replace_regions(ctx: &mut Ctx<'_, '_>, default: OldDefault, reply: &mut Reply) {
    let mut load = core::mem::take(&mut ctx.m.command.load);
    let result = change::region(ctx, RegionEdit::Replace(load.rows(), default));
    // The load that stays in the state has ended already.
    load.finish(result, reply);
}

/// Carries out a command. Either it writes the reply, or it returns what has to come first, with
/// its number.
fn run(
    ctx: &mut Ctx<'_, '_>,
    origin: Origin,
    to: IdentitySlot,
    sent_at: Option<EpochSecs>,
    command: Command<'_>,
    reply: &mut Reply,
) -> Option<(u32, Awaited)> {
    match command {
        Command::Get(name) => {
            let settings = ctx.cfg.settings();
            let radio = ctx.cfg.radio();
            let shown = Shown {
                settings,
                slot: to,
                keys: ctx.cfg.ids().get(to),
                legal_limit: radio.frequency.and_then(|frequency| {
                    legal_limit(settings.legal_limit, frequency, radio.lora.bandwidth)
                }),
            };
            name.show(&shown, origin, reply);
        }
        Command::Set(set) => return change_setting(ctx, origin, to, &set, reply),
        Command::SetPrivateKey(key) => return import_key(ctx, to, key, reply),
        Command::Region(command) => return change_regions(ctx, origin, command, reply),

        Command::Reboot => {
            // The sender of a signed command waits for a confirmation.
            let after = if origin.is_remote() {
                TIME_TO_REPLY
            } else {
                Duration::ZERO
            };
            let reason = RebootReason::Command;
            ctx.out
                .push(Action::System(SystemRequest::Reboot { reason, after }));
        }
        Command::PowerOff => ctx.out.push(Action::System(SystemRequest::PowerOff)),
        Command::Erase => return Some(ask(ctx, Question::FactoryReset)),
        Command::TempRadio {
            frequency,
            lora,
            minutes,
        } => {
            let (min, max) = ctx.cfg.settings().frequency_range();
            if !(min..=max).contains(&frequency) {
                reply.push("Error, invalid params");
                return None;
            }
            let start = ctx.now + TIME_TO_REPLY;
            let values = RadioValues {
                frequency: Some(frequency),
                lora,
            };
            ctx.m.command.temporary_radio = Some(TemporaryRadio {
                next: Some((start, values)),
                until: start + Duration::from_secs(60 * u64::from(minutes)),
            });
            reply.push_args(format_args!("OK - temp params for {minutes} mins"));
        }

        Command::Clock => clock::show(ctx, reply),
        Command::ClockSync => clock::sync(ctx, origin, sent_at, reply),
        Command::ClockReset => clock::reset(ctx, reply),
        Command::SetTime(time) => clock::set_time(ctx, origin, time, reply),

        Command::Version => info::version(ctx, reply),
        Command::Board => reply.push(ctx.node.board_name),
        Command::Power => info::power(ctx, reply),
        Command::StatsCore => info::core(ctx, reply),
        Command::StatsRadio => info::radio(ctx, reply),
        Command::StatsPackets => info::packets(ctx, reply),
        Command::RadioStatus => info::radio_status(ctx, reply),
        Command::ClearStats => {
            ctx.health.counters = Counters::default();
            reply.push("(OK - stats reset)");
        }

        Command::Crash => return Some(ask(ctx, Question::Crash)),
        Command::ClearCrash => return Some(ask(ctx, Question::ClearCrash)),
        Command::Events => return Some(ask(ctx, Question::Events)),
        Command::SensorSet { name, value } => {
            let mut text = Reply::new("");
            text.push_args(format_args!("{} {}", name.0, value.0));
            if text.is_cut() {
                reply.push(NO_SUCH_SENSOR);
                return None;
            }
            let Some(slot) = ctx.store_reply(origin, &text, Style::default()) else {
                reply.push(BUSY);
                return None;
            };
            return Some(ask(ctx, Question::SetSensor(slot)));
        }

        Command::SensorGet(name) => info::sensor(ctx, name.0, reply),
        Command::SensorList { start } => info::sensors(ctx, start, reply),

        Command::Advert { flood } => nearby::advert(ctx, to, flood, reply),
        Command::Neighbours => nearby::neighbours(ctx, reply),
        Command::RemoveNeighbour(key) => {
            ctx.neighbours.remove(key.as_bytes());
            reply.push("OK");
        }
        Command::DiscoverNeighbours => nearby::discover(ctx, reply),

        Command::SetPermissions { .. }
        | Command::AddSigner(_)
        | Command::RemoveSigner(_)
        | Command::ClearSigner(_)
        | Command::EnableRelay(_) => return access::change(ctx, to, &command, reply),
        Command::Relay => access::relay(ctx, reply),
        Command::Use(identity) => use_identity(ctx, origin, identity, reply),

        Command::Trial => trial::show(ctx, reply),
        Command::ConfirmTrial => return trial::end(ctx, true, reply),
        Command::RevertTrial => return trial::end(ctx, false, reply),

        // `on_line` shows the two lists, which can have more than one part.
        Command::AccessList | Command::Signers => reply.push(UNSUPPORTED),
    }
    None
}

fn use_identity(ctx: &mut Ctx<'_, '_>, origin: Origin, identity: IdentitySlot, reply: &mut Reply) {
    let profile = ctx.node.profile;
    if profile.endpoint().is_none() || !profile.has_relay() {
        return reply.push("Error, this node has one identity");
    }
    let from = match origin {
        Origin::Application => LocalOrigin::Application,
        _ => LocalOrigin::Usb,
    };
    ctx.m.command.console_mut(from).identity = identity;
    reply.push("OK");
}

fn ask(ctx: &mut Ctx<'_, '_>, about: Question) -> (u32, Awaited) {
    let id = ctx.number();
    let question = QuestionId(id);
    ctx.out.push(Action::Ask { question, about });
    (id, Awaited::Answer(about))
}

fn change_setting(
    ctx: &mut Ctx<'_, '_>,
    origin: Origin,
    to: IdentitySlot,
    set: &Set<'_>,
    reply: &mut Reply,
) -> Option<(u32, Awaited)> {
    let setting = set.change(ctx.cfg.settings());
    let mut signers = ctx.signers.rows.iter().flatten();
    if matches!(setting, SettingOf::StockAdmin(false)) && signers.all(|signer| signer.removed) {
        // Nobody could give commands over the mesh any more.
        reply.push("Error, add a signer first");
        return None;
    }
    match change::settings(ctx, SettingsChange(&[setting]), origin) {
        Ok(ChangeId(id)) => Some((id, Awaited::Setting(set.name, to))),
        Err(error) => {
            set.name.refused(&error, ctx.cfg.settings(), reply);
            None
        }
    }
}

fn change_regions(
    ctx: &mut Ctx<'_, '_>,
    origin: Origin,
    command: RegionCommand<'_>,
    reply: &mut Reply,
) -> Option<(u32, Awaited)> {
    let saves = matches!(command, RegionCommand::Save | RegionCommand::SetDefault(_));
    // Before a new default region is added to the table.
    if saves && ctx.cfg.is_busy() {
        reply.push(BUSY);
        return None;
    }
    let (default, what) = match command.run(ctx, origin, reply) {
        RegionStep::Done => return None,
        RegionStep::Load => {
            ctx.m.command.load.begin(origin, ctx.now, reply);
            return None;
        }
        RegionStep::Save => (None, Awaited::Regions),
        RegionStep::SaveDefault(new) => {
            let choice = new.map_or(RegionChoice::None, RegionChoice::Named);
            (Some(choice), Awaited::DefaultRegion(new))
        }
    };
    if let Ok(ChangeId(id)) = change::save_regions(ctx, default, origin) {
        Some((id, what))
    } else {
        region::saved(false, reply);
        None
    }
}

fn import_key(
    ctx: &mut Ctx<'_, '_>,
    to: IdentitySlot,
    key: TypedKey,
    reply: &mut Reply,
) -> Option<(u32, Awaited)> {
    let id = ctx.number();
    match roles::import_key(ctx, CommandId(id), to, key) {
        Ok(()) => Some((id, Awaited::Key(to))),
        Err(error) => {
            error.write(Awaited::Key(to), reply);
            None
        }
    }
}

const NO_SUCH_SENSOR: &str = "can't find custom var";

impl CommandError {
    /// The answer to a command that failed like this.
    fn write(&self, what: Awaited, reply: &mut Reply) {
        if let Awaited::Access(change) = what
            && let Some(text) = change.refused(self)
        {
            return reply.push(text);
        }
        match self {
            Self::Busy | Self::Change(ChangeError::Busy) => reply.push(BUSY),
            Self::Save(_) | Self::Change(ChangeError::Save(_)) => region::saved(false, reply),
            Self::Change(ChangeError::NoTrial) => reply.push("Err - no trial"),
            Self::Change(ChangeError::KeyClash(_)) => {
                reply.push("Error, starts like the key of the other identity");
            }
            Self::Change(ChangeError::NoRandom) => reply.push("Error, no random numbers"),
            Self::Change(ChangeError::Settings(SettingsError::Relay(why))) => {
                reply.push_args(format_args!("Error, {why}"));
            }
            Self::Key(_) => settings::key_replaced(None, reply),
            Self::Full => reply.push("Err - list full"),
            Self::NotFound => reply.push("Err - not found"),
            Self::Ambiguous => reply.push("Err - more than one key starts like this"),
            Self::NotRemoved => reply.push("Err - remove it first"),
            Self::Unsupported => reply.push(UNSUPPORTED),
            Self::NotAllowed | Self::Change(_) => reply.push("Error"),
        }
    }
}

// ---- The end of a command that waited ----

impl Waiting {
    fn reply(&self) -> Reply {
        Reply::new(self.prefix.as_str())
    }

    fn is_done(&self, ctx: &mut Ctx<'_, '_>, reply: &Reply) {
        #[cfg(test)]
        tests::done(self.origin, reply);
        ctx.command_done(CommandId(self.id), self.origin, reply, FRAMED);
    }
}

fn answer(ctx: &mut Ctx<'_, '_>, waiting: &Waiting, text: Result<&str, ()>) {
    let mut reply = waiting.reply();
    reply.push(match (text, waiting.what) {
        (Ok(text), _) => whole_lines(text),
        (Err(()), Awaited::Answer(Question::FactoryReset)) => "File system erase: Err",
        (Err(()), Awaited::Answer(Question::SetSensor(_))) => NO_SUCH_SENSOR,
        (Err(()), _) => UNSUPPORTED,
    });
    waiting.is_done(ctx, &reply);
}

/// As many lines as fit in a reply. A first line that is too long is cut by [`Reply`].
fn whole_lines(text: &str) -> &str {
    if text.len() <= MAX_COMMAND_REPLY {
        return text;
    }
    // A line can also end right after the last byte that fits.
    let start = text.get(..text.floor_char_boundary(MAX_COMMAND_REPLY + 1));
    start
        .and_then(|start| start.rsplit_once('\n'))
        .map_or(text, |(lines, _)| lines)
}

/// The last reply said that there is more, and has been shown.
pub fn on_more(ctx: &mut Ctx<'_, '_>, from: LocalOrigin) {
    let mut reply = Reply::new("");
    let style = access::go_on(ctx, from, &mut reply);
    let id = CommandId(ctx.number());
    ctx.command_done(id, from.into(), &reply, style);
}

/// The answer to an [`Action::Ask`](crate::Action::Ask).
pub fn on_answer(ctx: &mut Ctx<'_, '_>, question: QuestionId, text: Result<&str, ()>) {
    // One that comes too late finds nothing.
    if let Some(waiting) = ctx.m.command.take(question.0) {
        answer(ctx, &waiting, text);
    }
}

/// The result of a save for [`PersistOwner::Command`](crate::PersistOwner::Command). There are
/// none, because every save belongs to a change.
pub fn on_persisted(
    _ctx: &mut Ctx<'_, '_>,
    _token: PersistToken,
    _result: Result<(), PersistError>,
) {
}

/// The end of any change, also one that somebody else has asked for.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_changed(ctx: &mut Ctx<'_, '_>, id: ChangeId, result: Result<Applied, ChangeError>) {
    let Some(waiting) = ctx.m.command.take(id.0) else {
        return;
    };
    let mut reply = waiting.reply();
    let settings = ctx.cfg.settings();
    match (waiting.what, result) {
        (Awaited::Setting(name, to), Ok(_)) => {
            name.accepted(settings, to, &mut reply);
            let low_battery = settings.relay == RelayMode::On
                && roles::relay_mode(&ctx.m.roles, settings) == RelayMode::Paused;
            if name == SettingName::Repeat && low_battery {
                reply.push(", paused while the battery is low");
            }
        }
        (Awaited::Setting(name, _), Err(error)) => name.refused(&error, settings, &mut reply),
        (Awaited::DefaultRegion(new), Ok(_)) => {
            region::default_changed(&ctx.cfg.regions(), new, &mut reply);
        }
        (_, result) => region::saved(result.is_ok(), &mut reply),
    }
    waiting.is_done(ctx, &reply);
}

/// The end of a command that another module carries out, once for each `Ok` of
/// [`signer::edit`](crate::signer::edit),
/// [`server::set_permissions`](crate::server::set_permissions),
/// [`roles::import_key`](crate::roles::import_key),
/// [`roles::enable_relay`](crate::roles::enable_relay) and `trial::end_all`. Never before that
/// function has returned. At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_done(ctx: &mut Ctx<'_, '_>, id: CommandId, result: Result<(), CommandError>) {
    let Some(waiting) = ctx.m.command.take(id.0) else {
        return;
    };
    let mut reply = waiting.reply();
    match (waiting.what, result) {
        (Awaited::Key(slot), Ok(())) => {
            let key: Option<&PublicKey> = ctx.cfg.ids().get(slot).map(IdentityKeys::public);
            settings::key_replaced(key, &mut reply);
        }
        (Awaited::Access(change), Ok(())) => change.done(ctx, &mut reply),
        (_, Ok(())) => reply.push("OK"),
        (what, Err(error)) => error.write(what, &mut reply),
    }
    if let (Awaited::Access(access::Change::ClearSigner), Ok(())) = (waiting.what, result) {
        forget_cleared(ctx);
    }
    waiting.is_done(ctx, &reply);
}

/// Ends what signers have begun whose row was cleared, because the next one in the row would be
/// taken for them.
fn forget_cleared(ctx: &mut Ctx<'_, '_>) {
    let signers = &ctx.signers.rows;
    let is_gone = |origin: Origin| match origin {
        Origin::Signed { signer, .. } => {
            let row = signers.get(usize::from(signer.0));
            row.is_none_or(Option::is_none)
        }
        _ => false,
    };
    let state = &mut ctx.m.command;
    for row in &mut state.waiting {
        row.take_if(|waiting| is_gone(waiting.origin));
    }
    state.load.end_if(is_gone);
}

#[cfg(test)]
mod tests;
