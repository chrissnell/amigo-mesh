//! The arbiter, its partitions and the probe, on simulated flash.

use std::cell::{Cell, RefCell};
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use amigo_flash_mock::{Cut, Fault, MockError, MockFlash, Operation};
use amigo_mesh::storage::decide::{Contents, Stores};
use amigo_mesh::storage::driver::{FlashDriver, Simulated};
use amigo_mesh::storage::flash::{BadRange, FlashArbiter, FlashError, Partition};
use amigo_mesh::storage::gate::{AlwaysPermit, FlashOp, QuietGate, ReadOnly, Refused};
use amigo_mesh::storage::probe::{READ_TRIES, probe, probe_stores};
use embassy_futures::block_on;
use embassy_futures::join::join;
use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, NoopRawMutex};
use embedded_storage_async::nor_flash::{
    MultiwriteNorFlash, NorFlash, NorFlashError, NorFlashErrorKind, ReadNorFlash,
};
use proptest::prelude::*;
use sequential_storage::cache::Cache;
use sequential_storage::map::{MapConfig, MapStorage};
use sequential_storage::queue::{QueueConfig, QueueStorage};

const SECTOR: u32 = 4096;
const SIZE: usize = 32 * SECTOR as usize;

type Arbiter<'f, G = AlwaysPermit> = FlashArbiter<NoopRawMutex, Simulated<&'f mut MockFlash>, G>;

fn arbiter(flash: &mut MockFlash) -> Arbiter<'_> {
    FlashArbiter::new(Simulated(flash), AlwaysPermit)
}

/// Writes down each request, and that it was given back.
#[derive(Default)]
struct Recorder {
    log: RefCell<Vec<FlashOp>>,
    out: Cell<u32>,
    most_out: Cell<u32>,
    refuse_after: Option<usize>,
}

struct Slip<'a>(&'a Recorder);

impl Drop for Slip<'_> {
    fn drop(&mut self) {
        self.0.out.set(self.0.out.get() - 1);
    }
}

impl QuietGate for Recorder {
    type Permit<'a> = Slip<'a>;

    async fn permit(&self, op: FlashOp) -> Result<Slip<'_>, Refused> {
        if self.refuse_after == Some(self.log.borrow().len()) {
            return Err(Refused);
        }
        self.log.borrow_mut().push(op);
        self.out.set(self.out.get() + 1);
        self.most_out.set(self.most_out.get().max(self.out.get()));
        Ok(Slip(self))
    }
}

/// Records the operations that reach the driver, and checks their limits.
struct Watched<'a> {
    flash: MockFlash,
    gate: &'a Recorder,
    log: &'a RefCell<Vec<(Operation, u32, u32)>>,
}

impl FlashDriver for Watched<'_> {
    type Error = MockError;

    fn capacity(&self) -> u32 {
        SIZE as u32
    }

    fn read(&mut self, address: u32, words: &mut [u32]) -> Result<(), MockError> {
        assert!(words.len() <= 64);
        self.log
            .borrow_mut()
            .push((Operation::Read, address, words.len() as u32 * 4));
        Simulated(&mut self.flash).read(address, words)
    }

    fn write(&mut self, address: u32, words: &[u32]) -> Result<(), MockError> {
        let length = words.len() as u32 * 4;
        assert_eq!(self.gate.out.get(), 1, "a write without a permit");
        assert_eq!(address / 256, (address + length - 1) / 256);
        self.log
            .borrow_mut()
            .push((Operation::Write, address, length));
        Simulated(&mut self.flash).write(address, words)
    }

    fn erase_sector(&mut self, address: u32) -> Result<(), MockError> {
        assert_eq!(self.gate.out.get(), 1, "an erase without a permit");
        self.log
            .borrow_mut()
            .push((Operation::Erase, address, SECTOR));
        Simulated(&mut self.flash).erase_sector(address)
    }
}

#[test]
fn one_request_for_each_sector_and_each_piece_of_a_write() {
    let (gate, log) = (Recorder::default(), RefCell::default());
    let driver = Watched {
        flash: MockFlash::new(SIZE, 1),
        gate: &gate,
        log: &log,
    };
    let arbiter = FlashArbiter::<NoopRawMutex, _, _>::new(driver, &gate);
    let mut part = arbiter.partition(SECTOR..SIZE as u32).unwrap();

    // More than 64 KB, which the chip's driver would erase as one block.
    block_on(part.erase(0, 20 * SECTOR)).unwrap();
    let expected: Vec<_> = (1..21)
        .map(|n| (Operation::Erase, n * SECTOR, SECTOR))
        .collect();
    assert_eq!(log.take(), expected);
    assert_eq!(gate.log.take(), [FlashOp::Erase; 20]);

    let data: Vec<u8> = (0..600_u32).map(|n| n as u8).collect();
    block_on(part.write(0xF8, &data)).unwrap();
    let writes = [(0x10F8, 8), (0x1100, 256), (0x1200, 256), (0x1300, 80)];
    let expected = writes.map(|(address, length)| (Operation::Write, address, length));
    assert_eq!(log.take(), expected);
    assert_eq!(gate.log.take(), [FlashOp::Write; 4]);

    let mut found = vec![0; 600];
    block_on(part.read(0xF8, &mut found)).unwrap();
    assert_eq!(found, data);
    assert_eq!(log.take().len(), 3);
    assert!(gate.log.take().is_empty(), "reads need no permit");
    assert_eq!((gate.out.get(), gate.most_out.get()), (0, 1));
}

#[test]
fn a_partition_reaches_only_its_own_part() {
    let mut flash = MockFlash::new(SIZE, 1);
    flash.overwrite(0, &[0; SIZE]);
    let arbiter = arbiter(&mut flash);
    let mut part = arbiter.partition(2 * SECTOR..4 * SECTOR).unwrap();
    assert_eq!(part.capacity(), 2 * SECTOR as usize);

    let end = 2 * SECTOR;
    let mut word = [0; 4];
    let outside = Err(FlashError::OutOfBounds);
    assert_eq!(block_on(part.read(end, &mut word)), outside);
    assert_eq!(block_on(part.read(u32::MAX - 3, &mut word)), outside);
    assert_eq!(block_on(part.write(end - 4, &[0; 8])), outside);
    assert_eq!(block_on(part.erase(SECTOR, 3 * SECTOR)), outside);
    assert_eq!(block_on(part.erase(SECTOR, 0)), outside);

    let not_aligned = Err(FlashError::NotAligned);
    assert_eq!(block_on(part.read(2, &mut word)), not_aligned);
    assert_eq!(block_on(part.read(0, &mut word[..3])), not_aligned);
    assert_eq!(block_on(part.write(1, &word)), not_aligned);
    assert_eq!(block_on(part.erase(4, SECTOR)), not_aligned);
    assert_eq!(block_on(part.erase(0, 100)), not_aligned);

    block_on(part.erase(0, end)).unwrap();
    // Nothing to do, also at the very end.
    block_on(part.erase(end, end)).unwrap();
    block_on(part.write(end, &[])).unwrap();
    block_on(part.read(end, &mut [])).unwrap();

    let (start, end) = (2 * SECTOR as usize, 4 * SECTOR as usize);
    let bytes = flash.bytes();
    assert!(bytes[start..end].iter().all(|byte| *byte == 0xFF));
    assert!(bytes[..start].iter().chain(&bytes[end..]).all(|b| *b == 0));
}

#[test]
#[expect(clippy::reversed_empty_ranges, reason = "it must be refused")]
fn bad_ranges_are_refused() {
    let mut flash = MockFlash::new(SIZE, 1);
    let arbiter = arbiter(&mut flash);
    let size = SIZE as u32;
    for range in [
        4..SECTOR,
        0..SECTOR + 4,
        SECTOR..0,
        0..size + SECTOR,
        size..size + SECTOR,
    ] {
        assert_eq!(arbiter.partition(range).err(), Some(BadRange));
    }
    assert!(arbiter.partition(0..size).is_ok());
}

#[test]
fn a_refusal_changes_nothing_more() {
    let mut flash = MockFlash::new(SIZE, 1);
    flash.overwrite(0, &[0; 3 * SECTOR as usize]);
    let gate = Recorder {
        refuse_after: Some(1),
        ..Recorder::default()
    };
    let arbiter = Arbiter::<&Recorder>::new(Simulated(&mut flash), &gate);
    let mut part = arbiter.partition(0..SIZE as u32).unwrap();
    assert_eq!(
        block_on(part.erase(0, 3 * SECTOR)),
        Err(FlashError::Refused)
    );
    assert_eq!(gate.out.get(), 0);
    assert_eq!(flash.erase_counts()[..3], [1, 0, 0]);

    let arbiter = Arbiter::<ReadOnly>::new(Simulated(&mut flash), ReadOnly);
    let mut part = arbiter.partition(0..SIZE as u32).unwrap();
    let mut word = [1; 4];
    block_on(part.read(SECTOR, &mut word)).unwrap();
    assert_eq!(word, [0; 4]);
    assert_eq!(block_on(part.write(0, &word)), Err(FlashError::Refused));
    assert_eq!(flash.stats().writes, 0);
}

#[test]
fn driver_errors_are_passed_on_and_give_the_permit_back() {
    let mut flash = MockFlash::new(SIZE, 1);
    for operation in [Operation::Read, Operation::Write, Operation::Erase] {
        flash.inject(Fault {
            operation,
            range: SECTOR..2 * SECTOR,
            times: Some(1),
        });
    }
    let gate = Recorder::default();
    let arbiter = Arbiter::<&Recorder>::new(Simulated(&mut flash), &gate);
    let mut part = arbiter.partition(0..SIZE as u32).unwrap();
    let error = |operation| FlashError::Driver(MockError::Injected(operation));
    let results = [
        block_on(part.erase(0, 3 * SECTOR)),
        block_on(part.write(SECTOR, &[0; 512])),
        block_on(part.read(SECTOR, &mut [0; 512])),
    ];
    let expected = [Operation::Erase, Operation::Write, Operation::Read].map(error);
    assert_eq!(results, expected.map(Err));
    assert_eq!(gate.out.get(), 0);
    assert_eq!(expected[0].kind(), NorFlashErrorKind::Other);
    // It stops at the first error.
    assert_eq!(flash.erase_counts()[..3], [1, 0, 0]);
    assert_eq!(flash.stats().writes, 0);
}

/// Waits for `ready` before each permit.
struct Closed<'a> {
    ready: &'a Cell<bool>,
}

impl QuietGate for Closed<'_> {
    type Permit<'a>
        = ()
    where
        Self: 'a;

    async fn permit(&self, _: FlashOp) -> Result<(), Refused> {
        poll_fn(|_| match self.ready.get() {
            true => Poll::Ready(()),
            false => Poll::Pending,
        })
        .await;
        Ok(())
    }
}

#[test]
fn others_can_read_while_one_waits_for_a_permit() {
    let mut flash = MockFlash::new(SIZE, 1);
    let ready = Cell::new(false);
    let gate = Closed { ready: &ready };
    let arbiter = Arbiter::<Closed>::new(Simulated(&mut flash), gate);
    let mut writer = arbiter.partition(0..SECTOR).unwrap();
    let mut reader = arbiter.partition(SECTOR..2 * SECTOR).unwrap();

    let mut context = Context::from_waker(Waker::noop());
    {
        let mut write = pin!(writer.write(0, &[0; 4]));
        assert!(write.as_mut().poll(&mut context).is_pending());
        block_on(reader.read(0, &mut [0; 300])).unwrap();
        ready.set(true);
        assert_eq!(write.as_mut().poll(&mut context), Poll::Ready(Ok(())));
    }

    // Giving up while waiting changes nothing, and does not block the next one.
    ready.set(false);
    {
        let mut erase = pin!(writer.erase(0, SECTOR));
        assert!(erase.as_mut().poll(&mut context).is_pending());
    }
    ready.set(true);
    block_on(writer.write(4, &[1; 4])).unwrap();
    assert_eq!(flash.bytes()[..8], [0, 0, 0, 0, 1, 1, 1, 1]);
    assert_eq!(flash.stats().erases, 0);
}

/// What the outbox asks of its flash.
fn suits_the_outbox<F: MultiwriteNorFlash>(_: &F) {
    assert_eq!((F::READ_SIZE, F::WRITE_SIZE, F::ERASE_SIZE), (4, 4, 4096));
}

#[test]
fn two_stores_share_the_flash() {
    let mut flash = MockFlash::new(SIZE, 1);
    let arbiter = arbiter(&mut flash);
    let (left, right) = (0..4 * SECTOR, 4 * SECTOR..8 * SECTOR);
    let left = arbiter.partition(left).unwrap();
    let right = arbiter.partition(right).unwrap();
    suits_the_outbox(&right);

    let mut map =
        MapStorage::<u16, _, _>::new(left, MapConfig::new(0..4 * SECTOR), Cache::new_uncached());
    let mut queue = QueueStorage::new(
        right,
        QueueConfig::new(0..4 * SECTOR),
        Cache::new_uncached(),
    );
    let saves = async {
        for n in 0..400_u32 {
            let value = [n.to_le_bytes(); 25].concat();
            map.store_item(&mut [0; 128], &1, &&value[..])
                .await
                .unwrap();
        }
    };
    let pushes = async {
        for n in 0..400_u32 {
            queue
                .push(&[n.to_le_bytes(); 25].concat(), true)
                .await
                .unwrap();
        }
    };
    block_on(join(saves, pushes));

    let last = [399_u32.to_le_bytes(); 25].concat();
    let mut buffer = [0; 128];
    let found = block_on(map.fetch_item::<&[u8]>(&mut buffer, &1)).unwrap();
    assert_eq!(found, Some(&last[..]));
    let mut newest = Vec::new();
    while let Some(item) = block_on(queue.pop(&mut buffer)).unwrap() {
        newest = item.to_vec();
    }
    assert_eq!(newest, last);
    assert_eq!(flash.stats().impossible_words, 0);
    assert!(flash.erase_counts()[8..].iter().all(|count| *count == 0));
}

#[test]
fn a_power_cut_reaches_the_store_as_an_error() {
    let mut flash = MockFlash::new(SIZE, 1);
    flash.cut_power_at(Cut::Step(70));
    let arbiter = arbiter(&mut flash);
    let mut part = arbiter.partition(0..SECTOR).unwrap();
    let cut = Err(FlashError::Driver(MockError::PowerLost));
    assert_eq!(block_on(part.write(0, &[0; 1024])), cut);
    assert_eq!(flash.interrupted(), Some((Operation::Write, 280)));
}

#[test]
fn partitions_can_go_to_other_threads() {
    fn sendable<T: Send>(_: &T) {}
    let driver = Simulated(MockFlash::new(SIZE, 1));
    let arbiter = FlashArbiter::<CriticalSectionRawMutex, _, _>::new(driver, AlwaysPermit);
    let part = arbiter.partition(0..SECTOR).unwrap();
    sendable(&part);
}

proptest! {
    #[test]
    fn any_write_reads_back(
        offset in 0..1500_u32,
        words in prop::collection::vec(any::<u32>(), 0..500),
        lengths in prop::collection::vec(1..200_usize, 1..5),
    ) {
        let data: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        let mut flash = MockFlash::new(4 * SECTOR as usize, 1);
        let arbiter = arbiter(&mut flash);
        let mut part = arbiter.partition(SECTOR..3 * SECTOR).unwrap();
        block_on(part.write(offset * 4, &data)).unwrap();

        // Read in pieces of other sizes.
        let mut found = vec![0; data.len()];
        let mut at = 0;
        for length in lengths.iter().cycle() {
            if at == found.len() {
                break;
            }
            let end = found.len().min(at + length * 4);
            block_on(part.read(offset * 4 + at as u32, &mut found[at..end])).unwrap();
            at = end;
        }
        prop_assert_eq!(&found, &data);
        let start = (SECTOR + offset * 4) as usize;
        prop_assert_eq!(&flash.bytes()[start..start + data.len()], &data[..]);
        prop_assert_eq!(flash.stats().bytes_written, data.len() as u64);
    }
}

// ---- Probe ----

const STORE: usize = 5 * SECTOR as usize;

async fn no_pause() {}

fn fault(range: std::ops::Range<u32>, times: Option<u32>) -> Fault {
    Fault {
        operation: Operation::Read,
        range,
        times,
    }
}

#[test]
fn probe_finds_a_single_cleared_bit() {
    let mut flash = MockFlash::new(STORE, 1);
    assert_eq!(block_on(probe(&mut flash, no_pause)), Contents::Blank);
    assert_eq!(flash.stats().bytes_read, STORE as u64);
    for address in [0, 255, 256, SECTOR, STORE as u32 - 1] {
        for bit in [0, 7] {
            flash.flip_bit(address, bit);
            assert_eq!(block_on(probe(&mut flash, no_pause)), Contents::Used);
            flash.flip_bit(address, bit);
        }
    }
    assert_eq!((flash.stats().writes, flash.stats().erases), (0, 0));
}

#[test]
fn probe_tries_a_failing_read_again() {
    let mut pauses = 0;
    let mut flash = MockFlash::new(STORE, 1);
    flash.inject(fault(SECTOR..SECTOR + 4, Some(READ_TRIES - 1)));
    let contents = block_on(probe(&mut flash, async || pauses += 1));
    assert_eq!((contents, pauses), (Contents::Blank, 2));

    flash.inject(fault(SECTOR..SECTOR + 4, None));
    let contents = block_on(probe(&mut flash, async || pauses += 1));
    assert_eq!((contents, pauses), (Contents::Failed, 4));
    assert_eq!((flash.stats().writes, flash.stats().erases), (0, 0));
}

#[test]
fn blank_stores_are_probed_twice() {
    let blank = || MockFlash::new(STORE, 1);
    let (mut a, mut b, mut last) = (blank(), blank(), blank());
    let stores = block_on(probe_stores(&mut a, &mut b, &mut last, no_pause));
    assert_eq!(stores, Stores::BLANK);
    for flash in [&a, &b, &last] {
        assert_eq!(flash.stats().bytes_read, 2 * STORE as u64);
    }

    last.flip_bit(9000, 3);
    let stores = block_on(probe_stores(&mut a, &mut b, &mut last, no_pause));
    let expected = Stores {
        last_known_good: Contents::Used,
        ..Stores::BLANK
    };
    assert_eq!(stores, expected);

    b.inject(fault(0..4, None));
    let stores = block_on(probe_stores(&mut a, &mut b, &mut last, no_pause));
    let expected = Stores {
        core_b: Contents::Failed,
        ..expected
    };
    assert_eq!(stores, expected);
}

/// Reads as blank the first time, then as it is.
struct Flaky {
    flash: MockFlash,
    reads: usize,
}

impl embedded_storage_async::nor_flash::ErrorType for Flaky {
    type Error = MockError;
}

impl ReadNorFlash for Flaky {
    const READ_SIZE: usize = 4;

    async fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), MockError> {
        self.reads += 1;
        if self.reads <= STORE / 256 {
            bytes.fill(0xFF);
            return Ok(());
        }
        self.flash.read(offset, bytes).await
    }

    fn capacity(&self) -> usize {
        STORE
    }
}

#[test]
fn second_probe_catches_a_false_blank() {
    let store = |used: bool| {
        let mut flash = MockFlash::new(STORE, 1);
        if used {
            flash.overwrite(0, &[0; 4]);
        }
        Flaky { flash, reads: 0 }
    };
    let (mut a, mut b, mut last) = (store(true), store(false), store(false));
    let stores = block_on(probe_stores(&mut a, &mut b, &mut last, no_pause));
    assert_eq!(stores.core_a, Contents::Used);
}

#[test]
fn probe_works_on_a_partition_without_a_permit() {
    let mut flash = MockFlash::new(SIZE, 1);
    flash.overwrite(3 * SECTOR, &[0]);
    let arbiter = Arbiter::<ReadOnly>::new(Simulated(&mut flash), ReadOnly);
    let contents = |range| {
        let mut part: Partition<_, _, _> = arbiter.partition(range).unwrap();
        block_on(probe(&mut part, no_pause))
    };
    assert_eq!(contents(0..3 * SECTOR), Contents::Blank);
    assert_eq!(contents(3 * SECTOR..4 * SECTOR), Contents::Used);
}
