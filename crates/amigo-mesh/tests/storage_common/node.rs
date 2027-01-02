//! A node that has only its records. It stands for the loop that owns the core.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::ops::Range;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};

use amigo_core::config::{BoardLimits, BootState, EndpointKind, NodeConfig, Profile, StartKind};
use amigo_core::event::{
    ContactMeta, IdentityRecord, PersistClass, PersistError, RecordKey, RecordRef, RecordValue,
};
use amigo_core::settings::*;
use amigo_core::tables::RestoreError;
use amigo_core::*;
use amigo_flash_mock::{Cut, Fault, MockFlash, Operation, SECTOR_SIZE};
use amigo_mesh::radio_task::Time;
use amigo_mesh::storage::driver::Simulated;
use amigo_mesh::storage::flash::{FlashArbiter, NoopRawMutex, Partition};
use amigo_mesh::storage::gate::AlwaysPermit;
use amigo_mesh::storage::queue::Flushed;
use amigo_mesh::storage::record::{BootRecord, CORE_KEYS, DIAGNOSTIC_KEYS, Key, client_keys};
use amigo_mesh::storage::saver::*;
use amigo_mesh::storage::store::{Loaded, MapStore};
use amigo_proto::*;
use amigo_radio::{Clock, Dbm, Hertz, Instant, RadioState};
use embassy_futures::block_on;

use super::{Shared, seeds};

pub const CONTACTS: usize = 8;
pub const CLIENTS: usize = 6;
pub type Core = CoreResources<CONTACTS, CLIENTS, 1, 1, 1, 1, 1, 8, 4, 1>;
type Flash<'a> = Partition<'a, NoopRawMutex, Simulated<Shared<'a>>, AlwaysPermit>;
type TestSaver<'a> = Saver<NoopRawMutex, Flash<'a>, CONTACTS, { 2 * CONTACTS }>;

const S: u32 = SECTOR_SIZE as u32;
/// Small, so that pages are erased often.
pub const CORE_A: Range<u32> = 0..3 * S;
pub const CORE_B: Range<u32> = 3 * S..6 * S;
pub const GOOD: Range<u32> = 6 * S..8 * S;
pub const CONTACT: Range<u32> = 8 * S..11 * S;
pub const DIAGNOSTICS: Range<u32> = 11 * S..13 * S;
pub const OTHER: Range<u32> = 13 * S..15 * S;
pub const ALL: Range<u32> = 0..15 * S;

pub const BUILD_TIME: EpochSecs = EpochSecs(1_800_000_000);

pub const CONFIG: NodeConfig = NodeConfig {
    profile: Profile::Sensor,
    relay_allowed: true,
    sleeps: false,
    board: BoardLimits {
        min_frequency: Hertz(863_000_000),
        max_frequency: Hertz(928_000_000),
        min_power: Dbm::from_whole(-9),
        max_power: Dbm::from_whole(27),
        default_power: Dbm::from_whole(20),
        fem_rx_gain: true,
        fem_tx_gain: true,
        adc_multiplier: true,
    },
    settings: &[],
    channels: &[],
    signers: &[],
    contacts: &[],
    version: "1",
    board_name: "test",
    build_date: "today",
    build_time: BUILD_TIME,
};

pub const TWO_IDENTITIES: NodeConfig = NodeConfig {
    profile: Profile::Combined(EndpointKind::Sensor),
    settings: &[SettingOf::Relay(RelayMode::On)],
    ..CONFIG
};

/// Waits by moving itself ahead.
#[derive(Default)]
pub struct TestTime(pub Cell<u64>);

impl Clock for TestTime {
    fn now(&self) -> Instant {
        Instant::from_micros(self.0.get())
    }
}

impl TestTime {
    pub fn now_for_test(&self) -> Instant {
        self.now()
    }
}

impl Time for TestTime {
    async fn wait_until(&self, at: Instant) {
        self.0.set(self.0.get().max(at.as_micros()));
    }
}

pub fn blank_chip() -> MockFlash {
    MockFlash::new(ALL.end as usize, 1)
}

/// What a start can differ in.
#[derive(Clone)]
pub struct Start {
    pub config: NodeConfig,
    pub time: Option<EpochSecs>,
    pub noise: bool,
    /// Rows of the application's table of clients.
    pub clients: u8,
}

impl Default for Start {
    fn default() -> Self {
        Self {
            config: CONFIG,
            time: None,
            noise: true,
            clients: CLIENTS as u8,
        }
    }
}

pub struct Node<'a> {
    pub saver: TestSaver<'a>,
    pub flash: &'a RefCell<MockFlash>,
    pub core: Box<Core>,
    pub boot: BootState,
    pub report: Report,
    pub time: TestTime,
    pub starts: BootRecord,
    /// In the order in which they came.
    pub answers: Vec<(PersistToken, Result<(), PersistError>)>,
    pub wanted: Vec<Key>,
    pub reset: Option<Result<(), ResetError>>,
    last_token: u32,
}

/// Starts a node on this flash.
pub fn start<R>(flash: &mut MockFlash, start: &Start, then: impl FnOnce(&mut Node<'_>) -> R) -> R {
    let chip = RefCell::new(flash.clone());
    let skip = Cell::new(None);
    let result = {
        let arbiter = FlashArbiter::new(Simulated(Shared(&chip, &skip)), AlwaysPermit);
        let part = |range| arbiter.partition(range).unwrap();
        let saver = TestSaver::new(Partitions {
            core_a: part(CORE_A),
            core_b: part(CORE_B),
            last_known_good: part(GOOD),
            contacts: part(CONTACT),
            diagnostics: part(DIAGNOSTICS),
            others: [part(OTHER)].into_iter().collect(),
        });
        let conditions = Conditions {
            config: start.config,
            image_confirmed: true,
            time: start.time.map(|time| (time, TimeSource::Operator)),
            airtime: None,
            radio: RadioState::Starting,
            start: StartKind::PowerOn,
            sleep: None,
            past: None,
            crash: None,
        };
        let mut core = Box::new(Core::new());
        // Never the same, or a second identity would look like the first.
        static STARTS: AtomicU64 = AtomicU64::new(0);
        let mut rng = ChaCha20Rng::seed_from_u64(STARTS.fetch_add(1, Ordering::Relaxed));
        let mut restore = |record: RecordValue<'_>| match record {
            RecordValue::Client(row, _) if row.0 >= start.clients => Err(RestoreError::NoSuchRow),
            record => core.restore(record),
        };
        let started = block_on(saver.start(
            conditions,
            start.noise.then_some(&mut rng),
            &mut restore,
            Instant::from_micros(0),
            async || {},
        ));
        let mut node = Node {
            saver,
            flash: &chip,
            core,
            boot: started.boot,
            starts: started.report.starts,
            report: started.report,
            time: TestTime::default(),
            answers: Vec::new(),
            wanted: Vec::new(),
            reset: None,
            last_token: 0,
        };
        then(&mut node)
    };
    *flash = chip.into_inner();
    result
}

/// Starts with a good power supply, whatever happened before.
pub fn restart<R>(flash: &mut MockFlash, then: impl FnOnce(&mut Node<'_>) -> R) -> R {
    flash.power_on();
    start(flash, &Start::default(), then)
}

/// Everything in the records. For comparing.
#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub settings: Settings,
    pub keys: [Option<IdentityKeys>; 2],
    pub clock: ClockMark,
    pub signers: SignerList,
    pub region_meta: RegionMeta,
    pub regions: Vec<Option<RegionRow>>,
    pub channels: Vec<Option<ChannelRow>>,
    pub clients: Vec<Option<ClientEntry>>,
    pub contacts: Vec<Option<ContactEntry>>,
}

impl Node<'_> {
    pub fn state(&mut self) -> State {
        let tables = self.core.tables();
        State {
            settings: self.boot.settings.clone(),
            keys: self.boot.keys.clone(),
            clock: self.boot.clock_mark,
            signers: *tables.signers,
            region_meta: *tables.region_meta,
            regions: tables.regions.to_vec(),
            channels: tables.channels.to_vec(),
            clients: tables.clients.values().to_vec(),
            contacts: tables.contacts.values().to_vec(),
        }
    }

    pub fn set(&mut self, setting: Setting<'_>) {
        let change = SettingsChange(std::slice::from_ref(&setting));
        self.boot
            .settings
            .apply(change, Origin::Application)
            .unwrap();
    }

    pub fn put_client(&mut self, row: u8, client: Option<ClientEntry>) {
        let mut rows = self.core.tables().clients;
        if let Some(slot) = rows.slot(row) {
            rows.take(slot);
        }
        if let Some(client) = client {
            self.core.tables().clients.put(row, client).unwrap();
        }
    }

    pub fn put_contact(&mut self, row: u8, contact: Option<ContactEntry>) {
        let mut rows = self.core.tables().contacts;
        if let Some(slot) = rows.slot(row) {
            rows.take(slot);
        }
        if let Some(contact) = contact {
            self.core.tables().contacts.put(row, contact).unwrap();
        }
    }

    // ---- Saving ----

    pub fn token(&mut self) -> PersistToken {
        self.last_token += 1;
        PersistToken {
            owner: PersistOwner::Core,
            number: self.last_token,
        }
    }

    pub fn request(&mut self, key: RecordKey) -> PersistToken {
        let token = self.token();
        let class = PersistClass::Critical;
        let now = self.time.now();
        if let Err(error) = self.saver.request(now, token, key, class, None) {
            self.answers.push((token, Err(error)));
        }
        token
    }

    pub fn request_name(&mut self, row: u8, meta: &ContactMeta<'_>) -> Result<(), PersistError> {
        let token = self.token();
        let key = RecordKey::ContactMeta(ContactRow(row));
        let now = self.time.now();
        self.saver
            .request(now, token, key, PersistClass::Lazy, Some(meta))
    }

    pub fn answer(&self, token: PersistToken) -> Option<Result<(), PersistError>> {
        let mut found = self.answers.iter().filter(|(given, _)| *given == token);
        let answer = found.next().map(|(_, result)| *result);
        assert!(found.next().is_none(), "two answers for one request");
        answer
    }

    /// Saves now, and waits for the answer.
    pub fn save(&mut self, key: RecordKey) -> Result<(), PersistError> {
        let token = self.request(key);
        while self.answer(token).is_none() {
            self.step_when_due();
        }
        self.answer(token).unwrap()
    }

    /// Goes ahead to the next save and does it.
    pub fn step_when_due(&mut self) {
        if let Some(due) = self.saver.next_due() {
            block_on(self.time.wait_until(due));
        }
        self.step();
    }

    /// One step of the task that writes, while the loop answers. True if it did something.
    pub fn step(&mut self) -> bool {
        let Self {
            saver,
            core,
            boot,
            time,
            starts,
            answers,
            wanted,
            reset,
            ..
        } = self;
        let mut step = pin!(saver.step(time));
        let mut context = Context::from_waker(Waker::noop());
        loop {
            let state = step.as_mut().poll(&mut context);
            while let Some(notice) = saver.try_notice() {
                match notice {
                    Notice::Persisted { token, result } => answers.push((token, result)),
                    Notice::Wanted(key) => {
                        wanted.push(key);
                        let core = core.tables();
                        supply(saver, key, boot, core, starts);
                    }
                    Notice::Reset(result) => *reset = Some(result),
                }
            }
            if let Poll::Ready(did) = state {
                return did;
            }
        }
    }

    /// Saves everything that waits.
    pub fn flush(&mut self) -> Flushed {
        self.saver.flush(self.time.now());
        while self.saver.flushed() == Flushed::NotYet {
            self.step_when_due();
        }
        self.saver.flushed()
    }

    pub fn save_all(&mut self) {
        for key in ALL_SINGLE {
            self.save(key).unwrap();
        }
        for row in 0..CLIENTS as u8 {
            if self.core.tables().clients.values()[usize::from(row)].is_some() {
                self.save(RecordKey::Client(ClientRow(row))).unwrap();
            }
        }
        for row in 0..CONTACTS as u8 {
            if self.core.tables().contacts.values()[usize::from(row)].is_some() {
                self.save(RecordKey::Contact(ContactRow(row))).unwrap();
            }
        }
    }

    pub fn reset(&mut self, form: ResetForm) -> Result<(), ResetError> {
        self.reset = None;
        self.saver.request_reset(form);
        while self.reset.is_none() {
            self.step_when_due();
        }
        self.reset.unwrap()
    }

    pub fn name(&self, row: u8, key: &PublicKey) -> Option<(Vec<u8>, Option<Position>)> {
        let see = |meta: &ContactMeta<'_>| (meta.name.to_vec(), meta.position);
        block_on(self.saver.name(ContactRow(row), key, see))
    }
}

fn supply(
    saver: &TestSaver<'_>,
    key: Key,
    boot: &BootState,
    core: limits::Tables<'_>,
    starts: &BootRecord,
) {
    let Key::Core(record) = key else {
        assert_eq!(key, Key::Boot);
        return saver.supply(key, Value::Boot(starts));
    };
    let value = match record {
        RecordKey::Identity(slot) => {
            let keys = boot.keys[slot as usize].as_ref();
            let created = boot.keys_created[slot as usize];
            RecordRef::Identity(keys.map(|keys| IdentityRecord { keys, created }))
        }
        RecordKey::Settings => RecordRef::Settings(&boot.settings),
        RecordKey::Access => RecordRef::Access(&boot.settings.access),
        RecordKey::Regions => RecordRef::Regions {
            meta: core.region_meta,
            rows: core.regions,
        },
        RecordKey::Channels => RecordRef::Channels {
            rows: core.channels,
            changed: None,
        },
        RecordKey::Signers => RecordRef::Signers(core.signers),
        RecordKey::ClockMark => RecordRef::ClockMark(boot.clock_mark),
        RecordKey::Client(row) => {
            RecordRef::Client(core.clients.values()[usize::from(row.0)].as_ref())
        }
        RecordKey::Replay => RecordRef::Replay(core.clients.values()),
        RecordKey::Contact(row) => {
            RecordRef::Contact(core.contacts.values()[usize::from(row.0)].as_ref())
        }
        RecordKey::ContactMeta(_) => panic!("names are copied"),
    };
    saver.supply(key, Value::Core(value));
}

pub const ENDPOINT: RecordKey = RecordKey::Identity(IdentitySlot::Endpoint);
pub const RELAY: RecordKey = RecordKey::Identity(IdentitySlot::Relay);

/// All of which a node has one.
pub const ALL_SINGLE: [RecordKey; 8] = [
    ENDPOINT,
    RecordKey::Settings,
    RecordKey::Access,
    RecordKey::Regions,
    RecordKey::Channels,
    RecordKey::Signers,
    RecordKey::ClockMark,
    RecordKey::Replay,
];

// ---- Values ----

pub fn client(key: u8, role: u8) -> ClientEntry {
    ClientEntry {
        permissions: Permissions(role),
        last_active: EpochSecs(BUILD_TIME.0 + 10),
        ..ClientEntry::new(IdentitySlot::Endpoint, PublicKey([key; 32]))
    }
}

pub fn contact(key: u8, heard: u32) -> ContactEntry {
    ContactEntry {
        key: PublicKey([key; 32]),
        secret: None,
        path: None,
        node_type: NodeType::CHAT,
        flags: ContactFlags::default(),
        meta: MetaDigest::NONE,
        last_advert: EpochSecs(heard),
        last_request: EpochSecs(0),
        last_heard: EpochSecs(heard),
    }
}

pub fn meta(key: u8, name: &str, position: Option<Position>) -> ContactMeta<'_> {
    ContactMeta {
        key: PublicKey([key; 32]),
        node_type: NodeType::CHAT,
        name: name.as_bytes(),
        position,
    }
}

pub fn region(id: u16, name: &str) -> RegionRow {
    RegionRow {
        id: RegionId(id),
        parent: RegionId(0),
        key: RegionKey([0; 16]),
        name: ShortStr::new(name).unwrap(),
        allow_floods: true,
    }
}

pub fn channel(secret: u8, name: &str) -> ChannelRow {
    let secret = SharedSecret([secret; 32]);
    ChannelRow {
        hash: amigo_core::crypto::channel_hash(&secret),
        secret,
        key_len: ChannelKeyLen::Bytes32,
        name: ShortStr::new(name).unwrap(),
    }
}

pub fn signer(key: u8, last_number: u32) -> SignerRow {
    SignerRow {
        key: PublicKey([key; 32]),
        source: SignerSource::Operator,
        removed: false,
        last_number,
        last_signature: [key; 4],
    }
}

/// Flash of a node that has something in each record.
pub fn lived_in() -> MockFlash {
    let mut flash = blank_chip();
    start(&mut flash, &Start::default(), |node| {
        node.set(SettingOf::Name(IdentitySlot::Endpoint, "First"));
        node.set(SettingOf::AdminPassword(IdentitySlot::Endpoint, "old one"));
        let tables = node.core.tables();
        tables.signers.rows[0] = Some(signer(0x61, 5));
        tables.channels[1] = Some(channel(0x51, "Example"));
        amigo_core::region::RegionsMut::new(tables.regions, tables.region_meta)
            .restore(
                &RegionMeta {
                    default: Some(RegionId(1)),
                    next_id: 3,
                    ..RegionMeta::EMPTY
                },
                &[stored_region(1, "north"), stored_region(2, "south")],
            )
            .unwrap();
        node.put_client(0, Some(client(0x41, 3)));
        node.put_client(1, Some(client(0x42, 2)));
        node.put_contact(0, Some(contact(0x31, 100)));
        node.save_all();
        node.request_name(0, &meta(0x31, "Example", None)).unwrap();
        assert_eq!(node.flush(), Flushed::Complete);
    });
    flash
}

pub fn stored_region(id: u16, name: &str) -> amigo_core::event::StoredRegion<'_> {
    amigo_core::event::StoredRegion {
        id: RegionId(id),
        parent: RegionId(0),
        name,
        allow_floods: true,
    }
}

// ---- Damage ----

pub fn fail(flash: &mut MockFlash, operation: Operation, range: Range<u32>) {
    flash.inject(Fault {
        operation,
        range,
        times: None,
    });
}

static KEYS: [Range<u16>; 5] = [
    CORE_KEYS,
    client_keys(33),
    DIAGNOSTIC_KEYS[0].start..DIAGNOSTIC_KEYS[0].end,
    DIAGNOSTIC_KEYS[1].start..DIAGNOSTIC_KEYS[1].end,
    DIAGNOSTIC_KEYS[2].start..DIAGNOSTIC_KEYS[2].end,
];

/// Uses one store without the rest of the node.
pub fn with_store<R>(
    flash: &mut MockFlash,
    range: Range<u32>,
    then: impl FnOnce(&mut MapStore<Flash<'_>, 16, 64>) -> R,
) -> R {
    let chip = RefCell::new(flash.clone());
    let skip = Cell::new(None);
    let result = {
        let arbiter = FlashArbiter::new(Simulated(Shared(&chip, &skip)), AlwaysPermit);
        then(&mut MapStore::new(arbiter.partition(range).unwrap(), &KEYS))
    };
    *flash = chip.into_inner();
    result
}

/// Replaces a record in one store by these bytes.
pub fn write_raw(flash: &mut MockFlash, range: Range<u32>, key: RecordKey, bytes: &[u8]) {
    let key = Key::Core(key).number();
    with_store(flash, range, |store| {
        let _ = block_on(store.save(key, bytes, &mut [0; 3100])).unwrap();
    });
}

pub fn read_raw(flash: &mut MockFlash, range: Range<u32>, key: Key) -> Option<Vec<u8>> {
    with_store(flash, range, |store| {
        match block_on(store.load(key.number(), &mut [0; 3100])).unwrap() {
            Loaded::Found(bytes) => Some(bytes.to_vec()),
            Loaded::NeverWritten | Loaded::Lost => None,
        }
    })
}

/// Inverts a bit in the middle of what was written there since `before`.
pub fn damage_newest(flash: &mut MockFlash, before: &MockFlash, range: Range<u32>) {
    let changed: Vec<u32> = range
        .filter(|at| flash.bytes()[*at as usize] != before.bytes()[*at as usize])
        .collect();
    let middle = changed[changed.len() / 2];
    flash.flip_bit(middle, 3);
}

/// The words of a part of the flash.
pub fn part(flash: &MockFlash, range: Range<u32>) -> &[u8] {
    &flash.bytes()[range.start as usize..range.end as usize]
}

// ---- Power cuts ----

/// Does `change` and cuts the power at each of its steps. Starts again, and cuts the power at each
/// step of that too. After each start, `check` must accept what is there. Two starts in a row
/// must find the same.
pub fn cut_everywhere(
    before: &MockFlash,
    with: &Start,
    change: impl Fn(&mut MockFlash) + Sync,
    check: impl Fn(&mut Node<'_>) + Sync,
) {
    cut_with_stride(before, with, 1, change, check);
}

/// The same for changes of which each has a long repair: the power is cut only at one in ten steps
/// of each repair. With `AMIGO_STORAGE_SEEDS=10` or more, it is cut at all.
pub fn cut_long(
    before: &MockFlash,
    with: &Start,
    change: impl Fn(&mut MockFlash) + Sync,
    check: impl Fn(&mut Node<'_>) + Sync,
) {
    let stride = 10_u64.saturating_sub(seeds(1)).max(1);
    cut_with_stride(before, with, stride, change, check);
}

fn cut_with_stride(
    before: &MockFlash,
    with: &Start,
    stride: u64,
    change: impl Fn(&mut MockFlash) + Sync,
    check: impl Fn(&mut Node<'_>) + Sync,
) {
    let steps = {
        let mut flash = before.clone();
        change(&mut flash);
        flash.stats().steps - before.stats().steps
    };
    assert!(steps > 0, "nothing was written");
    let look = |flash: &mut MockFlash| {
        start(flash, with, |node| {
            check(node);
            node.state()
        })
    };

    let try_cut = |step: u64| {
        let mut cut = before.clone();
        cut.reseed(step);
        cut.cut_power_at(Cut::Step(step));
        change(&mut cut);
        assert!(!cut.has_power());
        cut.power_on();

        let mut repaired = cut.clone();
        let before = repaired.stats().steps;
        let first = look(&mut repaired);
        let repair = repaired.stats().steps - before;
        assert_eq!(look(&mut repaired), first);

        // Shifted each time, so that no step of the repairs is left out everywhere.
        for step in (step % stride..repair).step_by(stride as usize) {
            let mut again = cut.clone();
            again.cut_power_at(Cut::Step(step));
            start(&mut again, with, |_| {});
            assert!(!again.has_power());
            again.power_on();
            let settled = look(&mut again);
            assert_eq!(look(&mut again), settled);
        }
    };
    let workers = std::thread::available_parallelism().map_or(1, usize::from) as u64;
    std::thread::scope(|scope| {
        for worker in 0..workers {
            let try_cut = &try_cut;
            scope.spawn(move || {
                for step in (worker..steps).step_by(workers as usize) {
                    try_cut(step);
                }
            });
        }
    });
}
