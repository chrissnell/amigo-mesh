//! Decides how a node starts, from why it has started and what happened before.
//!
//! | Crashes in a row | The node starts |
//! |---|---|
//! | 1 or 2 | normally |
//! | 3 or more | in safe mode: radio, mesh, commands and console, but no application |
//! | 5 or more | also without the contacts, which are neither read nor written |
//! | 7 or more | also with the last known good settings, and after a pause of up to 10 minutes |
//!
//! Nothing is erased. Crashes are forgotten after [`HEALTHY_AFTER`] in normal mode. Safe mode ends
//! with any planned restart, and the node asks for one itself after [`SAFE_MODE_TIME`]. That is one
//! normal try: if the node crashes before the crashes are forgotten, it is in safe mode again.
//!
//! Restarts because of the radio have a count of their own. They are no crashes, and change neither
//! their count nor the mode.

use amigo_core::config::StartKind;
use amigo_core::event::RebootReason;
use amigo_radio::{Duration, Instant, RadioState};

/// Crashes in a row that lead to safe mode.
pub const SAFE_MODE_AT: u8 = 3;
/// From then on the contacts are left alone in safe mode.
pub const NO_CONTACTS_AT: u8 = 5;
/// From then on safe mode uses the last known good settings, and the node waits before each start.
pub const LAST_KNOWN_GOOD_AT: u8 = 7;
/// For so long the node must run normally before earlier crashes are forgotten.
pub const HEALTHY_AFTER: Duration = Duration::from_secs(600);
/// After this, a node in safe mode tries to start normally.
pub const SAFE_MODE_TIME: Duration = Duration::from_secs(6 * 60 * 60);
/// The longest pause before a start.
pub const LONGEST_WAIT: Duration = Duration::from_secs(600);

// ---- Why the chip has started ----

/// Why the chip has started, as its hardware says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetCause {
    /// Also after the supply voltage was too low for a moment.
    PowerOn,
    /// By a program: a planned restart, or the end of a panic.
    Software,
    Watchdog,
    /// By a computer, over USB.
    Usb,
    DeepSleep,
}

impl ResetCause {
    /// From the number that the ESP32-S3 has for the last reset. One that is not known says nothing
    /// about a crash.
    #[must_use]
    pub const fn from_code(code: u32) -> Self {
        match code {
            0x03 | 0x0C => Self::Software,
            0x05 => Self::DeepSleep,
            // The two main watchdogs, that of the RTC, and the super watchdog, each for a processor
            // or for more of the chip.
            0x07 | 0x08 | 0x09 | 0x0B | 0x0D | 0x10 | 0x11 | 0x12 => Self::Watchdog,
            0x15 | 0x16 => Self::Usb,
            _ => Self::PowerOn,
        }
    }
}

/// Why the node has started. A panic counts whatever the chip says, because its mark cannot be
/// there by chance.
#[must_use]
pub const fn start_kind(cause: ResetCause, kept: Option<Kept>) -> StartKind {
    let (planned, panicked) = match kept {
        Some(kept) => (kept.planned, kept.panicked),
        None => (None, false),
    };
    match (cause, planned) {
        _ if panicked => StartKind::Crash,
        (ResetCause::DeepSleep, _) => StartKind::Wake,
        (ResetCause::PowerOn, _) => StartKind::PowerOn,
        (_, Some(RebootReason::Radio)) => StartKind::RadioReboot,
        (_, Some(_)) | (ResetCause::Usb, None) => StartKind::Reboot,
        (ResetCause::Software | ResetCause::Watchdog, None) => StartKind::Crash,
    }
}

// ---- How it starts ----

/// What the starts before this one have left behind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Past {
    /// In a row, without a healthy time between them.
    pub crashes: u8,
    /// Restarts in a row because of the radio.
    pub radio_reboots: u8,
    /// Because of crashes. Storage that cannot be read also leads to safe mode, and is not noted.
    pub safe_mode: bool,
}

impl Past {
    /// The contacts are neither read nor written.
    #[must_use]
    pub const fn skips_contacts(self) -> bool {
        self.safe_mode && self.crashes >= NO_CONTACTS_AT
    }

    #[must_use]
    pub const fn uses_last_known_good(self) -> bool {
        self.safe_mode && self.crashes >= LAST_KNOWN_GOOD_AT
    }

    /// How long to wait before this start. Without it, a node that crashes while it starts would
    /// wear out its flash and empty its battery.
    #[must_use]
    pub fn wait(self, kind: StartKind) -> Duration {
        if kind != StartKind::Crash || self.crashes < LAST_KNOWN_GOOD_AT {
            return Duration::ZERO;
        }
        let doubled = u32::from(self.crashes - LAST_KNOWN_GOOD_AT).min(4);
        LONGEST_WAIT.min(Duration::from_secs(60 << doubled))
    }
}

/// How the node starts now. A restart by a computer over USB is a [`StartKind::Reboot`] that is not
/// `planned`.
#[must_use]
pub fn decide(kind: StartKind, planned: bool, before: Past) -> Past {
    match kind {
        StartKind::Crash => {
            // A normal try that fails says nothing new. Otherwise a node whose application always
            // crashes would lose its contacts after a day.
            let is_failed_try = !before.safe_mode && before.crashes >= SAFE_MODE_AT;
            let crashes = before.crashes.saturating_add(u8::from(!is_failed_try));
            Past {
                crashes,
                safe_mode: crashes >= SAFE_MODE_AT,
                ..before
            }
        }
        // Somebody, or the node itself, wants a normal start.
        StartKind::Reboot if planned => Past {
            safe_mode: false,
            ..before
        },
        _ => before,
    }
}

// ---- What survives a restart ----

/// What is kept in memory that survives a restart, but not a power cut.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kept {
    pub past: Past,
    /// Written just before a restart that was meant to happen.
    pub planned: Option<RebootReason>,
    /// Written by a panic.
    pub panicked: bool,
}

impl Kept {
    /// Size in memory, in words.
    pub const WORDS: usize = 3;
    const MAGIC: u32 = 0x414D_4B31;
    const PANICKED: u8 = 5;

    #[must_use]
    pub fn encode(self) -> [u32; Self::WORDS] {
        let Past {
            crashes,
            radio_reboots,
            safe_mode,
        } = self.past;
        let mark = match self.planned {
            _ if self.panicked => Self::PANICKED,
            None => 0,
            Some(RebootReason::Command) => 1,
            Some(RebootReason::Radio) => 2,
            Some(RebootReason::Settings) => 3,
            Some(RebootReason::ImageCheck) => 4,
        };
        let value = u32::from_le_bytes([radio_reboots, mark, crashes, u8::from(safe_mode)]);
        [Self::MAGIC, value, check(Self::MAGIC, &[value])]
    }

    /// `None` after a power cut, when the memory holds anything.
    #[must_use]
    pub fn decode(words: [u32; Self::WORDS]) -> Option<Self> {
        let [magic, value, sum] = words;
        if magic != Self::MAGIC || sum != check(Self::MAGIC, &[value]) {
            return None;
        }
        let [radio_reboots, mark, crashes, safe_mode] = value.to_le_bytes();
        Some(Self {
            past: Past {
                crashes,
                radio_reboots: radio_reboots.min(MAX_RADIO_REBOOTS),
                safe_mode: safe_mode != 0,
            },
            planned: match mark {
                1 => Some(RebootReason::Command),
                2 => Some(RebootReason::Radio),
                3 => Some(RebootReason::Settings),
                4 => Some(RebootReason::ImageCheck),
                _ => None,
            },
            panicked: mark == Self::PANICKED,
        })
    }

    /// After a panic. A restart that was planned before it, and whose mark no start has used up
    /// yet, must not hide the crash.
    #[must_use]
    pub const fn crashed(self) -> Self {
        Self {
            planned: None,
            panicked: true,
            ..self
        }
    }
}

/// The check over words that are kept, which begin with `magic`.
pub(crate) fn check(magic: u32, words: &[u32]) -> u32 {
    const CRC: crc::Crc<u32, crc::NoTable> = crc::Crc::<u32, _>::new(&crc::CRC_32_ISO_HDLC);
    let mut digest = CRC.digest();
    digest.update(&magic.to_le_bytes());
    for word in words {
        digest.update(&word.to_le_bytes());
    }
    digest.finalize()
}

// ---- The radio ----

/// Restarts in a row that may be tried to repair the radio.
pub const MAX_RADIO_REBOOTS: u8 = 3;
/// For so long the radio must work without a repair before earlier restarts are forgotten.
/// A radio that fails a minute after each start would otherwise restart the node for ever.
pub const RADIO_HEALTHY_AFTER: Duration = Duration::from_secs(600);

/// Counts the restarts because of the radio.
#[derive(Debug)]
pub struct RadioReboots {
    count: u8,
    healthy_since: Option<Instant>,
    has_failed: bool,
    repairs: u32,
}

impl RadioReboots {
    #[must_use]
    pub const fn new(count: u8) -> Self {
        Self {
            count,
            healthy_since: None,
            has_failed: false,
            repairs: 0,
        }
    }

    #[must_use]
    pub const fn count(&self) -> u8 {
        self.count
    }

    /// The radio task asks for a restart. If this is true, save the new count first. Otherwise
    /// restarting has not helped, and the node goes on without a radio.
    #[must_use]
    pub const fn ask(&mut self) -> bool {
        if self.count >= MAX_RADIO_REBOOTS {
            return false;
        }
        self.count += 1;
        true
    }

    /// The state has changed. True if the count has too.
    pub fn state(&mut self, now: Instant, state: RadioState) -> bool {
        match state {
            RadioState::Ready { .. } => {
                self.healthy_since.get_or_insert(now);
                core::mem::take(&mut self.has_failed) && self.forget()
            }
            RadioState::Starting | RadioState::Recovering => {
                self.healthy_since = None;
                false
            }
            RadioState::Failed => {
                self.healthy_since = None;
                self.has_failed = true;
                false
            }
        }
    }

    /// To be called regularly, with the number of repairs since the start. A short repair shows
    /// only there. True if the count has changed.
    pub fn repairs(&mut self, now: Instant, repairs: u32) -> bool {
        if repairs != self.repairs {
            self.repairs = repairs;
            self.healthy_since = self.healthy_since.map(|_| now);
        }
        let is_healthy = self
            .healthy_since
            .is_some_and(|since| now.since(since) >= RADIO_HEALTHY_AFTER);
        is_healthy && self.forget()
    }

    fn forget(&mut self) -> bool {
        core::mem::take(&mut self.count) != 0
    }
}
