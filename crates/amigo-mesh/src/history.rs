//! What a running node knows about its starts, its last crash and its last events.

use core::fmt::{self, Write};

use amigo_core::config::StartKind;
use amigo_core::event::{Note, RevertReason};
use amigo_core::limits::MAX_COMMAND_REPLY;
use amigo_core::{EpochSecs, TrialKind};
use amigo_radio::Duration;
use heapless::String;

use crate::crash::{Line, Span};
use crate::storage::record::{BootRecord, DIAGNOSTIC_ROWS, EventRecord};

const ROWS: usize = DIAGNOSTIC_ROWS as usize;

/// The last crash, ready to be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastCrash {
    /// The revision of its record.
    pub rev: u32,
    pub line: Line,
}

/// What the mesh task needs to know from the start.
#[derive(Clone, Debug, Default)]
pub struct History {
    pub starts: BootRecord,
    /// `None` also if the operator has cleared it.
    pub crash: Option<LastCrash>,
    pub events: EventLog,
    /// Starts since the power was last off, with this one.
    pub since_power: u32,
    /// Storage cannot be read. Then safe mode has no end, because a normal start would need it.
    pub storage_failed: bool,
}

// ---- Events ----

/// Something that the operator should know, also after a restart. Crashes are not among them: they
/// have records of their own, and would soon be the only thing here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Happened {
    Started(StartKind),
    /// After this many crashes.
    SafeMode(u8),
    /// The time in safe mode is over, and the node tries to start normally.
    NormalTry,
    /// Restarts did not help.
    RadioFailed,
    RadioWorks,
    TrialKept(TrialKind),
    TrialReverted(TrialKind, RevertReason),
    /// An update has proved itself.
    ImageAccepted,
    ImageRefused,
}

impl Happened {
    /// What of the core's notes is an event.
    #[must_use]
    pub const fn from_note(note: &Note) -> Option<Self> {
        match *note {
            Note::TrialKept(kind) => Some(Self::TrialKept(kind)),
            Note::TrialReverted { kind, why } => Some(Self::TrialReverted(kind, why)),
            _ => None,
        }
    }

    /// The code and the detail of its record. A code is never used again for something else.
    #[must_use]
    pub const fn encode(self) -> (u16, u32) {
        match self {
            Self::Started(kind) => (
                1,
                match kind {
                    StartKind::PowerOn => 1,
                    StartKind::Reboot => 2,
                    StartKind::RadioReboot => 3,
                    StartKind::Crash => 4,
                    StartKind::Wake => 5,
                    _ => 0,
                },
            ),
            Self::SafeMode(crashes) => (2, crashes as u32),
            Self::NormalTry => (3, 0),
            Self::RadioFailed => (4, 0),
            Self::RadioWorks => (5, 0),
            Self::TrialKept(kind) => (6, trial_code(kind)),
            Self::TrialReverted(kind, why) => (
                7,
                trial_code(kind)
                    | match why {
                        RevertReason::TimeOut => 1,
                        RevertReason::Restart => 2,
                        RevertReason::Command => 3,
                    } << 8,
            ),
            Self::ImageAccepted => (8, 0),
            Self::ImageRefused => (9, 0),
        }
    }
}

const fn trial_code(kind: TrialKind) -> u32 {
    match kind {
        TrialKind::Radio => 1,
        TrialKind::Power => 2,
        TrialKind::DefaultRegion => 3,
    }
}

/// An event as text. One of newer firmware is shown as a number.
struct Text<'a>(&'a EventRecord);

impl fmt::Display for Text<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let EventRecord { code, detail, .. } = *self.0;
        let trial = match detail & 0xFF {
            1 => "radio",
            2 => "tx",
            3 => "region default",
            _ => "change",
        };
        match (code, detail) {
            (1, 1) => f.write_str("power on"),
            (1, 2) => f.write_str("restart"),
            (1, 3) => f.write_str("restart for radio"),
            (1, _) => f.write_str("start"),
            (2, crashes) => write!(f, "safe mode, {crashes} crashes"),
            (3, _) => f.write_str("normal try"),
            (4, _) => f.write_str("radio failed"),
            (5, _) => f.write_str("radio works"),
            (6, _) => write!(f, "{trial} kept"),
            (7, _) => {
                write!(f, "{trial} undone")?;
                f.write_str(match detail >> 8 {
                    1 => ": not confirmed",
                    2 => ": restart",
                    _ => "",
                })
            }
            (8, _) => f.write_str("update kept"),
            (9, _) => f.write_str("update undone"),
            _ => write!(f, "event {code}/{detail}"),
        }
    }
}

/// The last events, in the rows in which the flash has them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventLog {
    rows: [Option<EventRecord>; ROWS],
    /// The next one is written here.
    next: u8,
}

impl EventLog {
    /// Puts back what was saved. `next` is the row with the oldest.
    pub(crate) fn restore(&mut self, row: u8, event: EventRecord) {
        if let Some(place) = self.rows.get_mut(usize::from(row)) {
            *place = Some(event);
        }
    }

    pub(crate) const fn set_next(&mut self, row: u8) {
        self.next = row % DIAGNOSTIC_ROWS;
    }

    /// Returns the row to save.
    pub fn add(&mut self, time: EpochSecs, what: Happened) -> u8 {
        let (code, detail) = what.encode();
        let row = self.next;
        self.restore(row, EventRecord { code, time, detail });
        self.set_next(row + 1);
        row
    }

    #[must_use]
    pub fn row(&self, row: u8) -> Option<&EventRecord> {
        self.rows.get(usize::from(row))?.as_ref()
    }

    /// The newest first, one on each line with the time since then, and only whole lines. The
    /// times are wrong if the clock was set in between.
    #[must_use]
    pub fn text(&self, now: EpochSecs) -> String<MAX_COMMAND_REPLY> {
        let mut text = String::new();
        for back in 1..=DIAGNOSTIC_ROWS {
            let Some(event) = self.row((self.next + DIAGNOSTIC_ROWS - back) % DIAGNOSTIC_ROWS)
            else {
                continue;
            };
            let age = Span(Duration::from_secs(
                now.0.saturating_sub(event.time.0).into(),
            ));
            let (before, end) = (text.len(), if text.is_empty() { "" } else { "\n" });
            if write!(text, "{end}{age} ago: {}", Text(event)).is_err() {
                text.truncate(before);
                break;
            }
        }
        if text.is_empty() {
            let _ = text.push_str("-none-");
        }
        text
    }
}
