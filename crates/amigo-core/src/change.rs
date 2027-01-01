//! Checked changes of the configuration: check, save, then use.
//!
//! [`Config`] is what a node is set to. Everybody can read it, and only the functions here change
//! it:
//!
//! 1. The change is checked. If it is refused, nothing has happened.
//! 2. The new value is kept aside and saved. [`Core::record`](crate::core::Core::record) gives
//!    the new value, and everything else still the old one.
//! 3. Once it is saved, it takes effect. If the save fails, it is dropped. Only the end of a trial
//!    with [`revert_trial`] takes effect then too.
//! 4. `command::on_changed`, `trial::on_changed` and `roles::on_changed` get the result with the
//!    [`ChangeId`] that the function here has returned. Each ignores those that are not its own.
//!
//! One change can be open at a time, for the whole node. Another is [`ChangeError::Busy`].
//!
//! Changes of the region table with [`region`] are the exception. As in MeshCore, they have an
//! effect at once, and are lost at the next start unless [`save_regions`] follows.

use amigo_proto::{NodeHash, SharedSecret};
use amigo_radio::{Duration, RadioConfig};

use crate::command::region::RegionTable;
use crate::config::{BootState, StartKind};
use crate::core::{Ctx, FEW_ACTIONS, hook, settings_changed};
use crate::crypto::channel_hash;
use crate::event::{
    Action, Area, ChangeError, ChannelEdit, Edit, EditDone, IdentityRecord, Note, PersistClass,
    PersistError, RecordKey, RecordRef, RegionEdit, RegionError,
};
use crate::region::{OldDefault, Regions, RegionsMut};
use crate::settings::{
    Applied, RadioValues, SettingKey, Settings, SettingsChange, SettingsError, Trial, TrialPhase,
};
use crate::tables::{Channels, Clients, Contacts};
use crate::types::{
    ChangeId, ChannelId, ChannelKeyLen, ChannelRow, EditToken, EpochSecs, IdentityKeys,
    IdentitySlot, Link, Origin, PersistOwner, PersistToken, RegionChoice, RegionId, RegionMeta,
    RegionRow, ShortStr, TrialKind,
};
use crate::{command, roles, trial};

/// The most actions at the end of a change: the radio, two areas, the answer to the application
/// and the save of [`Settings::discovery_modified`]. Then `trial::on_begin`, and `on_changed` of
/// three modules.
pub(crate) const CHANGE_ACTIONS: usize = 5 + 4 * FEW_ACTIONS;
/// The most of [`announce`].
pub(crate) const ANNOUNCE_ACTIONS: usize = 2;

// ---- What a node is set to ----

/// Settings, identities, regions and channels, as they are in use.
#[derive(Debug)]
pub struct Config<'r> {
    settings: Settings,
    radio: RadioInUse,
    ids: Identities,
    region_rows: &'r mut [Option<RegionRow>],
    region_meta: &'r mut RegionMeta,
    channels: Channels<'r>,
    random: bool,
    open: Option<Open>,
    /// What the radio was told last.
    announced: Option<RadioConfig>,
    keys_clash: bool,
}

/// [`Settings::radio`] is for the next start, so it can differ from this.
#[derive(Debug)]
struct RadioInUse {
    values: RadioValues,
    /// False while they are on trial.
    confirmed: bool,
    /// Instead of `values`, until it is taken back.
    temporary: Option<RadioValues>,
}

impl RadioInUse {
    /// New values are on trial only after that is saved. So a trial that is armed, or that a
    /// restart has ended, starts with the old ones.
    fn at_start(settings: &Settings, start: StartKind) -> Self {
        let on_trial = settings
            .radio_trial
            .filter(|trial| trial.new == settings.radio);
        let (values, confirmed) = match on_trial {
            Some(trial) if trial.phase == TrialPhase::Running && start == StartKind::Wake => {
                (trial.new, false)
            }
            Some(trial) => (trial.old, true),
            None => (settings.radio, true),
        };
        Self {
            values,
            confirmed,
            temporary: None,
        }
    }
}

impl<'r> Config<'r> {
    pub(crate) fn new(
        boot: BootState,
        region_rows: &'r mut [Option<RegionRow>],
        region_meta: &'r mut RegionMeta,
        channels: Channels<'r>,
    ) -> Self {
        let mut keys = boot.keys;
        let [endpoint, relay] = &mut keys;
        let first = |keys: &Option<IdentityKeys>| keys.as_ref().map(|keys| keys.public.node_hash());
        let keys_clash = first(endpoint).is_some() && first(endpoint) == first(relay);
        if keys_clash {
            *relay = None;
        }
        Self {
            radio: RadioInUse::at_start(&boot.settings, boot.start),
            settings: boot.settings,
            ids: Identities {
                keys,
                created: boot.keys_created,
                pair: None,
            },
            region_rows,
            region_meta,
            channels,
            random: boot.random,
            open: None,
            announced: None,
            keys_clash,
        }
    }

    pub const fn settings(&self) -> &Settings {
        &self.settings
    }

    pub const fn ids(&self) -> &Identities {
        &self.ids
    }

    pub const fn regions(&self) -> Regions<'_> {
        Regions::new(self.region_rows, self.region_meta)
    }

    pub const fn channels(&self) -> &Channels<'r> {
        &self.channels
    }

    /// What the radio uses now. Calculate all times from this, and not from
    /// [`Settings::radio`], which is for the next start.
    pub fn radio(&self) -> RadioValues {
        self.radio.temporary.unwrap_or(self.radio.values)
    }

    /// Whether [`set_temporary_radio`] is in force. Nothing that arrives then confirms a trial.
    pub const fn is_radio_temporary(&self) -> bool {
        self.radio.temporary.is_some()
    }

    /// False while the values in use are on trial. [`Settings::radio_trial`] does not show that,
    /// if the radio was changed again since.
    pub const fn is_radio_confirmed(&self) -> bool {
        self.radio.confirmed
    }

    /// Whether the random numbers come from real noise. If not, no keys are created and nothing
    /// is sent.
    pub const fn has_random(&self) -> bool {
        self.random
    }

    /// Whether a change is being saved.
    pub const fn is_busy(&self) -> bool {
        self.open.is_some()
    }

    pub const fn set_pair_secret(&mut self, secret: SharedSecret) {
        self.ids.pair = Some(secret);
    }

    /// A change that is being saved keeps this, because it takes the rules of the settings in use.
    pub(crate) const fn confirm_image(&mut self) {
        self.settings.rules.image_confirmed = true;
    }

    /// `None` without a frequency. Then the radio stays off.
    fn radio_config(&self) -> Option<RadioConfig> {
        let RadioValues { frequency, lora } = self.radio();
        let settings = &self.settings;
        let interval = Duration::from_secs(4 * u64::from(settings.agc_reset_interval));
        Some(RadioConfig {
            frequency: frequency?,
            lora,
            power: settings.tx_power,
            cad: settings.cad,
            int_thresh: settings.interference_threshold,
            rx_boosted: settings.rx_boosted_gain,
            fem_rx_gain: settings.fem_rx_gain,
            recalibrate_every: (interval > Duration::ZERO).then_some(interval),
        })
    }

    fn new_radio_config(&self) -> Option<RadioConfig> {
        let config = self.radio_config();
        config.filter(|_| config != self.announced)
    }

    /// Whether [`announce`] has something to say.
    pub(crate) fn is_due(&self) -> bool {
        self.keys_clash || self.new_radio_config().is_some()
    }

    /// What to save: the new value, if it is part of the open change.
    pub(crate) fn record(&self, key: RecordKey) -> RecordRef<'_> {
        let new = self.open.as_ref().map(|open| &open.new);
        let settings = match new {
            Some(New::Settings {
                record, settings, ..
            }) if *record == key => settings,
            _ => &self.settings,
        };
        match key {
            RecordKey::Identity(slot) => RecordRef::Identity(match new {
                Some(New::Identity {
                    slot: changed,
                    keys,
                    created,
                }) if *changed == slot => Some(IdentityRecord {
                    keys,
                    created: *created,
                }),
                _ => self.ids.record(slot),
            }),
            RecordKey::Access => RecordRef::Access(&settings.access),
            RecordKey::Regions => RecordRef::Regions {
                meta: match new {
                    Some(New::Regions { meta, .. }) => meta,
                    _ => self.region_meta,
                },
                rows: self.region_rows,
            },
            RecordKey::Channels => RecordRef::Channels {
                rows: self.channels.values(),
                changed: match new {
                    Some(New::Channel { id, channel }) => Some((*id, channel.as_ref())),
                    _ => None,
                },
            },
            _ => RecordRef::Settings(settings),
        }
    }
}

/// The key pairs of our identities.
#[derive(Debug)]
pub struct Identities {
    keys: [Option<IdentityKeys>; 2],
    created: [EpochSecs; 2],
    /// The secret that the two share.
    pair: Option<SharedSecret>,
}

impl Identities {
    /// `None` if the node does not have this identity, or no key for it.
    pub const fn get(&self, slot: IdentitySlot) -> Option<&IdentityKeys> {
        let [endpoint, relay] = &self.keys;
        match slot {
            IdentitySlot::Endpoint => endpoint.as_ref(),
            IdentitySlot::Relay => relay.as_ref(),
        }
    }

    /// The identity whose key starts with this byte. Never both.
    pub fn find(&self, hash: NodeHash) -> Option<IdentitySlot> {
        let mut slots = IdentitySlot::ALL.into_iter();
        slots.find(|slot| {
            let keys = self.get(*slot);
            keys.is_some_and(|keys| keys.public.node_hash() == hash)
        })
    }

    /// The secret that our two identities share. `None` until it is calculated.
    pub const fn pair_secret(&self) -> Option<&SharedSecret> {
        self.pair.as_ref()
    }

    fn record(&self, slot: IdentitySlot) -> Option<IdentityRecord<'_>> {
        let [endpoint, relay] = self.created;
        Some(IdentityRecord {
            keys: self.get(slot)?,
            created: match slot {
                IdentitySlot::Endpoint => endpoint,
                IdentitySlot::Relay => relay,
            },
        })
    }

    fn replace(&mut self, slot: IdentitySlot, keys: IdentityKeys, created: EpochSecs) {
        let [endpoint, relay] = &mut self.keys;
        let [endpoint_created, relay_created] = &mut self.created;
        let (to, to_created) = match slot {
            IdentitySlot::Endpoint => (endpoint, endpoint_created),
            IdentitySlot::Relay => (relay, relay_created),
        };
        (*to, *to_created) = (Some(keys), created);
        self.pair = None;
    }
}

// ---- The open change ----

/// A change that is being saved.
#[derive(Debug)]
struct Open {
    id: ChangeId,
    /// If the application has asked for it.
    edit: Option<EditToken>,
    new: New,
    applied: Applied,
    /// A trial begins with it, or begins again.
    begins: Option<TrialKind>,
    /// It goes back to a confirmed value, so it is used even if it cannot be saved.
    reverts: bool,
}

#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "there is one of these, and no heap to put the settings on"
)]
enum New {
    Settings {
        /// Of the two that the settings are saved in.
        record: RecordKey,
        settings: Settings,
        radio: NewRadio,
    },
    Identity {
        slot: IdentitySlot,
        keys: IdentityKeys,
        created: EpochSecs,
    },
    Channel {
        id: ChannelId,
        channel: Option<ChannelRow>,
    },
    Regions {
        /// That in use, with the new default and its trial. Changes of the table that are made
        /// during the save are in both.
        meta: RegionMeta,
    },
}

/// What happens to the radio values in use, which most changes of the settings leave alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NewRadio {
    Same,
    /// Use the new settings, on trial.
    Try,
    /// Use the new settings. They are confirmed.
    Revert,
    /// Those in use are good.
    Confirm,
}

fn open(
    ctx: &mut Ctx<'_, '_>,
    record: RecordKey,
    new: New,
    applied: Applied,
    begins: Option<TrialKind>,
) -> ChangeId {
    let token = ctx.persist(PersistOwner::Change, record, PersistClass::Critical);
    let id = ChangeId(token.number);
    ctx.cfg.open = Some(Open {
        id,
        edit: None,
        new,
        applied,
        begins,
        reverts: false,
    });
    id
}

const fn check_free(ctx: &Ctx<'_, '_>) -> Result<(), ChangeError> {
    if ctx.cfg.is_busy() {
        Err(ChangeError::Busy)
    } else {
        Ok(())
    }
}

/// Changes a group of settings that belong to the same record.
pub fn settings(
    ctx: &mut Ctx<'_, '_>,
    change: SettingsChange<'_>,
    origin: Origin,
) -> Result<ChangeId, ChangeError> {
    check_free(ctx)?;
    let mut settings = ctx.cfg.settings.clone();
    let applied = settings.apply(change, origin)?;
    let keys = || change.0.iter().map(|setting| setting.key());
    let record = keys()
        .next()
        .map_or(RecordKey::Settings, SettingKey::record);
    // A new radio trial waits for the next start.
    let tries_power =
        settings.power_trial.is_some() && keys().any(|key| key == SettingKey::TxPower);
    let new = New::Settings {
        record,
        settings,
        radio: NewRadio::Same,
    };
    let begins = tries_power.then_some(TrialKind::Power);
    Ok(open(ctx, record, new, applied, begins))
}

/// Fills or empties a channel's row.
pub fn channel(ctx: &mut Ctx<'_, '_>, edit: ChannelEdit<'_>) -> Result<ChangeId, ChangeError> {
    check_free(ctx)?;
    let channels = &ctx.cfg.channels;
    let (id, channel) = match edit {
        ChannelEdit::Set {
            row,
            name,
            secret,
            key_len,
        } => {
            let name = ShortStr::new(name).filter(|name| !name.is_empty());
            let name = name.ok_or(ChangeError::BadChannelName)?;
            let id = match row {
                Some(id) => id,
                None => channels.free().ok_or(ChangeError::ChannelsFull)?,
            };
            if usize::from(id.0) >= channels.values().len() {
                return Err(ChangeError::UnknownChannel);
            }
            (id, Some(channel_row(name, secret, key_len)))
        }
        ChannelEdit::Remove(id) => {
            channels.get(id).ok_or(ChangeError::UnknownChannel)?;
            (id, None)
        }
    };
    let new = New::Channel { id, channel };
    Ok(open(ctx, RecordKey::Channels, new, Applied::Now, None))
}

pub(crate) fn channel_row(
    name: ShortStr<32>,
    secret: &SharedSecret,
    key_len: ChannelKeyLen,
) -> ChannelRow {
    let mut secret = secret.clone();
    if key_len == ChannelKeyLen::Bytes16 {
        secret.0.iter_mut().skip(16).for_each(|byte| *byte = 0);
    }
    ChannelRow {
        hash: channel_hash(&secret),
        secret,
        key_len,
        name,
    }
}

/// Gives an identity a key pair, or another one. The caller checks first that the node can have
/// this identity, and with [`may_handle_private_key`](crate::settings::may_handle_private_key)
/// whether somebody may choose the key.
pub fn identity(
    ctx: &mut Ctx<'_, '_>,
    slot: IdentitySlot,
    keys: IdentityKeys,
) -> Result<ChangeId, ChangeError> {
    check_free(ctx)?;
    let other = match slot {
        IdentitySlot::Endpoint => IdentitySlot::Relay,
        IdentitySlot::Relay => IdentitySlot::Endpoint,
    };
    if ctx.cfg.ids.find(keys.public.node_hash()) == Some(other) {
        return Err(ChangeError::KeyClash(other));
    }
    let new = New::Identity {
        slot,
        keys,
        created: ctx.time.calendar(ctx.now),
    };
    let record = RecordKey::Identity(slot);
    Ok(open(ctx, record, new, Applied::Now, None))
}

/// Changes the region table in memory, at once. Nobody is told, as nothing is kept yet.
pub fn region(ctx: &mut Ctx<'_, '_>, edit: RegionEdit<'_>) -> Result<(), RegionError> {
    let cfg = &mut *ctx.cfg;
    // The default that is being saved must still name a region of the table afterwards.
    let saving = match &mut cfg.open {
        Some(Open {
            new: New::Regions { meta },
            ..
        }) => Some(meta),
        _ => None,
    };
    let Some(saving) = saving else {
        return RegionsMut::new(cfg.region_rows, cfg.region_meta).apply(edit);
    };
    let old = Regions::new(cfg.region_rows, cfg.region_meta);
    let moved = match edit {
        RegionEdit::Replace(new, OldDefault::Keep) => {
            let keep = |id: Option<RegionId>| match id {
                Some(id) => old.find_in(id, new).map(Some).ok_or(RegionError::NotFound),
                None => Ok(None),
            };
            let trial = saving.trial.map(|trial| -> Result<_, RegionError> {
                Ok(Trial {
                    old: keep(trial.old)?,
                    new: keep(trial.new)?,
                    ..trial
                })
            });
            (keep(saving.default)?, trial.transpose()?)
        }
        RegionEdit::Replace(_, OldDefault::Reset) => (None, None),
        RegionEdit::Remove(gone) => (
            saving.default.filter(|id| *id != gone),
            saving
                .trial
                .filter(|trial| trial.old != Some(gone) && trial.new != Some(gone)),
        ),
        _ => (saving.default, saving.trial),
    };
    RegionsMut::new(cfg.region_rows, cfg.region_meta).apply(edit)?;
    let (default, trial) = moved;
    *saving = RegionMeta {
        default,
        trial,
        ..*cfg.region_meta
    };
    Ok(())
}

/// Lets [`RegionCommand::run`](crate::command::RegionCommand::run) work on the node's table.
impl RegionTable for Ctx<'_, '_> {
    fn regions(&self) -> Regions<'_> {
        self.cfg.regions()
    }

    fn edit(&mut self, edit: RegionEdit<'_>) -> Result<(), RegionError> {
        region(self, edit)
    }
}

/// Saves the region table as it is now, and the default region with it. `default` is the new one.
/// `None` and [`RegionChoice::Default`] leave it as it is.
///
/// Over the mesh, a new default is on trial. If the save fails, the table stays as it is, unsaved,
/// with the default from before.
pub fn save_regions(
    ctx: &mut Ctx<'_, '_>,
    default: Option<RegionChoice>,
    origin: Origin,
) -> Result<ChangeId, ChangeError> {
    check_free(ctx)?;
    let mut meta = *ctx.cfg.region_meta;
    let (mut applied, mut begins) = (Applied::Now, None);
    if let Some(choice @ (RegionChoice::None | RegionChoice::Named(_))) = default {
        let new = match choice {
            RegionChoice::Named(id) => Some(id).filter(|id| *id != RegionId::WILDCARD),
            _ => None,
        };
        if new.is_some_and(|id| ctx.cfg.regions().get(id).is_none()) {
            return Err(ChangeError::UnknownRegion);
        }
        // A second change goes back to the same value as the first would.
        let old = meta.trial.map_or(meta.default, |trial| trial.old);
        meta.default = new;
        meta.trial = None;
        if origin.is_remote() && new != old {
            meta.trial = Some(Trial {
                old,
                new,
                phase: TrialPhase::Running,
            });
            (applied, begins) = (Applied::Trial, Some(TrialKind::DefaultRegion));
        }
    }
    let new = New::Regions { meta };
    Ok(open(ctx, RecordKey::Regions, new, applied, begins))
}

// ---- Trials ----

/// Starts to use radio settings that were set over the mesh before this start, once it is saved
/// that they are on trial. So a node that fails with them finds the old ones at its next start.
/// Not to be called for a trial that was armed since this start.
pub fn begin_radio_trial(ctx: &mut Ctx<'_, '_>) -> Result<ChangeId, ChangeError> {
    check_free(ctx)?;
    let mut settings = ctx.cfg.settings.clone();
    match &mut settings.radio_trial {
        Some(trial) if trial.phase == TrialPhase::Armed => trial.phase = TrialPhase::Running,
        _ => return Err(ChangeError::NoTrial),
    }
    let begins = Some(TrialKind::Radio);
    Ok(save_trial(
        ctx,
        settings,
        NewRadio::Try,
        Applied::Trial,
        begins,
    ))
}

/// Keeps what is on trial.
///
/// For the radio, that is what it uses now. If it has been set again since and waits for the next
/// start, then that is tried later, and ends with what is confirmed here.
pub fn confirm_trial(ctx: &mut Ctx<'_, '_>, kind: TrialKind) -> Result<ChangeId, ChangeError> {
    check_free(ctx)?;
    let mut settings = ctx.cfg.settings.clone();
    let radio = match kind {
        TrialKind::Radio => {
            let in_use = &ctx.cfg.radio;
            settings.radio_trial = match settings.radio_trial {
                Some(trial) if trial.phase == TrialPhase::Armed && !in_use.confirmed => {
                    let old = in_use.values;
                    Some(Trial { old, ..trial }).filter(|trial| trial.new != old)
                }
                None if in_use.confirmed => return Err(ChangeError::NoTrial),
                _ => None,
            };
            NewRadio::Confirm
        }
        TrialKind::Power => {
            settings.power_trial.take().ok_or(ChangeError::NoTrial)?;
            NewRadio::Same
        }
        TrialKind::DefaultRegion => {
            let mut meta = *ctx.cfg.region_meta;
            meta.trial.take().ok_or(ChangeError::NoTrial)?;
            let new = New::Regions { meta };
            return Ok(open(ctx, RecordKey::Regions, new, Applied::Now, None));
        }
    };
    Ok(save_trial(ctx, settings, radio, Applied::Now, None))
}

/// Goes back to the last confirmed value, unless another has been set since. The radio changes
/// without a restart.
///
/// The old value was in use before, so it is not checked again.
///
/// It is used even if the save fails, which is reported like any other failure. Otherwise a node
/// whose flash is broken would stay on radio settings with which nobody reaches it. What is
/// saved still says that there is a trial, so the next start goes back again.
pub fn revert_trial(ctx: &mut Ctx<'_, '_>, kind: TrialKind) -> Result<ChangeId, ChangeError> {
    let id = save_old_value(ctx, kind)?;
    if let Some(open) = &mut ctx.cfg.open {
        open.reverts = true;
    }
    Ok(id)
}

fn save_old_value(ctx: &mut Ctx<'_, '_>, kind: TrialKind) -> Result<ChangeId, ChangeError> {
    check_free(ctx)?;
    let mut settings = ctx.cfg.settings.clone();
    let radio = match kind {
        TrialKind::Radio => {
            match settings.radio_trial.take() {
                Some(trial) if settings.radio == trial.new => settings.radio = trial.old,
                None if ctx.cfg.radio.confirmed => return Err(ChangeError::NoTrial),
                _ => {}
            }
            NewRadio::Revert
        }
        TrialKind::Power => {
            let trial = settings.power_trial.take().ok_or(ChangeError::NoTrial)?;
            if settings.tx_power == trial.new {
                settings.tx_power = trial.old;
            }
            NewRadio::Same
        }
        TrialKind::DefaultRegion => {
            let mut meta = *ctx.cfg.region_meta;
            let trial = meta.trial.take().ok_or(ChangeError::NoTrial)?;
            if meta.default == trial.new {
                meta.default = trial.old;
            }
            let new = New::Regions { meta };
            return Ok(open(ctx, RecordKey::Regions, new, Applied::Now, None));
        }
    };
    Ok(save_trial(ctx, settings, radio, Applied::Now, None))
}

fn save_trial(
    ctx: &mut Ctx<'_, '_>,
    settings: Settings,
    radio: NewRadio,
    applied: Applied,
    begins: Option<TrialKind>,
) -> ChangeId {
    let record = RecordKey::Settings;
    let new = New::Settings {
        record,
        settings,
        radio,
    };
    open(ctx, record, new, applied, begins)
}

/// Uses other radio values at once, without saving them, or with `None` those from before again.
/// At most two actions.
///
/// The ones from before are those that were in use, and not [`Settings::radio`]. In MeshCore, new
/// settings that wait for a restart would begin here.
pub fn set_temporary_radio(
    ctx: &mut Ctx<'_, '_>,
    values: Option<RadioValues>,
) -> Result<(), SettingsError> {
    if let Some(values) = values {
        let (min, max) = ctx.cfg.settings.frequency_range();
        let in_range = |frequency| (min..=max).contains(&frequency);
        if !values.frequency.is_some_and(in_range) || !values.lora.is_valid() {
            return Err(SettingsError::OutOfRange(SettingKey::Radio));
        }
    }
    ctx.cfg.radio.temporary = values;
    if configure(ctx) {
        ctx.changed(Area::Radio);
        settings_changed(ctx, Area::Radio);
    }
    Ok(())
}

// ---- The end of a change ----

/// A change by the application. It gets one answer.
pub(crate) fn on_edit(ctx: &mut Ctx<'_, '_>, token: EditToken, edit: Edit<'_>) {
    let result = match edit {
        Edit::Settings(change) => settings(ctx, change, Origin::Application),
        Edit::Channel(edit) => channel(ctx, edit),
    };
    match (result, &mut ctx.cfg.open) {
        (Ok(_), Some(open)) => open.edit = Some(token),
        (Ok(_), None) => {}
        (Err(error), _) => ctx.out.push(Action::Edited {
            token,
            result: Err(error),
        }),
    }
}

pub(crate) fn on_persisted(
    ctx: &mut Ctx<'_, '_>,
    token: PersistToken,
    result: Result<(), PersistError>,
) {
    let id = ChangeId(token.number);
    let Some(open) = ctx.cfg.open.take_if(|open| open.id == id) else {
        // `discovery_modified`. Storage tries again by itself.
        return;
    };
    let record = match &open.new {
        New::Settings { record, .. } => *record,
        New::Identity { slot, .. } => RecordKey::Identity(*slot),
        New::Channel { .. } => RecordKey::Channels,
        New::Regions { .. } => RecordKey::Regions,
    };
    let result = result.map_err(ChangeError::Save);
    if result.is_err() {
        ctx.out.push(Action::Note(Note::SaveFailed(record)));
    }
    let in_use = result.is_ok() || open.reverts;
    let area = in_use.then(|| take_effect(ctx, open.new));
    if let Some(token) = open.edit {
        let done = match area {
            Some((_, Some(channel))) => EditDone::Channel(channel),
            _ => EditDone::Settings(open.applied),
        };
        let result = result.map(|()| done);
        ctx.out.push(Action::Edited { token, result });
    }
    if let Some((area, _)) = area {
        settings_changed(ctx, area);
        if let Some(kind) = open.begins {
            hook!(ctx, FEW_ACTIONS, trial::on_begin(kind));
        }
    }
    let result = result.map(|()| open.applied);
    hook!(ctx, FEW_ACTIONS, command::on_changed(id, result));
    hook!(ctx, FEW_ACTIONS, trial::on_changed(id, result));
    hook!(ctx, FEW_ACTIONS, roles::on_changed(id, result));
}

/// Puts a saved value in use. Returns what has changed, and the channel if it was one.
fn take_effect(ctx: &mut Ctx<'_, '_>, new: New) -> (Area, Option<ChannelId>) {
    let (area, channel) = match new {
        New::Settings {
            mut settings,
            radio,
            ..
        } => {
            // The firmware can have been confirmed during the save.
            settings.rules = ctx.cfg.settings.rules;
            ctx.cfg.settings = settings;
            let (new, in_use) = (ctx.cfg.settings.radio, &mut ctx.cfg.radio);
            match radio {
                NewRadio::Same => {}
                NewRadio::Try => (in_use.values, in_use.confirmed) = (new, false),
                NewRadio::Revert => (in_use.values, in_use.confirmed) = (new, true),
                NewRadio::Confirm => in_use.confirmed = true,
            }
            (Area::Settings, None)
        }
        New::Identity {
            slot,
            keys,
            created,
        } => {
            ctx.cfg.ids.replace(slot, keys, created);
            forget_secrets(ctx.contacts, ctx.clients, slot);
            (Area::Identity, None)
        }
        New::Channel { id, channel } => {
            ctx.cfg.channels.set(id, channel);
            (Area::Channels, Some(id))
        }
        New::Regions { meta } => {
            *ctx.cfg.region_meta = meta;
            // It is in another record, so it cannot be saved together with the regions. If it is
            // lost, a search for nodes that have changed misses this one.
            ctx.cfg.settings.discovery_modified = ctx.time.calendar(ctx.now);
            let record = RecordKey::Settings;
            ctx.persist(PersistOwner::Change, record, PersistClass::Prompt);
            (Area::Regions, None)
        }
    };
    ctx.changed(area);
    if configure(ctx) {
        ctx.changed(Area::Radio);
    }
    (area, channel)
}

/// Secrets that were shared with the old key. They are calculated again when they are needed.
fn forget_secrets(contacts: &mut Contacts<'_>, clients: &mut Clients<'_>, slot: IdentitySlot) {
    for row in 0..=u8::MAX {
        let client = clients.in_row(crate::ClientRow(row));
        if let Some(client) = client.and_then(|id| clients.get_mut(id))
            && client.identity == slot
        {
            client.secret = None;
        }
        // Only the endpoint has contacts.
        let contact = contacts.in_row(crate::ContactRow(row));
        if slot == IdentitySlot::Endpoint
            && let Some(contact) = contact.and_then(|id| contacts.get_mut(id))
        {
            contact.secret = None;
        }
    }
}

/// Tells the radio if its configuration is another one. Returns whether it did.
fn configure(ctx: &mut Ctx<'_, '_>) -> bool {
    let Some(config) = ctx.cfg.new_radio_config() else {
        return false;
    };
    ctx.cfg.announced = Some(config);
    ctx.out.push(Action::Configure {
        link: Link::LORA,
        config,
    });
    true
}

/// What nobody was told at the start: the first configuration of the radio, and that only one of
/// two keys can be used.
pub(crate) fn announce(ctx: &mut Ctx<'_, '_>) {
    configure(ctx);
    if ctx.cfg.keys_clash {
        ctx.cfg.keys_clash = false;
        ctx.out.push(Action::Note(Note::KeysClash));
    }
}

#[cfg(test)]
mod tests;
