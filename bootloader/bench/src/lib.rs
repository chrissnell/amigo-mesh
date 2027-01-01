//! What the bench images share: a journal in flash, and the check before an image is marked valid.
//!
//! Every start is written to the journal, with its reset reason. So a test does not depend on
//! what a serial monitor happened to see, and a reset caused by the computer is recognised.

#![no_std]

use core::fmt::{self, Write};
use core::panic::PanicInfo;

use esp_bootloader_esp_idf::ota::{Ota, OtaImageState};
use esp_bootloader_esp_idf::partitions::{
    AppPartitionSubType, DataPartitionSubType, Error, FlashStorage, PARTITION_TABLE_MAX_LEN,
    PartitionEntry, PartitionType, read_partition_table,
};
use esp_hal::clock::CpuClock;
use esp_hal::delay::Delay;
use esp_hal::flash::{Config, Flash};
use esp_hal::peripherals::RTC_TIMER;
use esp_hal::rtc_cntl::{Rtc, RwdtStage, RwdtStageAction};
use esp_hal::time::Duration;
use esp_println::println;

/// The journal is in the partition `kv`. `bench.py` erases it before each test.
const JOURNAL: (u8, u8) = (0x40, 0x07);
/// Every line has this length, filled with spaces, and ends with a line feed.
const LINE: usize = 128;
const SLOTS: usize = 2;

/// What [`Bench::confirm`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    /// This image was on trial, and is now marked valid.
    Marked,
    /// `otadata` selects the other slot. After a rollback that is the bad image, and marking it
    /// valid would start it again.
    OtherSlotSelected,
    /// This image is selected and not on trial.
    NothingToDo,
    /// The bootloader should have changed `New` before starting this image: it was built without
    /// rollback.
    WrongBootloader,
}

struct Slots {
    booted: AppPartitionSubType,
    selected: AppPartitionSubType,
    /// `None` if nothing was ever selected.
    state: Option<OtaImageState>,
}

pub struct Bench {
    image: &'static str,
    flash: FlashStorage<'static>,
    rtc_timer: RTC_TIMER<'static>,
    ota_data: PartitionEntry,
    journal: PartitionEntry,
    booted: AppPartitionSubType,
}

impl Bench {
    /// Starts the chip and writes the first line of the journal.
    pub fn start(image: &'static str) -> Self {
        let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
        let peripherals = esp_hal::init(config);
        let mut flash = or_panic(Flash::new(peripherals.FLASH, Config::default()));

        let mut buffer = [0; PARTITION_TABLE_MAX_LEN];
        let table = or_panic(read_partition_table(&mut flash, &mut buffer));
        let ota_data = PartitionType::Data(DataPartitionSubType::Ota);
        let ota_data = or_panic(table.find_partition(ota_data));
        let journal = table
            .iter()
            .find(|entry| (entry.raw_type(), entry.raw_subtype()) == JOURNAL);
        let booted = or_panic(table.booted_partition()).map(|entry| entry.partition_type());
        let (Some(ota_data), Some(journal), Some(PartitionType::App(booted))) =
            (ota_data, journal, booted)
        else {
            panic!("the partition table is not the one of this repository");
        };

        let mut bench = Self {
            image,
            flash,
            rtc_timer: peripherals.RTC_TIMER,
            ota_data,
            journal,
            booted,
        };
        bench.log("start");
        bench
    }

    /// Adds a line to the journal, and prints it.
    pub fn log(&mut self, event: &str) {
        let slots = or_panic(self.slots());
        let mut line = Line::new();
        let reset = esp_hal::system::reset_reason();
        let written = write!(
            line,
            "image={} event={event} booted={:?} selected={:?} ",
            self.image, slots.booted, slots.selected
        )
        .and_then(|()| match slots.state {
            Some(state) => write!(line, "state={state:?} "),
            None => write!(line, "state=None "),
        })
        .and_then(|()| match reset {
            Some(reason) => write!(line, "reset={reason:?}"),
            None => write!(line, "reset=Unknown"),
        });
        or_panic(written);
        println!("{}", line.text().trim_ascii_end().escape_ascii());
        or_panic(self.append(line.text()));
    }

    /// Marks this image valid, but only if it is the selected one and on trial.
    pub fn confirm(&mut self) -> Confirm {
        let slots = or_panic(self.slots());
        let result = if slots.booted != slots.selected {
            Confirm::OtherSlotSelected
        } else {
            match slots.state {
                Some(OtaImageState::PendingVerify) => {
                    let marked = self
                        .ota()
                        .and_then(|mut ota| ota.set_current_ota_state(OtaImageState::Valid));
                    or_panic(marked);
                    Confirm::Marked
                }
                Some(OtaImageState::New) => Confirm::WrongBootloader,
                _ => Confirm::NothingToDo,
            }
        };
        self.log(match result {
            Confirm::Marked => "marked-valid",
            Confirm::OtherSlotSelected => "other-slot-selected",
            Confirm::NothingToDo => "nothing-to-confirm",
            Confirm::WrongBootloader => "wrong-bootloader",
        });
        result
    }

    /// Starts a watchdog that nobody feeds.
    pub fn arm_watchdog(&mut self, timeout: Duration) {
        let mut rtc = Rtc::new(self.rtc_timer.reborrow());
        rtc.rwdt.set_timeout(RwdtStage::Stage0, timeout);
        rtc.rwdt.enable();
        rtc.rwdt
            .set_stage_action(RwdtStage::Stage0, RwdtStageAction::ResetCore);
    }

    fn ota(&mut self) -> Result<Ota<'_, 'static>, Error> {
        Ota::new(self.ota_data.as_auto_flash_region(&mut self.flash), SLOTS)
    }

    fn slots(&mut self) -> Result<Slots, Error> {
        let booted = self.booted;
        let mut ota = self.ota()?;
        Ok(Slots {
            booted,
            selected: ota.current_app_partition()?,
            state: match ota.current_ota_state() {
                Ok(state) => Some(state),
                Err(Error::InvalidState) => None,
                Err(error) => return Err(error),
            },
        })
    }

    fn append(&mut self, line: &[u8; LINE]) -> Result<(), Error> {
        let mut region = self.journal.as_flash_region(&mut self.flash)?;
        let mut old = [0; LINE];
        for offset in (0..self.journal.len()).step_by(LINE) {
            region.read(offset, &mut old)?;
            if old.iter().all(|byte| *byte == 0xFF) {
                return region.write(offset, line);
            }
        }
        // Full: the start of the story is what counts.
        Ok(())
    }
}

/// Does nothing more, and stays awake.
pub fn idle() -> ! {
    let delay = Delay::new();
    loop {
        delay.delay_millis(1000);
    }
}

/// For the handler of a panic. Prints it and restarts the chip.
pub fn restart_after_panic(info: &PanicInfo<'_>) -> ! {
    println!("{info}");
    Delay::new().delay_millis(100);
    esp_hal::system::software_reset()
}

fn or_panic<T, E: fmt::Debug>(result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{error:?}"),
    }
}

struct Line {
    bytes: [u8; LINE],
    used: usize,
}

impl Line {
    fn new() -> Self {
        let mut bytes = [b' '; LINE];
        bytes[LINE - 1] = b'\n';
        Self { bytes, used: 0 }
    }

    fn text(&self) -> &[u8; LINE] {
        &self.bytes
    }
}

impl Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.used + text.len();
        let free = self.bytes[..LINE - 1].get_mut(self.used..end);
        free.ok_or(fmt::Error)?.copy_from_slice(text.as_bytes());
        self.used = end;
        Ok(())
    }
}
