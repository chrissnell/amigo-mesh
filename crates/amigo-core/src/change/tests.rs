extern crate std;

use std::vec::Vec;

use amigo_proto::PublicKey;
use amigo_radio::{Dbm, Hertz};

use super::*;
use crate::core::tests::{Node, RADIO, boot, take_calls};
use crate::event::Event;
use crate::settings::SettingOf;
use crate::types::{AdvertTimers, ClientId, SleepSnapshot, TrialSnapshot};

const ADMIN: Origin = Origin::StockAdmin {
    client: ClientId::new(0, 0),
    identity: IdentitySlot::Relay,
};
const KEY: SharedSecret = SharedSecret([5; 32]);
const OTHER_RADIO: RadioValues = RadioValues {
    frequency: Some(Hertz(915_000_000)),
    ..RADIO
};

fn set(node: &mut Node, setting: SettingOf<&str>, origin: Origin) -> Saving {
    let (id, actions) = node.with(|ctx| settings(ctx, SettingsChange(&[setting]), origin));
    Saving::of(id.unwrap(), &actions)
}

/// An open change.
struct Saving {
    token: PersistToken,
    key: RecordKey,
}

impl Saving {
    fn of(id: ChangeId, actions: &[Action]) -> Self {
        let [
            Action::Persist {
                token,
                key,
                class: PersistClass::Critical,
            },
        ] = *actions
        else {
            panic!("{actions:?}");
        };
        assert_eq!(id.0, token.number);
        Self { token, key }
    }

    fn ends(&self, node: &mut Node, result: Result<(), PersistError>) -> Vec<Action> {
        let token = self.token;
        node.handle(Event::Persisted { token, result })
    }

    fn succeeds(&self, node: &mut Node) -> Vec<Action> {
        self.ends(node, Ok(()))
    }

    fn fails(&self, node: &mut Node) {
        let actions = self.ends(node, Err(PersistError::Flash));
        assert_eq!(actions, [Action::Note(Note::SaveFailed(self.key))]);
    }
}

fn power(dbm: i16) -> SettingOf<&'static str> {
    SettingOf::TxPower(Dbm::from_whole(dbm))
}

fn saved_settings(node: &Node) -> Settings {
    match node.core.record(RecordKey::Settings) {
        RecordRef::Settings(settings) => settings.clone(),
        other => panic!("{other:?}"),
    }
}

fn saved_meta(node: &Node) -> RegionMeta {
    match node.core.record(RecordKey::Regions) {
        RecordRef::Regions { meta, .. } => *meta,
        other => panic!("{other:?}"),
    }
}

fn put(node: &mut Node, name: &str) -> RegionId {
    let parent = RegionId::WILDCARD;
    let (result, actions) = node.with(|ctx| region(ctx, RegionEdit::Put { name, parent }));
    assert_eq!((result, actions), (Ok(()), Vec::new()));
    node.core.region(name).unwrap()
}

fn save(node: &mut Node, default: Option<RegionChoice>, origin: Origin) -> Saving {
    let (id, actions) = node.with(|ctx| save_regions(ctx, default, origin));
    Saving::of(id.unwrap(), &actions)
}

fn trial(
    node: &mut Node,
    f: impl FnOnce(&mut Ctx<'_, '_>) -> Result<ChangeId, ChangeError>,
) -> Saving {
    let (id, actions) = node.with(f);
    Saving::of(id.unwrap(), &actions)
}

fn configured(actions: &[Action]) -> Option<RadioConfig> {
    actions.iter().find_map(|action| match action {
        Action::Configure { config, .. } => Some(*config),
        _ => None,
    })
}

#[test]
fn change_unused_until_saved() {
    let mut node = Node::new(boot());
    let change = set(&mut node, power(10), Origin::Usb);
    assert_eq!(change.key, RecordKey::Settings);
    assert_eq!(saved_settings(&node).tx_power, Dbm::from_whole(10));
    assert_eq!(node.core.settings().tx_power, Dbm::from_whole(22));
    take_calls();

    let actions = change.succeeds(&mut node);
    assert_eq!(node.core.settings().tx_power, Dbm::from_whole(10));
    assert_eq!(configured(&actions).unwrap().power, Dbm::from_whole(10));
    assert!(actions.contains(&Action::Changed(Area::Settings)));
    assert!(actions.contains(&Action::Changed(Area::Radio)));
    let calls = take_calls();
    let results = calls.iter().filter(|call| call.ends_with("on_changed"));
    assert_eq!(results.count(), 3);
    assert!(calls.contains(&"send::on_settings"));
    assert!(!calls.contains(&"trial::on_begin"));
}

#[test]
fn failed_save_keeps_old_value() {
    let mut node = Node::new(boot());
    let before = node.core.settings().clone();
    let change = set(&mut node, power(10), Origin::Usb);
    take_calls();
    change.fails(&mut node);
    assert_eq!(*node.core.settings(), before);
    assert_eq!(saved_settings(&node), before);
    let calls = take_calls();
    assert!(calls.contains(&"command::on_changed"));
    assert!(!calls.iter().any(|call| call.ends_with("on_settings")));
    // The next one is free to go.
    set(&mut node, power(11), Origin::Usb).succeeds(&mut node);
    assert_eq!(node.core.settings().tx_power, Dbm::from_whole(11));
}

#[test]
fn refused_change_saves_nothing() {
    let mut node = Node::new(boot());
    let (result, actions) =
        node.with(|ctx| settings(ctx, SettingsChange(&[power(99)]), Origin::Usb));
    let error = SettingsError::OutOfRange(SettingKey::TxPower);
    assert_eq!(result, Err(ChangeError::Settings(error)));
    assert_eq!(actions, []);
    assert!(!node.cfg().is_busy());
}

#[test]
fn second_change_is_busy() {
    let mut node = Node::new(boot());
    let first = set(&mut node, power(10), Origin::Usb);
    let busy = |node: &mut Node, f: &dyn Fn(&mut Ctx<'_, '_>) -> Result<ChangeId, ChangeError>| {
        assert_eq!(node.with(f), (Err(ChangeError::Busy), Vec::new()));
    };
    busy(&mut node, &|ctx| {
        settings(ctx, SettingsChange(&[power(9)]), Origin::Usb)
    });
    busy(&mut node, &|ctx| {
        channel(ctx, ChannelEdit::Remove(ChannelId(0)))
    });
    busy(&mut node, &|ctx| {
        identity(ctx, IdentitySlot::Relay, keys(9))
    });
    busy(&mut node, &|ctx| save_regions(ctx, None, Origin::Usb));
    busy(&mut node, &|ctx| confirm_trial(ctx, TrialKind::Power));
    busy(&mut node, &|ctx| revert_trial(ctx, TrialKind::Power));
    first.succeeds(&mut node);
    assert_eq!(node.core.settings().tx_power, Dbm::from_whole(10));
}

#[test]
fn old_result_ends_no_other_change() {
    let mut node = Node::new(boot());
    let first = set(&mut node, power(10), Origin::Usb);
    first.succeeds(&mut node);
    let second = set(&mut node, power(11), Origin::Usb);
    assert_eq!(first.succeeds(&mut node), []);
    assert_eq!(node.core.settings().tx_power, Dbm::from_whole(10));
    second.succeeds(&mut node);
    assert_eq!(node.core.settings().tx_power, Dbm::from_whole(11));
}

#[test]
fn passwords_are_saved_in_their_own_record() {
    let mut node = Node::new(boot());
    let slot = IdentitySlot::Relay;
    let change = set(
        &mut node,
        SettingOf::AdminPassword(slot, "abc"),
        Origin::Usb,
    );
    assert_eq!(change.key, RecordKey::Access);
    let RecordRef::Access(access) = node.core.record(RecordKey::Access) else {
        panic!();
    };
    assert!(access.passwords[1].admin.is_some());
    assert!(saved_settings(&node).passwords(slot).admin.is_none());
    change.succeeds(&mut node);
    assert!(node.core.settings().passwords(slot).admin.is_some());
}

#[test]
fn image_confirmed_during_a_save_stays_confirmed() {
    let mut state = boot();
    state.settings.rules.image_confirmed = false;
    let mut node = Node::new(state);
    let change = set(&mut node, power(10), Origin::Usb);
    node.handle(Event::ImageConfirmed);
    change.succeeds(&mut node);
    assert!(node.core.settings().rules.image_confirmed);
}

#[test]
fn application_gets_one_answer() {
    let mut node = Node::new(boot());
    let token = EditToken(7);
    let [good, other, bad] = [5, 6, 99].map(|dbm| [power(dbm)]);
    let edit = |change| Event::Edit {
        token,
        edit: Edit::Settings(SettingsChange(change)),
    };
    let edited = |result| Action::Edited { token, result };
    let actions = node.handle(edit(&bad));
    let error = SettingsError::OutOfRange(SettingKey::TxPower);
    assert_eq!(actions, [edited(Err(ChangeError::Settings(error)))]);

    for (result, expected) in [
        (Ok(()), Ok(EditDone::Settings(Applied::Now))),
        (
            Err(PersistError::Full),
            Err(ChangeError::Save(PersistError::Full)),
        ),
    ] {
        let actions = node.handle(edit(&good));
        let [Action::Persist { token, .. }] = actions[..] else {
            panic!("{actions:?}");
        };
        assert_eq!(node.handle(edit(&other)), [edited(Err(ChangeError::Busy))]);
        let actions = node.handle(Event::Persisted { token, result });
        let answers = actions.iter().filter(|action| {
            let answer = matches!(action, Action::Edited { .. });
            answer && **action == edited(expected)
        });
        assert_eq!(answers.count(), 1, "{actions:?}");
    }
}

// ---- Channels and identities ----

fn add_channel(row: Option<ChannelId>, name: &str) -> ChannelEdit<'_> {
    ChannelEdit::Set {
        row,
        name,
        secret: &KEY,
        key_len: ChannelKeyLen::Bytes16,
    }
}

#[test]
fn channel_is_added_and_removed() {
    let mut node = Node::new(boot());
    let change = trial(&mut node, |ctx| channel(ctx, add_channel(None, "a")));
    let id = ChannelId(0);
    assert!(node.core.channel(id).is_none());
    let RecordRef::Channels { rows, changed } = node.core.record(RecordKey::Channels) else {
        panic!();
    };
    assert!(rows.iter().all(Option::is_none));
    assert!(matches!(changed, Some((ChannelId(0), Some(new))) if new.name.as_str() == "a"));
    change.succeeds(&mut node);
    let found = node.core.channel(id).unwrap();
    assert_eq!(found.secret.0[16..], [0; 16]);
    assert_eq!(found.hash, channel_hash(&found.secret));

    let change = trial(&mut node, |ctx| channel(ctx, ChannelEdit::Remove(id)));
    change.fails(&mut node);
    assert!(node.core.channel(id).is_some());
    let change = trial(&mut node, |ctx| channel(ctx, ChannelEdit::Remove(id)));
    change.succeeds(&mut node);
    assert!(node.core.channel(id).is_none());
}

#[test]
fn bad_channels_are_refused() {
    let mut node = Node::new(boot());
    let mut refused = |edit| node.with(|ctx| channel(ctx, edit)).0.unwrap_err();
    let long = "x".repeat(33);
    for name in ["", &long] {
        assert_eq!(
            refused(add_channel(None, name)),
            ChangeError::BadChannelName
        );
    }
    let unknown = ChangeError::UnknownChannel;
    assert_eq!(refused(add_channel(Some(ChannelId(4)), "a")), unknown);
    assert_eq!(refused(ChannelEdit::Remove(ChannelId(0))), unknown);
    for _ in 0..4 {
        trial(&mut node, |ctx| channel(ctx, add_channel(None, "a"))).succeeds(&mut node);
    }
    let (full, _) = node.with(|ctx| channel(ctx, add_channel(None, "a")));
    assert_eq!(full, Err(ChangeError::ChannelsFull));
}

fn keys(first: u8) -> IdentityKeys {
    let mut public = [first; 32];
    public[31] = 1;
    IdentityKeys {
        private: [first; 64],
        public: PublicKey(public),
    }
}

#[test]
fn new_key_is_unused_until_saved_and_forgets_old_secrets() {
    let mut state = boot();
    state.keys = [Some(keys(1)), Some(keys(2))];
    let mut node = Node::new(state);
    let ((contact, clients), _) = node.with(|ctx| {
        let (key, seen) = (PublicKey([8; 32]), EpochSecs(0));
        let contact = crate::ContactEntry::new(key, amigo_proto::NodeType::CHAT, seen);
        let contact = ctx.contacts.insert(contact).unwrap().slot();
        ctx.contacts.get_mut(contact).unwrap().secret = Some(KEY);
        let clients = IdentitySlot::ALL.map(|slot| {
            let client = ctx.clients.pin(slot, &key).unwrap().slot();
            ctx.clients.get_mut(client).unwrap().secret = Some(KEY);
            client
        });
        ctx.cfg.set_pair_secret(KEY);
        (contact, clients)
    });
    let slot = IdentitySlot::Endpoint;
    let change = trial(&mut node, |ctx| identity(ctx, slot, keys(3)));
    let public = |node: &Node| *node.cfg().ids().get(slot).unwrap().public();
    assert_eq!(public(&node), keys(1).public);
    let RecordRef::Identity(Some(record)) = node.core.record(change.key) else {
        panic!();
    };
    assert_eq!(record.keys.public, keys(3).public);
    change.succeeds(&mut node);
    assert_eq!(public(&node), keys(3).public);
    assert!(node.cfg().ids().pair_secret().is_none());
    node.with(|ctx| {
        assert_eq!(ctx.contacts.get(contact).unwrap().secret, None);
        let secrets = clients.map(|id| ctx.clients.get(id).unwrap().secret.clone());
        assert_eq!(secrets, [None, Some(KEY)]);
    });
}

#[test]
fn keys_that_start_alike_are_refused() {
    let mut state = boot();
    state.keys = [Some(keys(1)), None];
    let mut node = Node::new(state);
    let (result, _) = node.with(|ctx| identity(ctx, IdentitySlot::Relay, keys(1)));
    assert_eq!(result, Err(ChangeError::KeyClash(IdentitySlot::Endpoint)));
    // Its own old key does not matter.
    trial(&mut node, |ctx| {
        identity(ctx, IdentitySlot::Endpoint, keys(1))
    });
}

#[test]
fn of_two_stored_keys_that_start_alike_one_is_used() {
    let mut state = boot();
    state.keys = [Some(keys(1)), Some(keys(1))];
    let mut node = Node::just_started(state);
    let actions = node.handle(Event::Tick);
    assert!(actions.contains(&Action::Note(Note::KeysClash)));
    assert!(node.cfg().ids().get(IdentitySlot::Relay).is_none());
    assert_eq!(node.handle(Event::Tick), []);
}

// ---- Regions ----

#[test]
fn region_edit_is_ram_only() {
    let mut node = Node::new(boot());
    let id = put(&mut node, "europe");
    assert_eq!(node.cfg().regions().name(id), Some("europe"));
    // Through the trait that the commands use, too.
    let (result, actions) = node.with(|ctx| ctx.edit(RegionEdit::AllowFloods(id, false)));
    assert_eq!((result, actions), (Ok(()), Vec::new()));
    assert_eq!(node.cfg().regions().allows_floods(id), Some(false));
    assert!(!node.cfg().is_busy());

    let actions = save(&mut node, None, Origin::Usb).succeeds(&mut node);
    assert!(actions.contains(&Action::Changed(Area::Regions)));
    assert_ne!(node.core.settings().discovery_modified, EpochSecs(0));
}

#[test]
fn failed_region_save_keeps_edits() {
    let mut node = Node::new(boot());
    let id = put(&mut node, "europe");
    let default = Some(RegionChoice::Named(id));
    let change = save(&mut node, default, Origin::Usb);
    assert_eq!(saved_meta(&node).default, Some(id));
    assert_eq!(node.cfg().regions().meta().default, None);
    change.fails(&mut node);
    assert_eq!(node.core.region("europe"), Some(id));
    assert_eq!(saved_meta(&node).default, None);
    assert_eq!(node.core.settings().discovery_modified, EpochSecs(0));
}

#[test]
fn region_edits_go_on_during_a_save() {
    let mut node = Node::new(boot());
    let europe = put(&mut node, "europe");
    let change = save(&mut node, Some(RegionChoice::Named(europe)), ADMIN);
    put(&mut node, "asia");
    assert_eq!(saved_meta(&node).next_id, 3);
    assert_eq!(saved_meta(&node).default, Some(europe));
    let edit = RegionEdit::Remove(europe);
    assert_eq!(node.with(|ctx| region(ctx, edit)).0, Ok(()));
    assert_eq!(saved_meta(&node).default, None);
    assert_eq!(saved_meta(&node).trial, None);
    change.succeeds(&mut node);
    assert_eq!(node.cfg().regions().meta().default, None);
}

#[test]
fn replaced_table_keeps_the_default_that_is_being_saved() {
    let mut other = Node::new(boot());
    put(&mut other, "asia");
    put(&mut other, "europe");
    let (rows, _) = other.with(|ctx| ctx.cfg.region_rows.to_vec());
    let replace = |rows| RegionEdit::Replace(rows, OldDefault::Keep);

    let mut node = Node::new(boot());
    let old = put(&mut node, "europe");
    let change = save(&mut node, Some(RegionChoice::Named(old)), ADMIN);
    let (result, _) = node.with(|ctx| region(ctx, replace(&rows[..1])));
    assert_eq!(result, Err(RegionError::NotFound));
    assert_eq!(node.core.region("europe"), Some(old));
    let (result, _) = node.with(|ctx| region(ctx, replace(&rows)));
    assert_eq!(result, Ok(()));
    change.succeeds(&mut node);
    let new = node.core.region("europe");
    assert_ne!(new, Some(old));
    let meta = *node.cfg().regions().meta();
    assert_eq!(meta.default, new);
    assert_eq!(meta.trial.unwrap().new, new);
}

#[test]
fn default_region_over_the_mesh_is_on_trial() {
    let mut node = Node::new(boot());
    let [a, b] = ["a", "b"].map(|name| put(&mut node, name));
    let named = |id| Some(RegionChoice::Named(id));
    save(&mut node, named(a), Origin::Usb).succeeds(&mut node);
    let meta = |node: &Node| *node.cfg().regions().meta();
    assert_eq!(meta(&node).trial, None);

    take_calls();
    save(&mut node, named(b), ADMIN).succeeds(&mut node);
    assert!(take_calls().contains(&"trial::on_begin"));
    save(&mut node, Some(RegionChoice::None), ADMIN).succeeds(&mut node);
    let trial_now = meta(&node).trial.unwrap();
    assert_eq!((trial_now.old, trial_now.new), (Some(a), None));
    // Only a save of the table leaves the trial alone.
    save(&mut node, None, ADMIN).succeeds(&mut node);
    assert!(meta(&node).trial.is_some());

    let revert = |ctx: &mut Ctx<'_, '_>| revert_trial(ctx, TrialKind::DefaultRegion);
    trial(&mut node, revert).succeeds(&mut node);
    assert_eq!((meta(&node).default, meta(&node).trial), (Some(a), None));
    assert_eq!(node.with(revert).0, Err(ChangeError::NoTrial));

    save(&mut node, named(b), ADMIN).succeeds(&mut node);
    save(&mut node, named(a), ADMIN).succeeds(&mut node);
    assert_eq!(meta(&node).trial, None);
    let unknown = Some(RegionChoice::Named(RegionId(99)));
    let (result, _) = node.with(|ctx| save_regions(ctx, unknown, ADMIN));
    assert_eq!(result, Err(ChangeError::UnknownRegion));
}

// ---- Trials of settings ----

#[test]
fn trial_revert_retries_when_busy() {
    let mut node = Node::new(boot());
    take_calls();
    set(&mut node, power(5), ADMIN).succeeds(&mut node);
    assert!(take_calls().contains(&"trial::on_begin"));
    assert!(node.core.settings().power_trial.is_some());

    let other = set(&mut node, SettingOf::Cad(true), Origin::Usb);
    let revert = |ctx: &mut Ctx<'_, '_>| revert_trial(ctx, TrialKind::Power);
    assert_eq!(node.with(revert), (Err(ChangeError::Busy), Vec::new()));
    other.succeeds(&mut node);
    let again = trial(&mut node, revert);
    assert_eq!(node.core.settings().tx_power, Dbm::from_whole(5));
    let actions = again.succeeds(&mut node);
    assert_eq!(configured(&actions).unwrap().power, Dbm::from_whole(22));
    assert_eq!(node.core.settings().power_trial, None);
    assert!(node.core.settings().cad);
}

#[test]
fn confirmed_power_stays() {
    let mut node = Node::new(boot());
    set(&mut node, power(5), ADMIN).succeeds(&mut node);
    let confirm = |ctx: &mut Ctx<'_, '_>| confirm_trial(ctx, TrialKind::Power);
    trial(&mut node, confirm).succeeds(&mut node);
    assert_eq!(node.core.settings().tx_power, Dbm::from_whole(5));
    assert_eq!(node.with(confirm).0, Err(ChangeError::NoTrial));
}

/// A node with broken flash must not stay on radio settings that nobody has confirmed.
#[test]
fn revert_is_used_even_if_it_cannot_be_saved() {
    let mut node = restarted(StartKind::Reboot, TrialPhase::Armed);
    trial(&mut node, begin_radio_trial).succeeds(&mut node);
    set(&mut node, power(5), ADMIN).succeeds(&mut node);
    let region = put(&mut node, "a");
    let named = Some(RegionChoice::Named(region));
    save(&mut node, named, ADMIN).succeeds(&mut node);
    assert_eq!(node.cfg().radio(), OTHER_RADIO);

    for kind in [TrialKind::Radio, TrialKind::Power, TrialKind::DefaultRegion] {
        let change = trial(&mut node, |ctx| revert_trial(ctx, kind));
        take_calls();
        let actions = change.ends(&mut node, Err(PersistError::Flash));
        assert!(actions.contains(&Action::Note(Note::SaveFailed(change.key))));
        assert_eq!(
            configured(&actions).is_some(),
            kind != TrialKind::DefaultRegion
        );
        let calls = take_calls();
        assert!(calls.contains(&"send::on_settings"));
        assert!(calls.contains(&"trial::on_changed"));
        let (again, _) = node.with(|ctx| revert_trial(ctx, kind));
        assert_eq!(again, Err(ChangeError::NoTrial));
    }
    assert_eq!(node.cfg().radio(), RADIO);
    assert!(node.cfg().is_radio_confirmed());
    assert_eq!(node.core.settings().radio, RADIO);
    assert_eq!(node.core.settings().tx_power, Dbm::from_whole(22));
    assert_eq!(node.cfg().regions().meta().default, None);
    // The next save, whatever for, also ends the trials in the record.
    assert_eq!(saved_settings(&node).radio_trial, None);
}

#[test]
fn confirmation_that_cannot_be_saved_leaves_the_trial_open() {
    let mut node = Node::new(boot());
    set(&mut node, power(5), ADMIN).succeeds(&mut node);
    trial(&mut node, |ctx| confirm_trial(ctx, TrialKind::Power)).fails(&mut node);
    assert!(node.core.settings().power_trial.is_some());
}

fn power_trial(node: &Node) -> Option<(Dbm, Dbm)> {
    let trial = node.core.settings().power_trial;
    trial.map(|trial| (trial.old, trial.new))
}

/// The command that confirms a trial is carried out too, and only one change can be open.
#[test]
fn command_that_confirms_a_trial_is_also_carried_out() {
    let mut node = Node::new(boot());
    set(&mut node, power(10), ADMIN).succeeds(&mut node);
    let cad = SettingsChange(&[SettingOf::Cad(true)]);
    let change = trial(&mut node, |ctx| {
        let id = settings(ctx, cad, ADMIN);
        crate::trial::confirm(ctx, TrialKind::Power);
        id
    });
    // The confirmation follows as soon as the command is saved.
    let actions = change.succeeds(&mut node);
    assert!(node.core.settings().cad);
    assert!(node.core.settings().power_trial.is_some());
    let token = actions.iter().find_map(|action| match *action {
        Action::Persist { token, .. } => Some(token),
        _ => None,
    });
    let (token, result) = (token.unwrap(), Ok(()));
    node.handle(Event::Persisted { token, result });
    assert_eq!(node.core.settings().power_trial, None);
    assert_eq!(node.core.settings().tx_power, Dbm::from_whole(10));
}

#[test]
fn waiting_confirmation_does_not_keep_a_newer_value() {
    let mut node = Node::new(boot());
    set(&mut node, power(10), ADMIN).succeeds(&mut node);
    let lower = [power(2)];
    let change = trial(&mut node, |ctx| {
        let id = settings(ctx, SettingsChange(&lower), ADMIN);
        crate::trial::confirm(ctx, TrialKind::Power);
        id
    });
    let actions = change.succeeds(&mut node);
    let saves = |action: &Action| matches!(action, Action::Persist { .. });
    assert!(!actions.iter().any(saves));
    let tested_by_nobody = Some((Dbm::from_whole(22), Dbm::from_whole(2)));
    assert_eq!(power_trial(&node), tested_by_nobody);
    // Nor when another change ends later.
    let actions = set(&mut node, SettingOf::Cad(true), Origin::Usb).succeeds(&mut node);
    assert!(!actions.iter().any(saves));
    assert_eq!(power_trial(&node), tested_by_nobody);
}

fn radio(values: RadioValues) -> SettingOf<&'static str> {
    SettingOf::Radio(values.frequency.unwrap(), values.lora)
}

/// A node that was told over the mesh to use [`OTHER_RADIO`], at its next start. No timer has run
/// yet, so the trial is as it was. If the node wakes, it still knows how much time is left.
fn restarted(start: StartKind, phase: TrialPhase) -> Node {
    let mut state = boot();
    state.settings.radio = OTHER_RADIO;
    state.settings.radio_trial = Some(Trial {
        old: RADIO,
        new: OTHER_RADIO,
        phase,
    });
    state.start = start;
    state.sleep = (start == StartKind::Wake).then(|| SleepSnapshot {
        budget: Duration::ZERO,
        budget_age: Duration::ZERO,
        seen: [None; SleepSnapshot::SEEN],
        adverts: [AdvertTimers::default(); 2],
        trials: [
            Some(TrialSnapshot {
                left: Duration::from_secs(600),
                login: None,
            }),
            None,
            None,
        ],
        last_timestamp: EpochSecs(0),
    });
    Node::just_started(state)
}

#[test]
fn new_radio_settings_wait_for_a_restart_and_then_for_a_save() {
    let mut node = Node::new(boot());
    let actions = set(&mut node, radio(OTHER_RADIO), ADMIN).succeeds(&mut node);
    assert_eq!(configured(&actions), None);
    assert_eq!(node.cfg().radio(), RADIO);

    let mut node = restarted(StartKind::Reboot, TrialPhase::Armed);
    assert_eq!(node.cfg().radio(), RADIO);
    let begun = trial(&mut node, begin_radio_trial);
    let phase = saved_settings(&node).radio_trial.unwrap().phase;
    assert_eq!(phase, TrialPhase::Running);
    assert_eq!(node.cfg().radio(), RADIO);
    take_calls();
    let actions = begun.succeeds(&mut node);
    assert_eq!(
        configured(&actions).unwrap().frequency,
        OTHER_RADIO.frequency.unwrap()
    );
    assert!(!node.cfg().is_radio_confirmed());
    assert!(take_calls().contains(&"trial::on_begin"));
}

#[test]
fn restart_during_a_radio_trial_uses_the_old_values() {
    let node = restarted(StartKind::Crash, TrialPhase::Running);
    assert_eq!(node.cfg().radio(), RADIO);
    let node = restarted(StartKind::Wake, TrialPhase::Running);
    assert_eq!(node.cfg().radio(), OTHER_RADIO);
    assert!(!node.cfg().is_radio_confirmed());
}

/// After the radio was set once more, the saved trial is not about what is in use.
#[test]
fn second_radio_change_does_not_end_the_trial_in_use() {
    let third = RadioValues {
        frequency: Some(Hertz(433_500_000)),
        ..RADIO
    };
    for (values, origin, reverted, confirmed_old) in [
        (third, ADMIN, RADIO, Some(OTHER_RADIO)),
        (RADIO, ADMIN, RADIO, None),
        (third, Origin::Usb, third, None),
    ] {
        for revert in [true, false] {
            let mut node = restarted(StartKind::Wake, TrialPhase::Running);
            set(&mut node, radio(values), origin).succeeds(&mut node);
            assert_eq!(node.cfg().radio(), OTHER_RADIO);
            assert!(!node.cfg().is_radio_confirmed());
            if revert {
                let change = trial(&mut node, |ctx| revert_trial(ctx, TrialKind::Radio));
                change.succeeds(&mut node);
                assert_eq!(node.cfg().radio(), reverted);
                assert_eq!(node.core.settings().radio, reverted);
                assert_eq!(node.core.settings().radio_trial, None);
            } else {
                let change = trial(&mut node, |ctx| confirm_trial(ctx, TrialKind::Radio));
                change.succeeds(&mut node);
                assert_eq!(node.cfg().radio(), OTHER_RADIO);
                assert_eq!(node.core.settings().radio, values);
                let trial = node.core.settings().radio_trial;
                assert_eq!(trial.map(|trial| trial.old), confirmed_old);
            }
            assert!(node.cfg().is_radio_confirmed());
            for end in [confirm_trial, revert_trial] {
                if node.core.settings().radio_trial.is_none() {
                    let (result, _) = node.with(|ctx| end(ctx, TrialKind::Radio));
                    assert_eq!(result, Err(ChangeError::NoTrial));
                }
            }
        }
    }
}

#[test]
fn end_of_temporary_radio_does_not_use_new_settings() {
    let mut node = Node::new(boot());
    set(&mut node, radio(OTHER_RADIO), ADMIN).succeeds(&mut node);
    let temporary = RadioValues {
        frequency: Some(Hertz(868_000_000)),
        ..RADIO
    };
    for (values, frequency) in [
        (Some(temporary), temporary.frequency),
        (None, RADIO.frequency),
    ] {
        let (result, actions) = node.with(|ctx| set_temporary_radio(ctx, values));
        assert_eq!(result, Ok(()));
        assert_eq!(
            configured(&actions).map(|config| config.frequency),
            frequency
        );
        assert_eq!(node.cfg().is_radio_temporary(), values.is_some());
    }
    let off = RadioValues {
        frequency: None,
        ..RADIO
    };
    let (result, actions) = node.with(|ctx| set_temporary_radio(ctx, Some(off)));
    assert!(result.is_err() && actions.is_empty());
}
