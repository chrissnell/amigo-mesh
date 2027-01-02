extern crate std;

use core::cell::{Cell, RefCell};
use core::pin::{Pin, pin};
use core::task::{Context, Poll, Waker};
use std::boxed::Box;
use std::collections::BTreeMap;
use std::format;
use std::rc::Rc;
use std::string::String;
use std::vec::Vec;
use std::{println, vec};

use amigo_core::config::{BoardLimits, NodeConfig, Profile, StartKind};
use amigo_core::event::{IdentityRecord, PersistClass, RecordKey, RecordRef};
use amigo_core::{EpochSecs, IdentityKeys, IdentitySlot, PersistOwner, PersistToken};
use amigo_flash_mock::{
    Cut, Fault, MockError, MockFlash, Operation as FlashOperation, SECTOR_SIZE,
};
use amigo_radio::{Clock, Dbm, Hertz, RadioState};
use embassy_futures::block_on;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::{Rng, SeedableRng};

use super::*;
use crate::handle::{AppResources, Mesh};
use crate::storage::driver::Simulated;
use crate::storage::flash::FlashArbiter;
use crate::storage::gate::FlashOp;
use crate::storage::saver::{Conditions, Notice, Partitions, ResetForm, Saver, Value};

type Model = BTreeMap<(&'static str, String), Vec<u8>>;
type Error = StoreError<MockError>;

const APPS: [&str; 2] = ["a", "sign"];

/// A store that has just started.
struct Opened<'f>(Values<&'f mut MockFlash>, Item);

fn open(flash: &mut MockFlash) -> Opened<'_> {
    Opened(Values::new(flash), Item::EMPTY)
}

impl Opened<'_> {
    fn get(&mut self, app: &str, key: &str) -> core::result::Result<Option<Vec<u8>>, Error> {
        assert!(self.1.fill(app, key, &[]));
        let value = block_on(self.0.get(&self.1, &mut async || {}))?;
        Ok(value.map(<[u8]>::to_vec))
    }

    fn set(&mut self, app: &str, key: &str, value: &[u8]) -> core::result::Result<(), Error> {
        assert!(self.1.fill(app, key, value));
        block_on(self.0.set(&self.1, &mut async || {}))
    }

    fn remove(&mut self, app: &str, key: &str) -> core::result::Result<(), Error> {
        assert!(self.1.fill(app, key, &[]));
        block_on(self.0.remove(&self.1, &mut async || {}))
    }

    fn change(
        &mut self,
        (app, key): &(&'static str, String),
        value: Option<&[u8]>,
    ) -> core::result::Result<(), Error> {
        match value {
            Some(value) => self.set(app, key, value),
            None => self.remove(app, key),
        }
    }

    fn holds(&mut self, model: &Model, keys: usize) -> bool {
        names(keys).all(|name| self.get(name.0, &name.1).unwrap().as_ref() == model.get(&name))
    }

    /// What all values take.
    fn taken(&self) -> usize {
        self.0.places.iter().map(|it| usize::from(it.size)).sum()
    }
}

fn names(keys: usize) -> impl Iterator<Item = (&'static str, String)> {
    (0..keys).map(|n| (APPS[n % 2], format!("key{}", n / 2)))
}

fn blank(pages: usize) -> MockFlash {
    MockFlash::new(pages * SECTOR_SIZE, 1)
}

struct Random(ChaCha20Rng);

impl Random {
    fn new(seed: u64) -> Self {
        Self(ChaCha20Rng::seed_from_u64(seed))
    }

    fn below(&mut self, end: usize) -> usize {
        self.0.next_u32() as usize % end
    }

    /// One of the longest or shortest values, or one between, or none.
    fn change(&mut self, keys: usize) -> ((&'static str, String), Option<Vec<u8>>) {
        let name = names(keys).nth(self.below(keys)).unwrap();
        let length = match self.below(6) {
            0 => return (name, None),
            1 => Kv::MAX_VALUE,
            2 => 0,
            _ => self.below(Kv::MAX_VALUE),
        };
        let mut value = vec![0; length];
        self.0.fill_bytes(&mut value);
        (name, Some(value))
    }
}

fn put(model: &mut Model, name: (&'static str, String), value: Option<Vec<u8>>) {
    match value {
        Some(value) => model.insert(name, value),
        None => model.remove(&name),
    };
}

// ---- Values ----

#[test]
fn a_blank_store_works_and_keeps_values_over_a_restart() {
    let mut flash = blank(2);
    let mut kv = open(&mut flash);
    assert_eq!(kv.get("a", "key"), Ok(None));
    assert_eq!(kv.remove("a", "key"), Ok(()));
    kv.set("a", "key", b"1").unwrap();
    kv.set("sign", "key", b"two").unwrap();
    // The border between the two parts of a name counts.
    kv.set("ak", "ey", b"").unwrap();
    assert_eq!(kv.get("a", "key"), Ok(Some(b"1".to_vec())));
    let mut restarted = flash.clone();
    for mut kv in [open(&mut flash), open(&mut restarted)] {
        assert_eq!(kv.get("a", "key"), Ok(Some(b"1".to_vec())));
        assert_eq!(kv.get("sign", "key"), Ok(Some(b"two".to_vec())));
        assert_eq!(kv.get("ak", "ey"), Ok(Some(vec![])));
    }
    let steps = flash.stats().steps;
    let mut kv = open(&mut flash);
    kv.set("a", "key", b"1").unwrap();
    assert_eq!(flash.stats().steps, steps, "the value was there already");
    let mut kv = open(&mut flash);
    kv.remove("a", "key").unwrap();
    assert_eq!(kv.get("a", "key"), Ok(None));
    let mut kv = open(&mut flash);
    assert_eq!(kv.get("a", "key"), Ok(None));
    assert_eq!(kv.get("sign", "key"), Ok(Some(b"two".to_vec())));
}

/// Names of every length, with the longest value.
#[test]
fn the_longest_of_everything_fits() {
    let mut flash = blank(2);
    let mut kv = open(&mut flash);
    let (app, key) = ("a".repeat(Kv::MAX_APP), "k".repeat(Kv::MAX_KEY));
    let value = [7; Kv::MAX_VALUE];
    kv.set(&app, &key, &value).unwrap();
    assert_eq!(kv.get(&app, &key), Ok(Some(value.to_vec())));
    let mut item = Item::EMPTY;
    assert!(!item.fill(&app, &key, &[7; Kv::MAX_VALUE + 1]));
}

/// Random changes on small and nearly full stores. It is full only if the sum says so, and then
/// nothing was changed.
#[test]
fn full_is_reported_and_values_kept() {
    for (pages, keys, changes) in [(2, 24, 3000), (3, 40, 3000), (16, 240, 4000)] {
        let mut random = Random::new(pages as u64);
        let mut flash = blank(pages);
        let most = room::<&mut MockFlash>(pages);
        let (mut model, mut fulls) = (Model::new(), 0);
        let mut done = 0;
        while done < changes {
            let mut kv = open(&mut flash);
            assert!(kv.holds(&model, keys));
            for _ in 0..200 {
                done += 1;
                let (name, value) = random.change(keys);
                let before = kv.taken();
                match kv.change(&name, value.as_deref()) {
                    Ok(()) => put(&mut model, name, value),
                    Err(StoreError::Full) => {
                        fulls += 1;
                        let size = FIXED + name.0.len() + name.1.len() + value.unwrap().len();
                        let places = kv.0.places.iter().filter(|it| it.hash == 0).count();
                        assert!(places == 0 || before + value_size(size) > most);
                        assert_eq!(kv.taken(), before);
                    }
                    Err(error) => panic!("{error:?}"),
                }
                assert!(kv.taken() <= most);
            }
            assert!(kv.holds(&model, keys));
        }
        assert!(fulls > 0, "{pages} pages were never full");
        // Every value can be replaced by one of the same length, and removed.
        let mut kv = open(&mut flash);
        for (name, value) in &mut model {
            value.iter_mut().for_each(|byte| *byte ^= 1);
            kv.set(name.0, &name.1, value).unwrap();
        }
        assert!(kv.holds(&model, keys));
        for (app, key) in model.keys() {
            kv.remove(app, key).unwrap();
        }
        assert!(open(&mut flash).holds(&Model::new(), keys));
        assert_eq!(flash.stats().impossible_words, 0);
    }
}

#[test]
fn full_changes_nothing_in_flash() {
    let mut flash = blank(2);
    let value = [1; Kv::MAX_VALUE];
    let full = |flash: &mut MockFlash| {
        let mut kv = open(flash);
        (0..).find(|n| kv.set("a", &format!("{n}"), &value).is_err())
    };
    assert!(full(&mut flash) > Some(10));
    let before = flash.bytes().to_vec();
    let mut kv = open(&mut flash);
    assert_eq!(kv.set("sign", "one more", &value), Err(StoreError::Full));
    assert_eq!(flash.bytes(), before);
}

#[test]
fn places_are_used_again_when_all_were_used() {
    let mut flash = blank(16);
    let mut kv = open(&mut flash);
    for n in 0..PLACES {
        kv.set("a", &format!("{n}"), b"x").unwrap();
    }
    assert_eq!(kv.set("a", "more", b"x"), Err(StoreError::Full));
    kv.remove("a", "5").unwrap();
    kv.set("a", "more", b"y").unwrap();
    assert_eq!(kv.get("a", "5"), Ok(None));
    assert_eq!(open(&mut flash).get("a", "more"), Ok(Some(b"y".to_vec())));
}

#[test]
fn names_with_the_same_hash_are_told_apart() {
    let mut seen = BTreeMap::new();
    let (one, two) = (0_u32..)
        .find_map(|n| {
            let mut item = Item::EMPTY;
            item.fill("a", &format!("{n}"), &[]);
            Some((seen.insert(hash(item.name()), n)?, n))
        })
        .unwrap();
    let (one, two) = (format!("{one}"), format!("{two}"));
    let mut flash = blank(2);
    let mut kv = open(&mut flash);
    kv.set("a", &one, b"1").unwrap();
    assert_eq!(kv.get("a", &two), Ok(None));
    kv.set("a", &two, b"2").unwrap();
    assert_eq!(kv.get("a", &one), Ok(Some(b"1".to_vec())));
    assert_eq!(kv.get("a", &two), Ok(Some(b"2".to_vec())));
    kv.remove("a", &one).unwrap();
    assert_eq!(kv.get("a", &two), Ok(Some(b"2".to_vec())));
}

// ---- Power cuts and damage ----

/// Afterwards there is the old value or the new one, and everything else is as before.
#[test]
fn power_cut_at_every_step() {
    for (pages, keys) in [(2, 20), (3, 30)] {
        let mut random = Random::new(pages as u64);
        let mut flash = blank(pages);
        let mut model = Model::new();
        let (mut changes, mut builds, mut cuts) = (0, 0, 0);
        while builds < 4 {
            let (name, value) = random.change(keys);
            let before = flash.clone();
            match open(&mut flash).change(&name, value.as_deref()) {
                Ok(()) => {}
                Err(StoreError::Full) => continue,
                Err(error) => panic!("{error:?}"),
            }
            let old = model.clone();
            put(&mut model, name.clone(), value.clone());
            changes += 1;
            let has_built = flash.stats().erases > before.stats().erases;
            builds += u32::from(has_built);
            if !has_built && changes % 10 != 0 {
                continue;
            }
            let steps = flash.stats().steps - before.stats().steps;
            for step in 0..steps {
                let mut cut = before.clone();
                cut.reseed(step);
                cut.cut_power_at(Cut::Step(step));
                let result = open(&mut cut).change(&name, value.as_deref());
                assert_eq!(result, Err(StoreError::Flash(MockError::PowerLost)));
                cut.power_on();
                cuts += 1;
                let mut kv = open(&mut cut);
                let is_new = kv.holds(&model, keys);
                assert!(is_new || kv.holds(&old, keys), "step {step}");
                // It can be used further, also if the same is done again.
                kv.change(&name, value.as_deref()).unwrap();
                assert!(kv.holds(&model, keys));
                assert!(open(&mut cut).holds(&model, keys));
            }
        }
        println!("{pages} pages: {cuts} cuts in {changes} changes");
    }
}

/// Without power cuts in between, the same store object goes on after a future was dropped.
#[test]
fn works_further_after_an_error() {
    let mut flash = blank(2);
    open(&mut flash).set("a", "key", b"old").unwrap();
    let mut failing = flash.clone();
    failing.inject(Fault {
        operation: FlashOperation::Write,
        range: 0..2 * SECTOR_SIZE as u32,
        times: Some(1),
    });
    let mut kv = open(&mut failing);
    assert!(matches!(
        kv.set("a", "key", b"new"),
        Err(StoreError::Flash(_))
    ));
    let found = kv.get("a", "key").unwrap().unwrap();
    assert!(found == b"old" || found == b"new");
    kv.set("a", "key", b"new").unwrap();
    assert_eq!(kv.get("a", "key"), Ok(Some(b"new".to_vec())));
}

/// Whatever is in the flash, the store works afterwards, and no value is a mixture.
#[test]
fn damage_gives_older_values_or_none() {
    let mut random = Random::new(3);
    let mut flash = blank(3);
    let keys = 20;
    let mut written: Vec<((&str, String), Vec<u8>)> = Vec::new();
    for _ in 0..300 {
        let (name, value) = random.change(keys);
        let mut kv = open(&mut flash);
        if kv.change(&name, value.as_deref()).is_ok() {
            written.extend(value.map(|value| (name, value)));
        }
    }
    for round in 0..400 {
        let mut damaged = flash.clone();
        for _ in 0..1 + round % 30 {
            let address = random.below(3 * SECTOR_SIZE) as u32;
            damaged.flip_bit(address, random.below(8) as u8);
        }
        if round % 10 == 0 {
            let mut bytes = vec![0; SECTOR_SIZE];
            random.0.fill_bytes(&mut bytes);
            let page = random.below(3) * SECTOR_SIZE;
            damaged.overwrite(page as u32, &bytes);
        }
        let mut kv = open(&mut damaged);
        for name in names(keys) {
            if let Some(value) = kv.get(name.0, &name.1).unwrap() {
                assert!(written.contains(&(name, value)), "round {round}");
            }
        }
        for name in names(keys) {
            kv.remove(name.0, &name.1).unwrap();
            assert_eq!(kv.get(name.0, &name.1), Ok(None));
        }
        kv.set("a", "key", b"good").unwrap();
        assert_eq!(
            open(&mut damaged).get("a", "key"),
            Ok(Some(b"good".to_vec()))
        );
    }
}

/// How many pages are erased in the worst case, and that they take turns. The limit in the
/// documentation of `Kv::set` depends on this.
#[test]
fn wear_is_shared_and_limited() {
    const PAGES: usize = 16;
    let mut flash = blank(PAGES);
    let long = |n: u32| vec![n as u8; Kv::MAX_VALUE];
    let mut kv = open(&mut flash);
    let mut count = 0;
    let key = |n: u32| format!("a key with {n:05}");
    while kv.set("longest name ok", &key(count), &long(0)).is_ok() {
        count += 1;
    }
    let mut random = Random::new(9);
    let mut measure = |flash: &mut MockFlash, saves: u32, value: &dyn Fn(u32) -> Vec<u8>| {
        let before = flash.erase_counts().to_vec();
        let mut kv = open(flash);
        for n in 0..saves {
            let key = key(random.below(count as usize) as u32);
            kv.set("longest name ok", &key, &value(n + 1)).unwrap();
        }
        let after = flash.erase_counts().iter().zip(before);
        let erases: Vec<_> = after.map(|(after, before)| after - before).collect();
        let (least, most) = (erases.iter().min().unwrap(), erases.iter().max().unwrap());
        assert!(most - least <= 1, "{erases:?}");
        f64::from(saves) / f64::from(erases.iter().sum::<u32>())
    };
    let full = measure(&mut flash, 5000, &long);
    println!("{count} of the longest values: {full:.1} saves for each erase");
    assert_eq!(count as usize, PLACES);
    assert!(full >= 4.0);

    let mut flash = blank(PAGES);
    let mut kv = open(&mut flash);
    for n in 0..20_000_u32 {
        kv.set("sign", "level", &n.to_le_bytes()).unwrap();
    }
    let short = 20_000.0 / flash.stats().erases as f64;
    println!("one short value: {short:.0} saves for each erase");
    assert!(short > 100.0);
}

#[test]
fn only_the_first_pages_of_a_long_partition_are_used() {
    let sector = SECTOR_SIZE as u32;
    assert_eq!(used(&(sector..3 * sector)), sector..3 * sector);
    assert_eq!(used(&(sector..30 * sector)), sector..17 * sector);
}

// ---- Calls ----

type Asked<'a> = Pin<Box<dyn Future<Output = core::result::Result<(), KvError>> + 'a>>;

fn side() -> (Kv, KvRequests) {
    let resources: &'static AppResources<1, 1, 1> = Box::leak(Box::default());
    let requests = KvRequests::new(Mesh::new(resources));
    requests.open();
    (Kv::new(resources, "a"), requests)
}

fn look<T>(future: &mut (impl Future<Output = T> + ?Sized + Unpin)) -> Option<T> {
    match Pin::new(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => Some(value),
        Poll::Pending => None,
    }
}

fn set<'a>(kv: &'a Kv, value: &'a [u8]) -> Asked<'a> {
    Box::pin(kv.set("key", value))
}

/// The value of the next call, and its number.
fn take(requests: KvRequests) -> Option<(u32, Vec<u8>)> {
    let mut item = Item::EMPTY;
    let (number, _) = look(&mut pin!(requests.next(&mut item)))?;
    Some((number, item.bytes()[item.head..].to_vec()))
}

#[test]
fn a_late_answer_reaches_nobody_else() {
    let (kv, requests) = side();
    let mut first = set(&kv, b"1");
    assert!(look(&mut first).is_none());
    let (number, value) = take(requests).unwrap();
    assert_eq!(value, b"1");
    drop(first);
    let mut second = set(&kv, b"2");
    assert!(look(&mut second).is_none());
    requests.answer(number, Err(KvError::Flash));
    assert!(look(&mut second).is_none());
    let (number, value) = take(requests).unwrap();
    assert_eq!(value, b"2");
    requests.answer(number, Ok(None));
    assert_eq!(look(&mut second), Some(Ok(())));
}

#[test]
fn a_call_that_is_dropped_early_was_never_made() {
    let (kv, requests) = side();
    let mut first = set(&kv, b"1");
    let mut second = set(&kv, b"2");
    let mut third = set(&kv, b"3");
    for call in [&mut first, &mut second, &mut third] {
        assert!(look(call).is_none());
    }
    drop(first);
    drop(second);
    assert!(look(&mut third).is_none());
    assert_eq!(take(requests).unwrap().1, b"3");
    assert!(take(requests).is_none());
}

/// One that calls again at once must let the others have their turn.
#[test]
fn calls_take_turns() {
    let (kv, requests) = side();
    let mut eager = set(&kv, b"1");
    assert!(look(&mut eager).is_none());
    let mut patient = set(&kv, b"2");
    assert!(look(&mut patient).is_none());
    requests.answer(take(requests).unwrap().0, Ok(None));
    assert_eq!(look(&mut eager), Some(Ok(())));
    drop(eager);
    let mut eager = set(&kv, b"3");
    assert!(look(&mut eager).is_none());
    assert!(take(requests).is_none());
    assert!(look(&mut patient).is_none());
    assert_eq!(take(requests).unwrap().1, b"2");
}

#[test]
fn too_many_calls_are_refused() {
    let (kv, requests) = side();
    let mut calls: Vec<_> = (0..13).map(|_| set(&kv, b"1")).collect();
    assert!(calls.iter_mut().all(|call| look(call).is_none()));
    assert_eq!(look(&mut set(&kv, b"1")), Some(Err(KvError::Busy)));
    for mut call in calls {
        assert!(look(&mut call).is_none());
        requests.answer(take(requests).unwrap().0, Ok(None));
        assert_eq!(look(&mut call), Some(Ok(())));
    }
    assert!(look(&mut set(&kv, b"1")).is_none());
}

#[test]
fn without_a_store_calls_fail_at_once() {
    let resources: &'static AppResources<1, 1, 1> = Box::leak(Box::default());
    let kv = Kv::new(resources, "a");
    assert_eq!(look(&mut set(&kv, b"1")), Some(Err(KvError::Flash)));
    let kv = Kv::new(resources, "a name that is long");
    assert_eq!(look(&mut set(&kv, b"1")), Some(Err(KvError::TooLong)));
}

// ---- Beside the saves of the node ----

const SECTOR: u32 = SECTOR_SIZE as u32;
const KV: Range<u32> = 10 * SECTOR..12 * SECTOR;
const KEPT: &str = "kept";
const CHANGED: &str = "changed";

const CONFIG: NodeConfig = NodeConfig {
    profile: Profile::Sensor,
    relay_allowed: false,
    sleeps: false,
    board: BoardLimits {
        min_frequency: Hertz(863_000_000),
        max_frequency: Hertz(928_000_000),
        min_power: Dbm::from_whole(-9),
        max_power: Dbm::from_whole(27),
        default_power: Dbm::from_whole(20),
        fem_rx_gain: false,
        fem_tx_gain: false,
        adc_multiplier: false,
    },
    settings: &[],
    channels: &[],
    signers: &[],
    contacts: &[],
    version: "",
    board_name: "",
    build_date: "",
    build_time: EpochSecs(1),
};

/// Waiting takes no time, but gives the others a turn.
#[derive(Clone)]
struct Jumping(Rc<Cell<u64>>);

impl Clock for Jumping {
    fn now(&self) -> Instant {
        Instant::from_micros(self.0.get())
    }
}

impl Time for Jumping {
    async fn wait_until(&self, at: Instant) {
        self.0.set(self.0.get().max(at.as_micros()));
        yield_now().await;
    }
}

/// Counts the moments at which something can come in between, and does it at one of them.
#[derive(Default)]
struct Steps {
    moment: Cell<u32>,
    at: Cell<Option<u32>>,
    action: RefCell<Option<Box<dyn Fn()>>>,
    happened: Cell<bool>,
    /// The permit that was asked for at that moment comes only when this is false again.
    holds: Cell<bool>,
    /// Changes of the values since then, with one that was going on.
    after: Cell<u32>,
}

impl Steps {
    fn next(&self) -> bool {
        let moment = self.moment.replace(self.moment.get() + 1);
        let is_now = self.at.get() == Some(moment);
        if is_now {
            self.happened.set(true);
            if let Some(action) = &*self.action.borrow() {
                action();
            }
        }
        is_now
    }
}

/// Something can happen during each change.
struct Watched {
    flash: Simulated<MockFlash>,
    steps: &'static Steps,
    kept: &'static RefCell<MockFlash>,
}

impl Watched {
    fn change(&mut self, address: u32) {
        let is_now = self.steps.at.get().is_some() && self.steps.next();
        if KV.contains(&address) && (is_now || self.steps.happened.get()) {
            self.steps.after.set(self.steps.after.get() + 1);
        }
    }
}

impl FlashDriver for Watched {
    type Error = MockError;

    fn capacity(&self) -> u32 {
        self.flash.capacity()
    }

    fn read(&mut self, address: u32, words: &mut [u32]) -> core::result::Result<(), MockError> {
        self.flash.read(address, words)
    }

    fn write(&mut self, address: u32, words: &[u32]) -> core::result::Result<(), MockError> {
        self.change(address);
        let result = self.flash.write(address, words);
        *self.kept.borrow_mut() = self.flash.0.clone();
        result
    }

    fn erase_sector(&mut self, address: u32) -> core::result::Result<(), MockError> {
        self.change(address);
        let result = self.flash.erase_sector(address);
        *self.kept.borrow_mut() = self.flash.0.clone();
        result
    }
}

/// Gives permits in no order, after waits of different lengths, and something can happen during
/// each.
struct Unordered(&'static Steps, Cell<u32>);

impl QuietGate for Unordered {
    type Permit<'a> = ();

    async fn permit(&self, _: FlashOp) -> core::result::Result<(), Refused> {
        if self.0.at.get().is_some() && self.0.next() {
            while self.0.holds.get() {
                yield_now().await;
            }
        }
        self.1
            .set(self.1.get().wrapping_mul(1_103_515_245).wrapping_add(12345));
        for _ in 0..(self.1.get() >> 16) % 8 {
            yield_now().await;
        }
        Ok(())
    }
}

type Part = Partition<'static, NoopRawMutex, Watched, Unordered>;
type TestSaver = Saver<NoopRawMutex, Part, 2, 4>;

struct Bench {
    steps: &'static Steps,
    flash: &'static RefCell<MockFlash>,
    saver: &'static TestSaver,
    keys: &'static IdentityKeys,
    kv: Kv,
    task: Option<Pin<Box<dyn Future<Output = ()>>>>,
    saves: Pin<Box<dyn Future<Output = ()>>>,
    time: Jumping,
    persisted: u32,
    reset: Option<bool>,
}

impl Bench {
    fn new(flash: MockFlash, seed: u32) -> Self {
        let steps: &'static Steps = Box::leak(Box::default());
        let kept: &'static _ = Box::leak(Box::new(RefCell::new(flash.clone())));
        let driver = Watched {
            flash: Simulated(flash),
            steps,
            kept,
        };
        let gate = Unordered(steps, Cell::new(seed));
        let arbiter: &'static FlashArbiter<NoopRawMutex, _, _> =
            Box::leak(Box::new(FlashArbiter::new(driver, gate)));
        let part = |n: u32| {
            let range = 2 * n * SECTOR..2 * (n + 1) * SECTOR;
            arbiter.partition(range).unwrap()
        };
        let saver: &'static TestSaver = Box::leak(Box::new(Saver::new(Partitions {
            core_a: part(0),
            core_b: part(1),
            last_known_good: part(2),
            contacts: part(3),
            diagnostics: part(4),
            others: [part(5)].into_iter().collect(),
        })));
        let conditions = Conditions {
            config: CONFIG,
            image_confirmed: true,
            time: None,
            airtime: None,
            radio: RadioState::Starting,
            start: StartKind::PowerOn,
            sleep: None,
            past: None,
            crash: None,
        };
        let time = Jumping(Rc::default());
        let started = block_on(saver.start(
            conditions,
            Some(&mut ChaCha20Rng::seed_from_u64(1)),
            &mut |_| Ok(()),
            time.now(),
            async || {},
        ));
        let [Some(keys), _] = started.boot.keys else {
            panic!("no keys");
        };
        let (kv, requests) = side();
        let flash = AfterSaves::new(part(5), saver, time.clone());
        let (for_saves, for_task) = (time.clone(), time.clone());
        Self {
            steps,
            flash: kept,
            saver,
            keys: Box::leak(Box::new(keys)),
            kv,
            task: Some(Box::pin(async move {
                match run(requests, flash, &for_task).await {}
            })),
            saves: Box::pin(async move { match saver.run(&for_saves).await {} }),
            time,
            persisted: 0,
            reset: None,
        }
    }

    /// Gives everything one turn. The record that the saver wants is always the identity.
    fn turn(&mut self) {
        if let Some(task) = &mut self.task {
            let _ = look(task);
        }
        let _ = look(&mut self.saves);
        while let Some(notice) = self.saver.try_notice() {
            match notice {
                Notice::Wanted(key) => {
                    let record = RecordRef::Identity(Some(IdentityRecord {
                        keys: self.keys,
                        created: EpochSecs(1),
                    }));
                    self.saver.supply(key, Value::Core(record));
                }
                Notice::Persisted { result, .. } => {
                    assert!(result.is_ok());
                    self.persisted += 1;
                    self.steps.holds.set(false);
                }
                Notice::Reset(result) => {
                    self.reset = Some(result.is_ok());
                    self.steps.holds.set(false);
                }
            }
        }
    }

    fn call(&mut self, mut call: Asked<'_>) -> core::result::Result<(), KvError> {
        for _ in 0..100_000 {
            if let Some(result) = look(&mut call) {
                return result;
            }
            self.turn();
        }
        panic!("no answer");
    }

    fn set(&mut self, key: &str, value: &[u8]) -> core::result::Result<(), KvError> {
        let kv = self.kv;
        self.call(Box::pin(kv.set(key, value)))
    }

    fn finish(&mut self, mut is_done: impl FnMut(&Self) -> bool) {
        for _ in 0..100_000 {
            if is_done(self) {
                return;
            }
            self.turn();
        }
        panic!("it does not end");
    }

    /// From now on `action` happens at this moment.
    fn at(&self, moment: u32, action: impl Fn() + 'static) {
        self.steps.moment.set(0);
        self.steps.at.set(Some(moment));
        self.steps.holds.set(true);
        *self.steps.action.borrow_mut() = Some(Box::new(action));
    }
}

/// What a new store finds in this flash.
fn after_restart(flash: &MockFlash, key: &str) -> Option<Vec<u8>> {
    let range = KV.start as usize..KV.end as usize;
    let mut part = MockFlash::from_image(flash.bytes()[range].to_vec(), 1);
    open(&mut part).get("a", key).unwrap()
}

/// Two flashes of a node. On the first, the next save of `CHANGED` only adds an item, and on the
/// other it builds a page.
fn nodes() -> [MockFlash; 2] {
    let mut bench = Bench::new(blank(12), 1);
    bench.set(KEPT, &[9; 100]).unwrap();
    bench.set(CHANGED, b"old").unwrap();
    let simple = bench.flash.borrow().clone();
    for n in 0_u32.. {
        bench.set(KEPT, &[9; 100]).unwrap();
        bench.set(CHANGED, b"old").unwrap();
        let before = bench.flash.borrow().clone();
        bench.set(CHANGED, &new()).unwrap();
        // Only the values are in these pages.
        if bench.flash.borrow().stats().erases > before.stats().erases {
            println!("a page is built after {n} saves");
            return [simple, before];
        }
    }
    unreachable!("a page is full at some time")
}

fn new() -> [u8; Kv::MAX_VALUE] {
    [7; Kv::MAX_VALUE]
}

/// Tries each moment until there are no more. Returns how many there were.
fn at_every_moment(flash: &MockFlash, mut run: impl FnMut(Bench, u32) -> bool) -> u32 {
    (0..)
        .find(|moment| !run(Bench::new(flash.clone(), *moment), *moment))
        .unwrap()
}

/// The reset goes first, and nothing is written after it.
#[test]
fn factory_reset_at_every_step_of_a_save_leaves_no_value() {
    for flash in nodes() {
        let (mut saved, mut refused) = (0, 0);
        let moments = at_every_moment(&flash, |mut bench, moment| {
            let saver = bench.saver;
            bench.at(moment, move || saver.request_reset(ResetForm::Everything));
            match bench.set(CHANGED, &new()) {
                Ok(()) => saved += 1,
                Err(error) => {
                    assert_eq!(error, KvError::Flash);
                    refused += 1;
                }
            }
            if !bench.steps.happened.get() {
                return false;
            }
            bench.finish(|bench| bench.reset.is_some());
            assert_eq!(bench.reset, Some(true));
            // Until the restart, nothing can be saved.
            assert_eq!(bench.set(CHANGED, b"late"), Err(KvError::Flash));
            let flash = bench.flash.borrow();
            let part = &flash.bytes()[KV.start as usize..KV.end as usize];
            assert!(part.iter().all(|byte| *byte == 0xFF), "moment {moment}");
            assert_eq!(after_restart(&flash, KEPT), None);
            assert_eq!(after_restart(&flash, CHANGED), None);
            true
        });
        println!("{moments} moments, {saved} saved before, {refused} refused");
        assert!(moments > 3 && refused > 0);
    }
}

/// It waits for the operation that has begun, and for no other.
#[test]
fn critical_save_waits_for_one_operation_at_most() {
    for flash in nodes() {
        let mut longest = 0;
        let moments = at_every_moment(&flash, |mut bench, moment| {
            let (saver, time) = (bench.saver, bench.time.clone());
            let waited = Rc::new(Cell::new(None));
            bench.at(moment, move || {
                let token = PersistToken {
                    owner: PersistOwner::Core,
                    number: 1,
                };
                let key = RecordKey::Identity(IdentitySlot::Endpoint);
                let class = PersistClass::Critical;
                let result = saver.request(time.now(), token, key, class, None);
                result.unwrap();
            });
            let kv = bench.kv;
            let value = new();
            let mut call = set_changed(&kv, &value);
            let mut result = None;
            for _ in 0..100_000 {
                if result.is_none() {
                    result = look(&mut call);
                }
                bench.turn();
                if bench.persisted == 1 && waited.get().is_none() {
                    waited.set(Some(bench.steps.after.get()));
                }
                let is_saved = waited.get().is_some() || !bench.steps.happened.get();
                if result.is_some() && is_saved {
                    break;
                }
            }
            assert_eq!(result, Some(Ok(())));
            if !bench.steps.happened.get() {
                return false;
            }
            let waited = waited.get().expect("it was saved");
            assert!(waited <= 1, "moment {moment}: {waited}");
            longest = longest.max(waited);
            let flash = bench.flash.borrow();
            assert_eq!(after_restart(&flash, CHANGED), Some(new().to_vec()));
            assert_eq!(after_restart(&flash, KEPT), Some(vec![9; 100]));
            true
        });
        println!("{moments} moments, at most {longest} operation");
        assert_eq!(longest, 1);
    }
}

fn set_changed<'a>(kv: &'a Kv, value: &'a [u8]) -> Asked<'a> {
    Box::pin(kv.set(CHANGED, value))
}

/// Here the task of the store ends at every moment, as if the node had restarted.
#[test]
fn abandoned_save_leaves_the_old_or_the_new_value() {
    for flash in nodes() {
        let (mut olds, mut news) = (0, 0);
        at_every_moment(&flash, |mut bench, moment| {
            bench.at(moment, || {});
            let kv = bench.kv;
            let value = new();
            let mut call = set_changed(&kv, &value);
            while !bench.steps.happened.get() {
                if look(&mut call).is_some() {
                    return false;
                }
                bench.turn();
            }
            bench.task = None;
            let flash = bench.flash.borrow();
            match after_restart(&flash, CHANGED).as_deref() {
                Some(b"old") => olds += 1,
                Some(value) if value == new() => news += 1,
                other => panic!("moment {moment}: {other:?}"),
            }
            assert_eq!(after_restart(&flash, KEPT), Some(vec![9; 100]));
            true
        });
        println!("{olds} times the old value, {news} times the new one");
        assert!(olds > 0);
    }
}
