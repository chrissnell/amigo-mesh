extern crate std;

mod model;

use std::boxed::Box;
use std::string::String;
use std::sync::LazyLock;
use std::vec::Vec;
use std::{format, vec};

use amigo_radio::{Dbm, Hertz};
use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::SeedableRng;

use super::*;
use crate::command::{Answered, Reply};
use crate::core::Core;
use crate::core::tests::{self, Node, RADIO, boot};
use crate::event::{Actions, Event, RecordKey, RecordRef, RecordValue, StoredRegion};
use crate::limits::CoreResources;
use crate::settings::{RadioValues, Settings};
use crate::types::{
    AdvertTimers, AirtimeSnapshot, ClientEntry, EpochSecs, IdentityKeys, LocalOrigin, Permissions,
    RegionChoice, RegionId, RegionMeta, SignerList, SignerRow, SignerSource, SleepSnapshot,
};

const RELAY: IdentitySlot = IdentitySlot::Relay;
/// The three rows of clients, and the signers that the last two belong to.
const ADMIN: usize = 0;
const SIGNER: usize = 1;
const OTHER: usize = 2;

const fn radio(megahertz: u32) -> RadioValues {
    RadioValues {
        frequency: Some(Hertz(megahertz * 1_000_000)),
        ..RADIO
    }
}

fn set_radio(megahertz: u32) -> String {
    format!("set radio {megahertz}.0,62.5,8,5")
}

/// The keys of the node, 1 and 2, and of its clients. Calculating them for each start would take
/// most of the time of these tests.
fn keys(n: u8) -> IdentityKeys {
    static KEYS: LazyLock<[IdentityKeys; 5]> =
        LazyLock::new(|| [1, 2, 10, 11, 12].map(tests::keys));
    let place = [1, 2, 10, 11, 12].iter().position(|known| *known == n);
    KEYS[place.unwrap()].clone()
}

/// What is saved, as far as trials need it.
#[derive(Clone, Debug, PartialEq)]
struct Disk {
    settings: Settings,
    regions: RegionMeta,
}

impl Disk {
    fn new() -> Self {
        let mut settings = boot().settings;
        for identity in &mut settings.identities {
            (identity.advert_interval, identity.flood_advert_interval) = (0, 0);
        }
        Self {
            settings,
            regions: RegionMeta {
                default: Some(WEST),
                next_id: 3,
                ..RegionMeta::EMPTY
            },
        }
    }
}

const WEST: RegionId = RegionId(1);
const EAST: RegionId = RegionId(2);

/// What happens to the saves of one call, by their order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Fails(u8),
    /// The power goes when it has reached the disk. Before that is the same as after the save
    /// before it, or as a restart without any.
    Cut(u8),
}

/// A node with an admin and two signers, and what it has saved and said.
struct Lab {
    node: Node,
    disk: Disk,
    notes: Vec<Note>,
    /// Replies at the node itself.
    replies: Vec<String>,
    number: u32,
    fault: Option<Fault>,
    /// Saves wait until [`Lab::finish`].
    hold: bool,
    held: Vec<(PersistToken, RecordKey)>,
    /// How many saves could have failed.
    saves: u8,
    /// What the newest start found, if there was one since this was taken. Not if a save failed
    /// during that start, because another one from there would be different.
    started: Option<(Disk, StartKind, Option<SleepSnapshot>)>,
}

fn entry(n: u8, rights: u8) -> ClientEntry {
    ClientEntry {
        permissions: Permissions(rights),
        pinned: rights == 0,
        ..ClientEntry::new(RELAY, *keys(n).public())
    }
}

fn start_node(disk: &Disk, start: StartKind, sleep: Option<SleepSnapshot>) -> Node {
    let mut state = boot();
    state.keys = [Some(keys(1)), Some(keys(2))];
    state.settings = disk.settings.clone();
    (state.start, state.sleep) = (start, sleep);
    let mut tables = CoreResources::<1, 6, 1, 2, 1, 1, 1, 2, 1, 1>::new();
    let mut signers = SignerList::EMPTY;
    for (row, n) in [(0, 11), (1, 12)] {
        signers.rows[row] = Some(SignerRow {
            key: *keys(n).public(),
            source: SignerSource::Operator,
            removed: false,
            last_number: 0,
            last_signature: [0; 4],
        });
    }
    let region = |id, name| StoredRegion {
        id,
        parent: RegionId::WILDCARD,
        name,
        allow_floods: true,
    };
    let clients = [(10, 3), (11, 0), (12, 0)].map(|(n, rights)| entry(n, rights));
    tables.restore(RecordValue::Signers(&signers)).unwrap();
    for (row, client) in (0..).map(ClientRow).zip(&clients) {
        tables.restore(RecordValue::Client(row, client)).unwrap();
    }
    let regions = RecordValue::Regions {
        meta: disk.regions,
        rows: &[region(WEST, "west"), region(EAST, "east")],
    };
    tables.restore(regions).unwrap();
    let now = Instant::from_micros(1_000_000);
    let rng = ChaCha20Rng::from_seed([7; 32]);
    Node {
        core: Core::new(Box::leak(Box::new(tables)), state, rng, now),
        out: Actions::new(),
        now,
    }
}

impl Lab {
    fn new() -> Self {
        Self::start(&Disk::new(), StartKind::PowerOn, None, None)
    }

    fn start(
        disk: &Disk,
        start: StartKind,
        sleep: Option<SleepSnapshot>,
        fault: Option<Fault>,
    ) -> Self {
        let mut lab = Self {
            node: start_node(disk, start, sleep),
            disk: disk.clone(),
            notes: Vec::new(),
            replies: Vec::new(),
            number: 0,
            fault,
            hold: false,
            held: Vec::new(),
            saves: 0,
            started: None,
        };
        lab.settle();
        lab
    }

    /// Carries out what is asked for, until the node has nothing more to do now.
    fn carry_out(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Persist { token, key, .. } => self.held.push((token, key)),
                Action::Note(note) => self.notes.push(note),
                Action::CommandReply(slot) => {
                    self.replies.push(self.node.core.reply(slot).text.into());
                }
                _ => {}
            }
        }
        while !self.hold && !self.held.is_empty() {
            self.save();
        }
    }

    /// Ends the oldest save.
    fn save(&mut self) {
        let (token, key) = self.held.remove(0);
        let mut landed = true;
        if matches!(key, RecordKey::Settings | RecordKey::Regions) {
            self.saves += 1;
            let mut cut = false;
            match &mut self.fault {
                Some(Fault::Fails(0)) => (landed, self.fault) = (false, None),
                Some(Fault::Cut(0)) => (cut, self.fault) = (true, None),
                Some(Fault::Fails(n) | Fault::Cut(n)) => *n -= 1,
                None => {}
            }
            if landed {
                match self.node.core.record(key) {
                    RecordRef::Settings(settings) => self.disk.settings = settings.clone(),
                    RecordRef::Regions { meta, .. } => self.disk.regions = *meta,
                    other => panic!("{other:?}"),
                }
            }
            if cut {
                self.restart(StartKind::PowerOn, None);
                return;
            }
        }
        let result = if landed {
            Ok(())
        } else {
            Err(PersistError::Flash)
        };
        let actions = self.node.handle(Event::Persisted { token, result });
        self.carry_out(actions);
    }

    fn finish(&mut self) {
        self.hold = false;
        self.carry_out(Vec::new());
        self.settle();
    }

    fn settle(&mut self) {
        for _ in 0..30 {
            let due = self.node.core.next_deadline();
            if due.is_none_or(|due| due > self.node.now) {
                return;
            }
            let actions = self.node.handle(Event::Tick);
            self.carry_out(actions);
        }
        panic!("it is always due");
    }

    fn restart(&mut self, start: StartKind, sleep: Option<SleepSnapshot>) {
        let (notes, number) = (core::mem::take(&mut self.notes), self.number);
        let from = (self.disk.clone(), start, sleep);
        let after = Self::start(&from.0, start, from.2.clone(), self.fault);
        *self = Self {
            notes: [notes, after.notes].concat(),
            number,
            saves: self.saves + after.saves,
            // The power can be cut during this start already.
            started: after
                .started
                .clone()
                .or((after.fault == self.fault).then_some(from)),
            ..after
        };
    }

    /// Deep sleep, which takes no time here. The memory for it can be lost.
    fn sleep(&mut self, keeps: bool) {
        let sleep = self.snapshot();
        self.restart(StartKind::Wake, keeps.then_some(sleep));
    }

    fn snapshot(&self) -> SleepSnapshot {
        let mut sleep = SleepSnapshot {
            budget: Duration::ZERO,
            budget_age: Duration::ZERO,
            seen: [None; SleepSnapshot::SEEN],
            adverts: [AdvertTimers::default(); 2],
            trials: [None; 3],
            last_timestamp: EpochSecs(0),
        };
        let mut airtime = AirtimeSnapshot {
            bins: [0; AirtimeSnapshot::BINS],
            position: 0,
            minute_age: 0,
        };
        self.node
            .core
            .snapshot(self.node.now, &mut sleep, &mut airtime);
        sleep
    }

    fn pass(&mut self, minutes: u64) {
        self.node.pass(Duration::from_secs(60 * minutes));
        let actions = self.node.handle(Event::Tick);
        self.carry_out(actions);
        self.settle();
    }

    fn origin(&self, who: usize) -> Origin {
        match who {
            ADMIN => Origin::StockAdmin {
                client: ClientId::new(0, 0),
                identity: RELAY,
            },
            _ => Origin::Signed {
                signer: SignerId(who as u8 - 1),
                identity: RELAY,
            },
        }
    }

    fn login(&mut self, who: usize) {
        let origin = Origin::StockAdmin {
            client: ClientId::new(who as u8, 0),
            identity: RELAY,
        };
        self.heard(Confirm::Login, origin);
    }

    fn heard(&mut self, what: Confirm, origin: Origin) {
        let (_, actions) = self.node.with(|ctx| on_confirm(ctx, what, origin));
        self.carry_out(actions);
        self.settle();
    }

    /// A command over the mesh, as `server` and `signer` pass it on. If it is signed, its reply
    /// waits for [`Lab::reply`]. Returns what was answered at once.
    fn command(&mut self, who: usize, line: &str) -> String {
        let origin = self.origin(who);
        let signed = who != ADMIN;
        self.number += u32::from(signed);
        let number = signed.then_some(self.number);
        let (text, actions) = self.node.with(|ctx| {
            let mut reply = Reply::new("");
            let answered = command::on_line(ctx, origin, None, line, &mut reply);
            on_confirm(ctx, Confirm::Command { number }, origin);
            match answered {
                Answered::Now(_) => reply.as_str().into(),
                Answered::Later(_) => String::new(),
            }
        });
        self.carry_out(actions);
        self.settle();
        text
    }

    fn reply(&mut self, who: usize) {
        let (origin, number) = (self.origin(who), self.number);
        self.node.with(|ctx| on_reply_sent(ctx, origin, number));
    }

    /// A signed command, and its reply goes out.
    fn signed(&mut self, who: usize, line: &str) {
        self.command(who, line);
        self.reply(who);
    }

    fn usb(&mut self, line: &str) -> Option<String> {
        self.replies.clear();
        let from = LocalOrigin::Usb;
        let actions = self.node.handle(Event::Command { from, line });
        self.carry_out(actions);
        self.settle();
        self.replies.pop()
    }

    /// The time that is left.
    fn left(&self, kind: TrialKind) -> Option<u64> {
        let trials = self.node.core.status().trials;
        trials[index(kind)].map(|trial| trial.left.as_secs().div_ceil(60))
    }

    fn in_use(&self) -> RadioValues {
        self.node.cfg().radio()
    }

    fn power(&self) -> Dbm {
        self.node.core.settings().tx_power
    }

    fn region(&self) -> Option<RegionId> {
        self.node.core.regions().meta().default
    }

    fn take_notes(&mut self) -> Vec<Note> {
        core::mem::take(&mut self.notes)
    }

    /// A node with a trial of this kind. Nobody has sent anything since it began.
    fn on_trial(kind: TrialKind) -> Self {
        let mut lab = Self::new();
        lab.begin(kind);
        lab.take_notes();
        lab
    }

    fn begin(&mut self, kind: TrialKind) {
        match kind {
            TrialKind::Radio => {
                self.command(ADMIN, &set_radio(915));
                self.restart(StartKind::Reboot, None);
            }
            TrialKind::Power => {
                self.command(ADMIN, "set tx 5");
            }
            TrialKind::DefaultRegion => {
                self.command(ADMIN, "region default east");
            }
        }
        assert!(self.is_new(kind));
        assert_eq!(self.left(kind), Some(15));
    }

    /// Whether the value on trial is in use, and not the old one.
    fn is_new(&self, kind: TrialKind) -> bool {
        let (new, old) = match kind {
            TrialKind::Radio => (self.in_use() == radio(915), self.in_use() == RADIO),
            TrialKind::Power => (
                self.power() == Dbm::from_whole(5),
                self.power() == Dbm::from_whole(22),
            ),
            TrialKind::DefaultRegion => (self.region() == Some(EAST), self.region() == Some(WEST)),
        };
        assert_ne!(new, old);
        new
    }

    /// Whether it is kept in the end, here and on the disk.
    #[track_caller]
    fn is_kept(&mut self, kind: TrialKind) -> bool {
        let kept = self.left(kind).is_none() && self.is_new(kind);
        self.pass(16);
        assert_eq!(self.is_new(kind), kept);
        assert_eq!(self.left(kind), None);
        self.restart(StartKind::Reboot, None);
        assert_eq!(self.is_new(kind), kept, "after a restart");
        assert_eq!(self.left(kind), None);
        let why = RevertReason::TimeOut;
        let end = if kept {
            Note::TrialKept(kind)
        } else {
            Note::TrialReverted { kind, why }
        };
        assert_eq!(self.take_notes(), [end]);
        kept
    }
}

// ---- What confirms ----

#[test]
fn admin_confirms_with_a_login_and_a_command() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        lab.login(ADMIN);
        assert!(lab.left(kind).is_some());
        lab.command(ADMIN, "ver");
        assert!(lab.is_kept(kind));
    }
}

#[test]
fn login_alone_does_not_confirm() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        lab.login(ADMIN);
        lab.login(ADMIN);
        assert!(!lab.is_kept(kind));
    }
}

#[test]
fn command_from_old_session_does_not_confirm() {
    for kind in KINDS {
        let mut lab = Lab::new();
        lab.login(ADMIN);
        lab.command(ADMIN, "ver");
        lab.begin(kind);
        lab.take_notes();
        lab.command(ADMIN, "ver");
        lab.command(ADMIN, "ver");
        assert!(!lab.is_kept(kind));
    }
}

#[test]
fn login_of_one_and_command_of_another_do_not_confirm() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        lab.login(OTHER);
        lab.command(ADMIN, "ver");
        assert!(!lab.is_kept(kind));
    }
}

#[test]
fn second_signed_command_confirms() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        lab.signed(SIGNER, "ver");
        assert!(lab.left(kind).is_some());
        lab.command(SIGNER, "ver");
        assert!(lab.is_kept(kind));
    }
}

#[test]
fn one_signed_command_does_not_confirm() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        lab.signed(SIGNER, "ver");
        assert!(!lab.is_kept(kind));
    }
}

/// The second one came before our reply went out, so it says nothing about that reply. The one
/// after it does.
#[test]
fn signed_command_before_our_reply_does_not_confirm() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        lab.command(SIGNER, "ver");
        lab.command(SIGNER, "ver");
        assert!(lab.left(kind).is_some());
        lab.reply(SIGNER);
        assert!(lab.left(kind).is_some());
        lab.command(SIGNER, "ver");
        assert!(lab.is_kept(kind));
    }
}

/// It has the same number. `signer` does not even pass it on.
#[test]
fn signed_retry_does_not_confirm() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        lab.signed(SIGNER, "ver");
        let what = Confirm::Command {
            number: Some(lab.number),
        };
        let origin = lab.origin(SIGNER);
        lab.heard(what, origin);
        assert!(!lab.is_kept(kind));
    }
}

#[test]
fn signed_commands_of_two_signers_do_not_confirm() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        lab.signed(SIGNER, "ver");
        lab.signed(OTHER, "ver");
        assert!(!lab.is_kept(kind));
    }
}

/// A login with a password shows nothing for a signature, and the other way round.
#[test]
fn login_and_signed_command_do_not_confirm_together() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        lab.login(SIGNER);
        lab.command(SIGNER, "ver");
        assert!(lab.left(kind).is_some());
        // Also if the node sleeps in between, and knows only the row of the client.
        lab.login(SIGNER);
        lab.sleep(true);
        lab.command(SIGNER, "ver");
        assert!(!lab.is_kept(kind));
    }
}

#[test]
fn our_own_other_identity_does_not_confirm() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        let key = *keys(1).public();
        let (client, _) = lab.node.with(|ctx| {
            let placed = ctx.clients.login(RELAY, &key, Permissions(3), false);
            placed.unwrap().slot()
        });
        let origin = Origin::StockAdmin {
            client,
            identity: RELAY,
        };
        lab.heard(Confirm::Login, origin);
        lab.heard(Confirm::Command { number: None }, origin);
        assert!(!lab.is_kept(kind));
    }
}

#[test]
fn nothing_confirms_on_temporary_radio() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        let temporary = |lab: &mut Lab, values| {
            let (result, _) = lab
                .node
                .with(|ctx| change::set_temporary_radio(ctx, values));
            result.unwrap();
        };
        temporary(&mut lab, Some(radio(868)));
        lab.login(ADMIN);
        lab.command(ADMIN, "ver");
        lab.signed(SIGNER, "ver");
        lab.command(SIGNER, "ver");
        assert!(lab.left(kind).is_some());
        temporary(&mut lab, None);
        lab.command(ADMIN, "ver");
        // Its reply goes out on temporary values.
        lab.command(SIGNER, "ver");
        temporary(&mut lab, Some(radio(868)));
        lab.reply(SIGNER);
        temporary(&mut lab, None);
        lab.command(SIGNER, "ver");
        assert!(!lab.is_kept(kind));
    }
}

/// In MeshCore, the settings that wait for a restart would begin here, and nothing would undo them.
#[test]
fn tempradio_end_does_not_apply_pending_radio() {
    let mut lab = Lab::new();
    lab.command(ADMIN, &set_radio(915));
    lab.command(ADMIN, "tempradio 868.0,62.5,8,5,1");
    lab.node.pass(Duration::from_secs(3));
    lab.settle();
    assert_eq!(lab.in_use(), radio(868));
    lab.pass(2);
    assert_eq!(lab.in_use(), RADIO);
    assert_eq!(lab.node.core.settings().radio, radio(915));
    assert!(lab.node.core.settings().radio_trial.is_some());
}

/// The command that confirms puts a lower power on trial. Nobody has tested that one.
#[test]
fn confirming_command_can_begin_the_next_trial() {
    let mut lab = Lab::on_trial(TrialKind::Power);
    lab.login(ADMIN);
    lab.command(ADMIN, "set tx 2");
    assert_eq!(lab.power(), Dbm::from_whole(2));
    assert_eq!(lab.left(TrialKind::Power), Some(15));
    lab.command(ADMIN, "ver");
    lab.pass(16);
    assert_eq!(lab.power(), Dbm::from_whole(22));
}

// ---- The end ----

#[test]
fn region_default_reverts_to_old() {
    for to in ["east", "<null>"] {
        let mut lab = Lab::new();
        lab.command(ADMIN, &format!("region default {to}"));
        assert_ne!(lab.region(), Some(WEST));
        // A second one goes back to the same.
        lab.command(ADMIN, "region default east");
        lab.pass(14);
        assert_eq!(lab.region(), Some(EAST));
        lab.pass(1);
        assert_eq!(lab.region(), Some(WEST));
        assert_eq!(lab.disk.regions.default, Some(WEST));
        assert_eq!(lab.disk.regions.trial, None);
    }
}

#[test]
fn restart_reverts_and_says_so() {
    for kind in KINDS {
        for start in [StartKind::PowerOn, StartKind::Reboot, StartKind::Crash] {
            let mut lab = Lab::on_trial(kind);
            lab.restart(start, None);
            assert!(!lab.is_new(kind));
            let why = RevertReason::Restart;
            assert_eq!(lab.take_notes(), [Note::TrialReverted { kind, why }]);
            lab.restart(start, None);
            assert_eq!(lab.take_notes(), []);
        }
    }
}

/// Also if that cannot be saved. The next start does it again.
#[test]
fn trial_ends_with_broken_flash() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        lab.fault = Some(Fault::Fails(0));
        lab.pass(15);
        assert!(!lab.is_new(kind));
        assert_eq!(lab.left(kind), None);
        let why = RevertReason::TimeOut;
        let notes = lab.take_notes();
        assert!(notes.contains(&Note::TrialReverted { kind, why }));
        lab.restart(StartKind::PowerOn, None);
        assert!(!lab.is_new(kind));
    }
}

/// The save of a confirmation fails. The trial goes on, and the next command confirms it.
#[test]
fn failed_confirmation_can_be_repeated() {
    for kind in KINDS {
        for again in [true, false] {
            let mut lab = Lab::on_trial(kind);
            lab.login(ADMIN);
            lab.fault = Some(Fault::Fails(0));
            lab.command(ADMIN, "ver");
            assert!(lab.left(kind).is_some());
            lab.take_notes();
            if again {
                lab.command(ADMIN, "ver");
            }
            assert_eq!(lab.is_kept(kind), again);
        }
    }
}

/// The time runs out while another change is being saved.
#[test]
fn end_waits_for_another_change() {
    let mut lab = Lab::on_trial(TrialKind::Power);
    lab.hold = true;
    lab.usb("set name a");
    lab.pass(20);
    assert!(lab.is_new(TrialKind::Power));
    lab.finish();
    assert!(!lab.is_new(TrialKind::Power));
    assert_eq!(lab.disk.settings.identities[0].name.as_str(), "a");
}

/// A radio trial, one of the power and one of the region end one after the other.
#[test]
fn all_trials_run_at_once() {
    for keep in [true, false] {
        let mut lab = Lab::on_trial(TrialKind::Radio);
        for kind in [TrialKind::Power, TrialKind::DefaultRegion] {
            lab.begin(kind);
        }
        lab.signed(SIGNER, "ver");
        if keep {
            lab.command(SIGNER, "ver");
        } else {
            lab.pass(15);
        }
        for kind in KINDS {
            assert_eq!(lab.left(kind), None);
            assert_eq!(lab.is_new(kind), keep, "{kind:?}");
        }
        lab.restart(StartKind::PowerOn, None);
        for kind in KINDS {
            assert_eq!(lab.is_new(kind), keep, "{kind:?}");
        }
    }
}

/// A command from before a trial counts for older trials only.
#[test]
fn messages_count_for_trials_that_ran_already() {
    let mut lab = Lab::on_trial(TrialKind::Power);
    lab.login(ADMIN);
    // By somebody else, because the admin's own command would confirm the first one.
    let (signer, east) = (lab.origin(SIGNER), RegionChoice::Named(EAST));
    let save = |ctx: &mut Ctx<'_, '_>| change::save_regions(ctx, Some(east), signer);
    let (result, actions) = lab.node.with(save);
    assert!(result.is_ok());
    lab.carry_out(actions);
    lab.command(ADMIN, "ver");
    assert_eq!(lab.left(TrialKind::Power), None);
    assert_eq!(lab.left(TrialKind::DefaultRegion), Some(15));
    lab.command(ADMIN, "ver");
    lab.pass(15);
    assert!(lab.is_new(TrialKind::Power));
    assert!(!lab.is_new(TrialKind::DefaultRegion));
}

// ---- The radio is set again ----

/// The values on trial stay in use with a time of their own, also if nothing that is saved
/// speaks of a trial any more.
#[test]
fn second_radio_change_does_not_end_the_timer() {
    /// What was set as the second, where, and what is used after the time.
    const CHANGES: [(u32, bool, RadioValues); 3] = [
        (433, false, RADIO),
        // Back to the confirmed value.
        (869, false, RADIO),
        (433, true, radio(433)),
    ];
    let second = |(megahertz, usb, _): (u32, bool, RadioValues)| {
        let mut lab = Lab::on_trial(TrialKind::Radio);
        lab.pass(10);
        let line = match megahertz {
            869 => "set radio 869.525,62.5,8,5".into(),
            other => set_radio(other),
        };
        if usb {
            lab.usb(&line);
        } else {
            lab.command(ADMIN, &line);
        }
        assert_eq!(lab.in_use(), radio(915));
        assert_eq!(lab.left(TrialKind::Radio), Some(15), "it starts again");
        assert_eq!(lab.take_notes(), []);
        lab
    };
    let reverted = |why| Note::TrialReverted {
        kind: TrialKind::Radio,
        why,
    };
    for change in CHANGES {
        let (megahertz, usb, after) = change;
        let armed = megahertz == 433 && !usb;

        let mut lab = second(change);
        lab.pass(14);
        assert_eq!(lab.in_use(), radio(915));
        lab.pass(1);
        assert_eq!(lab.in_use(), after);
        assert_eq!(lab.node.core.settings().radio, after);
        assert_eq!(lab.disk.settings.radio_trial, None);
        assert_eq!(lab.take_notes(), [reverted(RevertReason::TimeOut)]);

        // After a sleep, nobody knows the values that were in use. An armed trial still waits.
        let mut lab = second(change);
        lab.sleep(true);
        assert_eq!(lab.in_use(), after);
        assert_eq!(lab.left(TrialKind::Radio), None);
        assert_eq!(lab.take_notes(), [reverted(RevertReason::Restart)]);
        assert_eq!(lab.disk.settings.radio_trial.is_some(), armed);

        let mut lab = second(change);
        lab.restart(StartKind::Reboot, None);
        if armed {
            assert_eq!(lab.in_use(), radio(433), "its trial begins");
            assert_eq!(lab.left(TrialKind::Radio), Some(15));
            lab.pass(15);
            assert_eq!(lab.in_use(), RADIO);
        } else {
            assert_eq!(lab.in_use(), after);
            assert_eq!(lab.left(TrialKind::Radio), None);
        }

        let mut lab = second(change);
        lab.login(ADMIN);
        lab.command(ADMIN, "ver");
        assert_eq!(lab.take_notes(), [Note::TrialKept(TrialKind::Radio)]);
        lab.pass(16);
        assert_eq!(lab.in_use(), radio(915));
        let trial = lab.disk.settings.radio_trial;
        assert_eq!(trial.map(|trial| trial.old), armed.then_some(radio(915)));
    }
}

/// An admin under the new values sets others. That command also confirms those in use.
#[test]
fn confirming_command_can_set_the_radio_again() {
    let mut lab = Lab::on_trial(TrialKind::Radio);
    lab.login(ADMIN);
    lab.command(ADMIN, &set_radio(433));
    assert_eq!(lab.take_notes(), [Note::TrialKept(TrialKind::Radio)]);
    lab.restart(StartKind::Reboot, None);
    assert_eq!(lab.in_use(), radio(433));
    lab.pass(15);
    assert_eq!(lab.in_use(), radio(915));
}

#[test]
fn usb_change_ends_a_trial() {
    let mut lab = Lab::on_trial(TrialKind::Power);
    lab.usb("set tx 3");
    assert_eq!(lab.left(TrialKind::Power), None);
    lab.pass(16);
    assert_eq!(lab.power(), Dbm::from_whole(3));

    let mut lab = Lab::on_trial(TrialKind::DefaultRegion);
    lab.usb("region default east");
    assert_eq!(lab.left(TrialKind::DefaultRegion), None);
    lab.pass(16);
    assert_eq!(lab.region(), Some(EAST));

    // This one is not saved, so nothing tells of its end, and the next start goes back.
    let mut lab = Lab::on_trial(TrialKind::DefaultRegion);
    lab.usb("region remove west");
    assert_eq!(lab.usb("trial").as_deref(), Some("> none"));
    lab.take_notes();
    lab.pass(16);
    assert_eq!((lab.region(), lab.take_notes()), (Some(EAST), vec![]));
    lab.restart(StartKind::PowerOn, None);
    assert_eq!(lab.region(), Some(WEST));
}

// ---- Sleep ----

#[test]
fn trial_goes_on_after_sleep() {
    for kind in KINDS {
        // Who has logged in must still send a command, and only awake time counts.
        for (confirmed, signed) in [(true, false), (true, true), (false, false)] {
            let mut lab = Lab::on_trial(kind);
            lab.pass(10);
            if signed {
                lab.signed(SIGNER, "ver");
            } else {
                lab.login(ADMIN);
            }
            for _ in 0..3 {
                lab.sleep(true);
                lab.pass(1);
            }
            assert!(lab.is_new(kind));
            assert_eq!(lab.left(kind), Some(2));
            assert_eq!(lab.take_notes(), []);
            if confirmed {
                lab.command(if signed { SIGNER } else { ADMIN }, "ver");
                assert_eq!(lab.left(kind), None);
            }
            assert_eq!(lab.is_kept(kind), confirmed);
        }
    }
}

/// The reply to the signer was not sent before the node slept.
#[test]
fn unanswered_signed_command_is_forgotten_in_sleep() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        lab.command(SIGNER, "ver");
        lab.sleep(true);
        lab.command(SIGNER, "ver");
        assert!(!lab.is_kept(kind));
    }
}

/// A node that wakes for a moment only must not stay on trial for ever.
#[test]
fn short_wakes_use_up_the_time() {
    let mut lab = Lab::on_trial(TrialKind::Radio);
    for _ in 0..1800 {
        assert!(lab.is_new(TrialKind::Radio));
        lab.node.pass(Duration::from_millis(500));
        lab.sleep(true);
    }
    assert!(!lab.is_new(TrialKind::Radio));
}

#[test]
fn wake_without_a_snapshot_is_a_restart() {
    for kind in KINDS {
        let mut lab = Lab::on_trial(kind);
        lab.sleep(false);
        assert!(!lab.is_new(kind));
        let why = RevertReason::Restart;
        assert_eq!(lab.take_notes(), [Note::TrialReverted { kind, why }]);
    }
}

#[test]
fn waking_does_not_begin_a_radio_trial() {
    for keeps in [true, false] {
        let mut lab = Lab::new();
        lab.command(ADMIN, &set_radio(915));
        lab.sleep(keeps);
        assert_eq!(lab.in_use(), RADIO);
        lab.restart(StartKind::Reboot, None);
        assert_eq!(lab.in_use(), radio(915));
    }
}

// ---- Commands at the node ----

#[test]
fn trial_commands() {
    let mut lab = Lab::new();
    assert_eq!(lab.usb("trial").as_deref(), Some("> none"));
    for line in ["trial confirm", "trial revert"] {
        assert_eq!(lab.usb(line).as_deref(), Some("Err - no trial"));
        assert_ne!(lab.command(ADMIN, line), "");
        lab.command(SIGNER, line);
    }
    lab.command(ADMIN, &set_radio(915));
    assert_eq!(lab.usb("trial").as_deref(), Some("> radio after reboot"));

    for (line, keep) in [("1a|trial confirm", true), ("1a|trial revert", false)] {
        let mut lab = Lab::on_trial(TrialKind::Radio);
        lab.pass(5);
        lab.begin(TrialKind::Power);
        lab.begin(TrialKind::DefaultRegion);
        lab.command(ADMIN, &set_radio(433));
        let list = "> radio 15 min, tx 15 min, region default 15 min, radio after reboot";
        assert_eq!(lab.command(ADMIN, "trial"), list);
        lab.pass(3);
        lab.take_notes();
        assert_eq!(lab.usb(line).as_deref(), Some("1a|OK"));
        let expected = KINDS.map(|kind| match keep {
            true => Note::TrialKept(kind),
            false => Note::TrialReverted {
                kind,
                why: RevertReason::Command,
            },
        });
        assert_eq!(lab.take_notes(), expected);
        for kind in KINDS {
            assert_eq!(lab.is_new(kind), keep);
        }
        assert_eq!(lab.disk.settings.radio_trial.is_some(), keep);
    }
}

#[test]
fn armed_trial_ends_by_command() {
    for (line, after) in [("trial confirm", radio(915)), ("trial revert", RADIO)] {
        let mut lab = Lab::new();
        lab.command(ADMIN, &set_radio(915));
        assert_eq!(lab.usb(line).as_deref(), Some("OK"));
        assert_eq!(lab.in_use(), RADIO);
        assert_eq!(lab.usb("trial").as_deref(), Some("> none"));
        lab.restart(StartKind::Reboot, None);
        assert_eq!(lab.in_use(), after);
        assert_eq!(lab.left(TrialKind::Radio), None);
    }
}

#[test]
fn trial_commands_say_what_went_wrong() {
    let mut lab = Lab::on_trial(TrialKind::Power);
    lab.fault = Some(Fault::Fails(0));
    let failed = Some("Err - save failed");
    assert_eq!(lab.usb("trial confirm").as_deref(), failed);
    assert!(lab.left(TrialKind::Power).is_some());
    lab.hold = true;
    let origin = lab.origin(ADMIN);
    let (_, actions) = lab
        .node
        .with(|ctx| command::on_line(ctx, origin, None, "set name a", &mut Reply::new("")));
    lab.carry_out(actions);
    assert_eq!(lab.usb("trial confirm").as_deref(), Some("Err - busy"));
    lab.finish();
    assert_eq!(lab.usb("trial confirm").as_deref(), Some("OK"));
    assert!(lab.is_new(TrialKind::Power));
}
