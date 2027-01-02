//! Trials: a remote change is undone unless somebody shows that the node can still be reached.
//!
//! What is on trial is in the saved records, and [`change`] makes and ends it. This module
//! decides when:
//!
//! - **Kept:** an admin logs in and then sends a command; or a signer sends a command, gets our
//!   reply, and sends another one; or somebody says so at the node itself. One message alone is
//!   not enough, because the one after it shows that our answer arrived.
//! - **Undone:** after [`TIME`] awake, at a restart, or by a command at the node itself. Waking from
//!   sleep is no restart.
//!
//! The time belongs to the radio values in use, and not to [`Settings::radio_trial`], which is
//! about the next start as soon as the radio is set once more.
//!
//! The node cannot see whether a signer has waited for our reply, only that the reply was sent
//! before the next command came. So a tool that signs commands must wait for it.
//!
//! [`Settings::radio_trial`]: crate::settings::Settings::radio_trial

use amigo_proto::PublicKey;
use amigo_radio::{Duration, Instant};

use crate::change;
use crate::command::{self, CommandError, CommandId};
use crate::config::{BootState, StartKind};
use crate::core::{Ctx, FEW_ACTIONS, hook};
use crate::event::{Action, Area, ChangeError, Note, PersistError, RevertReason};
use crate::settings::{Applied, TrialPhase};
use crate::types::{
    ChangeId, ClientId, ClientRow, IdentitySlot, Origin, PersistToken, SignerId, TrialKind,
    TrialSnapshot,
};

/// Time awake to confirm a change.
pub const TIME: Duration = Duration::from_secs(15 * 60);

pub(crate) const KINDS: [TrialKind; 3] =
    [TrialKind::Radio, TrialKind::Power, TrialKind::DefaultRegion];

/// What an admin did, as proof that the node can still be reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirm {
    Login,
    /// A command that was accepted, so it is no repeat.
    Command {
        /// Of a signed command.
        number: Option<u32>,
    },
}

/// What this module keeps. Lists are by [`TrialKind`].
#[derive(Debug)]
pub struct State {
    /// Only while the trial runs.
    until: [Instant; 3],
    first: First,
    /// `trial confirm` or `trial revert`, until all is done.
    command: Option<CommandId>,
    steps: [Step; 3],
    /// Whether `first` came during this trial.
    proven: [bool; 3],
    start: Start,
    /// Whose end is being saved.
    saving: Option<TrialKind>,
    /// Somebody else's change is open. [`on_changed`] tells when it ends.
    blocked: bool,
    /// [`on_begin`] was called for the change that ends now.
    began: bool,
    command_failed: bool,
}

/// How far a trial is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// There is none.
    Idle,
    /// Radio settings from before this start are to be tried.
    Begin,
    Running,
    /// To be kept, once that can be saved.
    Confirmed,
    /// To be undone, the same.
    Revert(RevertReason),
}

/// The newest message that the next one can confirm.
#[derive(Clone, Copy, Debug)]
struct First {
    client: ClientId,
    number: u32,
    how: How,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    Nothing,
    Login,
    /// With a key that is also a signer's. Not kept over sleep, where it would be taken for a
    /// signed command.
    LoginOfSigner,
    /// A signed command.
    Signed,
    /// A signed command, and our reply was sent.
    Answered,
    /// One of these two, from before the node slept: `Login` or `Answered`.
    BeforeSleep,
}

/// What is left to do after a start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
    Restarted,
    Woke,
    Done,
}

impl State {
    pub fn new(boot: &BootState, now: Instant) -> Self {
        let woke = boot.start == StartKind::Wake;
        let sleep = boot.sleep.as_ref().filter(|_| woke);
        let trials = sleep.map_or([None; 3], |sleep| sleep.trials);
        let login = trials.iter().flatten().find_map(|trial| trial.login);
        Self {
            until: trials.map(|trial| now + trial.map_or(Duration::ZERO, |trial| trial.left)),
            first: First {
                client: ClientId::new(login.map_or(0, |ClientRow(row)| row), 0),
                number: 0,
                how: login.map_or(How::Nothing, |_| How::BeforeSleep),
            },
            command: None,
            steps: trials.map(|trial| trial.map_or(Step::Idle, |_| Step::Running)),
            proven: trials.map(|trial| {
                let login_of = trial.and_then(|trial| trial.login);
                login_of.is_some() && login_of == login
            }),
            start: if woke { Start::Woke } else { Start::Restarted },
            saving: None,
            blocked: false,
            began: false,
            command_failed: false,
        }
    }

    const fn step(&self, kind: TrialKind) -> Step {
        let [radio, power, region] = self.steps;
        match kind {
            TrialKind::Radio => radio,
            TrialKind::Power => power,
            TrialKind::DefaultRegion => region,
        }
    }

    const fn set(&mut self, kind: TrialKind, step: Step) {
        let [radio, power, region] = &mut self.steps;
        *match kind {
            TrialKind::Radio => radio,
            TrialKind::Power => power,
            TrialKind::DefaultRegion => region,
        } = step;
    }

    fn give_time(&mut self, kind: TrialKind, now: Instant) {
        if let Some(until) = self.until.get_mut(index(kind)) {
            *until = now + TIME;
        }
    }

    /// Something waits to be saved.
    fn has_work(&self) -> bool {
        let waits = |step: &Step| !matches!(step, Step::Idle | Step::Running);
        self.steps.iter().any(waits)
    }
}

const fn index(kind: TrialKind) -> usize {
    match kind {
        TrialKind::Radio => 0,
        TrialKind::Power => 1,
        TrialKind::DefaultRegion => 2,
    }
}

// ---- Time ----

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(state: &State) -> Option<Instant> {
    let now = Some(Instant::from_micros(0));
    if state.start != Start::Done {
        return now;
    }
    if state.saving.is_some() {
        return None;
    }
    if state.has_work() {
        return if state.blocked { None } else { now };
    }
    if state.command.is_some() {
        return now;
    }
    let trials = state.steps.iter().zip(state.until);
    let running = trials.filter(|(step, _)| **step == Step::Running);
    running.map(|(_, until)| until).min()
}

/// Does one thing that is due.
pub fn on_timer(ctx: &mut Ctx<'_, '_>) {
    if ctx.m.trial.start != Start::Done {
        start(ctx);
    }
    let (now, state) = (ctx.now, &mut ctx.m.trial);
    for (step, until) in state.steps.iter_mut().zip(state.until) {
        if *step == Step::Running && until <= now {
            *step = Step::Revert(RevertReason::TimeOut);
        }
    }
    save_next(ctx);
    let state = &mut ctx.m.trial;
    if state.saving.is_none()
        && !state.has_work()
        && let Some(id) = state.command.take()
    {
        let result = match core::mem::take(&mut state.command_failed) {
            true => Err(CommandError::Save(PersistError::Flash)),
            false => Ok(()),
        };
        hook!(ctx, FEW_ACTIONS, command::on_done(id, result));
    }
}

/// Looks at what was on trial when the node stopped. One action.
fn start(ctx: &mut Ctx<'_, '_>) {
    let woke = ctx.m.trial.start == Start::Woke;
    ctx.m.trial.start = Start::Done;
    for kind in KINDS {
        let runs = ctx.m.trial.step(kind) == Step::Running;
        let armed = kind == TrialKind::Radio && is_armed(ctx);
        // Without a snapshot, nobody knows how long it has run already.
        let step = match (is_running(ctx, kind), runs) {
            (true, true) => continue,
            (true, false) => Step::Revert(RevertReason::Restart),
            (false, _) if armed && !woke => Step::Begin,
            // The radio was set again during the trial, so the values on trial were in use only,
            // and not saved. The node has woken with those from before.
            (false, true) if kind == TrialKind::Radio => {
                let why = RevertReason::Restart;
                ctx.out
                    .push(Action::Note(Note::TrialReverted { kind, why }));
                Step::Idle
            }
            (false, _) => Step::Idle,
        };
        ctx.m.trial.set(kind, step);
    }

    let First { client, how, .. } = ctx.m.trial.first;
    if how != How::BeforeSleep {
        return;
    }
    let client = ctx.clients.in_row(ClientRow(client.index()));
    let found = client.and_then(|id| Some((id, ctx.clients.get(id)?.key)));
    ctx.m.trial.first.how = match found {
        Some((id, key)) => {
            ctx.m.trial.first.client = id;
            if is_signer(ctx, &key) {
                How::Answered
            } else {
                How::Login
            }
        }
        None => How::Nothing,
    };
}

/// Whether a value of this kind is in use, or is saved as if it were, that nobody has confirmed.
fn is_running(ctx: &Ctx<'_, '_>, kind: TrialKind) -> bool {
    let settings = ctx.cfg.settings();
    match kind {
        TrialKind::Radio => {
            let saved = settings.radio_trial;
            !ctx.cfg.is_radio_confirmed()
                || saved.is_some_and(|trial| trial.phase == TrialPhase::Running)
        }
        TrialKind::Power => settings.power_trial.is_some(),
        TrialKind::DefaultRegion => ctx.cfg.regions().meta().trial.is_some(),
    }
}

/// Radio settings wait for the next start, to be tried then.
pub(crate) fn is_armed(ctx: &Ctx<'_, '_>) -> bool {
    let trial = ctx.cfg.settings().radio_trial;
    trial.is_some_and(|trial| trial.phase == TrialPhase::Armed)
}

/// Time that is left to confirm what runs now.
pub(crate) fn time_left(ctx: &Ctx<'_, '_>, kind: TrialKind) -> Option<Duration> {
    let [radio, power, region] = snapshot(&ctx.m.trial, ctx.now);
    let trial = match kind {
        TrialKind::Radio => radio,
        TrialKind::Power => power,
        TrialKind::DefaultRegion => region,
    };
    trial
        .filter(|_| is_running(ctx, kind))
        .map(|trial| trial.left)
}

/// Saves one thing that waits. At most one action.
fn save_next(ctx: &mut Ctx<'_, '_>) {
    if ctx.m.trial.saving.is_some() {
        return;
    }
    for kind in KINDS {
        let result = match ctx.m.trial.step(kind) {
            Step::Idle | Step::Running => continue,
            Step::Begin => change::begin_radio_trial(ctx),
            Step::Confirmed => change::confirm_trial(ctx, kind),
            Step::Revert(_) => change::revert_trial(ctx, kind),
        };
        match result {
            Ok(_) => {
                ctx.m.trial.saving = Some(kind);
                return;
            }
            Err(ChangeError::Busy) => {
                ctx.m.trial.blocked = true;
                return;
            }
            // It has ended in another way.
            Err(_) => ctx.m.trial.set(kind, Step::Idle),
        }
    }
}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(ctx: &mut Ctx<'_, '_>, _area: Area) {
    if ctx.m.trial.start != Start::Done {
        return;
    }
    for kind in KINDS {
        let is_over = match ctx.m.trial.step(kind) {
            Step::Idle | Step::Begin => false,
            _ => ctx.m.trial.saving != Some(kind) && !is_running(ctx, kind),
        };
        if is_over {
            ctx.m.trial.set(kind, Step::Idle);
        }
    }
}

// ---- Confirming ----

/// Keeps what is on trial. If another change is open, it waits for the end of that one. At most one
/// action.
///
/// That other change can be the very command that confirms. If it puts a new value on trial,
/// [`on_begin`] drops what waits, because nobody has tested the new one.
pub fn confirm(ctx: &mut Ctx<'_, '_>, kind: TrialKind) {
    if ctx.m.trial.step(kind) == Step::Running {
        ctx.m.trial.set(kind, Step::Confirmed);
    }
    save_next(ctx);
}

/// Ends all trials for a command at the node itself, and a radio change that waits for the next
/// start too: it is no trial any more then, or it is dropped. If this is `Ok`,
/// [`command::on_done`](crate::command::on_done) follows later. At most one action.
pub(crate) fn end_all(
    ctx: &mut Ctx<'_, '_>,
    id: CommandId,
    keep: bool,
) -> Result<(), CommandError> {
    let state = &ctx.m.trial;
    if ctx.cfg.is_busy() || state.command.is_some() || state.start != Start::Done {
        return Err(CommandError::Busy);
    }
    let step = if keep {
        Step::Confirmed
    } else {
        Step::Revert(RevertReason::Command)
    };
    let mut found = false;
    for kind in KINDS {
        if is_running(ctx, kind) || (kind == TrialKind::Radio && is_armed(ctx)) {
            ctx.m.trial.set(kind, step);
            found = true;
        }
    }
    if !found {
        return Err(CommandError::Change(ChangeError::NoTrial));
    }
    (ctx.m.trial.command, ctx.m.trial.command_failed) = (Some(id), false);
    save_next(ctx);
    Ok(())
}

fn is_signer(ctx: &Ctx<'_, '_>, key: &PublicKey) -> bool {
    let mut signers = ctx.signers.rows.iter().flatten();
    signers.any(|signer| signer.key == *key && !signer.removed)
}

/// The client row of whoever sent something over the mesh. Our own other identity does not
/// count, because it needs no radio.
fn sender(ctx: &Ctx<'_, '_>, origin: Origin) -> Option<ClientId> {
    let client = match origin {
        Origin::StockAdmin { client, .. } => client,
        Origin::Signed {
            signer: SignerId(row),
            identity,
        } => {
            let signer = ctx.signers.rows.get(usize::from(row))?.as_ref()?;
            ctx.clients.find(identity, &signer.key)?
        }
        Origin::Usb | Origin::Application | Origin::TrialRevert => return None,
    };
    let key = ctx.clients.get(client)?.key;
    let ours = |slot| ctx.cfg.ids().get(slot).map(|keys| *keys.public());
    let is_own = IdentitySlot::ALL
        .into_iter()
        .any(|slot| ours(slot) == Some(key));
    (!is_own).then_some(client)
}

/// Called by [`server`](crate::server) after a login or a command of an admin, and by
/// [`signer`](crate::signer) after a signed text command. For a command, always after
/// [`command::on_line`](crate::command::on_line): the other way round, the command would find that
/// another change is open, and fail.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_confirm(ctx: &mut Ctx<'_, '_>, what: Confirm, origin: Origin) {
    // Temporary radio values show nothing about those on trial.
    if ctx.m.trial.start != Start::Done || ctx.cfg.is_radio_temporary() {
        return;
    }
    let Some(client) = sender(ctx, origin) else {
        return;
    };
    let first = ctx.m.trial.first;
    let same = first.client == client;
    let (confirms, next) = match what {
        Confirm::Login => {
            let key = ctx.clients.get(client).map(|client| client.key);
            let how = if key.is_some_and(|key| is_signer(ctx, &key)) {
                How::LoginOfSigner
            } else {
                How::Login
            };
            (false, Some((how, 0)))
        }
        Confirm::Command { number: None } => {
            let logged_in = matches!(first.how, How::Login | How::LoginOfSigner);
            (same && logged_in, None)
        }
        Confirm::Command {
            number: Some(number),
        } => {
            let answered = first.how == How::Answered && number > first.number;
            (same && answered, Some((How::Signed, number)))
        }
    };
    let state = &mut ctx.m.trial;
    for (step, proven) in state.steps.iter_mut().zip(&mut state.proven) {
        if *step != Step::Running {
            continue;
        }
        if confirms && *proven {
            *step = Step::Confirmed;
        }
        *proven |= next.is_some();
    }
    if let Some((how, number)) = next {
        state.first = First {
            client,
            number,
            how,
        };
    }
    save_next(ctx);
}

/// The reply to the signed text command with this number has been sent, so that a later command of
/// the same signer can confirm. Called by [`signer`](crate::signer). No actions.
pub fn on_reply_sent(ctx: &mut Ctx<'_, '_>, origin: Origin, number: u32) {
    let First {
        client,
        number: first,
        how,
    } = ctx.m.trial.first;
    if how == How::Signed
        && first == number
        && !ctx.cfg.is_radio_temporary()
        && sender(ctx, origin) == Some(client)
    {
        ctx.m.trial.first.how = How::Answered;
    }
}

// ---- Changes ----

/// A trial has begun, or has begun again with another value. The time to confirm it starts now.
/// For the radio, this follows [`change::begin_radio_trial`],
/// which this module calls at the start of the node. A confirmation that
/// still waits is dropped.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_begin(ctx: &mut Ctx<'_, '_>, kind: TrialKind) {
    let state = &mut ctx.m.trial;
    state.set(kind, Step::Running);
    state.give_time(kind, ctx.now);
    if let Some(proven) = state.proven.get_mut(index(kind)) {
        *proven = false;
    }
    state.began = true;
    ctx.out.push(Action::Note(Note::TrialBegan(kind)));
}

/// The end of any change, also one that somebody else has asked for. After
/// [`change::revert_trial`], the old value is in use also if the save failed.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_changed(ctx: &mut Ctx<'_, '_>, _id: ChangeId, result: Result<Applied, ChangeError>) {
    let state = &mut ctx.m.trial;
    state.blocked = false;
    let began = core::mem::take(&mut state.began);
    if let Some(kind) = state.saving.take() {
        // Only one change can be open, so this is the end of ours.
        let step = state.step(kind);
        let note = match step {
            Step::Confirmed if result.is_ok() => Some(Note::TrialKept(kind)),
            Step::Revert(why) => Some(Note::TrialReverted { kind, why }),
            _ => None,
        };
        let next = match step {
            Step::Running => Step::Running,
            // It goes on, and the next command can confirm it.
            Step::Confirmed if result.is_err() && is_running(ctx, kind) => Step::Running,
            _ => Step::Idle,
        };
        ctx.m.trial.set(kind, next);
        ctx.m.trial.command_failed |= result.is_err();
        if let Some(note) = note {
            ctx.out.push(Action::Note(note));
        }
    } else if !began
        && matches!(result, Ok(Applied::Trial | Applied::AfterReboot))
        && state.step(TrialKind::Radio) == Step::Running
    {
        // The radio was set again. The values in use stay on trial, with the whole time.
        state.give_time(TrialKind::Radio, ctx.now);
    }
    save_next(ctx);
}

/// The result of a save for [`PersistOwner::Trial`](crate::PersistOwner::Trial). There are none,
/// because every save belongs to a change.
pub fn on_persisted(
    _ctx: &mut Ctx<'_, '_>,
    _token: PersistToken,
    _result: Result<(), PersistError>,
) {
}

/// The trials that run, by [`TrialKind`].
pub fn snapshot(state: &State, now: Instant) -> [Option<TrialSnapshot>; 3] {
    let First { client, how, .. } = state.first;
    let keeps = matches!(how, How::Login | How::Answered | How::BeforeSleep);
    KINDS.map(|kind| {
        if !matches!(state.step(kind), Step::Running | Step::Confirmed) {
            return None;
        }
        let proven = state.proven.get(index(kind)) == Some(&true);
        let until = state.until.get(index(kind))?;
        Some(TrialSnapshot {
            left: until.since(now),
            login: (proven && keeps).then_some(ClientRow(client.index())),
        })
    })
}

#[cfg(test)]
mod tests;
