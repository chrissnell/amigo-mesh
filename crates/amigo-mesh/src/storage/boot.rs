//! Loads everything when the node starts, and repairs what can be repaired.
//!
//! 0. The crash that led to this start is saved, and the record of starts says how to go on.
//! 1. Everything in both core areas and the last known good settings is read and checked. Nothing
//!    is written before that.
//! 2. [`decide`] says for each record which copy counts.
//! 3. The values go to [`BootState`] and to the tables of the core.
//! 4. What is missing or older is written. A cut at any moment leaves each record with its old or
//!    its new value, and the next start goes on.
//!
//! If a part of the two core areas cannot be read, nothing in them is written, and no identity
//! is created.

use amigo_core::config::{BootState, NodeConfig, StartKind};
use amigo_core::crypto::channel_hash;
use amigo_core::event::{IdentityRecord, RecordKey, RecordValue, StoredRegion};
use amigo_core::settings::{RelayMode, Rules, SettingKey, SettingsChange};
use amigo_core::tables::RestoreError;
use amigo_core::{
    AirtimeSnapshot, ChannelId, ChannelRow, ClientRow, ClockMark, ContactRow, EpochSecs,
    IdentityKeys, IdentitySlot, MetaDigest, Origin, RegionMeta, Settings, ShortStr, SignerList,
    SleepSnapshot, TimeSource,
};
use amigo_proto::PublicKey;
use amigo_radio::RadioState;
use embedded_storage_async::nor_flash::MultiwriteNorFlash;
use heapless::Vec;
pub use rand_chacha::ChaCha20Rng;
pub use rand_chacha::rand_core::SeedableRng;

use crate::boot::{Past, decide as decide_start};
use crate::crash::line;
use crate::history::{EventLog, LastCrash};

use super::decide::{Contents, CoreArea, Decision, Event, Kind, Read, Replacement, decide};
use super::flash::FlashError;
use super::probe::probe_stores;
use super::queue::Outcome;
use super::reading::read_record;
use super::record::*;
use super::reset::{KEPT, ResetForm};
use super::store::{Loaded, VALUE_OFFSET};
use super::stores::{
    Area, CORE_RECORDS, SINGLE_RECORDS, Stores, Wiped, client_rows, core_records, slot,
};

/// Time reserved by one clock mark, in seconds. If one save of it may be lost, the clock starts
/// this much later.
pub const CLOCK_BLOCK: u32 = 10 * 60;
/// Added to the estimate when the clock mark is lost.
const CLOCK_MARGIN: u32 = 24 * 60 * 60;
/// Tries to create an identity. About 1 in 85 fails, so after this many something is wrong with
/// the random numbers.
const KEY_TRIES: u32 = 64;
/// Records that can be lost in one start and have an event of their own.
const MAX_EVENTS: usize = SINGLE_RECORDS.len();

/// What the node knows when it starts, besides what is in flash.
#[derive(Clone, Debug)]
pub struct Conditions<'a> {
    pub config: NodeConfig,
    /// The running firmware has proved itself.
    pub image_confirmed: bool,
    /// `None` if the clock did not survive.
    pub time: Option<(EpochSecs, TimeSource)>,
    pub airtime: Option<AirtimeSnapshot>,
    pub radio: RadioState,
    pub start: StartKind,
    pub sleep: Option<SleepSnapshot>,
    /// How to start. `None` if only the flash knows what happened before.
    pub past: Option<Past>,
    /// The crash that led to this start.
    pub crash: Option<&'a CrashRecord<'a>>,
}

/// Puts a record in the tables of the core. For
/// [`CoreResources::restore`](amigo_core::CoreResources::restore).
pub type Restore<'a> = dyn FnMut(RecordValue<'_>) -> Result<(), RestoreError> + 'a;

/// What was found while loading. Each thing here that is not ordinary is for the operator to see.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Something in the core areas could not be read. Nothing in them is written until the next
    /// start. Without keys the node must not transmit.
    pub safe_mode: bool,
    /// The stores were blank, or a factory reset has just ended.
    pub first_start: bool,
    /// The factory reset that this start has finished.
    pub reset: Option<ResetForm>,
    /// A factory reset could not be finished. Only identities that were to be kept are used,
    /// nothing is saved, and the next start tries again.
    pub reset_failed: bool,
    /// Records that were damaged or far too old in core area A, and B, and were replaced by their
    /// other copy.
    pub repaired: [u8; 2],
    /// Records without a good copy in either core area. Clients are not among them: a lost one
    /// looks like a row that was never used.
    pub lost: Vec<(RecordKey, Event), MAX_EVENTS>,
    /// Something could not be written. It is tried again while the node runs.
    pub unsaved: bool,
    /// Contacts that could not be read and are gone.
    pub contacts_lost: u16,
    /// The contacts could not be read. They are left as they are, and none is saved.
    pub contacts_failed: bool,
    /// The same for crashes, events and the record of starts.
    pub diagnostics_failed: bool,
    /// Saved settings, and settings and channels from the application's code, that were refused.
    pub refused: u8,
    /// Channels and clients for which the tables of this application have no row.
    pub without_row: u8,
    /// The contacts were left alone, because of crashes.
    pub contacts_skipped: bool,
    /// Settings, regions or channels are the last known good ones, because of crashes.
    pub last_known_good: bool,
    /// The record of starts, with this one. Its mode says nothing about storage that cannot be
    /// read: see `safe_mode`.
    pub starts: BootRecord,
    /// The last crash that the operator has not cleared.
    pub crash: Option<LastCrash>,
    pub events: EventLog,
    /// The row for the next crash, and for the next event.
    pub next_crash: u8,
    pub next_event: u8,
}

/// The result of loading.
#[derive(Clone, Debug)]
pub struct Started {
    pub boot: BootState,
    pub report: Report,
}

/// What is known about the three copies of a record: in A, B, and last known good.
type Copies = [Read<()>; 3];

struct Survey {
    contents: [Contents; 3],
    copies: [Copies; CORE_RECORDS],
}

/// A copy that was good when it was checked can no longer be read.
struct Changed;

/// What counts, before it is written.
struct Values {
    settings: Settings,
    keys: [Option<IdentityKeys>; 2],
    created: [EpochSecs; 2],
    clock: ClockMark,
    signers: SignerList,
    signers_lost: bool,
    /// Rows to be saved as vacant.
    vacate: [bool; MAX_CLIENTS],
    /// Revision of the record of each identity. Secrets of clients belong to it.
    identity_revs: [u32; 2],
    /// Some of them are the last known good ones.
    last_known_good: bool,
    refused: u8,
    without_row: u8,
}

const AREAS: [Area; 3] = [Area::A, Area::B, Area::LastKnownGood];

impl Survey {
    fn copies(&self, key: RecordKey) -> Copies {
        let copies = slot(Key::Core(key)).and_then(|slot| self.copies.get(slot));
        copies.copied().unwrap_or([Read::Failed; 3])
    }

    /// A core area that is otherwise good says that it never had this record.
    fn never_had(&self, key: RecordKey) -> bool {
        let areas = [Area::A, Area::B].into_iter().zip(self.copies(key));
        areas
            .into_iter()
            .any(|(area, copy)| self.contents(area) == Contents::Used && copy == Read::Empty)
    }

    fn contents(&self, area: Area) -> Contents {
        let contents = self.contents.get(area as usize);
        contents.copied().unwrap_or(Contents::Failed)
    }

    fn set(&mut self, key: Key, area: Area, state: Read<()>) {
        if state == Read::Failed
            && let Some(contents) = self.contents.get_mut(area as usize)
        {
            *contents = Contents::Failed;
        }
        let copies = slot(key).and_then(|slot| self.copies.get_mut(slot));
        if let Some(copy) = copies.and_then(|copies| copies.get_mut(area as usize)) {
            *copy = state;
        }
    }

    /// For a factory reset that could not be finished. What should be gone is not used.
    fn forget(&mut self, keep_identities: bool) {
        self.contents = [Contents::Failed; 3];
        for key in core_records() {
            if keep_identities && KEPT.contains(&key) {
                continue;
            }
            for area in AREAS {
                self.set(Key::Core(key), area, Read::Failed);
            }
        }
    }

    fn decide(&self, key: RecordKey, fresh: bool) -> Decision<Area> {
        let Some(kind) = Key::Core(key).kind() else {
            return Decision::SafeMode { best: None };
        };
        let [core_a, core_b, last_known_good] = self.contents;
        let stores = super::decide::Stores {
            core_a,
            core_b,
            last_known_good,
        };
        let [a, b, good] = self.copies(key);
        let decision = decide(
            kind,
            stores,
            a.map(|()| Area::A),
            b.map(|()| Area::B),
            good.map(|()| Area::LastKnownGood),
        );
        // After a factory reset, what was kept is used, and everything else is new.
        let is_kept = KEPT.contains(&key) && matches!(decision, Decision::Use { .. });
        if fresh && !is_kept && !matches!(decision, Decision::SafeMode { .. }) {
            return Decision::FirstStart;
        }
        decision
    }

    /// Whether something important cannot be read. An identity that the node never had and does
    /// not need does not count: most nodes have only one.
    fn is_safe_mode(&self, needs: impl Fn(IdentitySlot) -> bool) -> bool {
        core_records().any(|key| {
            let is_absent = matches!(key, RecordKey::Identity(slot) if !needs(slot))
                && matches!(self.copies(key), [Read::Empty, Read::Empty, _]);
            !is_absent && matches!(self.decide(key, false), Decision::SafeMode { .. })
        })
    }
}

/// The copy to use and its revision.
fn chosen(decision: &Decision<Area>) -> Option<(Area, u32)> {
    match decision {
        Decision::SafeMode { best } => *best,
        Decision::Use { value, rev, .. } | Decision::Restore { value, rev, .. } => {
            Some((*value, *rev))
        }
        Decision::FirstStart | Decision::Replace { .. } => None,
    }
}

/// The settings of a new node. Without `login`, nobody can log in with a password unless the
/// application's code says so. Also returns how many settings in the code were refused.
fn defaults(config: &NodeConfig, rules: Rules, login: bool) -> (Settings, u8) {
    let mut settings = Settings::new(rules);
    let has_password =
        |setting: &amigo_core::Setting<'_>| setting.key() == SettingKey::AdminPassword;
    settings.access.stock_admin = login || config.settings.iter().any(has_password);
    let mut refused = 0_u8;
    for setting in config.settings {
        let change = SettingsChange(core::slice::from_ref(setting));
        if settings.apply(change, Origin::Application).is_err() {
            refused = refused.saturating_add(1);
        }
    }
    (settings, refused)
}

/// The channels in the application's code, in the first rows.
fn code_channels(config: &NodeConfig) -> Vec<Option<ChannelRow>, MAX_CHANNELS> {
    let row = |channel: &amigo_core::config::CodeChannel| {
        Some(ChannelRow {
            hash: channel_hash(&channel.secret),
            secret: channel.secret.clone(),
            key_len: channel.key_len,
            name: ShortStr::new(channel.name)?,
        })
    };
    config
        .channels
        .iter()
        .filter_map(row)
        .map(Some)
        .take(MAX_CHANNELS)
        .collect()
}

fn restore_regions(
    regions: &RegionsRecord<'_>,
    restore: &mut Restore<'_>,
) -> Result<(), RestoreError> {
    let rows: Vec<StoredRegion<'_>, MAX_REGIONS> = regions.rows().collect();
    restore(RecordValue::Regions {
        meta: regions.meta,
        rows: &rows,
    })
}

/// Checks one copy of a record as strictly as if it were used.
fn check(key: RecordKey, bytes: &[u8], rules: Rules, restore: &mut Restore<'_>) -> Read<()> {
    match key {
        RecordKey::Identity(_) => read_identity(bytes).state(),
        RecordKey::Settings => read_settings(bytes, rules).state(),
        RecordKey::Access => read_access(bytes, rules).state(),
        RecordKey::Regions => match read_regions(bytes) {
            // The core finds contradictions. What it accepts here is replaced by the copy that
            // counts.
            Read::Found { value, .. } if restore_regions(&value, restore).is_err() => Read::Corrupt,
            read => read.state(),
        },
        RecordKey::Channels => read_channels(bytes).state(),
        RecordKey::Signers => read_signers(bytes).state(),
        RecordKey::ClockMark => read_clock_mark(bytes).state(),
        RecordKey::Client(_) => read_client(bytes).state(),
        RecordKey::Replay => read_replay(bytes).state(),
        RecordKey::Contact(_) | RecordKey::ContactMeta(_) => Read::Failed,
    }
}

/// The revision of a record that may be damaged. It is never used again.
pub(super) fn rev_in(bytes: &[u8]) -> Option<u32> {
    let rev = bytes.get(1..HEADER_SIZE)?;
    Some(u32::from_le_bytes(rev.try_into().ok()?))
}

impl<F, E, const CONTACTS: usize, const CONTACT_KEYS: usize> Stores<F, CONTACTS, CONTACT_KEYS>
where
    F: MultiwriteNorFlash<Error = FlashError<E>>,
{
    /// Loads and repairs everything. `rng` is `None` if there is no noise for random numbers.
    /// `dirty` gets the records that could not be written. Also returns the revisions of the
    /// identities.
    pub(super) async fn start(
        &mut self,
        conditions: Conditions<'_>,
        rng: Option<&mut ChaCha20Rng>,
        restore: &mut Restore<'_>,
        value: &mut [u8],
        dirty: &mut Vec<RecordKey, CORE_RECORDS>,
        pause: &mut impl AsyncFnMut(),
    ) -> (Started, [u32; 2]) {
        let rules = Rules::new(&conditions.config, conditions.image_confirmed);
        let mut report = Report::default();
        let reset = self.go_on_with_reset(&mut report, value, pause).await;
        let noted = self
            .note_start(&conditions, reset.is_none(), &mut report, value, pause)
            .await;
        let past = report.starts.past();

        let mut survey = self.survey(rules, restore, value, pause).await;
        let mut heard = EpochSecs(0);
        if report.reset_failed {
            survey.forget(reset == Some(ResetForm::KeepIdentities));
            report.contacts_failed = true;
        } else if past.skips_contacts() {
            report.contacts_skipped = true;
        } else {
            let contacts = self.load_contacts(restore, &mut report, value, pause);
            heard = contacts.await;
        }
        let mut values = loop {
            let values = self.load_values(
                &conditions,
                rules,
                reset,
                heard,
                past.uses_last_known_good(),
                &mut survey,
                restore,
                value,
                pause,
            );
            // Each time, one copy less is taken for good.
            if let Ok(values) = values.await {
                break values;
            }
        };

        report.safe_mode =
            survey.is_safe_mode(|slot| needs_identity(&conditions.config, &values.settings, slot));
        report.first_start = survey.contents == [Contents::Blank; 3];
        self.writable.core = !report.safe_mode;
        self.writable.last_known_good = !report.safe_mode && survey.contents[2] != Contents::Failed;
        let mut random = rng.is_some();
        if !report.safe_mode {
            random = self
                .write_values(
                    &conditions,
                    reset.is_some(),
                    &survey,
                    &mut values,
                    rng,
                    &mut report,
                    dirty,
                    value,
                    pause,
                )
                .await;
        }
        if let Some(form) = reset {
            let complete = !report.safe_mode && !report.unsaved;
            if complete && self.end_reset(pause).await.is_ok() {
                report.reset = Some(form);
                report.first_start = true;
                report.diagnostics_failed = false;
                self.closed = false;
            } else {
                // The next start erases what would be saved now.
                report.reset_failed = true;
                self.closed = true;
            }
        }
        report.unsaved |= !noted;
        report.last_known_good = values.last_known_good;
        report.refused = values.refused;
        report.without_row = values.without_row;

        let Conditions {
            config,
            image_confirmed: _,
            time,
            airtime,
            radio,
            start,
            sleep,
            past: _,
            crash: _,
        } = conditions;
        let boot = BootState {
            config,
            settings: values.settings,
            keys: values.keys,
            keys_created: values.created,
            clock_mark: values.clock,
            time,
            airtime,
            radio,
            start,
            sleep,
            signers_lost: values.signers_lost,
            random,
        };
        (Started { boot, report }, values.identity_revs)
    }

    // ---- Reading ----

    /// Opens the diagnostics. If a factory reset was interrupted, erases what is left.
    async fn go_on_with_reset(
        &mut self,
        report: &mut Report,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Option<ResetForm> {
        let contents = self.open_diagnostics(pause).await;
        report.diagnostics_failed = contents == Contents::Failed;
        if contents == Contents::Used {
            if let Some(note) = self.reset_note(value, pause).await {
                let form = if note.keep_identities {
                    ResetForm::KeepIdentities
                } else {
                    ResetForm::Everything
                };
                let erased = note.erased || self.erase_for_reset(form, value, pause).await.is_ok();
                report.reset_failed = !erased;
                self.writable.diagnostics = true;
                return Some(form);
            }
            let read = self.load_diagnostics(report, value, pause).await;
            report.diagnostics_failed = read.is_none();
        }
        self.writable.diagnostics = !report.diagnostics_failed;
        None
    }

    /// Saves the crash that led to this start, and how the node starts now. Before anything else,
    /// because that may crash again. False if something could not be saved.
    async fn note_start(
        &mut self,
        conditions: &Conditions<'_>,
        may_save: bool,
        report: &mut Report,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> bool {
        let found = report.starts;
        let past = conditions
            .past
            .unwrap_or_else(|| decide_start(conditions.start, false, found.past()));
        report.starts = found.with(past);
        report.events.set_next(report.next_event);
        let may_save = may_save && self.writable.diagnostics;
        let mut is_saved = true;
        if let Some(crash) = conditions.crash {
            let key = Key::Crash(report.next_crash);
            let rev = self.next_rev(key);
            report.crash = Some(LastCrash {
                rev,
                line: line(crash),
            });
            if may_save && let Ok(bytes) = encode_crash(crash, rev, value) {
                is_saved &= self.write_now(key, bytes, pause).await == Outcome::Saved;
                report.next_crash = (report.next_crash + 1) % DIAGNOSTIC_ROWS;
            }
        }
        if may_save && report.starts != found {
            let rev = self.next_rev(Key::Boot);
            if let Ok(bytes) = encode_boot(&report.starts, rev, value) {
                is_saved &= self.write_now(Key::Boot, bytes, pause).await == Outcome::Saved;
            }
        }
        is_saved
    }

    /// `None` if something cannot be read.
    async fn load_diagnostics(
        &mut self,
        report: &mut Report,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Option<()> {
        let used = Contents::Used;
        let boot = self.fetch(Area::Diagnostics, Key::Boot, value, pause).await;
        match read_record(Key::Boot, boot, used, None, read_boot) {
            Read::Found { value, rev } => {
                report.starts = value;
                self.saw_rev(Key::Boot, rev);
            }
            Read::Failed => return None,
            Read::Empty | Read::Corrupt => {}
        }
        // The next row is an empty one, or the one with the lowest revision.
        let (mut crash, mut event) = (u32::MAX, u32::MAX);
        for row in 0..DIAGNOSTIC_ROWS {
            let key = Key::Crash(row);
            let loaded = self.fetch(Area::Diagnostics, key, value, pause).await;
            let (cleared, last) = (report.starts.cleared, &mut report.crash);
            let read = read_record(key, loaded, used, None, |bytes| {
                let read = read_crash(bytes);
                if let Read::Found { value, rev } = &read
                    && *rev > last.as_ref().map_or(cleared, |last| last.rev)
                {
                    *last = Some(LastCrash {
                        rev: *rev,
                        line: line(value),
                    });
                }
                read.state()
            });
            let rev = self.rev_of_row(key, read)?;
            if rev < crash {
                (crash, report.next_crash) = (rev, row);
            }
            let key = Key::Event(row);
            let loaded = self.fetch(Area::Diagnostics, key, value, pause).await;
            let events = &mut report.events;
            let read = read_record(key, loaded, used, None, |bytes| {
                read_event(bytes).map(|event| events.restore(row, event))
            });
            let rev = self.rev_of_row(key, read)?;
            if rev < event {
                (event, report.next_event) = (rev, row);
            }
        }
        Some(())
    }

    fn rev_of_row(&mut self, key: Key, read: Read<()>) -> Option<u32> {
        if read == Read::Failed {
            return None;
        }
        let rev = read.rev().unwrap_or(0);
        self.saw_rev(key, rev);
        Some(rev)
    }

    /// Reads and checks every copy of every record in the core areas and the last known good
    /// settings.
    async fn survey(
        &mut self,
        rules: Rules,
        restore: &mut Restore<'_>,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Survey {
        let [a, b, good] = self.important();
        let stores = probe_stores(a, b, good, &mut *pause).await;
        let mut survey = Survey {
            contents: [stores.core_a, stores.core_b, stores.last_known_good],
            copies: [[Read::Empty; 3]; CORE_RECORDS],
        };
        for area in AREAS {
            let probed = survey.contents(area);
            let contents = self.open(area, probed, pause).await;
            if contents == Contents::Failed {
                survey.set(Key::Format, area, Read::Failed);
            }

            let mut format = None;
            for key in core::iter::once(Key::Format).chain(core_records().map(Key::Core)) {
                let has_copy = key.kind().is_none_or(Kind::has_last_known_good);
                if area == Area::LastKnownGood && !has_copy {
                    continue;
                }
                let contents = survey.contents(area);
                if contents != Contents::Used {
                    // After the first error, the others would only take time.
                    let state = match contents {
                        Contents::Failed => Read::Failed,
                        _ => Read::Empty,
                    };
                    survey.set(key, area, state);
                    continue;
                }
                let mut value = Wiped(value);
                let loaded = self.fetch(area, key, &mut value, pause).await;
                let bytes = match &loaded {
                    Ok(Loaded::Found(bytes)) => *bytes,
                    _ => &[],
                };
                let rev = rev_in(bytes);
                let owner = match (key, read_client(bytes)) {
                    (
                        Key::Core(RecordKey::Client(_)),
                        Read::Found {
                            value: Some(client),
                            ..
                        },
                    ) => Some((client.identity(), client.identity_rev())),
                    _ => None,
                };
                let is_unreadable = loaded.is_err();
                let state = read_record(key, loaded, contents, format, |bytes| match key {
                    Key::Core(key) => check(key, bytes, rules, restore),
                    _ => match read_format(bytes) {
                        Read::Found { value, rev } => {
                            format = Some(value);
                            Read::Found { value: (), rev }
                        }
                        other => other.state(),
                    },
                });
                if let Some(rev) = rev {
                    self.saw_rev(key, rev);
                }
                // A new identity must not get a revision that a saved client names.
                if let Some((identity, rev)) = owner {
                    self.saw_rev(Key::Core(RecordKey::Identity(identity)), rev);
                }
                if is_unreadable || state == Read::Failed {
                    survey.set(key, area, Read::Failed);
                } else {
                    survey.set(key, area, state);
                }
            }
            if let Some(known) = self.formats.get_mut(area as usize) {
                *known = format;
            }
        }
        survey
    }

    /// Returns when one of them was last heard, by our own clock.
    async fn load_contacts(
        &mut self,
        restore: &mut Restore<'_>,
        report: &mut Report,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> EpochSecs {
        let mut newest = EpochSecs(0);
        let (contents, lost) = self.open_contacts(pause).await;
        report.contacts_lost = lost;
        let mut failed = contents == Contents::Failed;
        let mut vacate = [false; CONTACTS];
        let rows = if contents == Contents::Used {
            CONTACTS
        } else {
            0
        };
        for row in (0..rows).map(|row| ContactRow(row as u8)) {
            let key = Key::Core(RecordKey::Contact(row));
            let loaded = self.fetch_contact(key, value, pause).await;
            let rev = match &loaded {
                Ok(Loaded::Found(bytes)) => rev_in(bytes),
                _ => None,
            };
            let read = read_record(key, loaded, contents, None, read_contact);
            self.saw_rev(key, rev.unwrap_or(0));
            let mut contact = match read {
                Read::Found {
                    value: Some(contact),
                    ..
                } => contact,
                Read::Failed => {
                    failed = true;
                    continue;
                }
                Read::Corrupt if rev.is_some() => {
                    report.contacts_lost = report.contacts_lost.saturating_add(1);
                    continue;
                }
                _ => continue,
            };

            let key = Key::Core(RecordKey::ContactMeta(row));
            let loaded = self.fetch_contact(key, value, pause).await;
            let named = read_record(key, loaded, contents, None, |bytes| {
                self.saw_rev(key, rev_in(bytes).unwrap_or(0));
                read_contact_meta(bytes).map(|meta| meta.of(&contact.key).is_some())
            });
            match named {
                Read::Found { value: true, .. } => {}
                Read::Failed => failed = true,
                // So that the next advert is saved.
                _ => contact.meta = MetaDigest::NONE,
            }
            newest = newest.max(contact.last_heard);
            if let Err(RestoreError::Duplicate(row)) = restore(RecordValue::Contact(row, &contact))
                && let Some(vacate) = vacate.get_mut(usize::from(row))
            {
                *vacate = true;
            }
        }
        report.contacts_failed = failed;
        self.writable.contacts = !failed;
        if failed {
            return newest;
        }
        for row in (0..=u8::MAX)
            .zip(vacate)
            .filter_map(|(row, is)| is.then_some(row))
        {
            let key = Key::Core(RecordKey::Contact(ContactRow(row)));
            let rev = self.next_rev(key);
            // If it fails, the next start finds the same.
            if let Ok(bytes) = encode_contact(None, rev, value) {
                report.unsaved |= self.write_now(key, bytes, pause).await != Outcome::Saved;
            }
        }
        newest
    }

    /// Loads a copy that was good before.
    async fn load_again<T>(
        &mut self,
        survey: &mut Survey,
        key: RecordKey,
        (area, rev): (Area, u32),
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
        decode: impl FnOnce(&[u8]) -> Read<T>,
    ) -> Result<T, Changed> {
        let mut value = Wiped(value);
        if let Ok(Loaded::Found(bytes)) = self.fetch(area, Key::Core(key), &mut value, pause).await
            && rev_in(bytes) == Some(rev)
            && let Read::Found { value, .. } = decode(bytes)
        {
            return Ok(value);
        }
        survey.set(Key::Core(key), area, Read::Failed);
        Err(Changed)
    }

    /// Loads the copy of each record that counts, or what takes its place. Writes nothing.
    #[allow(
        clippy::too_many_arguments,
        reason = "they are the whole state of a start"
    )]
    async fn load_values(
        &mut self,
        conditions: &Conditions<'_>,
        rules: Rules,
        reset: Option<ResetForm>,
        heard: EpochSecs,
        prefer_last_known_good: bool,
        survey: &mut Survey,
        restore: &mut Restore<'_>,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Result<Values, Changed> {
        let fresh = reset.is_some();
        let config = &conditions.config;
        let time = conditions.time.map_or(EpochSecs(0), |(time, _)| time);
        let mut last_known_good = false;
        // Only for this start: the newest copies stay where they are.
        let mut pick = |survey: &Survey, key| {
            if let [.., Read::Found { rev, .. }] = survey.copies(key)
                && prefer_last_known_good
                && !fresh
            {
                last_known_good = true;
                return Some((Area::LastKnownGood, rev));
            }
            chosen(&survey.decide(key, fresh))
        };

        let key = RecordKey::Settings;
        let (mut settings, mut refused) = match pick(survey, key) {
            Some(copy) => {
                let read = |bytes: &[u8]| read_settings(bytes, rules);
                let loaded = self.load_again(survey, key, copy, value, pause, read);
                let loaded = loaded.await?;
                (loaded.settings, loaded.refused)
            }
            None => defaults(config, rules, true),
        };
        let key = RecordKey::Access;
        let decision = survey.decide(key, fresh);
        settings.access = match chosen(&decision) {
            Some(copy) => {
                let read = |bytes: &[u8]| read_access(bytes, rules);
                let access = self.load_again(survey, key, copy, value, pause, read);
                access.await?
            }
            None => {
                let login = matches!(decision, Decision::FirstStart);
                defaults(config, rules, login).0.access
            }
        };

        let key = RecordKey::Regions;
        match pick(survey, key) {
            Some(copy) => {
                let read = |bytes: &[u8]| match read_regions(bytes) {
                    Read::Found { value, rev } if restore_regions(&value, restore).is_ok() => {
                        Read::Found { value: (), rev }
                    }
                    _ => Read::Corrupt,
                };
                let loaded = self.load_again(survey, key, copy, value, pause, read);
                loaded.await?;
            }
            None => {
                let none = RecordValue::Regions {
                    meta: RegionMeta::EMPTY,
                    rows: &[],
                };
                // An empty table fits everywhere.
                let _ = restore(none);
            }
        }

        let key = RecordKey::Channels;
        let mut without_row = 0_u8;
        let mut channel = |id, row: &ChannelRow| {
            if restore(RecordValue::Channel(id, row)).is_err() {
                without_row = without_row.saturating_add(1);
            }
        };
        match pick(survey, key) {
            Some(copy) => {
                let read = |bytes: &[u8]| {
                    read_channels(bytes)
                        .map(|channels| channels.rows().for_each(|(id, row)| channel(id, &row)))
                };
                let loaded = self.load_again(survey, key, copy, value, pause, read);
                loaded.await?;
            }
            None => {
                let rows = code_channels(config);
                for (id, row) in (0..=u8::MAX).zip(rows.iter().flatten()) {
                    channel(ChannelId(id), row);
                }
                let left = config.channels.len().saturating_sub(rows.len());
                refused = refused.saturating_add(u8::try_from(left).unwrap_or(u8::MAX));
            }
        }

        let mut keys = [None, None];
        let mut created = [EpochSecs(0); 2];
        let mut identity_revs = [0; 2];
        for ((slot, keys), (created, rev)) in IdentitySlot::ALL
            .into_iter()
            .zip(&mut keys)
            .zip(created.iter_mut().zip(&mut identity_revs))
        {
            let key = RecordKey::Identity(slot);
            // That of the next identity. No saved client has it.
            *rev = self.last_rev(Key::Core(key)).saturating_add(1);
            let Some(copy) = chosen(&survey.decide(key, fresh)) else {
                continue;
            };
            let stored = self.load_again(survey, key, copy, value, pause, read_identity);
            if let Some(stored) = stored.await? {
                (*keys, *created) = (Some(stored.keys), stored.created);
                *rev = copy.1;
            }
        }

        let mut active = EpochSecs(0);
        let mut owners: [Option<(PublicKey, IdentitySlot)>; MAX_CLIENTS] = [None; MAX_CLIENTS];
        let mut vacate = [false; MAX_CLIENTS];
        for (row, owner) in client_rows().zip(&mut owners) {
            let key = RecordKey::Client(row);
            let Some(copy) = chosen(&survey.decide(key, fresh)) else {
                continue;
            };
            let client = self.load_again(survey, key, copy, value, pause, read_client);
            let Some(client) = client.await? else {
                continue;
            };
            let [endpoint, relay] = identity_revs;
            let identity_rev = match client.identity() {
                IdentitySlot::Endpoint => endpoint,
                IdentitySlot::Relay => relay,
            };
            let entry = client.into_entry(identity_rev);
            active = active.max(entry.last_active);
            *owner = Some((entry.key, entry.identity));
            // A row that the table does not have is given up. Otherwise a client whose rights
            // are taken away now could have them again when the table grows.
            let empty = match restore(RecordValue::Client(row, &entry)) {
                Ok(()) | Err(RestoreError::Region(_)) => None,
                Err(RestoreError::Duplicate(row)) => Some(row),
                Err(RestoreError::NoSuchRow) => {
                    without_row = without_row.saturating_add(1);
                    Some(row.0)
                }
            };
            if let Some(vacate) = empty.and_then(|row| vacate.get_mut(usize::from(row))) {
                *vacate = true;
            }
        }
        let key = RecordKey::Replay;
        if let Some(copy) = chosen(&survey.decide(key, fresh)) {
            let read = |bytes: &[u8]| {
                read_replay(bytes).map(|replay| restore_times(&replay, &owners, &vacate, restore))
            };
            let loaded = self.load_again(survey, key, copy, value, pause, read);
            loaded.await?;
        }

        let key = RecordKey::ClockMark;
        let decision = survey.decide(key, fresh);
        let known = config.build_time.max(time);
        let clock = match chosen(&decision) {
            Some(copy) => {
                let mark = self.load_again(survey, key, copy, value, pause, read_clock_mark);
                let mut mark = mark.await?;
                if is_uncertain(survey.copies(key)) {
                    mark.time = later(mark.time, CLOCK_BLOCK);
                }
                mark
            }
            None if matches!(decision, Decision::FirstStart) => ClockMark {
                time: known,
                source: TimeSource::Unknown,
            },
            None => ClockMark {
                time: later(known.max(heard).max(active), CLOCK_MARGIN),
                source: TimeSource::Unknown,
            },
        };

        let key = RecordKey::Signers;
        let decision = survey.decide(key, fresh);
        let is_first = matches!(decision, Decision::FirstStart);
        let signers = match chosen(&decision) {
            Some(copy) => {
                let signers = self.load_again(survey, key, copy, value, pause, read_signers);
                signers.await?
            }
            None => SignerList {
                // Commands to an identity that others know already can be recorded ones.
                floor: if is_first && reset != Some(ResetForm::KeepIdentities) {
                    0
                } else {
                    clock.time.max(time).0
                },
                ..SignerList::EMPTY
            },
        };
        let _ = restore(RecordValue::Signers(&signers));

        Ok(Values {
            settings,
            keys,
            created,
            clock,
            signers,
            signers_lost: chosen(&decision).is_none() && !is_first,
            vacate,
            identity_revs,
            last_known_good,
            refused,
            without_row,
        })
    }

    // ---- Writing ----

    /// Writes what is missing or older. Returns whether the random numbers are good.
    #[allow(
        clippy::too_many_arguments,
        reason = "they are the whole state of a start"
    )]
    async fn write_values(
        &mut self,
        conditions: &Conditions<'_>,
        fresh: bool,
        survey: &Survey,
        values: &mut Values,
        mut rng: Option<&mut ChaCha20Rng>,
        report: &mut Report,
        dirty: &mut Vec<RecordKey, CORE_RECORDS>,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> bool {
        let config = &conditions.config;
        let mut random = rng.is_some();
        for key in core_records() {
            let decision = survey.decide(key, fresh);
            if matches!(decision, Decision::SafeMode { .. }) {
                continue;
            }
            // What an interrupted factory reset leaves half written is no damage.
            let mut event = decision.event().filter(|_| !fresh);
            let mut saved = Outcome::Saved;
            if let RecordKey::Identity(slot) = key
                && slot_of(&values.keys, slot).is_none()
            {
                let needed = needs_identity(config, &values.settings, slot);
                if needed && let Some(rng) = rng.as_deref_mut() {
                    saved = self
                        .create(slot, conditions, values, rng, value, pause)
                        .await;
                    random &= saved != Outcome::NoRoom;
                }
                event = event.filter(|_| !survey.never_had(key));
            } else {
                match &decision {
                    Decision::Use { rewrite: None, .. } => {}
                    Decision::Use {
                        value: from,
                        rewrite: Some(to),
                        ..
                    } if key != RecordKey::ClockMark => {
                        let to = match to {
                            CoreArea::A => Area::A,
                            CoreArea::B => Area::B,
                        };
                        saved = self.copy(key, *from, to, value, pause).await;
                    }
                    Decision::Restore { .. } => {
                        saved = self.copy_to_both(key, value, pause).await;
                    }
                    Decision::Replace {
                        with: Replacement::NoClient,
                        ..
                    } => {}
                    _ => {
                        let key = Key::Core(key);
                        let rev = self.next_rev(key);
                        let mut value = Wiped(value);
                        let bytes = encode_new(key, config, values, rev, &mut value);
                        if let Some(bytes) = bytes {
                            saved = self.write_now(key, bytes, pause).await;
                        }
                    }
                }
                // Wherever the passwords are, the ones before them must not be.
                if key == RecordKey::Access
                    && self.writable.last_known_good
                    && let Decision::Use {
                        value: from, rev, ..
                    } = decision
                    && survey.copies(key)[2].rev() < Some(rev)
                {
                    let copied = self
                        .copy(key, from, Area::LastKnownGood, value, pause)
                        .await;
                    saved = Outcome::of_two(saved, copied);
                }
            }
            if saved != Outcome::Saved {
                report.unsaved = true;
                // An identity that is nowhere is not used, so there is nothing to save later.
                if !matches!(key, RecordKey::Identity(slot) if slot_of(&values.keys, slot).is_none())
                {
                    let _ = dirty.push(key);
                }
            }
            match event {
                Some(Event::CopyRepaired(CoreArea::A)) => report.repaired[0] += 1,
                Some(Event::CopyRepaired(CoreArea::B)) => report.repaired[1] += 1,
                Some(event) => {
                    let _ = report.lost.push((key, event));
                }
                None => {}
            }
        }

        for (row, vacate) in client_rows().zip(values.vacate) {
            if !vacate {
                continue;
            }
            let key = Key::Core(RecordKey::Client(row));
            let rev = self.next_rev(key);
            let saved = match encode_client(None, 0, rev, value) {
                Ok(bytes) => self.write_now(key, bytes, pause).await,
                Err(_) => Outcome::NoRoom,
            };
            if saved != Outcome::Saved {
                report.unsaved = true;
                let _ = dirty.push(RecordKey::Client(row));
            }
        }
        // Last, so that a store that is not complete does not look like one that is.
        if !report.unsaved {
            report.unsaved = !self.complete_formats(survey, values).await;
        }
        random
    }

    /// Creates an identity and saves it. It is used only if at least one core area has it.
    /// [`Outcome::NoRoom`] means that the random numbers are bad.
    async fn create(
        &mut self,
        slot: IdentitySlot,
        conditions: &Conditions<'_>,
        values: &mut Values,
        rng: &mut ChaCha20Rng,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Outcome {
        let other = match slot {
            IdentitySlot::Endpoint => IdentitySlot::Relay,
            IdentitySlot::Relay => IdentitySlot::Endpoint,
        };
        let avoid = slot_of(&values.keys, other).map(|keys| keys.public().node_hash());
        let Some(keys) = (0..KEY_TRIES).find_map(|_| IdentityKeys::try_create(rng, avoid)) else {
            return Outcome::NoRoom;
        };
        let created = conditions.time.map_or(values.clock.time, |(time, _)| time);
        let key = Key::Core(RecordKey::Identity(slot));
        let rev = self.next_rev(key);
        let mut value = Wiped(value);
        let record = IdentityRecord {
            keys: &keys,
            created,
        };
        let saved = match encode_identity(Some(record), rev, &mut value) {
            Ok(bytes) => self.write_now(key, bytes, pause).await,
            Err(_) => Outcome::Failed,
        };
        if !matches!(saved, Outcome::Saved | Outcome::OneCopy) {
            return Outcome::Failed;
        }
        let index = slot as usize;
        if let (Some(to), Some(at), Some(revision)) = (
            values.keys.get_mut(index),
            values.created.get_mut(index),
            values.identity_revs.get_mut(index),
        ) {
            (*to, *at, *revision) = (Some(keys), created, rev);
        }
        saved
    }

    /// Copies a record as it is, with its revision, and with fields of newer firmware.
    async fn copy(
        &mut self,
        key: RecordKey,
        from: Area,
        to: Area,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Outcome {
        let key = Key::Core(key);
        let mut value = Wiped(value);
        match self.fetch(from, key, &mut value, pause).await {
            Ok(Loaded::Found(bytes)) => self.write_now_to(to, key, bytes, pause).await,
            _ => Outcome::Failed,
        }
    }

    /// Copies a record from the last known good settings to both core areas.
    async fn copy_to_both(
        &mut self,
        key: RecordKey,
        value: &mut [u8],
        pause: &mut impl AsyncFnMut(),
    ) -> Outcome {
        let key = Key::Core(key);
        let rev = self.next_rev(key);
        let mut value = Wiped(value);
        let loaded = self
            .fetch(Area::LastKnownGood, key, &mut value, pause)
            .await;
        let Ok(Loaded::Found(bytes)) = loaded else {
            return Outcome::Failed;
        };
        let end = VALUE_OFFSET + bytes.len();
        let Some(bytes) = value.get_mut(VALUE_OFFSET..end) else {
            return Outcome::Failed;
        };
        if let Some(field) = bytes.get_mut(1..HEADER_SIZE) {
            field.copy_from_slice(&rev.to_le_bytes());
        }
        self.write_now(key, bytes, pause).await
    }

    /// Says in each store what it has, if that is not there yet. False if that failed.
    async fn complete_formats(&mut self, survey: &Survey, values: &Values) -> bool {
        let [a, b, good] = self.formats;
        let known = |format: Option<FormatRecord>| format.unwrap_or_default().known;
        let mut core = known(a)
            .and(known(b))
            .with(Key::Format)
            .with(Key::Core(RecordKey::Client(ClientRow(0))));
        let mut last_known_good = known(good)
            .with(Key::Format)
            .with(Key::Core(RecordKey::Access));
        for key in SINGLE_RECORDS {
            let copies = survey.copies(key);
            let has_record = match key {
                RecordKey::Identity(slot) => {
                    slot_of(&values.keys, slot).is_some()
                        || copies.iter().any(|copy| copy.rev().is_some())
                }
                _ => true,
            };
            // One that is not there would count as lost again at each start.
            core = if has_record {
                core.with(Key::Core(key))
            } else {
                core.without(Key::Core(key))
            };
            if copies[2].rev().is_some() {
                last_known_good = last_known_good.with(Key::Core(key));
            }
        }
        let mut complete = true;
        for (area, old, known) in [
            (Area::B, b, core),
            (Area::A, a, core),
            (Area::LastKnownGood, good, last_known_good),
        ] {
            let may_write = area != Area::LastKnownGood || self.writable.last_known_good;
            if may_write && old != Some(FormatRecord { known }) {
                complete &= self.write_format(area, known).await == Outcome::Saved;
            }
        }
        complete
    }
}

/// Whether the node needs this identity now. The core creates that of a relay that is turned on
/// later.
fn needs_identity(config: &NodeConfig, settings: &Settings, slot: IdentitySlot) -> bool {
    match slot {
        IdentitySlot::Endpoint => config.profile.endpoint().is_some(),
        IdentitySlot::Relay => config.profile.has_relay() && settings.relay != RelayMode::Disabled,
    }
}

fn slot_of(keys: &[Option<IdentityKeys>; 2], slot: IdentitySlot) -> Option<&IdentityKeys> {
    let [endpoint, relay] = keys;
    match slot {
        IdentitySlot::Endpoint => endpoint.as_ref(),
        IdentitySlot::Relay => relay.as_ref(),
    }
}

/// The copies in the two core areas are not the same, so a save may be lost.
fn is_uncertain([a, b, _]: Copies) -> bool {
    a.rev().is_none() || a.rev() != b.rev()
}

fn later(time: EpochSecs, seconds: u32) -> EpochSecs {
    EpochSecs(time.0.saturating_add(seconds))
}

/// Gives each client its newest times. If it was in two rows, those of both count.
fn restore_times(
    replay: &ReplayRecord<'_>,
    owners: &[Option<(PublicKey, IdentitySlot)>],
    vacate: &[bool],
    restore: &mut Restore<'_>,
) {
    for (row, owner) in client_rows().zip(owners) {
        let Some((key, _)) = owner else { continue };
        let Some((last_command, last_request)) = replay.times(row, key) else {
            continue;
        };
        let in_use = client_rows()
            .zip(owners.iter().zip(vacate))
            .find(|(_, (other, vacate))| *other == owner && !**vacate);
        if let Some((row, _)) = in_use {
            // The client was put there before.
            let _ = restore(RecordValue::Replay {
                row,
                last_command,
                last_request,
            });
        }
    }
}

/// A record of a new node, or the clock mark after an uncertain one. `None` if it does not fit.
fn encode_new<'v>(
    key: Key,
    config: &NodeConfig,
    values: &Values,
    rev: u32,
    value: &'v mut [u8],
) -> Option<&'v [u8]> {
    let Key::Core(key) = key else { return None };
    match key {
        RecordKey::Settings => encode_settings(&values.settings, rev, value),
        RecordKey::Access => encode_access(&values.settings.access, rev, value),
        RecordKey::Regions => encode_regions(&RegionMeta::EMPTY, &[], rev, value),
        RecordKey::Channels => encode_channels(&code_channels(config), None, rev, value),
        RecordKey::Signers => encode_signers(&values.signers, rev, value),
        RecordKey::ClockMark => encode_clock_mark(values.clock, rev, value),
        RecordKey::Replay => encode_replay(&[], rev, value),
        // A client that is not there needs no record, and identities are created elsewhere.
        _ => return None,
    }
    .ok()
}
