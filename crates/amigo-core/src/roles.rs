//! Two identities in one node, and the states of relaying.
//!
//! What the operator wants is in [`Settings::relay`]. A low battery can pause the relaying on top
//! of that, and the application's code can forbid it, see [`relay_mode`].

use amigo_radio::{Duration, Instant};

use crate::advert::{self, Scope};
use crate::change;
use crate::command::parse::TypedKey;
use crate::command::{self, CommandError, CommandId};
use crate::config::{BootState, Profile};
use crate::core::{Ctx, FEW_ACTIONS, hook};
use crate::crypto::KeyError;
use crate::event::{Area, ChangeError, PowerState};
use crate::jobs::{self, Job};
use crate::settings::{Applied, RelayMode, Rules, SettingOf, Settings, SettingsChange};
use crate::tables::Full;
use crate::types::{ChangeId, IdentityKeys, IdentitySlot, Origin};

/// Before the first advert of an identity that others do not know yet. The same as after a start,
/// so that there is time to give it a name.
const ADVERT_DELAY: Duration = Duration::from_secs(16);
/// Before another try to make the key of a relay that is on without one.
const RETRY: Duration = Duration::from_secs(600);

/// What this module keeps.
#[derive(Debug)]
pub struct State {
    low_battery: bool,
    /// Whether the relay identity took part when this was last looked at.
    in_use: bool,
    /// One at a time.
    open: Option<Open>,
    /// When to make a key for the relay, because it is on and has none.
    make_key: Option<Instant>,
}

/// A change of a key or of the relay that is being carried out.
#[derive(Clone, Copy, Debug)]
struct Open {
    /// `None` if nobody has asked for it.
    command: Option<CommandId>,
    step: Step,
}

#[derive(Clone, Copy, Debug)]
enum Step {
    /// A key for the relay is being made.
    Make,
    /// The same, once the change of somebody else has ended.
    MakeLater,
    /// The public key of a typed one is being calculated.
    Import(IdentitySlot),
    SaveKey(ChangeId, IdentitySlot, Then),
    /// The relay is to be turned on once the change of somebody else has ended.
    EnableLater,
    SaveMode(ChangeId),
}

/// What follows when a key is saved.
#[derive(Clone, Copy, Debug)]
enum Then {
    Enable,
    Nothing,
}

impl State {
    pub fn new(boot: &BootState, now: Instant) -> Self {
        let in_use = mode(&boot.settings, false) != RelayMode::Disabled;
        let [_, relay] = &boot.keys;
        Self {
            low_battery: false,
            in_use,
            open: None,
            make_key: (in_use && relay.is_none()).then_some(now),
        }
    }
}

/// Whether the application's code lets the node have a relay identity.
pub(crate) fn is_allowed(rules: &Rules) -> bool {
    let sleeps = rules.sleeps && rules.profile != Profile::Repeater;
    rules.profile.has_relay() && rules.relay_allowed && !sleeps
}

fn mode(settings: &Settings, low_battery: bool) -> RelayMode {
    match settings.relay {
        _ if !is_allowed(&settings.rules) => RelayMode::Disabled,
        RelayMode::On if low_battery => RelayMode::Paused,
        mode => mode,
    }
}

/// Whether the node relays now. It can be less than [`Settings::relay`] says: nothing while the
/// battery is low, and no identity at all if the application's code does not allow one.
pub fn relay_mode(state: &State, settings: &Settings) -> RelayMode {
    mode(settings, state.low_battery)
}

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(state: &State) -> Option<Instant> {
    state.make_key.filter(|_| state.open.is_none())
}

/// Does one thing that is due.
pub fn on_timer(ctx: &mut Ctx<'_, '_>) {
    let state = &mut ctx.m.roles;
    let due = |at: &mut Instant| *at <= ctx.now;
    if state.open.is_some() || state.make_key.take_if(due).is_none() {
        return;
    }
    let missing = state.in_use && ctx.cfg.ids().get(IdentitySlot::Relay).is_none();
    if missing && make_key(ctx, None).is_err() {
        ctx.m.roles.make_key = Some(ctx.now + RETRY);
    }
}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(ctx: &mut Ctx<'_, '_>, _area: Area) {
    let in_use = relay_mode(&ctx.m.roles, ctx.cfg.settings()) != RelayMode::Disabled;
    if in_use == core::mem::replace(&mut ctx.m.roles.in_use, in_use) {
        return;
    }
    if !in_use {
        ctx.m.roles.make_key = None;
        ctx.tx.drop_disabled();
    } else if ctx.cfg.ids().get(IdentitySlot::Relay).is_none() {
        ctx.m.roles.make_key = Some(ctx.now);
    } else {
        introduce(ctx, IdentitySlot::Relay);
    }
}

/// The nodes around learn of an identity that is new or back, as after a start. MeshCore's chat
/// nodes never advertise by themselves.
fn introduce(ctx: &mut Ctx<'_, '_>, slot: IdentitySlot) {
    let is_chat = slot == IdentitySlot::Endpoint
        && ctx.node.profile.endpoint() == Some(crate::config::EndpointKind::Chat);
    if !is_chat {
        // Refused if the identity is not in use, and without a frequency.
        let _ = advert::request(ctx, slot, Scope::ZeroHop, ADVERT_DELAY);
    }
}

/// The battery allows less or more than before.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_power(ctx: &mut Ctx<'_, '_>, state: PowerState) {
    let before = relay_mode(&ctx.m.roles, ctx.cfg.settings());
    ctx.m.roles.low_battery = match state {
        PowerState::NoRelay | PowerState::NoTransmit => true,
        PowerState::Normal | PowerState::Woke { .. } => false,
        PowerState::PrepareSleep { .. } => return,
    };
    if relay_mode(&ctx.m.roles, ctx.cfg.settings()) != before {
        ctx.changed(Area::Power);
    }
}

// ---- Commands ----

/// Gives an identity the key that somebody typed over USB. `Ok` if it is being carried out: then
/// [`command::on_done`](crate::command::on_done) follows.
pub fn import_key(
    ctx: &mut Ctx<'_, '_>,
    id: CommandId,
    slot: IdentitySlot,
    key: TypedKey,
) -> Result<(), CommandError> {
    let can_have = match slot {
        IdentitySlot::Endpoint => ctx.node.profile.endpoint().is_some(),
        IdentitySlot::Relay => is_allowed(&ctx.cfg.settings().rules),
    };
    if !can_have {
        return Err(CommandError::NotAllowed);
    }
    if ctx.m.roles.open.is_some() {
        return Err(CommandError::Busy);
    }
    jobs::request(ctx, Job::ImportKey(slot, key)).map_err(|Full| CommandError::Busy)?;
    go_on(ctx, Some(id), Step::Import(slot));
    Ok(())
}

/// Turns the relay identity on or off, `relay enable`. The first time, it needs a new key. `Ok`
/// if it is being carried out: then [`command::on_done`](crate::command::on_done) follows. No
/// more than one action.
///
/// The caller refuses the command over the mesh. A relay that is paused stays so.
pub fn enable_relay(
    ctx: &mut Ctx<'_, '_>,
    id: CommandId,
    enabled: bool,
) -> Result<(), CommandError> {
    if ctx.m.roles.open.is_some() {
        return Err(CommandError::Busy);
    }
    if enabled && ctx.cfg.ids().get(IdentitySlot::Relay).is_none() {
        // So that no key is made for a relay that cannot be turned on.
        let mut settings = ctx.cfg.settings().clone();
        let change = [SettingOf::Relay(RelayMode::On)];
        let refused = settings.apply(SettingsChange(&change), Origin::Usb);
        refused.map_err(|error| CommandError::Change(error.into()))?;
        return make_key(ctx, Some(id));
    }
    let change = save_mode(ctx, enabled).map_err(CommandError::from)?;
    go_on(ctx, Some(id), Step::SaveMode(change));
    Ok(())
}

impl From<ChangeError> for CommandError {
    fn from(error: ChangeError) -> Self {
        match error {
            ChangeError::Busy => Self::Busy,
            ChangeError::Save(error) => Self::Save(error),
            error => Self::Change(error),
        }
    }
}

fn save_mode(ctx: &mut Ctx<'_, '_>, enabled: bool) -> Result<ChangeId, ChangeError> {
    let mode = match ctx.cfg.settings().relay {
        _ if !enabled => RelayMode::Disabled,
        RelayMode::Disabled => RelayMode::On,
        mode => mode,
    };
    let change = [SettingOf::Relay(mode)];
    change::settings(ctx, SettingsChange(&change), Origin::Usb)
}

fn make_key(ctx: &mut Ctx<'_, '_>, command: Option<CommandId>) -> Result<(), CommandError> {
    if !ctx.cfg.has_random() {
        return Err(CommandError::Change(ChangeError::NoRandom));
    }
    jobs::request(ctx, Job::NewKey(IdentitySlot::Relay)).map_err(|Full| CommandError::Busy)?;
    go_on(ctx, command, Step::Make);
    Ok(())
}

fn go_on(ctx: &mut Ctx<'_, '_>, command: Option<CommandId>, step: Step) {
    ctx.m.roles.open = Some(Open { command, step });
}

// ---- The steps of a change ----

/// The result of [`Job::NewKey`](crate::jobs::Job::NewKey) or
/// [`Job::ImportKey`](crate::jobs::Job::ImportKey). About one new key in 85 is
/// [`KeyError::Reserved`]: then another is asked for, 64 times at most.
pub fn on_key(ctx: &mut Ctx<'_, '_>, slot: IdentitySlot, result: Result<IdentityKeys, KeyError>) {
    let Some(Open { command, step }) = ctx.m.roles.open else {
        return;
    };
    match (step, result) {
        (Step::Make, Err(error)) => {
            // This job has left a place in the queue, so only too many tries are refused.
            if jobs::request(ctx, Job::NewKey(slot)).is_err() {
                done(ctx, command, Err(CommandError::Key(error)));
            }
        }
        (Step::Make, Ok(keys)) => match change::identity(ctx, slot, keys) {
            Ok(change) => {
                let then = command.map_or(Then::Nothing, |_| Then::Enable);
                go_on(ctx, command, Step::SaveKey(change, slot, then));
            }
            // Another key is made then, so that this one need not be kept.
            Err(ChangeError::Busy) => go_on(ctx, command, Step::MakeLater),
            Err(error) => done(ctx, command, Err(error.into())),
        },
        (Step::Import(wanted), result) if wanted == slot => {
            let saving = match result {
                Ok(keys) => change::identity(ctx, slot, keys).map_err(CommandError::from),
                Err(error) => Err(CommandError::Key(error)),
            };
            match saving {
                Ok(change) => go_on(ctx, command, Step::SaveKey(change, slot, Then::Nothing)),
                Err(error) => done(ctx, command, Err(error)),
            }
        }
        _ => {}
    }
}

/// The end of any change, also one that somebody else has asked for.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_changed(ctx: &mut Ctx<'_, '_>, id: ChangeId, result: Result<Applied, ChangeError>) {
    let Some(Open { command, step }) = ctx.m.roles.open else {
        return;
    };
    match step {
        Step::SaveKey(change, slot, then) if change == id => match (result, then) {
            (Err(error), _) => done(ctx, command, Err(error.into())),
            (Ok(_), Then::Enable) => enable(ctx, command),
            (Ok(_), Then::Nothing) => {
                introduce(ctx, slot);
                done(ctx, command, Ok(()));
            }
        },
        Step::SaveMode(change) if change == id => {
            done(ctx, command, result.map(|_| ()).map_err(CommandError::from));
        }
        Step::MakeLater => {
            if let Err(error) = make_key(ctx, command) {
                done(ctx, command, Err(error));
            }
        }
        Step::EnableLater => enable(ctx, command),
        _ => {}
    }
}

/// The key is saved, so the relay can be turned on.
fn enable(ctx: &mut Ctx<'_, '_>, command: Option<CommandId>) {
    match save_mode(ctx, true) {
        Ok(change) => go_on(ctx, command, Step::SaveMode(change)),
        Err(ChangeError::Busy) => go_on(ctx, command, Step::EnableLater),
        Err(error) => done(ctx, command, Err(error.into())),
    }
}

fn done(ctx: &mut Ctx<'_, '_>, command: Option<CommandId>, result: Result<(), CommandError>) {
    ctx.m.roles.open = None;
    #[cfg(test)]
    tests::ended(command, &result);
    match command {
        Some(id) => hook!(ctx, FEW_ACTIONS, command::on_done(id, result)),
        None if result.is_err() => ctx.m.roles.make_key = Some(ctx.now + RETRY),
        None => {}
    }
}

#[cfg(test)]
mod tests;
