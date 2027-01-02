//! The trial of an update.
//!
//! The bootloader starts a new image once. If the chip restarts before the image is marked as
//! valid, for whatever reason, the image before it comes back. This one is marked when for 10
//! minutes without a break
//!
//! - the node runs normally, so that its settings and contacts could be read,
//! - it has keys, and nothing is waiting because it could not be saved,
//! - the radio works without a repair, or is off because no frequency is set, or had already failed
//!   before the update, which then is not to blame,
//! - and the radio task, the mesh task, and the executor of the applications and the console report
//!   to the watchdog, which restarts the chip otherwise.
//!
//! If that has not happened after 30 minutes, the chip is restarted.

use core::sync::atomic::{AtomicBool, Ordering};

use amigo_mesh::handle::{Kv, Mesh, Radio, Status};
use amigo_mesh::radio_task::Time;
use amigo_mesh::start::StartReport;
use amigo_mesh::storage::driver::FlashDriver;
use amigo_mesh::storage::layout::SECTOR_SIZE;
use amigo_mesh::watchdog::AppBeat;
use amigo_radio::Duration;
use embassy_futures::select::select;

const GOOD_AFTER: Duration = Duration::from_secs(600);
const LIMIT: Duration = Duration::from_secs(1800);
const LOOK_EVERY: Duration = Duration::from_secs(1);
const SAVE_LIMIT: Duration = Duration::from_secs(5);

// ---- The bootloader's data ----

/// One entry of `otadata`, which has two, each in a sector of its own: a sequence number, a label
/// that is not used, the state, and the check of the number.
type Entry = [u32; 8];
const STATE: usize = 6;
const PENDING_VERIFY: u32 = 1;
const VALID: u32 = 2;
const SLOTS: u32 = 2;

/// The entry of an image that the bootloader has just started for the first time.
#[derive(Debug, PartialEq, Eq)]
pub struct Trial {
    address: u32,
    entry: Entry,
}

impl Trial {
    /// `None` if the running image, in slot `booted`, is not on trial. `ota_data` is the address of
    /// the partition.
    ///
    /// The newest entry can also be that of the other slot: after an image was undone, or if it
    /// is damaged. Marking that one would start it again.
    pub fn find<D: FlashDriver>(
        flash: &mut D,
        ota_data: u32,
        booted: u32,
    ) -> Result<Option<Self>, D::Error> {
        let mut newest: Option<Self> = None;
        for address in [ota_data, ota_data + SECTOR_SIZE] {
            let mut entry = Entry::default();
            flash.read(address, &mut entry)?;
            let [sequence, .., check] = entry;
            let is_used = sequence != u32::MAX && check == check_of(sequence);
            if is_used && newest.as_ref().is_none_or(|it| it.entry[0] <= sequence) {
                newest = Some(Self { address, entry });
            }
        }
        Ok(newest.filter(|it| {
            let slot = it.entry[0].checked_sub(1).map(|number| number % SLOTS);
            slot == Some(booted) && it.entry[STATE] == PENDING_VERIFY
        }))
    }

    /// If the power fails in between, the entry is gone, and the image before this one comes back.
    fn accept<D: FlashDriver>(&self, flash: &mut D) -> Result<(), D::Error> {
        let mut entry = self.entry;
        entry[STATE] = VALID;
        flash.erase_sector(self.address)?;
        flash.write(self.address, &entry)
    }
}

/// CRC-32 as the bootloader calculates it, which begins with 0 instead of all ones.
fn check_of(sequence: u32) -> u32 {
    !(0..32).fold(sequence, |crc, _| {
        (crc >> 1) ^ if crc & 1 == 1 { 0xEDB8_8320 } else { 0 }
    })
}

// ---- Marking it while the node runs ----

/// Between the task that decides and the flash.
#[derive(Debug)]
pub struct Acceptance {
    wanted: AtomicBool,
    done: AtomicBool,
}

impl Acceptance {
    pub const fn new() -> Self {
        Self {
            wanted: AtomicBool::new(false),
            done: AtomicBool::new(false),
        }
    }
}

/// The flash of a node that can also mark its image.
///
/// The node alone uses the flash, at moments when the radio can do without the processor. So the
/// mark is made together with a write of the node.
pub struct NodeFlash<D> {
    flash: D,
    trial: Option<Trial>,
    acceptance: &'static Acceptance,
}

impl<D> NodeFlash<D> {
    pub const fn new(flash: D, trial: Option<Trial>, acceptance: &'static Acceptance) -> Self {
        Self {
            flash,
            trial,
            acceptance,
        }
    }
}

impl<D: FlashDriver> FlashDriver for NodeFlash<D> {
    type Error = D::Error;

    fn capacity(&self) -> u32 {
        self.flash.capacity()
    }

    fn read(&mut self, address: u32, words: &mut [u32]) -> Result<(), D::Error> {
        self.flash.read(address, words)
    }

    fn write(&mut self, address: u32, words: &[u32]) -> Result<(), D::Error> {
        self.flash.write(address, words)?;
        // If it fails, the write above has still succeeded, and the mark is tried again.
        if self.acceptance.wanted.load(Ordering::Acquire)
            && let Some(trial) = &self.trial
            && trial.accept(&mut self.flash).is_ok()
        {
            self.trial = None;
            self.acceptance.done.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn erase_sector(&mut self, address: u32) -> Result<(), D::Error> {
        self.flash.erase_sector(address)
    }
}

// ---- The decision ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Verdict {
    /// The image is marked, and stays.
    Good,
    /// Restart the chip, and the image before this one comes back.
    Undo,
}

/// Whether the radio worked before the update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioBefore {
    Worked,
    /// Restarts could not repair it.
    HadFailed,
}

impl RadioBefore {
    pub const fn of(report: &StartReport) -> Self {
        if report.radio_had_failed() {
            Self::HadFailed
        } else {
            Self::Worked
        }
    }
}

fn works(status: &Status, before: RadioBefore) -> bool {
    // The radio only stays at `Starting` if there is no frequency.
    let radio =
        before == RadioBefore::HadFailed || matches!(status.radio, Radio::Ready | Radio::Starting);
    radio && status.key.is_some() && !status.storage_fault
}

/// Watches an image on trial until the decision. `node` is `None` in safe mode.
pub async fn run(
    acceptance: &Acceptance,
    node: Option<(Mesh, Kv, AppBeat<'_>)>,
    radio: RadioBefore,
    time: impl Time,
) -> Verdict {
    let start = time.now();
    let mut good_since = None;
    let mut repairs = 0;
    loop {
        let now = time.now();
        if now.since(start) >= LIMIT {
            return Verdict::Undo;
        }
        if let Some((mesh, kv, beat)) = &node {
            beat.beat();
            let status = mesh.status();
            // A repair can be over before the next look.
            let had_repair =
                core::mem::replace(&mut repairs, status.radio_repairs) != status.radio_repairs;
            if had_repair && radio == RadioBefore::Worked {
                good_since = None;
            }
            good_since = works(&status, radio).then(|| good_since.unwrap_or(now));
            if good_since.is_some_and(|since| now.since(since) >= GOOD_AFTER) {
                acceptance.wanted.store(true, Ordering::Release);
                // Another value each time, because an equal one is not written.
                let value = now.as_micros().to_le_bytes();
                let save = kv.set("accepted", &value);
                select(save, time.wait_until(now + SAVE_LIMIT)).await;
                acceptance.wanted.store(false, Ordering::Release);
                if acceptance.done.load(Ordering::Acquire) {
                    return Verdict::Good;
                }
            }
        }
        time.wait_until(time.now() + LOOK_EVERY).await;
    }
}
