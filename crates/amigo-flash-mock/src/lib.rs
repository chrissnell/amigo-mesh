//! NOR flash in memory, for tests on a computer.
//!
//! [`MockFlash`] follows the rules of the real chip: a write only clears bits, an erase
//! covers whole sectors of 4 KB, and reads and writes are in words of 4 bytes. It can lose
//! power in the middle of a word or a sector, return errors, and be damaged on purpose.
//! Everything random comes from the seed, so a failing test can be repeated.

#![forbid(unsafe_code)]

use core::fmt;
use core::ops::Range;

use embedded_storage_async::nor_flash::{
    ErrorType, MultiwriteNorFlash, NorFlash, NorFlashError, NorFlashErrorKind, ReadNorFlash,
};

/// Smallest unit of an erase, in bytes.
pub const SECTOR_SIZE: usize = 4096;
/// Smallest unit of a read or a write, in bytes.
pub const WORD_SIZE: usize = 4;

const ERASED: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Read,
    Write,
    Erase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockError {
    NotAligned,
    OutOfBounds,
    /// The power was cut, in this operation or earlier. See [`MockFlash::power_on`].
    PowerLost,
    /// Asked for with [`MockFlash::inject`].
    Injected(Operation),
}

impl fmt::Display for MockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAligned => f.write_str("not aligned"),
            Self::OutOfBounds => f.write_str("out of bounds"),
            Self::PowerLost => f.write_str("no power"),
            Self::Injected(operation) => write!(f, "injected {operation:?} error"),
        }
    }
}

impl std::error::Error for MockError {}

impl NorFlashError for MockError {
    fn kind(&self) -> NorFlashErrorKind {
        match self {
            Self::NotAligned => NorFlashErrorKind::NotAligned,
            Self::OutOfBounds => NorFlashErrorKind::OutOfBounds,
            Self::PowerLost | Self::Injected(_) => NorFlashErrorKind::Other,
        }
    }
}

/// When the power fails, counted from the call to [`MockFlash::cut_power_at`]. The first is 0.
/// Reads do not count, because a cut during a read leaves the same flash as one before the
/// next change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cut {
    /// During this word written or sector erased. Trying every step up to [`Stats::steps`]
    /// covers every place where a cut can happen.
    Step(u64),
    /// During this write or erase, at a word or sector chosen from the seed.
    Operation(u64),
}

/// Makes operations that touch `range` fail and change nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub operation: Operation,
    pub range: Range<u32>,
    /// How many operations fail. `None` means all, until [`MockFlash::clear_faults`].
    pub times: Option<u32>,
}

/// What was done since the start or [`MockFlash::reset_stats`]. Operations that were refused
/// are not counted. One that lost power is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub reads: u64,
    pub writes: u64,
    pub erases: u64,
    /// Words written and sectors erased. See [`Cut::Step`].
    pub steps: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    /// Words written that asked for a 0 bit to become 1. The chip ignores that without an
    /// error, so it is nearly always a mistake in the caller.
    pub impossible_words: u64,
}

/// Cloning it keeps the contents, the faults and the random state, so one prepared flash can
/// be the start of many tests.
#[derive(Debug, Clone)]
pub struct MockFlash {
    bytes: Vec<u8>,
    erase_counts: Vec<u32>,
    random: Random,
    stats: Stats,
    faults: Vec<Fault>,
    cut: Option<Cut>,
    interrupted: Option<(Operation, u32)>,
    powered: bool,
}

impl MockFlash {
    /// Erased flash.
    ///
    /// # Panics
    /// If `capacity` is not a whole number of sectors, or does not fit an address.
    pub fn new(capacity: usize, seed: u64) -> Self {
        Self::from_image(vec![0xFF; capacity], seed)
    }

    /// Flash with any contents, such as random ones.
    ///
    /// # Panics
    /// As [`MockFlash::new`].
    pub fn from_image(bytes: Vec<u8>, seed: u64) -> Self {
        assert!(
            bytes.len().is_multiple_of(SECTOR_SIZE) && u32::try_from(bytes.len()).is_ok(),
            "the size must be a multiple of {SECTOR_SIZE}, and below 4 GB"
        );
        Self {
            erase_counts: vec![0; bytes.len() / SECTOR_SIZE],
            bytes,
            random: Random(seed),
            stats: Stats::default(),
            faults: Vec::new(),
            cut: None,
            interrupted: None,
            powered: true,
        }
    }

    /// Starts the random sequence again. With a clone, this gives another way to tear the
    /// same word.
    pub fn reseed(&mut self, seed: u64) {
        self.random = Random(seed);
    }

    /// The contents. Works without power, and is not counted.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Also clears [`MockFlash::erase_counts`].
    pub fn reset_stats(&mut self) {
        self.stats = Stats::default();
        self.erase_counts.fill(0);
    }

    /// Erases of each sector, to measure wear.
    pub fn erase_counts(&self) -> &[u32] {
        &self.erase_counts
    }

    // ---- Power ----

    /// Cuts the power later. The interrupted word or sector is left partly changed, and the
    /// operation returns [`MockError::PowerLost`], as does every one after it.
    pub fn cut_power_at(&mut self, cut: Cut) {
        self.cut = Some(cut);
        self.interrupted = None;
    }

    /// Restores power, and forgets a cut that has not happened yet.
    pub fn power_on(&mut self) {
        self.powered = true;
        self.cut = None;
    }

    /// What the last cut hit: the operation, and the address of the word or sector.
    pub fn interrupted(&self) -> Option<(Operation, u32)> {
        self.interrupted
    }

    pub fn has_power(&self) -> bool {
        self.powered
    }

    // ---- Errors and damage ----

    pub fn inject(&mut self, fault: Fault) {
        self.faults.push(fault);
    }

    pub fn clear_faults(&mut self) {
        self.faults.clear();
    }

    /// Inverts one bit, in either direction. Bit 0 is the lowest.
    ///
    /// # Panics
    /// If the address or the bit does not exist.
    pub fn flip_bit(&mut self, address: u32, bit: u8) {
        assert!(bit < 8, "a byte has bits 0 to 7");
        self.bytes[address as usize] ^= 1 << bit;
    }

    /// Replaces bytes without the rules of flash: any address, and bits can also be set.
    ///
    /// # Panics
    /// If the range is outside the flash.
    pub fn overwrite(&mut self, address: u32, bytes: &[u8]) {
        let start = address as usize;
        self.bytes[start..start + bytes.len()].copy_from_slice(bytes);
    }

    /// Makes a range read as erased, without the rules of flash.
    ///
    /// # Panics
    /// If the range is outside the flash.
    pub fn blank(&mut self, range: Range<u32>) {
        self.bytes[range.start as usize..range.end as usize].fill(0xFF);
    }

    // ---- Inside ----

    fn check(
        &mut self,
        operation: Operation,
        from: u32,
        length: usize,
        unit: usize,
    ) -> Result<Range<usize>, MockError> {
        if !self.powered {
            return Err(MockError::PowerLost);
        }
        let start = from as usize;
        if !start.is_multiple_of(unit) || !length.is_multiple_of(unit) {
            return Err(MockError::NotAligned);
        }
        let end = start.checked_add(length).ok_or(MockError::OutOfBounds)?;
        if end > self.bytes.len() {
            return Err(MockError::OutOfBounds);
        }

        let hit = self.faults.iter().position(|fault| {
            fault.operation == operation
                && fault.times != Some(0)
                && (fault.range.start as usize) < end
                && start < fault.range.end as usize
        });
        if let Some(index) = hit {
            if let Some(times) = &mut self.faults[index].times {
                *times -= 1;
            }
            return Err(MockError::Injected(operation));
        }
        Ok(start..end)
    }

    /// Called once for each write or erase, before its first step.
    fn begin_change(&mut self, steps: usize) {
        self.cut = match self.cut {
            Some(Cut::Operation(0)) => Some(Cut::Step(self.random.below(steps as u64))),
            Some(Cut::Operation(n)) => Some(Cut::Operation(n - 1)),
            other => other,
        };
    }

    /// Whether the power fails during this step.
    fn step(&mut self, operation: Operation, address: usize) -> bool {
        self.stats.steps += 1;
        match &mut self.cut {
            Some(Cut::Step(0)) => {
                self.cut = None;
                self.powered = false;
                self.interrupted = Some((operation, address as u32));
                true
            }
            Some(Cut::Step(n)) => {
                *n -= 1;
                false
            }
            _ => false,
        }
    }

    fn word(&self, address: usize) -> u32 {
        let mut word = [0; WORD_SIZE];
        word.copy_from_slice(&self.bytes[address..address + WORD_SIZE]);
        u32::from_le_bytes(word)
    }

    fn set_word(&mut self, address: usize, word: u32) {
        self.bytes[address..address + WORD_SIZE].copy_from_slice(&word.to_le_bytes());
    }

    /// Leaves a sector as an interrupted erase might. The data sheet promises nothing about
    /// the contents, so this takes one of several shapes.
    fn tear_sector(&mut self, start: usize) {
        let shape = self.random.below(8);
        let words = SECTOR_SIZE / WORD_SIZE;
        let boundary = self.random.below(words as u64) as usize;
        for index in 0..words {
            let address = start + index * WORD_SIZE;
            let old = self.word(address);
            let noise = self.random.word();
            let torn = match shape {
                0 => old,
                1 => ERASED,
                2 if index < boundary => ERASED,
                3 if index >= boundary => ERASED,
                2 | 3 => old,
                // The chip clears all bits before it sets them.
                4 if index < boundary => 0,
                4 => old,
                5 => noise,
                // Almost finished: a few bits are still 0.
                6 => noise | self.random.word() | self.random.word() | self.random.word(),
                _ => match self.random.below(3) {
                    0 => old,
                    1 => ERASED,
                    _ => noise,
                },
            };
            self.set_word(address, torn);
        }
    }

    /// Which of the bits in `clearing` were cleared before the power failed.
    fn tear_word(&mut self, clearing: u32) -> u32 {
        let (a, b) = (self.random.word(), self.random.word());
        clearing
            & match self.random.below(8) {
                0 => 0,
                1 => u32::MAX,
                2 | 3 => a & b,
                4 | 5 => a | b,
                _ => a,
            }
    }
}

impl ErrorType for MockFlash {
    type Error = MockError;
}

impl ReadNorFlash for MockFlash {
    const READ_SIZE: usize = WORD_SIZE;

    async fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), MockError> {
        let range = self.check(Operation::Read, offset, bytes.len(), WORD_SIZE)?;
        self.stats.reads += 1;
        self.stats.bytes_read += bytes.len() as u64;
        bytes.copy_from_slice(&self.bytes[range]);
        Ok(())
    }

    fn capacity(&self) -> usize {
        self.bytes.len()
    }
}

impl NorFlash for MockFlash {
    const WRITE_SIZE: usize = WORD_SIZE;
    const ERASE_SIZE: usize = SECTOR_SIZE;

    async fn erase(&mut self, from: u32, to: u32) -> Result<(), MockError> {
        let length = to.checked_sub(from).ok_or(MockError::OutOfBounds)? as usize;
        let range = self.check(Operation::Erase, from, length, SECTOR_SIZE)?;
        if range.is_empty() {
            return Ok(());
        }
        self.stats.erases += 1;
        self.begin_change(length / SECTOR_SIZE);
        for start in range.step_by(SECTOR_SIZE) {
            self.erase_counts[start / SECTOR_SIZE] += 1;
            if self.step(Operation::Erase, start) {
                self.tear_sector(start);
                return Err(MockError::PowerLost);
            }
            self.bytes[start..start + SECTOR_SIZE].fill(0xFF);
        }
        Ok(())
    }

    async fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), MockError> {
        let range = self.check(Operation::Write, offset, bytes.len(), WORD_SIZE)?;
        if range.is_empty() {
            return Ok(());
        }
        self.stats.writes += 1;
        self.begin_change(bytes.len() / WORD_SIZE);
        let (words, _) = bytes.as_chunks::<WORD_SIZE>();
        for (address, source) in range.step_by(WORD_SIZE).zip(words) {
            let old = self.word(address);
            let wanted = u32::from_le_bytes(*source);
            let clearing = old & !wanted;
            if wanted & !old != 0 {
                self.stats.impossible_words += 1;
            }
            self.stats.bytes_written += WORD_SIZE as u64;
            if self.step(Operation::Write, address) {
                let cleared = self.tear_word(clearing);
                self.set_word(address, old & !cleared);
                return Err(MockError::PowerLost);
            }
            self.set_word(address, old & !clearing);
        }
        Ok(())
    }
}

/// The ESP32-S3's flash allows a second write to a word, which can clear more bits.
impl MultiwriteNorFlash for MockFlash {}

/// SplitMix64. Written out here so that a seed means the same after any update.
#[derive(Debug, Clone)]
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn word(&mut self) -> u32 {
        (self.next() >> 32) as u32
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }
}

#[cfg(test)]
mod tests {
    use embassy_futures::block_on;
    use proptest::prelude::*;

    use super::*;

    const SIZE: usize = 4 * SECTOR_SIZE;

    fn flash() -> MockFlash {
        MockFlash::new(SIZE, 1)
    }

    fn read(flash: &mut MockFlash, offset: u32, length: usize) -> Result<Vec<u8>, MockError> {
        let mut bytes = vec![0; length];
        block_on(flash.read(offset, &mut bytes)).map(|()| bytes)
    }

    fn write(flash: &mut MockFlash, offset: u32, bytes: &[u8]) -> Result<(), MockError> {
        block_on(flash.write(offset, bytes))
    }

    fn erase(flash: &mut MockFlash, from: u32, to: u32) -> Result<(), MockError> {
        block_on(flash.erase(from, to))
    }

    #[test]
    fn write_cannot_set_bits() {
        let mut flash = flash();
        write(&mut flash, 8, &[0b1010_1010, 0, 0xFF, 0x0F]).unwrap();
        assert_eq!(flash.stats().impossible_words, 0);

        write(&mut flash, 8, &[0b1100_1100, 0xFF, 0xF0, 0xF0]).unwrap();
        assert_eq!(read(&mut flash, 8, 4).unwrap(), [0b1000_1000, 0, 0xF0, 0]);
        assert_eq!(flash.stats().impossible_words, 1);
    }

    #[test]
    fn erase_sets_whole_sectors_only() {
        let mut flash = MockFlash::from_image(vec![0; SIZE], 1);
        erase(&mut flash, 0x1000, 0x3000).unwrap();
        assert!(flash.bytes()[..0x1000].iter().all(|b| *b == 0));
        assert!(flash.bytes()[0x1000..0x3000].iter().all(|b| *b == 0xFF));
        assert!(flash.bytes()[0x3000..].iter().all(|b| *b == 0));
        assert_eq!(flash.erase_counts(), [0, 1, 1, 0]);
    }

    #[test]
    fn bad_arguments_change_nothing() {
        let mut flash = MockFlash::from_image(vec![0x55; SIZE], 1);
        let end = SIZE as u32;
        assert_eq!(read(&mut flash, 2, 4), Err(MockError::NotAligned));
        assert_eq!(read(&mut flash, 0, 3), Err(MockError::NotAligned));
        assert_eq!(read(&mut flash, end, 4), Err(MockError::OutOfBounds));
        assert_eq!(write(&mut flash, 1, &[0; 4]), Err(MockError::NotAligned));
        assert_eq!(write(&mut flash, 0, &[0; 5]), Err(MockError::NotAligned));
        assert_eq!(
            write(&mut flash, end - 4, &[0; 8]),
            Err(MockError::OutOfBounds)
        );
        assert_eq!(erase(&mut flash, 0x800, 0x1000), Err(MockError::NotAligned));
        assert_eq!(
            erase(&mut flash, 0x1000, 0x1800),
            Err(MockError::NotAligned)
        );
        assert_eq!(
            erase(&mut flash, 0x2000, 0x1000),
            Err(MockError::OutOfBounds)
        );
        assert_eq!(
            erase(&mut flash, 0, end + 0x1000),
            Err(MockError::OutOfBounds)
        );
        assert!(flash.bytes().iter().all(|b| *b == 0x55));
        assert_eq!(flash.stats(), Stats::default());
    }

    #[test]
    fn counts_operations() {
        let mut flash = flash();
        write(&mut flash, 0, &[0; 12]).unwrap();
        write(&mut flash, 64, &[0; 4]).unwrap();
        erase(&mut flash, 0, 0x2000).unwrap();
        read(&mut flash, 0, 16).unwrap();
        let expected = Stats {
            reads: 1,
            writes: 2,
            erases: 1,
            steps: 3 + 1 + 2,
            bytes_read: 16,
            bytes_written: 16,
            impossible_words: 0,
        };
        assert_eq!(flash.stats(), expected);
        flash.reset_stats();
        assert_eq!(flash.stats(), Stats::default());
    }

    #[test]
    fn cut_tears_word() {
        let mut results = std::collections::HashSet::new();
        for seed in 0..200 {
            let mut flash = MockFlash::new(SIZE, seed);
            write(&mut flash, 4, &0xFFFF_00FF_u32.to_le_bytes()).unwrap();
            flash.cut_power_at(Cut::Step(1));
            assert_eq!(write(&mut flash, 0, &[0; 12]), Err(MockError::PowerLost));

            assert_eq!(flash.word(0), 0, "the word before the cut is written");
            let torn = flash.word(4);
            assert_eq!(torn & !0xFFFF_00FF, 0, "a torn write sets no bits");
            assert_eq!(flash.word(8), ERASED, "the word after the cut is untouched");
            results.insert(torn);
        }
        assert!(results.contains(&0), "sometimes the word is finished");
        assert!(results.contains(&0xFFFF_00FF), "sometimes it is not begun");
        assert!(results.len() > 100, "otherwise a random part of it");
    }

    #[test]
    fn cut_during_erase_leaves_random_contents() {
        let mut unchanged = 0;
        let mut finished = 0;
        let mut partial = 0;
        for seed in 0..200 {
            let mut flash = MockFlash::from_image(vec![0x5A; SIZE], seed);
            flash.cut_power_at(Cut::Step(1));
            assert_eq!(erase(&mut flash, 0, 0x3000), Err(MockError::PowerLost));
            assert_eq!(flash.interrupted(), Some((Operation::Erase, 0x1000)));
            assert!(flash.bytes()[..0x1000].iter().all(|b| *b == 0xFF));
            assert!(flash.bytes()[0x2000..].iter().all(|b| *b == 0x5A));

            let sector = &flash.bytes()[0x1000..0x2000];
            if sector.iter().all(|b| *b == 0x5A) {
                unchanged += 1;
            } else if sector.iter().all(|b| *b == 0xFF) {
                finished += 1;
            } else {
                partial += 1;
            }
        }
        assert!(unchanged > 0 && finished > 0 && partial > 100);
    }

    #[test]
    fn nothing_works_without_power() {
        let mut flash = flash();
        flash.cut_power_at(Cut::Step(0));
        assert_eq!(write(&mut flash, 0, &[0; 4]), Err(MockError::PowerLost));
        let after = flash.bytes().to_vec();
        assert!(!flash.has_power());
        assert_eq!(flash.interrupted(), Some((Operation::Write, 0)));
        assert_eq!(read(&mut flash, 0, 4), Err(MockError::PowerLost));
        assert_eq!(write(&mut flash, 8, &[0; 4]), Err(MockError::PowerLost));
        assert_eq!(erase(&mut flash, 0, 0x1000), Err(MockError::PowerLost));
        assert_eq!(flash.bytes(), after);

        flash.power_on();
        write(&mut flash, 8, &[0; 4]).unwrap();
        assert_eq!(read(&mut flash, 8, 4).unwrap(), [0; 4]);
    }

    #[test]
    fn cut_at_operation_hits_that_operation() {
        for seed in 0..50 {
            let mut flash = MockFlash::new(SIZE, seed);
            flash.cut_power_at(Cut::Operation(2));
            write(&mut flash, 0, &[0; 64]).unwrap();
            erase(&mut flash, 0x1000, 0x2000).unwrap();
            read(&mut flash, 0, 4).unwrap();
            assert_eq!(write(&mut flash, 64, &[0; 64]), Err(MockError::PowerLost));
            assert!(flash.bytes()[..64].iter().all(|b| *b == 0));
            assert!(flash.bytes()[128..].iter().all(|b| *b == 0xFF));
        }
    }

    #[test]
    fn faults_hit_their_operation_range_and_number() {
        let mut flash = flash();
        flash.inject(Fault {
            operation: Operation::Read,
            range: 0x1000..0x2000,
            times: Some(2),
        });
        read(&mut flash, 0, 0x1000).unwrap();
        write(&mut flash, 0x1000, &[0; 4]).unwrap();
        for _ in 0..2 {
            assert_eq!(
                read(&mut flash, 0xFFC, 8),
                Err(MockError::Injected(Operation::Read))
            );
        }
        read(&mut flash, 0x1000, 4).unwrap();

        for operation in [Operation::Write, Operation::Erase] {
            flash.inject(Fault {
                operation,
                range: 0..SIZE as u32,
                times: None,
            });
        }
        let before = flash.bytes().to_vec();
        for _ in 0..5 {
            assert_eq!(
                write(&mut flash, 0, &[0; 4]),
                Err(MockError::Injected(Operation::Write))
            );
            assert_eq!(
                erase(&mut flash, 0x1000, 0x2000),
                Err(MockError::Injected(Operation::Erase))
            );
        }
        assert_eq!(flash.bytes(), before);
        flash.clear_faults();
        erase(&mut flash, 0x1000, 0x2000).unwrap();
    }

    #[test]
    fn damage_ignores_the_rules_of_flash() {
        let mut flash = flash();
        flash.flip_bit(5, 7);
        assert_eq!(flash.bytes()[5], 0x7F);
        flash.flip_bit(5, 7);
        assert_eq!(flash.bytes()[5], 0xFF);
        flash.overwrite(3, &[1, 2, 3]);
        flash.overwrite(4, &[0xF0]);
        assert_eq!(flash.bytes()[3..6], [1, 0xF0, 3]);
        flash.blank(4..6);
        assert_eq!(flash.bytes()[3..6], [1, 0xFF, 0xFF]);
    }

    #[derive(Debug, Clone)]
    enum Step {
        Write(u32, Vec<u8>),
        Erase(u32),
    }

    fn steps() -> impl Strategy<Value = Vec<Step>> {
        let write = (0..SIZE as u32 / 4 - 16, 1..16_usize, any::<u8>())
            .prop_map(|(word, words, byte)| Step::Write(word * 4, vec![byte; words * 4]));
        let erase = (0..4_u32).prop_map(|sector| Step::Erase(sector * 0x1000));
        prop::collection::vec(prop_oneof![4 => write, 1 => erase], 1..30)
    }

    fn run(seed: u64, steps: &[Step], cut: Cut) -> MockFlash {
        let mut flash = MockFlash::new(SIZE, seed);
        flash.cut_power_at(cut);
        for step in steps {
            let result = match step {
                Step::Write(offset, bytes) => write(&mut flash, *offset, bytes),
                Step::Erase(from) => erase(&mut flash, *from, from + 0x1000),
            };
            if result.is_err() {
                break;
            }
        }
        flash
    }

    proptest! {
        #[test]
        fn same_seed_gives_same_damage(seed: u64, steps in steps(), at in 0..40_u64, whole: bool) {
            let cut = if whole { Cut::Operation(at) } else { Cut::Step(at) };
            let first = run(seed, &steps, cut);
            let second = run(seed, &steps, cut);
            prop_assert_eq!(first.bytes(), second.bytes());
            prop_assert_eq!(first.stats(), second.stats());
        }
    }
}
