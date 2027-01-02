//! Lines for the operator, which wait here until the console prints them.

use core::cell::RefCell;
use core::fmt::{self, Write};

use amigo_core::config::{EndpointKind, StartKind};
use amigo_core::event::{Fate, Note, RecordKey};
use amigo_core::settings::UsbLog;
use amigo_core::{IdentitySlot, NodeConfig};
use amigo_proto::{Header, PublicKey, RouteType};
use amigo_radio::{Dbm, Instant};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;
use heapless::{Deque, String, Vec};

use super::editor::printable;
use crate::mesh_task::LogLine;
use crate::start::{Raw, StartReport};
use crate::storage::queue::StorageFault;

/// Bytes that can wait.
pub const LOG_SIZE: usize = 2048;
/// The longest line, in bytes. What is longer is cut.
pub const MAX_LOG_LINE: usize = 250;

pub(super) type Text = String<MAX_LOG_LINE>;

/// Tasks whose stack can be watched.
const STACKS: usize = 4;

/// The version of the lines for programs. They begin with `@` and this.
const FORMAT: u8 = 1;

struct Queue {
    /// Each line has its length in front.
    bytes: Deque<u8, LOG_SIZE>,
    /// Lines that had to go since the last one was taken.
    lost: u32,
    level: UsbLog,
    stacks: Vec<(&'static str, usize), STACKS>,
}

impl Queue {
    fn push(&mut self, line: &str) {
        let Ok(len) = u8::try_from(line.len()) else {
            return;
        };
        while self.bytes.capacity() - self.bytes.len() <= line.len() {
            self.drop_oldest();
            self.lost = self.lost.saturating_add(1);
        }
        for byte in core::iter::once(len).chain(line.bytes()) {
            // Cannot fail: there is room.
            let _ = self.bytes.push_back(byte);
        }
    }

    fn drop_oldest(&mut self) {
        for _ in 0..self.bytes.pop_front().unwrap_or_default() {
            self.bytes.pop_front();
        }
    }

    fn pop(&mut self) -> Option<Text> {
        let mut text = Text::new();
        if self.lost > 0 {
            let lost = core::mem::take(&mut self.lost);
            let _ = write!(text, "[{lost} log lines lost]");
            return Some(text);
        }
        let len = self.bytes.pop_front()?;
        let mut line = [0; MAX_LOG_LINE];
        let line = line.get_mut(..usize::from(len))?;
        line.fill_with(|| self.bytes.pop_front().unwrap_or_default());
        let _ = text.push_str(str::from_utf8(line).unwrap_or_default());
        Some(text)
    }
}

/// The log on USB. It belongs in a static, because the node writes to it and the console reads
/// it. If nobody reads it, the oldest lines are lost.
///
/// It never holds a password, a private key, or what a message says.
pub struct Log {
    config: NodeConfig,
    queue: Mutex<Raw, RefCell<Queue>>,
    added: Signal<Raw, ()>,
}

/// The fields of [`LogLine::Status`].
#[derive(Clone, Copy, Debug, Default)]
struct StatusLine {
    battery_millivolts: Option<u16>,
    noise_floor: Option<Dbm>,
    radio_faults: u32,
    radio_resets: u32,
    storage_fault: Option<StorageFault>,
    records_given_up: u32,
}

impl Log {
    /// `config` is that of the node.
    #[must_use]
    pub const fn new(config: NodeConfig) -> Self {
        Self {
            config,
            queue: Mutex::new(RefCell::new(Queue {
                bytes: Deque::new(),
                lost: 0,
                level: UsbLog::Warnings,
                stacks: Vec::new(),
            })),
            added: Signal::new(),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Queue) -> R) -> R {
        self.queue.lock(|queue| f(&mut queue.borrow_mut()))
    }

    /// What is logged from now on, as in the setting `usb.log`, which the node passes on. It begins
    /// with warnings.
    pub fn set_level(&self, level: UsbLog) {
        self.with(|queue| queue.level = level);
    }

    /// How many bytes of a task's stack were never used, for the line about the state of the node.
    /// Only the program can know it. Of more than 4 tasks, the first 4 count.
    pub fn set_free_stack(&self, task: &'static str, bytes: usize) {
        self.with(|queue| {
            let mut stacks = queue.stacks.iter_mut();
            if let Some(stack) = stacks.find(|stack| stack.0 == task) {
                stack.1 = bytes;
            } else {
                let _ = queue.stacks.push((task, bytes));
            }
        });
    }

    fn shows(&self, level: UsbLog) -> bool {
        let rank = |level| match level {
            UsbLog::Warnings => 0,
            UsbLog::Info => 1,
            UsbLog::Packets => 2,
        };
        self.with(|queue| rank(level) <= rank(queue.level))
    }

    /// The text is made before the lock is taken, which stops interrupts.
    fn push(&self, text: fmt::Arguments<'_>) {
        struct Clean(Text);

        impl Write for Clean {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                let mut chars = text.chars().map(printable);
                chars.try_for_each(|c| self.0.push(c).map_err(|_| fmt::Error))
            }
        }

        let mut line = Clean(Text::new());
        // What does not fit is cut.
        let _ = line.write_fmt(text);
        self.with(|queue| queue.push(&line.0));
        self.added.signal(());
    }

    fn say(&self, now: Instant, level: UsbLog, text: fmt::Arguments<'_>) {
        if !self.shows(level) {
            return;
        }
        let at = now.as_micros() / 1000;
        let kind = match level {
            UsbLog::Warnings => "warning: ",
            _ => "",
        };
        self.push(format_args!(
            "[{}.{:03}] {kind}{text}",
            at / 1000,
            at % 1000
        ));
    }

    /// For programs: always `@1`, the uptime in milliseconds, and then `name=value`.
    fn record(&self, now: Instant, fields: fmt::Arguments<'_>) {
        let at = now.as_micros() / 1000;
        self.push(format_args!("@{FORMAT} {at} {fields}"));
    }

    /// Something that the node has to say. Returns at once, whatever the host does.
    pub fn add(&self, now: Instant, line: &LogLine<'_>) {
        use UsbLog::{Info, Warnings};

        match *line {
            LogLine::Started(report) => self.started(now, report),
            LogLine::Note(note) => self.note(now, &note),
            LogLine::RadioGaveUp { reboot } => self.say(
                now,
                Warnings,
                format_args!(
                    "the radio has failed, {}",
                    if reboot {
                        "restarting"
                    } else {
                        "and restarting did not help"
                    }
                ),
            ),
            LogLine::StorageFault(Some(fault)) => self.say(
                now,
                Warnings,
                format_args!(
                    "{}",
                    match fault {
                        StorageFault::OneCopy => "some records are saved only once",
                        StorageFault::NoSaves => "nothing can be saved",
                    }
                ),
            ),
            LogLine::StorageFault(None) => {
                self.say(now, Warnings, format_args!("saving works again"));
            }
            LogLine::RecordsGivenUp(count) => {
                self.say(
                    now,
                    Warnings,
                    format_args!("{count} records were not saved"),
                );
            }
            LogLine::ActionsLost(count) => {
                self.say(
                    now,
                    Warnings,
                    format_args!("internal fault: {count} actions lost"),
                );
            }
            LogLine::FactoryReset(Ok(())) => {
                self.say(now, Warnings, format_args!("everything was erased"));
            }
            LogLine::FactoryReset(Err(error)) => {
                self.say(now, Warnings, format_args!("factory reset: {error}"));
            }
            LogLine::Restarting(reason) => {
                self.say(now, Info, format_args!("restarting: {reason:?}"));
            }
            LogLine::PoweringOff => self.say(now, Info, format_args!("powering off")),
            LogLine::Level(level) => self.set_level(level),
            // Each line of this kind begins with the time since the start.
            LogLine::Status {
                uptime: _,
                battery_millivolts,
                noise_floor,
                radio_faults,
                radio_resets,
                storage_fault,
                records_given_up,
            } => self.status(
                now,
                &StatusLine {
                    battery_millivolts,
                    noise_floor,
                    radio_faults,
                    radio_resets,
                    storage_fault,
                    records_given_up,
                },
            ),
        }
    }

    fn started(&self, now: Instant, report: &StartReport) {
        let storage = &report.storage;
        for (slot, key) in [IdentitySlot::Endpoint, IdentitySlot::Relay]
            .into_iter()
            .zip(&report.public_keys)
        {
            if let Some(key) = key {
                self.identity(slot, key);
            }
        }
        // At every level, and always in the same form.
        self.record(
            now,
            format_args!(
                "event=start version={} build={} reason={} crashes_in_a_row={} radio_restarts_in_a_row={} safe={}",
                Value(self.config.version),
                Value(self.config.build_date),
                match report.kind {
                    StartKind::PowerOn => "power",
                    StartKind::Reboot => "restart",
                    StartKind::RadioReboot => "radio",
                    StartKind::Crash => "crash",
                    StartKind::Wake => "wake",
                    _ => "other",
                },
                storage.starts.crashes,
                storage.starts.radio_reboots,
                yes_no(storage.safe_mode),
            ),
        );

        let warn = |is_so: bool, text: &str| {
            if is_so {
                self.say(now, UsbLog::Warnings, format_args!("{text}"));
            }
        };
        warn(storage.safe_mode, "safe mode: saved data cannot be read");
        warn(storage.reset_failed, "the factory reset is not complete");
        warn(storage.unsaved, "something could not be saved");
        warn(storage.contacts_failed, "the contacts cannot be read");
        warn(storage.diagnostics_failed, "the crash log cannot be read");
        warn(!report.random, "no random numbers, so nothing is sent");
        warn(!report.has_keys, "no identity, so nothing is sent");
        for (record, _) in &storage.lost {
            let record = Record(*record);
            self.say(now, UsbLog::Warnings, format_args!("lost: {record}"));
        }
        let left_out = &report.left_out;
        for (count, what) in [
            (usize::from(storage.contacts_lost), "contacts were damaged"),
            (usize::from(storage.refused), "settings were refused"),
            (usize::from(storage.without_row), "saved rows have no place"),
            (left_out.contacts, "contacts of the program have no place"),
            (left_out.channels, "channels of the program have no place"),
            (left_out.signers, "signers of the program have no place"),
        ] {
            if count > 0 {
                self.say(now, UsbLog::Warnings, format_args!("{count} {what}"));
            }
        }
        let repaired = storage.repaired.iter().copied().map(u32::from).sum::<u32>();
        if repaired > 0 {
            self.say(
                now,
                UsbLog::Info,
                format_args!("{repaired} records were repaired"),
            );
        }
    }

    fn note(&self, now: Instant, note: &Note) {
        use UsbLog::{Info, Packets, Warnings};

        match *note {
            Note::Packet {
                hash,
                header,
                hops,
                snr,
                rssi,
                airtime,
                fate,
            } => {
                if !self.shows(Packets) {
                    return;
                }
                let (event, reason) = match fate {
                    Fate::Heard => ("heard", None),
                    Fate::Relayed => ("relayed", None),
                    Fate::Dropped(reason) => ("dropped", Some(reason)),
                    Fate::Sent => ("sent", None),
                };
                self.record(
                    now,
                    format_args!(
                        "event={event} hash={} {} hops={hops}{}{} airtime_ms={}{}",
                        Hex(&hash.0),
                        Kind(header),
                        Field(" snr=", snr.map(|snr| Quarters(snr.0))),
                        Field(" rssi=", rssi.map(|rssi| Quarters(rssi.0))),
                        airtime.as_millis(),
                        Field(" reason=", reason.map(Name)),
                    ),
                );
            }
            Note::Damaged { airtime } if self.shows(Packets) => {
                let airtime = airtime.as_millis();
                self.record(now, format_args!("event=damaged airtime_ms={airtime}"));
            }
            Note::Damaged { .. } => {}
            Note::TrialBegan(kind) => self.say(now, Info, format_args!("trial of {kind:?} began")),
            Note::TrialKept(kind) => self.say(now, Info, format_args!("trial of {kind:?} kept")),
            Note::TrialReverted { kind, why } => self.say(
                now,
                Warnings,
                format_args!("trial of {kind:?} ended with the old value: {why:?}"),
            ),
            Note::SaveFailed(record) => {
                let record = Record(record);
                self.say(now, Warnings, format_args!("not saved: {record}"));
            }
            Note::SignersLost => {
                self.say(now, Warnings, format_args!("the list of signers was lost"));
            }
            Note::ContactsFull => self.say(now, Warnings, format_args!("no room for a contact")),
            Note::ClientsFull => self.say(now, Warnings, format_args!("no room for a client")),
            Note::TelemetryFull => {
                self.say(now, Warnings, format_args!("no room for a telemetry value"));
            }
            Note::SensorSettingsFull => {
                self.say(now, Warnings, format_args!("no room for a sensor setting"));
            }
            Note::KeysClash => self.say(
                now,
                Warnings,
                format_args!("both identities start with the same byte, so only one is used"),
            ),
        }
    }

    /// As MeshCore's repeater prints it.
    fn identity(&self, slot: IdentitySlot, key: &PublicKey) {
        let role = match (slot, self.config.profile.endpoint()) {
            (IdentitySlot::Relay, _) => "Repeater",
            (IdentitySlot::Endpoint, Some(EndpointKind::Sensor)) => "Sensor",
            (IdentitySlot::Endpoint, _) => "Companion",
        };
        self.push(format_args!("{role} ID: {}", Hex(&key.0)));
    }

    /// Only logged at the level [`UsbLog::Packets`].
    fn status(&self, now: Instant, status: &StatusLine) {
        if !self.shows(UsbLog::Packets) {
            return;
        }
        let stacks = self.with(|queue| queue.stacks.clone());
        self.record(
            now,
            format_args!(
                "event=status{}{} radio_faults={} radio_resets={} storage={} records_given_up={}{}",
                Field(" battery_mv=", status.battery_millivolts),
                Field(
                    " noise_floor=",
                    status.noise_floor.map(|noise| Quarters(noise.0))
                ),
                status.radio_faults,
                status.radio_resets,
                match status.storage_fault {
                    None => "ok",
                    Some(StorageFault::OneCopy) => "one_copy",
                    Some(StorageFault::NoSaves) => "no_saves",
                },
                status.records_given_up,
                FreeStacks(&stacks),
            ),
        );
    }

    pub(super) fn try_next(&self) -> Option<Text> {
        self.with(Queue::pop)
    }

    /// The next line. May be dropped at any time.
    pub(super) async fn next(&self) -> Text {
        loop {
            if let Some(line) = self.try_next() {
                return line;
            }
            self.added.wait().await;
        }
    }
}

const fn yes_no(yes: bool) -> &'static str {
    if yes { "yes" } else { "no" }
}

/// A value for programs, so without spaces.
struct Value<'a>(&'a str);

impl fmt::Display for Value<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut chars = self.0.chars();
        chars.try_for_each(|c| f.write_char(if c.is_whitespace() { '_' } else { c }))
    }
}

/// A name and a value, or nothing at all.
struct Field<T>(&'static str, Option<T>);

impl<T: fmt::Display> fmt::Display for Field<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.1 {
            Some(value) => write!(f, "{}{value}", self.0),
            None => Ok(()),
        }
    }
}

/// One field for each, such as ` free_stack_mesh=22576`.
struct FreeStacks<'a>(&'a [(&'static str, usize)]);

impl fmt::Display for FreeStacks<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut stacks = self.0.iter();
        stacks.try_for_each(|(task, bytes)| write!(f, " free_stack_{}={bytes}", Value(task)))
    }
}

struct Hex<'a>(&'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02X}"))
    }
}

/// A number of quarters, such as -3.25.
struct Quarters(i16);

impl fmt::Display for Quarters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.2}", f32::from(self.0) / 4.0)
    }
}

/// The name of a value without contents.
struct Name<T>(T);

impl<T: fmt::Debug> fmt::Display for Name<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Type and route of a packet, from its first byte.
struct Kind(u8);

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Ok(Header {
            route,
            payload_type,
        }) = Header::parse(self.0)
        else {
            return f.write_str("type=unknown route=unknown");
        };
        let route = match route {
            RouteType::Flood | RouteType::TransportFlood => "flood",
            RouteType::Direct | RouteType::TransportDirect => "direct",
        };
        write!(f, "type={payload_type:?} route={route}")
    }
}

struct Record(RecordKey);

impl fmt::Display for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            RecordKey::Identity(IdentitySlot::Endpoint) => "identity of the endpoint",
            RecordKey::Identity(IdentitySlot::Relay) => "identity of the relay",
            RecordKey::Settings => "settings",
            RecordKey::Access => "passwords and access",
            RecordKey::Regions => "regions",
            RecordKey::Channels => "channels",
            RecordKey::Signers => "signers",
            RecordKey::ClockMark => "clock",
            RecordKey::Client(_) => "a client",
            RecordKey::Replay => "times of the clients",
            RecordKey::Contact(_) | RecordKey::ContactMeta(_) => "a contact",
        })
    }
}
