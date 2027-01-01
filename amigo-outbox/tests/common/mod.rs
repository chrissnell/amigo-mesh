#![allow(dead_code, reason = "each test program uses a part of this")]

use std::cell::{Ref, RefCell, RefMut};
use std::collections::BTreeMap;
use std::rc::Rc;

use amigo_flash_mock::{Cut, MockError, MockFlash, Operation, SECTOR_SIZE};
use amigo_outbox::{Error, FullPolicy, Outbox, Seq, Stats};
use embassy_futures::{block_on, yield_now};
use embedded_storage_async::nor_flash::{ErrorType, MultiwriteNorFlash, NorFlash, ReadNorFlash};

pub const PAGES: usize = 6;
pub const MAX_PAGES: usize = 16;
pub const BUFFER: usize = 1024;

pub type TestBox<P> = Outbox<Shared, P, MAX_PAGES, BUFFER>;
pub type Failure = Error<MockError>;

/// Flash that is still there when an outbox could not be opened, or was dropped. It lets other
/// futures run after each operation.
#[derive(Debug)]
pub struct Shared(Rc<RefCell<MockFlash>>);

impl Shared {
    pub fn new(flash: MockFlash) -> Self {
        Self(Rc::new(RefCell::new(flash)))
    }

    pub fn erased(pages: usize) -> Self {
        Self::new(MockFlash::new(pages * SECTOR_SIZE, 1))
    }

    /// The same flash.
    pub fn handle(&self) -> Self {
        Self(self.0.clone())
    }

    /// Another flash with the same contents.
    pub fn copy(&self) -> Self {
        Self::new(self.0.borrow().clone())
    }

    pub fn get(&self) -> Ref<'_, MockFlash> {
        self.0.borrow()
    }

    pub fn change(&self) -> RefMut<'_, MockFlash> {
        self.0.borrow_mut()
    }
}

impl ErrorType for Shared {
    type Error = MockError;
}

impl ReadNorFlash for Shared {
    const READ_SIZE: usize = MockFlash::READ_SIZE;

    async fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), MockError> {
        let result = block_on(self.change().read(offset, bytes));
        yield_now().await;
        result
    }

    fn capacity(&self) -> usize {
        self.get().capacity()
    }
}

impl NorFlash for Shared {
    const WRITE_SIZE: usize = MockFlash::WRITE_SIZE;
    const ERASE_SIZE: usize = MockFlash::ERASE_SIZE;

    async fn erase(&mut self, from: u32, to: u32) -> Result<(), MockError> {
        let result = block_on(self.change().erase(from, to));
        yield_now().await;
        result
    }

    async fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), MockError> {
        let result = block_on(self.change().write(offset, bytes));
        yield_now().await;
        result
    }
}

impl MultiwriteNorFlash for Shared {}

pub fn try_open<P: FullPolicy>(flash: &Shared, policy: P) -> Result<TestBox<P>, Failure> {
    let end = flash.capacity() as u32;
    block_on(Outbox::open(flash.handle(), 0..end, policy))
}

pub fn open<P: FullPolicy>(flash: &Shared, policy: P) -> TestBox<P> {
    try_open(flash, policy).unwrap()
}

/// How often to try each interrupted erase and write. `AMIGO_OUTBOX_SEEDS` multiplies it.
pub fn seeds(default: u64) -> u64 {
    let factor = std::env::var("AMIGO_OUTBOX_SEEDS").map_or(1, |value| {
        value.parse().expect("AMIGO_OUTBOX_SEEDS: a number")
    });
    default * factor
}

/// SplitMix64.
pub struct Random(pub u64);

impl Random {
    pub fn below(&mut self, limit: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % limit
    }
}

/// Bytes that show which record they belong to. Some are blank flash.
pub fn content(id: u32, len: usize) -> Vec<u8> {
    let mut bytes = id.to_le_bytes().to_vec();
    let filler = if id.is_multiple_of(3) { 0xFF } else { id as u8 };
    bytes.resize(len.max(4), filler);
    bytes
}

pub type Contents = BTreeMap<u32, Vec<u8>>;

/// Everything that waits, by way of `next_after`. Checks it against the statistics.
pub fn waiting<P: FullPolicy>(outbox: &mut TestBox<P>) -> Contents {
    let mut found = Contents::new();
    let mut buffer = [0; BUFFER];
    let mut last = Seq::START;
    while let Some(record) = block_on(outbox.next_after(last, &mut buffer)).unwrap() {
        assert!(record.seq > last);
        last = record.seq;
        found.insert(last.0, record.bytes.to_vec());
    }
    let stats = outbox.stats();
    assert_eq!(stats.waiting as usize, found.len());
    assert_eq!(stats.oldest.map(|s| s.0), found.keys().next().copied());
    assert_eq!(stats.newest.map(|s| s.0), found.keys().last().copied());
    found
}

#[derive(Debug, Clone)]
pub enum Op {
    Push(usize),
    Confirm(u32),
    ConfirmThrough(u32),
    Reopen,
}

/// An outbox beside a plain list of what it should hold.
pub struct Pair<P: FullPolicy + Clone> {
    pub flash: Shared,
    pub outbox: Option<TestBox<P>>,
    policy: P,
    pub list: Contents,
    /// Highest number ever seen.
    pub highest: u32,
    pub accepted: u32,
    pub confirmed: u32,
    next_id: u32,
}

impl<P: FullPolicy + Clone> Pair<P> {
    pub fn new(pages: usize, policy: P) -> Self {
        let flash = Shared::erased(pages);
        Self {
            outbox: Some(open(&flash, policy.clone())),
            flash,
            policy,
            list: Contents::new(),
            highest: 0,
            accepted: 0,
            confirmed: 0,
            next_id: 0,
        }
    }

    /// The same, with flash of its own and freshly started.
    pub fn fork(&self) -> Self {
        let flash = self.flash.copy();
        Self {
            outbox: Some(open(&flash, self.policy.clone())),
            flash,
            policy: self.policy.clone(),
            list: self.list.clone(),
            ..*self
        }
    }

    /// Whether `op` would erase something in these pages.
    pub fn would_erase(&self, op: &Op, pages: std::ops::Range<usize>) -> bool {
        let mut next = self.fork();
        next.flash.change().reset_stats();
        next.apply(op).unwrap();
        next.flash.get().erase_counts()[pages]
            .iter()
            .any(|count| *count > 0)
    }

    pub fn restart(&mut self) -> Result<(), Failure> {
        self.outbox = None;
        self.outbox = Some(try_open(&self.flash, self.policy.clone())?);
        Ok(())
    }

    pub fn stats(&self) -> Stats {
        self.outbox.as_ref().unwrap().stats()
    }

    /// Runs one operation, and checks everything after it.
    pub fn run(&mut self, op: &Op) {
        self.apply(op).unwrap();
        self.compare(None);
    }

    /// Runs one operation. If it fails, the list is not changed.
    pub fn apply(&mut self, op: &Op) -> Result<(), Failure> {
        let outbox = self.outbox.as_mut().unwrap();
        match *op {
            Op::Push(len) => {
                let bytes = content(self.next_id, len);
                self.next_id += 1;
                let time = self.next_id.is_multiple_of(2).then_some(self.next_id);
                let seq = block_on(outbox.push(time, &bytes))?;
                assert!(seq.0 > self.highest, "{seq:?} was used before");
                self.highest = seq.0;
                self.accepted += 1;
                self.list.insert(seq.0, bytes);
            }
            Op::Confirm(seq) => {
                let done = block_on(outbox.confirm(Seq(seq)))?;
                assert_eq!(done, self.list.remove(&seq).is_some());
                self.confirmed += u32::from(done);
            }
            Op::ConfirmThrough(seq) => {
                let count = block_on(outbox.confirm_through(Seq(seq)))?;
                let rest = self.list.split_off(&(seq + 1));
                assert_eq!(count as usize, self.list.len());
                self.confirmed += count;
                self.list = rest;
            }
            Op::Reopen => self.restart()?,
        }
        Ok(())
    }

    /// The outbox must hold what the list holds, except records that it says it removed.
    /// `interrupted` may have taken effect or not. Nothing may be counted as damaged.
    pub fn compare(&mut self, interrupted: Option<&Op>) {
        let outbox = self.outbox.as_mut().unwrap();
        let found = waiting(outbox);
        let stats = outbox.stats();

        let old = std::mem::take(&mut self.list);
        for (seq, bytes) in &found {
            match old.get(seq) {
                Some(expected) => assert_eq!(bytes, expected, "record {seq}"),
                None => {
                    assert!(matches!(interrupted, Some(Op::Push(_))), "{seq} is new");
                    assert!(*seq > self.highest);
                    assert_eq!(bytes[..4], (self.next_id - 1).to_le_bytes());
                    self.highest = *seq;
                    self.accepted += 1;
                }
            }
        }
        for seq in old.keys().filter(|seq| !found.contains_key(seq)) {
            let confirmed = match interrupted {
                Some(Op::Confirm(confirmed)) => seq == confirmed,
                Some(Op::ConfirmThrough(last)) => seq <= last,
                _ => false,
            };
            self.confirmed += u32::from(confirmed);
        }
        self.list = found;
        assert_eq!(stats.damaged, 0);
        assert_eq!(
            self.accepted,
            stats.waiting + self.confirmed + stats.removed,
            "every record must be waiting, confirmed or counted: {stats:?}"
        );
    }
}

/// Runs `op` with the power cut at every step of it, and gives `check` each result after a
/// restart. Interrupted erases are tried `erase_seeds` times, writes `write_seeds` times.
pub fn cut_everywhere<P: FullPolicy + Clone>(
    start: &Pair<P>,
    op: &Op,
    write_seeds: u64,
    erase_seeds: u64,
    mut check: impl FnMut(&mut Pair<P>, Operation),
) {
    let mut done = start.fork();
    let before = done.flash.get().stats().steps;
    done.apply(op).unwrap();
    let steps = done.flash.get().stats().steps - before;

    for step in 0..steps {
        for seed in 0..erase_seeds.max(write_seeds) {
            let mut cut = start.fork();
            cut.flash.change().reseed(seed ^ step << 32);
            cut.flash.change().cut_power_at(Cut::Step(step));
            cut.apply(op).unwrap_err();
            let (operation, _) = cut.flash.get().interrupted().unwrap();
            if operation == Operation::Write && seed >= write_seeds {
                break;
            }
            cut.flash.change().power_on();
            cut.restart().unwrap();
            cut.compare(Some(op));
            check(&mut cut, operation);
            assert_eq!(cut.flash.get().stats().impossible_words, 0);
        }
    }
}

/// An outbox whose next push thins.
pub fn before_thinning<P: FullPolicy + Clone>(policy: P, pages: usize, op: &Op) -> Pair<P> {
    let mut pair = Pair::new(pages, policy);
    loop {
        let mut next = pair.fork();
        next.apply(op).unwrap();
        if next.stats().removed > 0 {
            pair.compare(None);
            return pair;
        }
        pair.apply(op).unwrap();
    }
}

impl<P: FullPolicy + Clone> Pair<P> {
    pub fn any_number(&self, random: &mut Random) -> u32 {
        let index = random.below(self.list.len() as u64 + 1) as usize;
        self.list.keys().nth(index).copied().unwrap_or(1)
    }

    pub fn run_or_full(&mut self, op: &Op) {
        match self.apply(op) {
            Ok(()) | Err(Error::Full) => self.compare(None),
            Err(error) => panic!("{error:?}"),
        }
    }

    /// Runs `op` with a cut, if it lasts that long, and restarts. The restart may be cut too,
    /// several times.
    pub fn cut_next(&mut self, op: &Op, cut: Cut, random: &mut Random) {
        self.flash.change().reseed(random.below(u64::MAX));
        self.flash.change().cut_power_at(cut);
        let interrupted = match self.apply(op) {
            Ok(()) | Err(Error::Full) => None,
            Err(Error::Flash(MockError::PowerLost)) => Some(op),
            Err(error) => panic!("{error:?}"),
        };
        while random.below(2) == 0 {
            self.flash.change().power_on();
            let cut = Cut::Step(random.below(6));
            self.flash.change().cut_power_at(cut);
            let _ = self.restart();
        }
        self.flash.change().power_on();
        self.restart().unwrap();
        self.compare(interrupted);
        assert_eq!(self.flash.get().stats().impossible_words, 0);
    }

    /// Takes over the result of a push that was dropped, or was `done`.
    pub fn adopt(&mut self, bytes: &[u8], done: bool) {
        let outbox = self.outbox.as_mut().unwrap();
        let found = waiting(outbox);
        let new = found.iter().find(|(seq, _)| **seq > self.highest);
        assert!(new.is_some() || !done);
        if let Some((seq, stored)) = new {
            assert_eq!(stored, bytes);
            self.highest = *seq;
            self.accepted += 1;
            self.list.insert(*seq, bytes.to_vec());
        }
        self.compare(None);
    }
}
