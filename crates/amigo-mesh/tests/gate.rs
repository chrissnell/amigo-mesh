//! The flash shared with a working radio.

mod node_common;
mod storage_common;

use std::cell::RefCell;
use std::rc::Rc;

use amigo_core::TxToken;
use amigo_flash_mock::Operation;
use amigo_mesh::gate::{RadioGate, Supply};
use amigo_mesh::radio_task::{RadioLink, RadioPort, RadioTask, TX_YIELDS_FOR, TxResult, tx_limit};
use amigo_mesh::start::Raw;
use amigo_mesh::storage::driver::FlashDriver;
use amigo_mesh::storage::flash::{FlashArbiter, FlashError, Partition};
use amigo_mesh::storage::gate::{FlashOp, QuietGate};
use amigo_radio::airtime::time_on_air;
use amigo_radio::mock::{CallKind, MockControl, MockRadio};
use amigo_radio::{Access, Clock, Duration, Instant, RadioState};
use embassy_futures::block_on;
use embedded_storage_async::nor_flash::NorFlash;
use node_common::*;
use storage_common::node::{ALL, blank_chip, fail};

const SECTOR: u32 = 4096;
const LENGTH: usize = 20;
/// The whole chip stands still for this long.
const ERASE: Duration = ms(40);

/// When each operation that changes the flash was done.
type Journal = Rc<RefCell<Vec<(Instant, FlashOp, usize)>>>;

/// Writes down each change, and looks whether the radio is sending then.
struct Watched {
    flash: Driver,
    journal: Journal,
    time: TestTime,
}

impl Watched {
    fn note(&self, op: FlashOp, bytes: usize) {
        self.journal.borrow_mut().push((self.time.now(), op, bytes));
    }
}

impl FlashDriver for Watched {
    type Error = <Driver as FlashDriver>::Error;

    fn capacity(&self) -> u32 {
        self.flash.capacity()
    }

    fn read(&mut self, address: u32, words: &mut [u32]) -> Result<(), Self::Error> {
        self.flash.read(address, words)
    }

    fn write(&mut self, address: u32, words: &[u32]) -> Result<(), Self::Error> {
        self.note(FlashOp::Write, size_of_val(words));
        self.flash.write(address, words)
    }

    fn erase_sector(&mut self, address: u32) -> Result<(), Self::Error> {
        self.note(FlashOp::Erase, SECTOR as usize);
        self.time.clock.advance(ERASE);
        self.flash.erase_sector(address)
    }
}

type Gate = RadioGate<'static, Raw, TxToken>;
type Part = Partition<'static, Raw, Watched, Gate>;

type Spawn = Box<dyn FnOnce(&mut Executor)>;

struct Bench {
    executor: Executor,
    link: RadioLink<'static, Raw, TxToken>,
    radio: MockControl,
    supply: &'static Supply,
    flash: FlashCell,
    arbiter: &'static FlashArbiter<Raw, Watched, Gate>,
    journal: Journal,
    /// The radio's task, until it runs.
    task: Option<Spawn>,
}

impl Bench {
    /// The radio's task does not run yet.
    fn new() -> Self {
        let time = TestTime::new();
        let (radio, control) = MockRadio::new(&time.clock);
        let port: &'static mut RadioPort<Raw, TxToken> = Box::leak(Box::default());
        let (link, runner, permission) = port.split();
        let supply: &'static Supply = Box::leak(Box::default());
        let (flash, driver) = share(blank_chip());
        let journal = Journal::default();
        let driver = Watched {
            flash: driver,
            journal: Rc::clone(&journal),
            time: time.clone(),
        };
        let gate = RadioGate::new(permission, supply);
        let task_time = time.clone();
        Self {
            executor: Executor::new(&time),
            link,
            radio: control,
            supply,
            flash,
            arbiter: Box::leak(Box::new(FlashArbiter::new(driver, gate))),
            journal,
            task: Some(Box::new(move |executor| {
                executor.spawn(async move {
                    let mut task = RadioTask::new(radio, task_time, runner, false);
                    match task.run().await {}
                });
            })),
        }
    }

    /// Runs the radio's task from now on.
    fn run_radio(&mut self) {
        let spawn = self.task.take().unwrap();
        spawn(&mut self.executor);
        self.executor.settle();
    }

    fn ready() -> Self {
        let mut bench = Self::new();
        bench.link.configure(RADIO);
        bench.run_radio();
        assert!(matches!(
            bench.link.take_state(),
            Some(RadioState::Ready { .. })
        ));
        bench
    }

    fn part(&self) -> Part {
        self.arbiter.partition(ALL).unwrap()
    }

    /// Changes the flash in a task of its own. The cell gets the result.
    fn change<E: 'static>(
        &mut self,
        run: impl AsyncFnOnce(&mut Part) -> Result<(), E> + 'static,
    ) -> Rc<RefCell<Option<Result<(), E>>>> {
        let result = Rc::new(RefCell::new(None));
        let (mut part, done) = (self.part(), Rc::clone(&result));
        self.executor.spawn(async move {
            let ended = run(&mut part).await;
            *done.borrow_mut() = Some(ended);
            core::future::pending::<()>().await;
        });
        result
    }

    fn send(&mut self, token: u32) {
        self.link
            .transmit(TxToken(token), &[7; LENGTH], Access::IfClear)
            .unwrap();
        self.executor.settle();
    }

    fn changes(&self) -> usize {
        self.journal.borrow().len()
    }
}

fn airtime() -> Duration {
    time_on_air(&LORA, LENGTH)
}

#[test]
fn gate_grants_until_radio_runner_starts() {
    let mut bench = Bench::new();
    // Also with settings that wait already.
    bench.link.configure(RADIO);
    let mut part = bench.part();
    block_on(part.erase(0, 2 * SECTOR)).unwrap();
    block_on(part.write(0, &[1; 1024])).unwrap();
    assert_eq!(bench.changes(), 2 + 4);
}

#[test]
fn runner_takes_over_gate_before_configure() {
    let mut bench = Bench::new();
    bench.link.configure(RADIO);
    bench.radio.slow_next(CallKind::Configure, ms(50));
    bench.run_radio();
    assert!(bench.link.take_state().is_none(), "still being configured");
    let result = bench.change(async |part| part.erase(0, SECTOR).await);
    bench.executor.advance(ms(45));
    assert_eq!(bench.changes(), 0);
    bench.executor.advance(ms(10));
    assert_eq!(bench.changes(), 1);
    assert_eq!(result.take(), Some(Ok(())));
}

/// One that was granted before the radio's task started is waited for.
#[test]
fn runner_waits_for_an_early_permit() {
    let mut bench = Bench::new();
    let port: &'static mut RadioPort<Raw, TxToken> = Box::leak(Box::default());
    let (mut link, runner, permission) = port.split();
    let gate = RadioGate::new(permission, bench.supply);
    let permit = block_on(gate.permit(FlashOp::Erase)).unwrap();
    link.configure(RADIO);
    let (radio, control) = MockRadio::new(&bench.executor.time.clock);
    let time = bench.executor.time.clone();
    bench
        .executor
        .spawn(async move { match RadioTask::new(radio, time, runner, false).run().await {} });
    bench.executor.advance(ms(100));
    assert!(control.calls().is_empty());
    drop(permit);
    bench.executor.settle();
    assert!(!control.calls().is_empty());
}

#[test]
fn gate_blocks_during_tx() {
    let mut bench = Bench::ready();
    bench.send(1);
    let from = bench.executor.time.now();
    let result = bench.change(async |part| part.write(0, &[1; 256]).await);
    bench.executor.advance(airtime() - ms(10));
    assert_eq!(bench.changes(), 0);
    bench.executor.advance(ms(20));
    assert_eq!(result.take(), Some(Ok(())));
    let (at, _, _) = bench.journal.borrow()[0];
    assert!(at >= from + airtime());
    assert_eq!(
        bench.link.take_result(),
        Some((TxToken(1), TxResult::Sent)),
        "and the frame went out whole"
    );
    assert_eq!(bench.radio.tx_cut_off(), 0);
}

#[test]
fn gate_erase_is_per_sector() {
    let mut bench = Bench::ready();
    // A store may ask for a lot at once. A frame has to fit in between.
    let result = bench.change(async |part| {
        part.erase(0, 15 * SECTOR).await?;
        part.write(0, &[1; 1000]).await
    });
    let from = bench.executor.time.now();
    for token in 0..4 {
        bench.send(token);
        bench.executor.advance(tx_limit(airtime()));
        assert_eq!(
            bench.link.take_result(),
            Some((TxToken(token), TxResult::Sent))
        );
    }
    bench.executor.advance(secs(1));
    assert_eq!(result.take(), Some(Ok(())));
    let calls = bench.radio.calls();
    let sent = calls
        .iter()
        .find(|(_, call)| call.kind() == CallKind::Transmit);
    assert!(sent.unwrap().0.since(from) < TX_YIELDS_FOR + ERASE + ms(5));
    let journal = bench.journal.borrow();
    let sizes: Vec<_> = journal.iter().map(|(_, op, bytes)| (*op, *bytes)).collect();
    let mut expected = vec![(FlashOp::Erase, 4096); 15];
    expected.extend([256, 256, 256, 232].map(|bytes| (FlashOp::Write, bytes)));
    assert_eq!(sizes, expected);
}

#[test]
fn guard_dropped_on_error() {
    let mut bench = Bench::ready();
    for operation in [Operation::Erase, Operation::Write] {
        fail(&mut bench.flash.borrow_mut(), operation, 0..SECTOR);
    }
    let erased = bench.change(async |part| part.erase(0, SECTOR).await);
    let written = bench.change(async |part| part.write(0, &[1; 256]).await);
    bench.executor.advance(ms(50));
    for result in [erased, written] {
        assert!(matches!(result.take(), Some(Err(FlashError::Driver(_)))));
    }
    // The radio is not held off any more, and no permit is missing.
    bench.send(1);
    bench.executor.advance(airtime() + ms(20));
    assert_eq!(bench.link.take_result(), Some((TxToken(1), TxResult::Sent)));
    assert_eq!(bench.link.report().counters.overdue_permits, 0);
}

#[test]
fn nothing_is_written_with_a_low_supply() {
    let mut bench = Bench::ready();
    bench.supply.set_too_low(true);
    let result = bench.change(async |part| part.erase(0, SECTOR).await);
    bench.executor.advance(ms(10));
    assert_eq!(result.take(), Some(Err(FlashError::Refused)));

    // Also if it falls while the permit is waited for. That permit goes back.
    bench.supply.set_too_low(false);
    bench.send(1);
    let result = bench.change(async |part| part.erase(0, SECTOR).await);
    bench.executor.advance(ms(5));
    assert_eq!(result.take(), None);
    bench.supply.set_too_low(true);
    bench.executor.advance(airtime() + ms(20));
    assert_eq!(result.take(), Some(Err(FlashError::Refused)));
    assert_eq!(bench.changes(), 0);
    assert_eq!(bench.link.take_result(), Some((TxToken(1), TxResult::Sent)));
    bench.send(2);
    bench.executor.advance(airtime() + ms(20));
    assert_eq!(bench.link.take_result(), Some((TxToken(2), TxResult::Sent)));
}

/// With a failed radio, every permit is ready at once. Others must get a turn all the same.
#[test]
fn a_long_erase_lets_others_run() {
    let bench = Bench::new();
    let mut polls = 0;
    let mut part = bench.part();
    let mut erase = std::pin::pin!(part.erase(0, 15 * SECTOR));
    while now_or_never(erase.as_mut()).is_none() {
        polls += 1;
        assert!(bench.changes() <= polls);
    }
    assert_eq!(polls, 15);
}
