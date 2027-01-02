//! What a store holds, the clock mark, and records about starts, crashes and events.

use amigo_core::event::RecordKey;
use amigo_core::{ClockMark, EpochSecs, IdentitySlot, TimeSource};
use amigo_radio::RadioState;
use heapless::Vec;

use super::super::decide::Read;
use super::{Coded, DecodeError, EncodeError, Form, HEADER_SIZE, Key, codes, field_size as size};
use crate::boot::Past;

// ---- Format ----

/// The arrangement of stores and keys. It rises if older firmware could not use them any more.
pub const LAYOUT: u8 = 1;

mod format_tag {
    pub const LAYOUT: u8 = 1;
    pub const KNOWN: u8 = 2;
}

pub(super) const FORMAT_SIZE: usize = HEADER_SIZE + size(1) + size(4);
pub(super) const FORMAT: Form = Form::new(1, 32, FORMAT_SIZE);

/// The kinds of record that a store has ever had. If one is missing and not among them, it was
/// never written. Otherwise it was lost.
///
/// Kinds of newer firmware stay in the set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KnownKinds(u32);

impl KnownKinds {
    pub const NONE: Self = Self(0);

    #[must_use]
    pub const fn with(self, key: Key) -> Self {
        Self(self.0 | Self::bit(key))
    }

    #[must_use]
    pub const fn without(self, key: Key) -> Self {
        Self(self.0 & !Self::bit(key))
    }

    #[must_use]
    pub const fn and(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, key: Key) -> bool {
        self.0 & Self::bit(key) != 0
    }

    /// All rows of a table share a bit, but the identities do not: most nodes have only one.
    const fn bit(key: Key) -> u32 {
        1 << match key {
            Key::Format => 0,
            Key::Core(key) => match key {
                RecordKey::Identity(IdentitySlot::Endpoint) => 1,
                RecordKey::Identity(IdentitySlot::Relay) => 2,
                RecordKey::Settings => 3,
                RecordKey::Access => 4,
                RecordKey::Regions => 5,
                RecordKey::Channels => 6,
                RecordKey::Signers => 7,
                RecordKey::ClockMark => 8,
                RecordKey::Client(_) => 9,
                RecordKey::Replay => 10,
                RecordKey::Contact(_) => 11,
                RecordKey::ContactMeta(_) => 12,
            },
            Key::Boot => 13,
            Key::Crash(_) => 14,
            Key::Event(_) => 15,
            Key::Reset => 16,
        }
    }
}

/// What a store holds. Write it last when a store is first filled. Then a cut before it cannot
/// leave a store that looks complete.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FormatRecord {
    pub known: KnownKinds,
}

pub fn encode_format<'b>(
    format: &FormatRecord,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    let FormatRecord { known } = format;
    FORMAT.encode(buffer, rev, |e| {
        e.put(format_tag::LAYOUT, LAYOUT)?;
        e.put(format_tag::KNOWN, known.0)
    })
}

/// A newer [`LAYOUT`] is [`Read::Failed`], like a newer record.
pub fn read_format(bytes: &[u8]) -> Read<FormatRecord> {
    FORMAT.read(bytes, |fields| {
        let layout = fields.need(format_tag::LAYOUT)?;
        if layout > LAYOUT {
            return Err(DecodeError::Newer { version: layout });
        }
        Ok(FormatRecord {
            known: KnownKinds(fields.need(format_tag::KNOWN)?),
        })
    })
}

// ---- Clock mark ----

codes! {
    TimeSource { Unknown = 0, Mesh = 1, Operator = 2, Network = 3, Gps = 4 }
}

mod clock_tag {
    pub const TIME: u8 = 1;
    pub const SOURCE: u8 = 2;
}

pub(super) const CLOCK_MARK_SIZE: usize = HEADER_SIZE + size(4) + size(1);
pub(super) const CLOCK_MARK: Form = Form::new(1, 32, CLOCK_MARK_SIZE);

pub fn encode_clock_mark(
    mark: ClockMark,
    rev: u32,
    buffer: &mut [u8],
) -> Result<&[u8], EncodeError> {
    let ClockMark { time, source } = mark;
    CLOCK_MARK.encode(buffer, rev, |e| {
        e.put(clock_tag::TIME, time.0)?;
        e.put(clock_tag::SOURCE, source.code())
    })
}

/// The time is good even if newer firmware had it from a source that is not known here.
pub fn read_clock_mark(bytes: &[u8]) -> Read<ClockMark> {
    CLOCK_MARK.read(bytes, |fields| {
        let source = fields.get(clock_tag::SOURCE)?;
        Ok(ClockMark {
            time: EpochSecs(fields.need(clock_tag::TIME)?),
            source: source.and_then(TimeSource::from_code).unwrap_or_default(),
        })
    })
}

// ---- Starts ----

mod boot_tag {
    pub const CRASHES: u8 = 1;
    pub const RADIO_REBOOTS: u8 = 2;
    pub const SAFE_MODE: u8 = 3;
    pub const IMAGE_CONFIRMED: u8 = 4;
    pub const CLEARED: u8 = 5;
}

pub(super) const BOOT_SIZE: usize = HEADER_SIZE + 4 * size(1) + size(4);
pub(super) const BOOT: Form = Form::new(1, 64, BOOT_SIZE);

/// What the next start needs to know, also after a power cut.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BootRecord {
    /// In a row, without a healthy time between them.
    pub crashes: u8,
    /// Restarts in a row because of the radio. They are not crashes.
    pub radio_reboots: u8,
    pub safe_mode: bool,
    /// Not used: the bootloader keeps whether the running firmware has proved itself.
    pub image_confirmed: bool,
    /// The operator has seen all crashes up to this revision. 0 if none.
    pub cleared: u32,
}

impl BootRecord {
    #[must_use]
    pub const fn past(&self) -> Past {
        Past {
            crashes: self.crashes,
            radio_reboots: self.radio_reboots,
            safe_mode: self.safe_mode,
        }
    }

    #[must_use]
    pub const fn with(self, past: Past) -> Self {
        let Past {
            crashes,
            radio_reboots,
            safe_mode,
        } = past;
        Self {
            crashes,
            radio_reboots,
            safe_mode,
            ..self
        }
    }
}

pub fn encode_boot<'b>(
    boot: &BootRecord,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    let BootRecord {
        crashes,
        radio_reboots,
        safe_mode,
        image_confirmed,
        cleared,
    } = *boot;
    BOOT.encode(buffer, rev, |e| {
        e.put(boot_tag::CRASHES, crashes)?;
        e.put(boot_tag::RADIO_REBOOTS, radio_reboots)?;
        e.put(boot_tag::SAFE_MODE, safe_mode)?;
        e.put(boot_tag::IMAGE_CONFIRMED, image_confirmed)?;
        if cleared != 0 {
            e.put(boot_tag::CLEARED, cleared)?;
        }
        Ok(())
    })
}

pub fn read_boot(bytes: &[u8]) -> Read<BootRecord> {
    BOOT.read(bytes, |fields| {
        Ok(BootRecord {
            crashes: fields.get(boot_tag::CRASHES)?.unwrap_or_default(),
            radio_reboots: fields.get(boot_tag::RADIO_REBOOTS)?.unwrap_or_default(),
            safe_mode: fields.get(boot_tag::SAFE_MODE)?.unwrap_or_default(),
            image_confirmed: fields.get(boot_tag::IMAGE_CONFIRMED)?.unwrap_or_default(),
            cleared: fields.get(boot_tag::CLEARED)?.unwrap_or_default(),
        })
    })
}

// ---- Factory reset ----

mod reset_tag {
    pub const KEEP_IDENTITIES: u8 = 1;
    pub const ERASED: u8 = 2;
}

pub(super) const RESET_SIZE: usize = HEADER_SIZE + 2 * size(1);
pub(super) const RESET: Form = Form::new(1, 64, RESET_SIZE);

/// A factory reset that has begun. If the power fails, the next start goes on with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResetRecord {
    pub keep_identities: bool,
    /// Everything is erased, and only the records of a new node are missing.
    pub erased: bool,
}

pub fn encode_reset(reset: ResetRecord, rev: u32, buffer: &mut [u8]) -> Result<&[u8], EncodeError> {
    let ResetRecord {
        keep_identities,
        erased,
    } = reset;
    RESET.encode(buffer, rev, |e| {
        e.put(reset_tag::KEEP_IDENTITIES, keep_identities)?;
        e.put(reset_tag::ERASED, erased)
    })
}

pub fn read_reset(bytes: &[u8]) -> Read<ResetRecord> {
    RESET.read(bytes, |fields| {
        Ok(ResetRecord {
            keep_identities: fields.need(reset_tag::KEEP_IDENTITIES)?,
            erased: fields.need(reset_tag::ERASED)?,
        })
    })
}

// ---- Crashes ----

mod crash_tag {
    pub const KIND: u8 = 1;
    pub const VERSION: u8 = 2;
    pub const BUILD_ID: u8 = 3;
    pub const UPTIME: u8 = 4;
    pub const BOOTS: u8 = 5;
    pub const FILE: u8 = 6;
    pub const LINE: u8 = 7;
    pub const ADDRESSES: u8 = 8;
    pub const TASK: u8 = 9;
    pub const RADIO: u8 = 10;
    pub const MESSAGE: u8 = 11;
}

/// Return addresses in a [`CrashRecord`].
pub const MAX_ADDRESSES: usize = 16;
const MAX_VERSION: usize = 16;
const MAX_FILE: usize = 32;
const MAX_TASK: usize = 16;
const MAX_MESSAGE: usize = 64;

pub(super) const CRASH_SIZE: usize = HEADER_SIZE
    + 2 * size(1)
    + size(MAX_VERSION)
    + size(8)
    + 3 * size(4)
    + size(MAX_FILE)
    + size(4 * MAX_ADDRESSES)
    + size(MAX_TASK)
    + size(MAX_MESSAGE);
pub(super) const CRASH: Form = Form::new(1, 256, CRASH_SIZE);

/// What went wrong. A kind of newer firmware keeps its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CrashKind(pub u8);

impl CrashKind {
    pub const PANIC: Self = Self(1);
    pub const WATCHDOG: Self = Self(2);
    /// A restart that nobody had asked for and that left no record.
    pub const RESTART: Self = Self(3);
}

/// What the radio was doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CrashRadio {
    Starting,
    Ready,
    Recovering,
    Failed,
}

codes! {
    CrashRadio { Starting = 0, Ready = 1, Recovering = 2, Failed = 3 }
}

impl From<RadioState> for CrashRadio {
    fn from(state: RadioState) -> Self {
        match state {
            RadioState::Starting => Self::Starting,
            RadioState::Ready { .. } => Self::Ready,
            RadioState::Recovering => Self::Recovering,
            RadioState::Failed => Self::Failed,
        }
    }
}

/// Why and where the node crashed. It must hold no keys, passwords or messages of users, because
/// it can be read over the mesh.
///
/// A text that is too long is cut. Of a file name, the end is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashRecord<'a> {
    pub kind: CrashKind,
    /// At most 16 bytes, as for `task`.
    pub version: &'a str,
    pub build_id: [u8; 8],
    /// In seconds.
    pub uptime: u32,
    /// Starts since the power was last off.
    pub boots: u32,
    /// File, at most 32 bytes, and line.
    pub location: Option<(&'a str, u32)>,
    pub addresses: Vec<u32, MAX_ADDRESSES>,
    /// The one that the watchdog waited for.
    pub task: Option<&'a str>,
    pub radio: Option<CrashRadio>,
    /// At most 64 bytes. Only a text that is fixed in the code, because one that was put
    /// together could hold anything.
    pub message: Option<&'a str>,
}

pub fn encode_crash<'b>(
    crash: &CrashRecord<'_>,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    let CrashRecord {
        kind,
        version,
        build_id,
        uptime,
        boots,
        location,
        addresses,
        task,
        radio,
        message,
    } = crash;
    CRASH.encode(buffer, rev, |e| {
        e.put(crash_tag::KIND, kind.0)?;
        e.put(crash_tag::VERSION, start_of(version, MAX_VERSION))?;
        e.put(crash_tag::BUILD_ID, *build_id)?;
        e.put(crash_tag::UPTIME, *uptime)?;
        e.put(crash_tag::BOOTS, *boots)?;
        if let Some((file, line)) = location {
            e.put(crash_tag::FILE, end_of(file, MAX_FILE))?;
            e.put(crash_tag::LINE, *line)?;
        }
        e.put_group(crash_tag::ADDRESSES, |e| {
            addresses
                .iter()
                .try_for_each(|address| e.append(&address.to_le_bytes()))
        })?;
        if let Some(task) = task {
            e.put(crash_tag::TASK, start_of(task, MAX_TASK))?;
        }
        if let Some(radio) = radio {
            e.put(crash_tag::RADIO, radio.code())?;
        }
        if let Some(message) = message {
            e.put(crash_tag::MESSAGE, start_of(message, MAX_MESSAGE))?;
        }
        Ok(())
    })
}

fn start_of(text: &str, max: usize) -> &str {
    text.get(..text.floor_char_boundary(max))
        .unwrap_or_default()
}

fn end_of(text: &str, max: usize) -> &str {
    let start = text.ceil_char_boundary(text.len().saturating_sub(max));
    text.get(start..).unwrap_or_default()
}

pub fn read_crash(bytes: &[u8]) -> Read<CrashRecord<'_>> {
    CRASH.read(bytes, |fields| {
        let bytes: &[u8] = fields.get(crash_tag::ADDRESSES)?.unwrap_or_default();
        let (words, []) = bytes.as_chunks() else {
            return Err(DecodeError::Corrupt);
        };
        let file = fields.get(crash_tag::FILE)?;
        let line = fields.get(crash_tag::LINE)?;
        let radio = fields.get(crash_tag::RADIO)?;
        Ok(CrashRecord {
            kind: CrashKind(fields.need(crash_tag::KIND)?),
            version: fields.get(crash_tag::VERSION)?.unwrap_or_default(),
            build_id: fields.get(crash_tag::BUILD_ID)?.unwrap_or_default(),
            uptime: fields.get(crash_tag::UPTIME)?.unwrap_or_default(),
            boots: fields.get(crash_tag::BOOTS)?.unwrap_or_default(),
            location: file.zip(line),
            addresses: words
                .iter()
                .take(MAX_ADDRESSES)
                .map(|word| u32::from_le_bytes(*word))
                .collect(),
            task: fields.get(crash_tag::TASK)?,
            radio: radio.and_then(CrashRadio::from_code),
            message: fields.get(crash_tag::MESSAGE)?,
        })
    })
}

// ---- Events ----

mod event_tag {
    pub const CODE: u8 = 1;
    pub const TIME: u8 = 2;
    pub const DETAIL: u8 = 3;
}

pub(super) const EVENT_SIZE: usize = HEADER_SIZE + size(2) + 2 * size(4);
pub(super) const EVENT: Form = Form::new(1, 64, EVENT_SIZE);

/// Something that the operator should know, in numbers. The text is made when it is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventRecord {
    /// What happened. A code of newer firmware is shown as a number.
    pub code: u16,
    pub time: EpochSecs,
    /// Its meaning depends on `code`.
    pub detail: u32,
}

pub fn encode_event<'b>(
    event: &EventRecord,
    rev: u32,
    buffer: &'b mut [u8],
) -> Result<&'b [u8], EncodeError> {
    let EventRecord { code, time, detail } = *event;
    EVENT.encode(buffer, rev, |e| {
        e.put(event_tag::CODE, code)?;
        e.put(event_tag::TIME, time.0)?;
        e.put(event_tag::DETAIL, detail)
    })
}

pub fn read_event(bytes: &[u8]) -> Read<EventRecord> {
    EVENT.read(bytes, |fields| {
        Ok(EventRecord {
            code: fields.need(event_tag::CODE)?,
            time: EpochSecs(fields.get(event_tag::TIME)?.unwrap_or_default()),
            detail: fields.get(event_tag::DETAIL)?.unwrap_or_default(),
        })
    })
}
