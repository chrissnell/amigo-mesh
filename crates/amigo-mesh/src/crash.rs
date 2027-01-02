//! What is known about a crash, and how it gets from a panic to the operator.
//!
//! 1. The running node notes its state every second, as a [`Trace`].
//! 2. A panic writes a [`CrashRecord`] to an [`Area`] of memory that survives the restart. It never
//!    touches the flash. The watchdog cannot write anything, so the next start makes a record from
//!    the trace.
//! 3. The next start saves the record. The flash keeps the last
//!    [`DIAGNOSTIC_ROWS`](crate::storage::record::DIAGNOSTIC_ROWS).
//!
//! A record can be read over the mesh, so nothing goes into it that could be a key, a password or
//! a message: see [`record`].

use core::fmt::{self, Write};
use core::panic::PanicInfo;

use amigo_core::NodeConfig;
use amigo_core::limits::MAX_COMMAND_REPLY;
use amigo_radio::{Duration, Instant, RadioState};
use heapless::{String, Vec};

use crate::boot::{ResetCause, check};
use crate::storage::decide::Read;
use crate::storage::record::{
    CrashKind, CrashRadio, CrashRecord, MAX_ADDRESSES, encode_crash, read_crash,
};

/// Return addresses of a [`CrashRecord`].
pub type Addresses = Vec<u32, MAX_ADDRESSES>;

// ---- Kept in memory ----

/// The longest record, in bytes.
const SIZE: usize = 256;
const SIZE_WORDS: usize = SIZE / 4;

/// Memory for one record, which survives a restart.
#[derive(Clone, Debug)]
pub struct Area(pub [u32; Self::WORDS]);

impl Area {
    /// A mark, the length, the check, and the record.
    pub const WORDS: usize = 3 + SIZE_WORDS;
    pub const EMPTY: Self = Self([0; Self::WORDS]);
    const MAGIC: u32 = 0x414D_4352;

    #[must_use]
    pub fn new(crash: &CrashRecord<'_>) -> Self {
        let mut bytes = [0; SIZE];
        // The revision is given when it is saved.
        let Ok(length) = encode_crash(crash, 0, &mut bytes).map(<[u8]>::len) else {
            return Self::EMPTY;
        };
        let mut area = Self::EMPTY;
        let [magic, size, sum, words @ ..] = &mut area.0;
        let (chunks, _) = bytes.as_chunks();
        for (word, chunk) in words.iter_mut().zip(chunks) {
            *word = u32::from_le_bytes(*chunk);
        }
        *size = length as u32;
        *sum = Self::sum(*size, words);
        *magic = Self::MAGIC;
        area
    }

    /// Copies the record out. `None` if there is none, or if the memory holds anything.
    pub fn read<'b>(&self, buffer: &'b mut [u8; SIZE]) -> Option<CrashRecord<'b>> {
        let [magic, size, sum, words @ ..] = &self.0;
        if *magic != Self::MAGIC || *sum != Self::sum(*size, words) {
            return None;
        }
        let (chunks, _) = buffer.as_chunks_mut();
        for (chunk, word) in chunks.iter_mut().zip(words) {
            *chunk = word.to_le_bytes();
        }
        match read_crash(buffer.get(..usize::try_from(*size).ok()?)?) {
            Read::Found { value, .. } => Some(value),
            _ => None,
        }
    }

    fn sum(size: u32, words: &[u32]) -> u32 {
        check(Self::MAGIC ^ size, words)
    }
}

/// Who has kept the watchdog waiting for a while.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Late {
    Radio,
    /// A part of the application that has an [`AppBeat`](crate::watchdog::AppBeat).
    Application,
}

/// The state of a running node, noted every second. In memory that survives a restart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trace {
    /// In seconds.
    pub uptime: u32,
    /// Starts since the power was last off, with this one.
    pub starts: u32,
    pub radio: Option<CrashRadio>,
    pub late: Option<Late>,
}

impl Trace {
    pub const WORDS: usize = 5;
    const MAGIC: u32 = 0x414D_5452;

    #[must_use]
    pub fn encode(self) -> [u32; Self::WORDS] {
        let radio = match self.radio {
            None => 0,
            Some(CrashRadio::Starting) => 1,
            Some(CrashRadio::Ready) => 2,
            Some(CrashRadio::Recovering) => 3,
            Some(CrashRadio::Failed) => 4,
        };
        let late = match self.late {
            None => 0,
            Some(Late::Radio) => 1,
            Some(Late::Application) => 2,
        };
        let state = u32::from_le_bytes([radio, late, 0, 0]);
        let words = [self.uptime, self.starts, state];
        let [uptime, starts, state] = words;
        [
            Self::MAGIC,
            uptime,
            starts,
            state,
            check(Self::MAGIC, &words),
        ]
    }

    /// `None` after a power cut, when the memory holds anything.
    #[must_use]
    pub fn decode(words: [u32; Self::WORDS]) -> Option<Self> {
        let [magic, uptime, starts, state, sum] = words;
        if magic != Self::MAGIC || sum != check(Self::MAGIC, &[uptime, starts, state]) {
            return None;
        }
        let [radio, late, ..] = state.to_le_bytes();
        Some(Self {
            uptime,
            starts,
            radio: match radio {
                1 => Some(CrashRadio::Starting),
                2 => Some(CrashRadio::Ready),
                3 => Some(CrashRadio::Recovering),
                4 => Some(CrashRadio::Failed),
                _ => None,
            },
            late: match late {
                1 => Some(Late::Radio),
                2 => Some(Late::Application),
                _ => None,
            },
        })
    }

    #[must_use]
    pub fn of(now: Instant, starts: u32, radio: RadioState, late: Option<Late>) -> Self {
        Self {
            uptime: seconds(now),
            starts,
            radio: Some(radio.into()),
            late,
        }
    }
}

fn seconds(now: Instant) -> u32 {
    u32::try_from(now.as_micros() / 1_000_000).unwrap_or(u32::MAX)
}

// ---- Records ----

/// The record of a panic. Of its message it keeps only one that stands in the code as it is:
/// one that was put together could hold anything.
#[must_use]
pub fn record<'a>(
    info: &'a PanicInfo<'_>,
    config: &NodeConfig,
    now: Instant,
    trace: Option<Trace>,
    addresses: Addresses,
) -> CrashRecord<'a> {
    let trace = trace.unwrap_or_default();
    CrashRecord {
        kind: CrashKind::PANIC,
        version: config.version,
        build_id: build_id(config),
        uptime: seconds(now),
        boots: trace.starts,
        location: info.location().map(|place| (place.file(), place.line())),
        addresses,
        task: None,
        radio: trace.radio,
        message: info.message().as_str(),
    }
}

/// The record of a crash that left none. `trace` is the last one of the start before.
#[must_use]
pub fn without_panic(
    cause: ResetCause,
    config: &NodeConfig,
    trace: Option<Trace>,
) -> CrashRecord<'static> {
    let trace = trace.unwrap_or_default();
    let is_watchdog = cause == ResetCause::Watchdog;
    CrashRecord {
        kind: if is_watchdog {
            CrashKind::WATCHDOG
        } else {
            CrashKind::RESTART
        },
        version: config.version,
        build_id: build_id(config),
        uptime: trace.uptime,
        boots: trace.starts,
        location: None,
        addresses: Addresses::new(),
        // If the mesh task stands still, nobody writes down what it is that holds it up.
        task: is_watchdog.then_some(match trace.late {
            Some(Late::Radio) => "radio",
            Some(Late::Application) => "application",
            None => "mesh or radio",
        }),
        radio: trace.radio,
        message: None,
    }
}

/// The time of the build. Return addresses mean something only together with that build.
fn build_id(config: &NodeConfig) -> [u8; 8] {
    u64::from(config.build_time.0).to_le_bytes()
}

// ---- For reading ----

/// One line about a crash that fits in a reply.
pub type Line = String<MAX_COMMAND_REPLY>;

/// What is there first is the most important. What does not fit is left out.
#[must_use]
pub fn line(crash: &CrashRecord<'_>) -> Line {
    let mut line = Line::new();
    let mut add = |part: fmt::Arguments<'_>| {
        let before = line.len();
        if line.write_fmt(part).is_err() {
            line.truncate(before);
        }
    };
    match crash.kind {
        CrashKind::PANIC => add(format_args!("panic")),
        CrashKind::WATCHDOG => add(format_args!("watchdog")),
        CrashKind::RESTART => add(format_args!("restart")),
        CrashKind(other) => add(format_args!("kind {other}")),
    }
    let uptime = Span(Duration::from_secs(crash.uptime.into()));
    add(format_args!(" after {uptime}"));
    if let Some((file, number)) = crash.location {
        add(format_args!(" at {file}:{number}"));
    }
    if let Some(task) = crash.task {
        add(format_args!(" in {task}"));
    }
    if let Some(message) = crash.message {
        add(format_args!(" '{}'", Plain(message)));
    }
    let build = u64::from_le_bytes(crash.build_id);
    add(format_args!(" v{}/{build:x}", crash.version));
    match crash.radio {
        None => {}
        Some(CrashRadio::Starting) => add(format_args!(" radio off")),
        Some(CrashRadio::Ready) => add(format_args!(" radio ok")),
        Some(CrashRadio::Recovering) => add(format_args!(" radio repairing")),
        Some(CrashRadio::Failed) => add(format_args!(" radio failed")),
    }
    add(format_args!(" start {}", crash.boots));
    for address in &crash.addresses {
        add(format_args!(" {address:x}"));
    }
    line
}

/// Keeps a message on one line.
struct Plain<'a>(&'a str);

impl fmt::Display for Plain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
            .chars()
            .try_for_each(|c| f.write_char(if c.is_control() { ' ' } else { c }))
    }
}

/// A time in its largest unit.
pub(crate) struct Span(pub Duration);

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seconds = self.0.as_micros() / 1_000_000;
        match seconds {
            0..120 => write!(f, "{seconds}s"),
            120..7200 => write!(f, "{}m", seconds / 60),
            7200..172_800 => write!(f, "{}h", seconds / 3600),
            _ => write!(f, "{}d", seconds / 86_400),
        }
    }
}
