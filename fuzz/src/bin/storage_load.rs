//! Starts a node on damaged flash. It must not panic, must write nothing if something important
//! cannot be read, and must find the same after it has repaired what it could.

#![no_main]

use std::future::Future;
use std::ops::Range;
use std::pin::pin;
use std::sync::OnceLock;
use std::task::{Context, Poll, Waker};

use amigo_core::config::{BoardLimits, EndpointKind, NodeConfig, Profile, StartKind};
use amigo_core::event::RecordKey;
use amigo_core::*;
use amigo_flash_mock::{Cut, Fault, MockFlash, Operation, SECTOR_SIZE};
use amigo_mesh::storage::driver::Simulated;
use amigo_mesh::storage::flash::{FlashArbiter, NoopRawMutex};
use amigo_mesh::storage::gate::AlwaysPermit;
use amigo_mesh::storage::record::*;
use amigo_mesh::storage::saver::{ChaCha20Rng, Conditions, Partitions, Report, Saver, SeedableRng};
use amigo_mesh::storage::store::{Loaded, MapStore};
use amigo_proto::{NodeType, PublicKey};
use amigo_radio::{Dbm, Hertz, Instant, RadioState};
use libfuzzer_sys::fuzz_target;

const S: u32 = SECTOR_SIZE as u32;
/// Core areas A and B, last known good, contacts, diagnostics.
const PARTS: [Range<u32>; 5] = [
    0..3 * S,
    3 * S..6 * S,
    6 * S..8 * S,
    8 * S..10 * S,
    10 * S..12 * S,
];
const SIZE: usize = 12 * SECTOR_SIZE;
/// Nothing here may change if the node starts without writing.
const IMPORTANT: usize = 8 * SECTOR_SIZE;

static KEYS: [Range<u16>; 7] = [
    CORE_KEYS,
    client_keys(33),
    DIAGNOSTIC_KEYS[0].start..DIAGNOSTIC_KEYS[0].end,
    DIAGNOSTIC_KEYS[1].start..DIAGNOSTIC_KEYS[1].end,
    DIAGNOSTIC_KEYS[2].start..DIAGNOSTIC_KEYS[2].end,
    contact_keys(4),
    contact_meta_keys(4),
];

const CONFIG: NodeConfig = NodeConfig {
    profile: Profile::Combined(EndpointKind::Sensor),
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
    board_name: "fuzz",
    build_date: "today",
    build_time: EpochSecs(1_800_000_000),
};

type Core = CoreResources<4, 3, 1, 1, 1, 1, 1, 4, 2, 1>;

/// Nothing here ever waits.
fn block_on<T>(future: impl Future<Output = T>) -> T {
    let mut context = Context::from_waker(Waker::noop());
    match pin!(future).poll(&mut context) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("it waits for something"),
    }
}

struct Found {
    boot: BootState,
    report: Report,
    used_random: bool,
}

fn start(flash: &mut MockFlash, seed: u64) -> Found {
    let arbiter: FlashArbiter<NoopRawMutex, _, _> =
        FlashArbiter::new(Simulated(flash), AlwaysPermit);
    let [core_a, core_b, last_known_good, contacts, diagnostics] =
        PARTS.map(|range| arbiter.partition(range).unwrap());
    let saver: Saver<NoopRawMutex, _, 4, 8> = Saver::new(Partitions {
        core_a,
        core_b,
        last_known_good,
        contacts,
        diagnostics,
        others: Default::default(),
    });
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
    let mut core = Core::new();
    let mut rng = ChaCha20Rng::seed_from_u64(seed);
    let started = block_on(saver.start(
        conditions,
        Some(&mut rng),
        &mut |record| core.restore(record),
        Instant::from_micros(0),
        async || {},
    ));
    Found {
        boot: started.boot,
        report: started.report,
        used_random: rng.get_word_pos() != 0,
    }
}

/// Reads a record, changes it, and saves it with a good checksum.
fn change(flash: &mut MockFlash, part: usize, key: u16, edit: impl FnOnce(Vec<u8>) -> Vec<u8>) {
    let arbiter: FlashArbiter<NoopRawMutex, _, _> =
        FlashArbiter::new(Simulated(flash), AlwaysPermit);
    let partition = arbiter.partition(PARTS[part].clone()).unwrap();
    let mut store = MapStore::<_, 16, 80>::new(partition, &KEYS);
    let mut buffer = [0; 3100];
    let old = match block_on(store.load(key, &mut buffer)) {
        Ok(Loaded::Found(bytes)) => bytes.to_vec(),
        _ => Vec::new(),
    };
    let _ = block_on(store.save(key, &edit(old), &mut buffer));
}

/// A new chip, one after its first start, and one with clients and contacts.
fn images() -> &'static [MockFlash; 3] {
    static IMAGES: OnceLock<[MockFlash; 3]> = OnceLock::new();
    IMAGES.get_or_init(|| {
        let blank = MockFlash::new(SIZE, 1);
        let mut new = blank.clone();
        start(&mut new, 1);
        let mut used = new.clone();
        let mut buffer = [0; 512];
        for row in 0..3 {
            let key = PublicKey([0x41 + row; 32]);
            let client = ClientEntry {
                permissions: Permissions(row + 1),
                ..ClientEntry::new(IdentitySlot::Endpoint, key)
            };
            let bytes = encode_client(Some(&client), 1, 1, &mut buffer)
                .unwrap()
                .to_vec();
            for part in [0, 1] {
                let key = Key::Core(RecordKey::Client(ClientRow(row))).number();
                change(&mut used, part, key, |_| bytes.clone());
            }
            let contact = ContactEntry {
                key,
                secret: None,
                path: None,
                node_type: NodeType::CHAT,
                flags: ContactFlags::default(),
                meta: MetaDigest([1, 2, 3]),
                last_advert: EpochSecs(1),
                last_request: EpochSecs(0),
                last_heard: EpochSecs(1),
            };
            let bytes = encode_contact(Some(&contact), 1, &mut buffer)
                .unwrap()
                .to_vec();
            let key = Key::Core(RecordKey::Contact(ContactRow(row))).number();
            change(&mut used, 3, key, |_| bytes);
        }
        [blank, new, used]
    })
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(*first)
    }

    fn address(&mut self) -> Option<u32> {
        let high = u32::from(self.byte()?);
        Some((high << 8 | u32::from(self.byte()?)) % SIZE as u32)
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = usize::from(self.byte()?).min(self.0.len());
        let (bytes, rest) = self.0.split_at(len);
        self.0 = rest;
        Some(bytes)
    }

    fn key(&mut self) -> Option<u16> {
        let all: usize = KEYS.iter().map(Range::len).sum();
        let number = usize::from(self.byte()?) % all;
        KEYS.iter().cloned().flatten().nth(number)
    }
}

/// One kind of damage. `None` at the end of the input.
fn damage(flash: &mut MockFlash, input: &mut Input<'_>) -> Option<()> {
    let sectors = SIZE as u32 / S;
    match input.byte()? % 8 {
        0 => flash.flip_bit(input.address()?, input.byte()? % 8),
        1 => {
            let at = input.address()?;
            let bytes = input.bytes()?;
            let len = bytes.len().min(SIZE - at as usize);
            flash.overwrite(at, &bytes[..len]);
        }
        2 => {
            let sector = u32::from(input.byte()?) % sectors * S;
            flash.blank(sector..sector + S);
        }
        3 => {
            let from = u32::from(input.byte()?) % sectors * S;
            let to = u32::from(input.byte()?) % sectors * S;
            let copy = flash.bytes()[from as usize..(from + S) as usize].to_vec();
            flash.overwrite(to, &copy);
        }
        4 => {
            let (part, key) = (usize::from(input.byte()?) % 5, input.key()?);
            let bytes = input.bytes()?;
            change(flash, part, key, |_| bytes.to_vec());
        }
        5 => {
            let (part, key) = (usize::from(input.byte()?) % 5, input.key()?);
            let (at, value) = (usize::from(input.byte()?), input.byte()?);
            change(flash, part, key, |mut old| {
                if !old.is_empty() {
                    let at = at % old.len();
                    old[at] = value;
                }
                old
            });
        }
        6 => {
            let sector = u32::from(input.byte()?) % sectors * S;
            flash.inject(Fault {
                operation: Operation::Read,
                range: sector..sector + S,
                times: Some(u32::from(input.byte()?)),
            });
        }
        _ => {
            let step = u64::from(input.address()?) % 2000;
            flash.cut_power_at(Cut::Step(step));
            start(flash, 2);
            flash.power_on();
        }
    }
    Some(())
}

fuzz_target!(|data: &[u8]| {
    let mut input = Input(data);
    let Some(image) = input.byte() else { return };
    let mut flash = images()[usize::from(image) % 3].clone();
    while damage(&mut flash, &mut input).is_some() {}

    let before = flash.bytes()[..IMPORTANT].to_vec();
    let found = start(&mut flash, 3);
    if found.report.safe_mode {
        assert!(!found.used_random, "an identity was created");
        assert!(flash.bytes()[..IMPORTANT] == before, "written");
    }
    let [endpoint, _] = &found.boot.keys;
    assert!(endpoint.is_some() || found.report.safe_mode || found.report.reset_failed);

    flash.clear_faults();
    let second = start(&mut flash, 4);
    if found.report.safe_mode || found.report.reset_failed || found.report.unsaved {
        return;
    }
    // Everything was repaired.
    assert!(!second.report.safe_mode || found.report.contacts_failed);
    assert_eq!(second.boot.keys, found.boot.keys);
    assert_eq!(second.boot.settings, found.boot.settings);
    assert_eq!(second.boot.clock_mark, found.boot.clock_mark);
    assert!(second.report.lost.is_empty() && second.report.repaired == [0, 0]);
    let steps = flash.stats().steps;
    start(&mut flash, 5);
    assert_eq!(flash.stats().steps, steps, "it is never done");
});
