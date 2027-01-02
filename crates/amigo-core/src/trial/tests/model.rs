//! Everything that can happen to a node with trials, in every order.

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use super::*;

/// Minutes of one [`Wait`], more than half of the time to confirm.
const HALF: u64 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Happens {
    Login,
    /// By the admin, who can have logged in long ago.
    Command,
    /// By a signer. The reply waits.
    Signed,
    ReplySent,
    /// By the admin over the mesh, like the next two.
    SetRadio(u32),
    LowerPower,
    DefaultRegion,
    /// At the node itself, like the next three.
    UsbRadio,
    UsbPower,
    UsbConfirm,
    UsbRevert,
    /// Temporary radio values begin or end.
    Temporary,
    Wait,
    Restart,
    Sleep,
    /// The snapshot is lost.
    SleepAndForget,
}

use Happens::{
    Command, DefaultRegion, Login, LowerPower, ReplySent, Restart, SetRadio, Signed, Sleep,
    SleepAndForget, Temporary, UsbConfirm, UsbPower, UsbRadio, UsbRevert, Wait,
};

const ALWAYS: [Happens; 11] = [
    Login,
    Command,
    Signed,
    ReplySent,
    UsbConfirm,
    UsbRevert,
    Temporary,
    Wait,
    Restart,
    Sleep,
    SleepAndForget,
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Value {
    Radio(RadioValues),
    Power(Dbm),
    Region(Option<RegionId>),
}

/// All values that are used here. The first is good from the start.
fn known(kind: TrialKind) -> Vec<Value> {
    match kind {
        TrialKind::Radio => [RADIO, radio(915), radio(433)].map(Value::Radio).to_vec(),
        TrialKind::Power => [22, 5, 20]
            .map(|dbm| Value::Power(Dbm::from_whole(dbm)))
            .to_vec(),
        TrialKind::DefaultRegion => [WEST, EAST].map(|id| Value::Region(Some(id))).to_vec(),
    }
}

/// What the node may do, worked out from the messages alone.
#[derive(Clone, Debug)]
struct Expected {
    /// Values that were confirmed, or set at the node. All lists are by [`TrialKind`].
    good: [Vec<Value>; 3],
    logged_in: [bool; 3],
    /// Whether the newest signed command in this trial has its reply.
    signed: [Option<bool>; 3],
    /// Awake since the trial began.
    minutes: [u64; 3],
    /// The radio values that temporary ones cover.
    covered: Option<Value>,
}

/// A node before a step.
struct Before {
    in_use: [Value; 3],
    runs: [bool; 3],
    /// The radio settings, which can wait for the next start.
    saved: Value,
}

impl Expected {
    fn new() -> Self {
        Self {
            good: KINDS.map(|kind| known(kind)[..1].to_vec()),
            logged_in: [false; 3],
            signed: [None; 3],
            minutes: [0; 3],
            covered: None,
        }
    }

    fn in_use(&self, lab: &Lab) -> [Value; 3] {
        [
            self.covered.unwrap_or(Value::Radio(lab.in_use())),
            Value::Power(lab.power()),
            Value::Region(lab.region()),
        ]
    }

    fn forget(&mut self, kind: TrialKind) {
        let i = index(kind);
        (self.logged_in[i], self.signed[i], self.minutes[i]) = (false, None, 0);
    }

    /// What [`next`](Self::next) has to know of the node before the step.
    fn look(&self, lab: &Lab) -> Before {
        Before {
            in_use: self.in_use(lab),
            runs: KINDS.map(|kind| lab.left(kind).is_some()),
            saved: Value::Radio(lab.node.core.settings().radio),
        }
    }

    /// Goes on by one step.
    fn next(&mut self, step: Happens, before: &Before, after: &mut Lab) -> Result<(), String> {
        let was = before.in_use;
        let on_line = matches!(step, Command | SetRadio(_) | LowerPower | DefaultRegion);
        let mut may_keep = [false; 3];
        for i in 0..KINDS.len() {
            let runs = before.runs[i];
            let counts = runs && self.covered.is_none();
            may_keep[i] = match step {
                UsbConfirm => runs,
                Signed => counts && self.signed[i] == Some(true),
                _ => counts && on_line && self.logged_in[i],
            };
            match step {
                Login => self.logged_in[i] |= counts,
                Signed if counts => self.signed[i] = Some(false),
                ReplySent if counts && self.signed[i].is_some() => self.signed[i] = Some(true),
                Wait => self.minutes[i] += HALF,
                _ => {}
            }
            if may_keep[i] {
                self.good[i].push(was[i]);
            }
        }
        match step {
            UsbRadio => self.good[0].push(Value::Radio(radio(433))),
            UsbPower => self.good[1].push(Value::Power(Dbm::from_whole(20))),
            // One that waits for the next start.
            UsbConfirm if !may_keep[0] => {
                may_keep[0] = true;
                self.good[0].push(before.saved);
            }
            _ => {}
        }

        for note in &after.notes {
            match note {
                Note::TrialBegan(kind) => self.forget(*kind),
                Note::TrialKept(kind) if !may_keep[index(*kind)] => {
                    return Err(format!("nobody has confirmed {kind:?}"));
                }
                _ => {}
            }
        }
        if matches!(step, SetRadio(_) | UsbRadio) && after.left(TrialKind::Radio) == Some(15) {
            self.minutes[0] = 0;
        }
        self.covered = match after.node.cfg().is_radio_temporary() {
            true => Some(was[0]),
            false => None,
        };
        let values = self.in_use(after);
        for (i, kind) in KINDS.into_iter().enumerate() {
            if let Some(left) = after.left(kind) {
                if left + self.minutes[i] != TIME.as_secs() / 60 {
                    return Err(format!("{kind:?} has {left} minutes left"));
                }
            } else {
                self.forget(kind);
                // Covered values are looked at when they are in use again.
                let covered = kind == TrialKind::Radio && self.covered.is_some();
                if !covered && !self.good[i].contains(&values[i]) {
                    return Err(format!("{:?} is in use without a trial", values[i]));
                }
            }
            // The order in which they came makes no difference.
            let good = known(kind).into_iter();
            self.good[i] = good.filter(|value| self.good[i].contains(value)).collect();
        }
        let is_idle =
            |state: &State| state.saving.is_none() && !state.has_work() && state.command.is_none();
        if !after.trial(is_idle) || !after.held.is_empty() {
            return Err("something is left to do".into());
        }
        Ok(())
    }
}

impl Lab {
    fn trial<T>(&mut self, f: impl FnOnce(&State) -> T) -> T {
        self.node.with(|ctx| f(&ctx.m.trial)).0
    }

    fn step(&mut self, step: Happens) {
        match step {
            Login => self.login(ADMIN),
            Command => drop(self.command(ADMIN, "ver")),
            Signed => drop(self.command(SIGNER, "ver")),
            ReplySent => self.reply(SIGNER),
            SetRadio(869) => drop(self.command(ADMIN, "set radio 869.525,62.5,8,5")),
            SetRadio(megahertz) => drop(self.command(ADMIN, &set_radio(megahertz))),
            LowerPower => drop(self.command(ADMIN, "set tx 5")),
            DefaultRegion => drop(self.command(ADMIN, "region default east")),
            UsbRadio => drop(self.usb(&set_radio(433))),
            UsbPower => drop(self.usb("set tx 20")),
            UsbConfirm => drop(self.usb("trial confirm")),
            UsbRevert => drop(self.usb("trial revert")),
            Temporary => {
                let values = (!self.node.cfg().is_radio_temporary()).then_some(radio(900));
                let change = |ctx: &mut Ctx<'_, '_>| change::set_temporary_radio(ctx, values);
                let (result, actions) = self.node.with(change);
                result.unwrap();
                self.carry_out(actions);
                self.settle();
            }
            Wait => self.pass(HALF),
            Restart => self.restart(StartKind::Reboot, None),
            Sleep => self.sleep(true),
            SleepAndForget => self.sleep(false),
        }
    }

    /// All that can make a difference later.
    fn state(&mut self, expected: &Expected) -> u64 {
        let values = |settings: &Settings, regions: &RegionMeta| {
            let trials = (settings.radio_trial, settings.power_trial, regions.trial);
            let values = (settings.radio, settings.tx_power, regions.default);
            format!("{values:?}{trials:?}")
        };
        let number = self.number;
        let trial = self.trial(|state| {
            let First { client, how, .. } = state.first;
            let is_newest = how == How::Signed && state.first.number == number;
            let steps = (state.steps, state.proven);
            format!("{steps:?}{how:?}{}{is_newest}", client.index())
        });
        let core = &self.node.core;
        let in_use = values(core.settings(), core.regions().meta());
        let saved = values(&self.disk.settings, &self.disk.regions);
        let radio = (self.in_use(), self.node.cfg().is_radio_confirmed());
        let left = KINDS.map(|kind| self.left(kind));
        let mut hasher = DefaultHasher::new();
        format!("{in_use}{saved}{trial}{radio:?}{left:?}{expected:?}").hash(&mut hasher);
        hasher.finish()
    }
}

/// How to get to a state: a start, and what has happened since. A restart leaves nothing but the
/// disk, so what was before it does not have to be done again.
#[derive(Clone)]
struct Way {
    disk: Disk,
    start: StartKind,
    sleep: Option<SleepSnapshot>,
    since: Vec<(Happens, Option<Fault>)>,
    expected: Expected,
    /// What [`Lab::state`] says at the end.
    state: u64,
    story: Vec<(Happens, Option<Fault>)>,
}

impl Way {
    fn new() -> Self {
        Self {
            disk: Disk::new(),
            start: StartKind::PowerOn,
            sleep: None,
            since: Vec::new(),
            expected: Expected::new(),
            state: Lab::new().state(&Expected::new()),
            story: Vec::new(),
        }
    }

    fn walk(&self) -> Lab {
        let mut lab = Lab::start(&self.disk, self.start, self.sleep.clone(), None);
        for (step, fault) in &self.since {
            lab.fault = *fault;
            lab.step(*step);
            lab.fault = None;
        }
        lab.take_notes();
        (lab.saves, lab.started) = (0, None);
        let state = lab.state(&self.expected);
        assert_eq!(state, self.state, "another end of {:?}", self.story);
        lab
    }

    /// The way with one more step, which `lab` takes.
    fn go_on(&self, lab: &mut Lab, step: Happens, fault: Option<Fault>) -> Self {
        let before = self.expected.look(lab);
        lab.fault = fault;
        lab.step(step);
        lab.fault = None;
        let mut way = self.clone();
        way.since.push((step, fault));
        way.story.push((step, fault));
        if let Err(why) = way.expected.next(step, &before, lab) {
            panic!("{why}, after {:?}", way.story);
        }
        // All that is left from before a start is what it found.
        if let Some((disk, start, sleep)) = lab.started.take() {
            (way.disk, way.start, way.sleep) = (disk, start, sleep);
            way.since = Vec::new();
        }
        way.state = lab.state(&way.expected);
        way
    }
}

/// Goes through all states that can be reached in so many steps, with each save of each step
/// done, failed, or cut off. Ways that lead to the same state go on alike, so only the first of
/// them is followed.
fn explore(depth: usize, kinds: &[TrialKind], also: &[Happens]) {
    let steps: Vec<Happens> = ALWAYS.iter().chain(also).copied().collect();
    let mut seen = HashSet::new();
    let mut ways = vec![Way::new()];
    let (mut labs, mut notes) = (0, Vec::new());
    for depth in 1..=depth {
        let mut next = Vec::new();
        for way in &ways {
            let mut lab = way.walk();
            for step in &steps {
                let mut faults = vec![None];
                while let Some(fault) = faults.pop() {
                    let longer = way.go_on(&mut lab, *step, fault);
                    if fault.is_none() {
                        faults.extend(
                            (0..lab.saves).flat_map(|n| [Fault::Fails(n), Fault::Cut(n)].map(Some)),
                        );
                    }
                    for note in &lab.notes {
                        if !notes.contains(note) {
                            notes.push(*note);
                        }
                    }
                    if longer.state == way.state {
                        // The next step can begin with the same node.
                        (lab.notes, lab.saves) = (Vec::new(), 0);
                        continue;
                    }
                    if seen.insert(longer.state) {
                        next.push(longer);
                    }
                    lab = way.walk();
                    labs += 1;
                }
            }
        }
        std::println!("{depth} steps: {} new states, {labs} labs", next.len());
        ways = next;
    }
    // Trials of each kind have ended in every way.
    for kind in kinds.iter().copied() {
        let reverted = [
            RevertReason::TimeOut,
            RevertReason::Restart,
            RevertReason::Command,
        ]
        .map(|why| Note::TrialReverted { kind, why });
        for note in [
            &[Note::TrialBegan(kind), Note::TrialKept(kind)],
            &reverted[..],
        ]
        .concat()
        {
            assert!(notes.contains(&note), "never {note:?}");
        }
    }
}

/// After every step, each value in use is a confirmed one, or its trial runs and has the right
/// time left.
#[test]
fn trial_model_radio() {
    let radio = [915, 433, 869].map(SetRadio);
    explore(8, &[TrialKind::Radio], &[&radio[..], &[UsbRadio]].concat());
}

#[test]
fn trial_model_power() {
    explore(8, &[TrialKind::Power], &[LowerPower, UsbPower]);
}

#[test]
fn trial_model_default_region() {
    explore(8, &[TrialKind::DefaultRegion], &[DefaultRegion]);
}

/// They share the one open change, and what is known of the newest login or signed command.
#[test]
fn trial_model_all_at_once() {
    explore(5, &KINDS, &[SetRadio(915), LowerPower, DefaultRegion]);
}
