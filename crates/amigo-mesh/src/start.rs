//! Starts a node.
//!
//! [`start`] loads and repairs what was saved, creates the identities of a new node, and returns
//! the parts to run: the [`RadioRunner`], the [`MeshRunner`], the [`ConsolePort`], and the handle
//! for applications. If storage cannot be read it returns a [`SafeNode`], which has no such
//! handle.
//!
//! On the chip, the radio runner belongs on an interrupt executor, and the mesh runner in a thread
//! of its own above the one of the applications. A calculation with keys may take many
//! milliseconds, and an application may take as long as it likes.

use core::cell::RefCell;
use core::future::{Future, pending};
use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering};

use amigo_core::config::StartKind;
use amigo_core::core::{Core, LeftOut};
use amigo_core::event::{BoardState, CommandReply, RebootReason};
use amigo_core::{BootState, CoreResources, NodeConfig, ReplyText, ShortStr, TxToken};
use amigo_proto::PublicKey;
use amigo_radio::{Duration, Instant, Radio, RadioState};
use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::Mutex;
pub use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex as Raw;
use embassy_sync::signal::Signal;
use heapless::{Deque, String, Vec};
use rand_chacha::rand_core::SeedableRng;

use crate::gate::{RadioGate, Supply};
use crate::handle::KvRequests;
use crate::kv_store::{self, AfterSaves};
use crate::mesh_task::{Apps, LogLine, MeshTask, NoApps, Parts, run_with_storage};
use crate::radio_task::{RadioPort, RadioTask, RunnerSide, Time};
use crate::rng::{ChaCha20Rng, NoNoise};
use crate::storage::driver::FlashDriver;
use crate::storage::flash::{BadRange, FlashArbiter, Partition};
use crate::storage::layout::Layout;
use crate::storage::probe::RETRY_PAUSE;
use crate::storage::record::assert_tables_fit;
use crate::storage::saver::{Conditions, Partitions, Report as StorageReport, Saver, Started};
use crate::watchdog::{AppBeat, Beats};

// ---- The console ----

/// The longest command line, in bytes.
pub const MAX_LINE: usize = 159;
/// Replies that wait for the console. Of more, the oldest is lost.
pub const REPLY_QUEUE: usize = 4;

type Line = String<MAX_LINE>;

/// The command is longer than [`MAX_LINE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineTooLong;

impl core::fmt::Display for LineTooLong {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("line too long")
    }
}

impl core::error::Error for LineTooLong {}

/// A reply, or a part of a long one. It may hold a password, so `Debug` shows only its length.
#[derive(Clone, Debug)]
pub struct ConsoleReply {
    text: ShortStr<{ ReplyText::MAX }>,
    framed: bool,
    more: bool,
}

impl ConsoleReply {
    #[must_use]
    pub fn text(&self) -> &str {
        self.text.as_str()
    }

    /// Print `  -> ` in front, as MeshCore's console does.
    #[must_use]
    pub const fn is_framed(&self) -> bool {
        self.framed
    }

    /// Another part follows.
    #[must_use]
    pub const fn has_more(&self) -> bool {
        self.more
    }
}

struct Exchange {
    line: Option<Line>,
    replies: Deque<ConsoleReply, REPLY_QUEUE>,
    /// The console has taken a reply that has more.
    more: bool,
}

/// What the console and the mesh task share.
pub struct ConsoleCell {
    exchange: Mutex<Raw, RefCell<Exchange>>,
    for_loop: Signal<Raw, ()>,
    for_console: Signal<Raw, ()>,
}

impl Default for ConsoleCell {
    fn default() -> Self {
        Self::new()
    }
}

impl ConsoleCell {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            exchange: Mutex::new(RefCell::new(Exchange {
                line: None,
                replies: Deque::new(),
                more: false,
            })),
            for_loop: Signal::new(),
            for_console: Signal::new(),
        }
    }

    /// The console's side. There must be only one.
    pub fn port(&mut self) -> (&Self, ConsolePort<'_>) {
        *self = Self::new();
        (self, ConsolePort { cell: self })
    }

    fn with<R>(&self, f: impl FnOnce(&mut Exchange) -> R) -> R {
        self.exchange.lock(|exchange| f(&mut exchange.borrow_mut()))
    }

    /// Waits until the console has done something.
    pub(crate) async fn called(&self) {
        self.for_loop.wait().await;
    }

    pub(crate) fn take_line(&self) -> Option<Line> {
        let line = self.with(|exchange| exchange.line.take());
        if line.is_some() {
            self.for_console.signal(());
        }
        line
    }

    pub(crate) fn take_more(&self) -> bool {
        self.with(|exchange| core::mem::take(&mut exchange.more))
    }

    pub(crate) fn put_reply(&self, reply: &CommandReply<'_>) {
        let Some(text) = ShortStr::new(reply.text) else {
            return;
        };
        let reply = ConsoleReply {
            text,
            framed: reply.framed,
            more: reply.more,
        };
        self.with(|exchange| {
            if exchange.replies.is_full()
                && let Some(lost) = exchange.replies.pop_front()
            {
                // The core must not wait for somebody to read it.
                exchange.more |= lost.more;
            }
            // Cannot fail: there is room.
            let _ = exchange.replies.push_back(reply);
        });
        self.for_console.signal(());
    }
}

/// Commands over USB, and their replies. Nothing else of the node can be reached through it. It
/// works in every mode, also if the radio has failed.
pub struct ConsolePort<'a> {
    cell: &'a ConsoleCell,
}

impl ConsolePort<'_> {
    /// Hands over a line, without its end. Waits only until the mesh task has taken the line
    /// before. A line without an answer gets no reply.
    ///
    /// If this is dropped before it ends, the line is not handed over.
    ///
    /// # Errors
    ///
    /// If it is longer than [`MAX_LINE`].
    pub async fn command(&mut self, line: &str) -> Result<(), LineTooLong> {
        let line = Line::try_from(line).map_err(|_| LineTooLong)?;
        while self.cell.with(|exchange| exchange.line.is_some()) {
            self.cell.for_console.wait().await;
        }
        self.cell.with(|exchange| exchange.line = Some(line));
        self.cell.for_loop.signal(());
        Ok(())
    }

    /// The next reply. May be dropped at any time.
    pub async fn next_reply(&mut self) -> ConsoleReply {
        loop {
            let reply = self.cell.with(|exchange| {
                let reply = exchange.replies.pop_front()?;
                exchange.more |= reply.more;
                Some(reply)
            });
            if let Some(reply) = reply {
                self.cell.for_loop.signal(());
                return reply;
            }
            self.cell.for_console.wait().await;
        }
    }
}

// ---- The board ----

/// What only the board can measure. Its code writes it here, and the node reads it.
pub struct BoardCell {
    state: Mutex<Raw, RefCell<BoardState>>,
    supply: Supply,
    image_confirmed: AtomicBool,
}

impl Default for BoardCell {
    fn default() -> Self {
        Self::new()
    }
}

impl BoardCell {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(RefCell::new(BoardState {
                battery_millivolts: None,
                chip_temperature: None,
                usb: None,
                solar_charging: None,
                external_power: false,
                charging: false,
                radio_faults: 0,
                radio_resets: 0,
                storage_fault: false,
            })),
            supply: Supply::new(),
            image_confirmed: AtomicBool::new(false),
        }
    }

    /// The node sees it within a second. It fills in the faults of the radio and the storage
    /// itself.
    pub fn set_state(&self, state: BoardState) {
        self.state.lock(|cell| *cell.borrow_mut() = state);
    }

    pub(crate) fn state(&self) -> BoardState {
        self.state.lock(|cell| *cell.borrow())
    }

    pub const fn supply(&self) -> &Supply {
        &self.supply
    }

    /// To be called when the running firmware has been marked as valid, if [`Setup`] said that it
    /// was not. From then on, within a second, the radio can be changed over the mesh. Before,
    /// that is refused, because the change needs a restart, which would undo the update.
    pub fn confirm_image(&self) {
        self.image_confirmed.store(true, Ordering::Release);
    }

    /// True once after each call of [`confirm_image`](Self::confirm_image).
    pub(crate) fn take_confirmed(&self) -> bool {
        self.image_confirmed.swap(false, Ordering::AcqRel)
    }
}

// ---- What survives a restart ----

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

/// What is kept in memory that survives a restart, but not a power cut.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kept {
    /// Restarts in a row because of the radio.
    pub radio_reboots: u8,
    /// Written just before a restart that was meant to happen.
    pub planned: Option<RebootReason>,
}

impl Kept {
    /// Size in memory, in words.
    pub const WORDS: usize = 3;
    const MAGIC: u32 = 0x414D_4B31;

    #[must_use]
    pub fn encode(self) -> [u32; Self::WORDS] {
        let planned = match self.planned {
            None => 0,
            Some(RebootReason::Command) => 1,
            Some(RebootReason::Radio) => 2,
            Some(RebootReason::Settings) => 3,
            Some(RebootReason::ImageCheck) => 4,
        };
        let value = u32::from_le_bytes([self.radio_reboots, planned, 0, 0]);
        [Self::MAGIC, value, Self::check(value)]
    }

    /// After a power cut the memory holds anything. Then this is the default.
    #[must_use]
    pub fn decode(words: [u32; Self::WORDS]) -> Self {
        let [magic, value, check] = words;
        if magic != Self::MAGIC || check != Self::check(value) {
            return Self::default();
        }
        let [radio_reboots, planned, ..] = value.to_le_bytes();
        Self {
            radio_reboots: radio_reboots.min(MAX_RADIO_REBOOTS),
            planned: match planned {
                1 => Some(RebootReason::Command),
                2 => Some(RebootReason::Radio),
                3 => Some(RebootReason::Settings),
                4 => Some(RebootReason::ImageCheck),
                _ => None,
            },
        }
    }

    /// After a panic. A restart that was planned before it, and whose mark no start has used up
    /// yet, must not hide the crash.
    #[must_use]
    pub const fn crashed(self) -> Self {
        Self {
            planned: None,
            ..self
        }
    }

    fn check(value: u32) -> u32 {
        const CRC: crc::Crc<u32, crc::NoTable> = crc::Crc::<u32, _>::new(&crc::CRC_32_ISO_HDLC);
        let mut digest = CRC.digest();
        digest.update(&Self::MAGIC.to_le_bytes());
        digest.update(&value.to_le_bytes());
        digest.finalize()
    }
}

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

/// Why the node has started.
#[must_use]
pub const fn start_kind(cause: ResetCause, planned: Option<RebootReason>) -> StartKind {
    match (cause, planned) {
        (ResetCause::DeepSleep, _) => StartKind::Wake,
        (ResetCause::PowerOn, _) => StartKind::PowerOn,
        (_, Some(RebootReason::Radio)) => StartKind::RadioReboot,
        (_, Some(_)) | (ResetCause::Usb, None) => StartKind::Reboot,
        (ResetCause::Software | ResetCause::Watchdog, None) => StartKind::Crash,
    }
}

/// What a node needs from its chip, besides radio, flash and clock. Nothing here may wait, but
/// for [`pause`](Self::pause).
pub trait Platform {
    fn reset_cause(&self) -> ResetCause;

    /// What was kept over the restart.
    fn kept(&self) -> Kept;

    fn keep(&mut self, kept: Kept);

    /// The watchdog must run already, with [`TIMEOUT`](crate::watchdog::TIMEOUT).
    fn feed_watchdog(&mut self);

    /// Waits without giving anything else a turn. Only used while the node starts.
    fn pause(&mut self, time: Duration);

    /// Restarts the chip. In a test it may return, and then the node does nothing more.
    fn restart(&mut self);

    /// The same for going off.
    fn power_off(&mut self);

    fn log(&mut self, now: Instant, line: LogLine<'_>);
}

// ---- Starting ----

/// The parts of a radio that can still be moved to the task that uses it.
///
/// A driver that waits for interrupts belongs to the executor on which it was made. So
/// [`RadioRunner::run`] makes it.
pub trait IntoRadio {
    type Radio: Radio;

    fn into_radio(self) -> Self::Radio;
}

/// The interface for applications, before the node has started.
pub trait Interface {
    /// What applications get. There is none in safe mode.
    type Handle;
    /// The side of the mesh task.
    type Apps;

    /// What applications ask of their store of values. `None` if they have none.
    fn kv_requests(&self) -> Option<KvRequests> {
        None
    }

    /// `start` is why the node started, as in [`StartReport::kind`].
    fn split(self, start: StartKind, board: &'static BoardCell) -> (Self::Handle, Self::Apps);
}

/// For a node without applications.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoInterface;

impl Interface for NoInterface {
    type Handle = ();
    type Apps = NoApps;

    fn split(self, _: StartKind, _: &'static BoardCell) -> ((), NoApps) {
        ((), NoApps)
    }
}

/// The flash, seen by one store of the node.
pub type StorePart<D> = Partition<'static, Raw, D, RadioGate<'static, Raw, TxToken>>;
type NodeSaver<D, const CONTACTS: usize, const CONTACT_KEYS: usize> =
    Saver<Raw, StorePart<D>, CONTACTS, CONTACT_KEYS>;

/// All memory of a node. It belongs in a static. `CONTACT_KEYS` must be twice `CONTACTS`, and
/// the others are those of [`CoreResources`].
pub struct Resources<
    D: FlashDriver + 'static,
    const CONTACTS: usize = 200,
    const CONTACT_KEYS: usize = 400,
    const CLIENTS: usize = 32,
    const SEEN: usize = 512,
    const TX: usize = 16,
    const RX: usize = 8,
    const INBOX: usize = 4,
    const NEIGHBOURS: usize = 50,
    const REGIONS: usize = 32,
    const CHANNELS: usize = 16,
    const SENT: usize = 64,
> {
    core:
        CoreResources<CONTACTS, CLIENTS, SEEN, TX, RX, INBOX, NEIGHBOURS, REGIONS, CHANNELS, SENT>,
    port: RadioPort<Raw, TxToken>,
    console: ConsoleCell,
    board: BoardCell,
    beats: Beats,
    flash: Option<FlashArbiter<Raw, D, RadioGate<'static, Raw, TxToken>>>,
    saver: Option<NodeSaver<D, CONTACTS, CONTACT_KEYS>>,
    logic: Option<Core<'static>>,
    loading: LoadingSpace,
}

impl<
    D: FlashDriver + 'static,
    const CONTACTS: usize,
    const CONTACT_KEYS: usize,
    const CLIENTS: usize,
    const SEEN: usize,
    const TX: usize,
    const RX: usize,
    const INBOX: usize,
    const NEIGHBOURS: usize,
    const REGIONS: usize,
    const CHANNELS: usize,
    const SENT: usize,
>
    Resources<
        D,
        CONTACTS,
        CONTACT_KEYS,
        CLIENTS,
        SEEN,
        TX,
        RX,
        INBOX,
        NEIGHBOURS,
        REGIONS,
        CHANNELS,
        SENT,
    >
{
    #[must_use]
    pub const fn new() -> Self {
        const {
            assert!(
                CONTACT_KEYS == 2 * CONTACTS,
                "CONTACT_KEYS must be twice CONTACTS"
            );
        }
        Self {
            core: CoreResources::new(),
            port: RadioPort::new(),
            console: ConsoleCell::new(),
            board: BoardCell::new(),
            beats: Beats::new(),
            flash: None,
            saver: None,
            logic: None,
            loading: LoadingSpace::new(),
        }
    }
}

impl<
    D: FlashDriver + 'static,
    const CONTACTS: usize,
    const CONTACT_KEYS: usize,
    const CLIENTS: usize,
    const SEEN: usize,
    const TX: usize,
    const RX: usize,
    const INBOX: usize,
    const NEIGHBOURS: usize,
    const REGIONS: usize,
    const CHANNELS: usize,
    const SENT: usize,
> Default
    for Resources<
        D,
        CONTACTS,
        CONTACT_KEYS,
        CLIENTS,
        SEEN,
        TX,
        RX,
        INBOX,
        NEIGHBOURS,
        REGIONS,
        CHANNELS,
        SENT,
    >
{
    fn default() -> Self {
        Self::new()
    }
}

/// What a node is started with.
pub struct Setup<R, D, T, P, I> {
    pub radio: R,
    /// The power and the signal strength of this board have been measured.
    pub calibrated: bool,
    pub flash: D,
    /// Where the stores are. See [`store_ranges`].
    pub stores: Partitions<Range<u32>>,
    /// Where the applications' values are: the `kv` partition. It must not be in `stores`. A
    /// factory reset erases it too.
    pub key_value: Range<u32>,
    /// From [`seed`](crate::rng::seed). Without noise the node creates no keys and sends nothing.
    pub rng: Result<ChaCha20Rng, NoNoise>,
    pub time: T,
    pub platform: P,
    pub interface: I,
    /// The running firmware has proved itself. While it is false, no change of the radio is
    /// accepted from the mesh. See [`BoardCell::confirm_image`].
    pub image_confirmed: bool,
    pub config: NodeConfig,
}

/// The stores of the node in this partition table, without [`Setup::key_value`].
#[must_use]
pub fn store_ranges(layout: &Layout) -> Partitions<Range<u32>> {
    Partitions {
        core_a: layout.core_a.range(),
        core_b: layout.core_b.range(),
        last_known_good: layout.last_known_good.range(),
        contacts: layout.contacts.range(),
        diagnostics: layout.diagnostics.range(),
        others: [layout.outbox.range()].into_iter().collect(),
    }
}

/// What was found at the start. Each thing that is not ordinary is for the operator to see.
#[derive(Clone, Debug)]
pub struct StartReport {
    pub kind: StartKind,
    pub storage: StorageReport,
    /// What [`NodeConfig`] has too much of.
    pub left_out: LeftOut,
    /// Without random numbers, the node has no new keys and sends nothing.
    pub random: bool,
    /// Without any identity, it sends nothing.
    pub has_keys: bool,
    /// By [`IdentitySlot`](amigo_core::IdentitySlot): endpoint, relay. Also in safe mode, if the
    /// keys could be read.
    pub public_keys: [Option<PublicKey>; 2],
}

/// A node that is ready to run.
pub enum Boot<
    H,
    R,
    A,
    D: FlashDriver + 'static,
    T,
    P,
    const CONTACTS: usize,
    const CONTACT_KEYS: usize,
> {
    Normal(Node<H, R, A, D, T, P, CONTACTS, CONTACT_KEYS>),
    /// Storage could not be read. The mesh and the console work as far as possible, and
    /// applications do not run.
    Safe(SafeNode<R, A, D, T, P, CONTACTS, CONTACT_KEYS>),
}

pub struct Node<
    H,
    R,
    A,
    D: FlashDriver + 'static,
    T,
    P,
    const CONTACTS: usize,
    const CONTACT_KEYS: usize,
> {
    mesh: H,
    common: SafeNode<R, A, D, T, P, CONTACTS, CONTACT_KEYS>,
}

impl<H, R, A, D: FlashDriver, T, P, const CONTACTS: usize, const CONTACT_KEYS: usize>
    Node<H, R, A, D, T, P, CONTACTS, CONTACT_KEYS>
{
    pub const fn report(&self) -> &StartReport {
        &self.common.report
    }

    pub const fn board(&self) -> &'static BoardCell {
        self.common.board
    }

    /// For a part of the application without which the node should restart. `None` if there are
    /// 32 already.
    pub fn add_beat(&self) -> Option<AppBeat<'static>> {
        self.common.beats.add()
    }

    /// The handle for applications, the console, and what has to run.
    #[allow(clippy::type_complexity, reason = "four parts with their own types")]
    pub fn split(
        self,
    ) -> (
        H,
        ConsolePort<'static>,
        RadioRunner<R, T>,
        MeshRunner<A, D, T, P, CONTACTS, CONTACT_KEYS>,
    ) {
        let (console, radio, mesh) = self.common.split();
        (self.mesh, console, radio, mesh)
    }
}

pub struct SafeNode<
    R,
    A,
    D: FlashDriver + 'static,
    T,
    P,
    const CONTACTS: usize,
    const CONTACT_KEYS: usize,
> {
    report: StartReport,
    board: &'static BoardCell,
    beats: &'static Beats,
    console: ConsolePort<'static>,
    radio: RadioRunner<R, T>,
    runner: MeshRunner<A, D, T, P, CONTACTS, CONTACT_KEYS>,
}

impl<R, A, D: FlashDriver, T, P, const CONTACTS: usize, const CONTACT_KEYS: usize>
    SafeNode<R, A, D, T, P, CONTACTS, CONTACT_KEYS>
{
    pub const fn report(&self) -> &StartReport {
        &self.report
    }

    pub const fn board(&self) -> &'static BoardCell {
        self.board
    }

    /// The console, and what has to run.
    #[allow(clippy::type_complexity, reason = "three parts with their own types")]
    pub fn split(
        self,
    ) -> (
        ConsolePort<'static>,
        RadioRunner<R, T>,
        MeshRunner<A, D, T, P, CONTACTS, CONTACT_KEYS>,
    ) {
        (self.console, self.radio, self.runner)
    }
}

/// Runs the radio. Nothing may hold it up for long.
pub struct RadioRunner<R, T> {
    parts: R,
    port: RunnerSide<'static, Raw, TxToken>,
    time: T,
    calibrated: bool,
}

impl<R: IntoRadio, T: Time> RadioRunner<R, T> {
    pub async fn run(self) -> ! {
        let radio = self.parts.into_radio();
        RadioTask::new(radio, self.time, self.port, self.calibrated)
            .run()
            .await
    }
}

/// Runs the logic of the node, and writes to flash.
pub struct MeshRunner<
    A,
    D: FlashDriver + 'static,
    T,
    P,
    const CONTACTS: usize,
    const CONTACT_KEYS: usize,
> {
    task: MeshTask<'static, Core<'static>, A, StorePart<D>, T, P, CONTACTS, CONTACT_KEYS>,
    saver: &'static NodeSaver<D, CONTACTS, CONTACT_KEYS>,
    time: T,
    values: Option<(KvRequests, StorePart<D>)>,
}

impl<A, D, T, P, const CONTACTS: usize, const CONTACT_KEYS: usize>
    MeshRunner<A, D, T, P, CONTACTS, CONTACT_KEYS>
where
    A: Apps<Core<'static>>,
    D: FlashDriver,
    T: Time + Clone,
    P: Platform,
{
    /// Runs for ever. A task that returns this future, and does not await it, is smaller.
    #[allow(
        clippy::manual_async_fn,
        reason = "an `async fn` would keep a second copy of `self`"
    )]
    pub fn run(mut self) -> impl Future<Output = !> {
        async move {
            let Self {
                task,
                saver,
                time,
                values,
            } = &mut self;
            let values = async {
                let Some((requests, flash)) = values.take() else {
                    return pending().await;
                };
                let flash = AfterSaves::new(flash, *saver, time.clone());
                kv_store::run(requests, flash, &*time).await
            };
            match select(run_with_storage(task), values).await {
                Either::First(never) | Either::Second(never) => never,
            }
        }
    }
}

/// Starts a node. Returns when everything is loaded, repaired and, on a new node, created.
///
/// This blocks for as long as that takes. The watchdog is fed meanwhile, and must have been
/// started right after the chip was set up.
///
/// On the ESP32-S3, with the default sizes of the tables, it needs about 25 KB of stack, and
/// interrupts need more on top. That is calculated from the compiled code, and not yet measured.
///
/// # Errors
///
/// If a store is not inside the flash, or not made of whole sectors.
#[allow(
    clippy::type_complexity,
    reason = "the sizes of all tables are in the types"
)]
pub fn start<
    R,
    D,
    T,
    P,
    I,
    const CONTACTS: usize,
    const CONTACT_KEYS: usize,
    const CLIENTS: usize,
    const SEEN: usize,
    const TX: usize,
    const RX: usize,
    const INBOX: usize,
    const NEIGHBOURS: usize,
    const REGIONS: usize,
    const CHANNELS: usize,
    const SENT: usize,
>(
    resources: &'static mut Resources<
        D,
        CONTACTS,
        CONTACT_KEYS,
        CLIENTS,
        SEEN,
        TX,
        RX,
        INBOX,
        NEIGHBOURS,
        REGIONS,
        CHANNELS,
        SENT,
    >,
    setup: Setup<R, D, T, P, I>,
) -> Result<Boot<I::Handle, R, I::Apps, D, T, P, CONTACTS, CONTACT_KEYS>, BadRange>
where
    R: IntoRadio,
    D: FlashDriver,
    T: Time + Clone,
    P: Platform,
    I: Interface,
    I::Apps: Apps<Core<'static>>,
{
    let Setup {
        radio,
        calibrated,
        flash,
        mut stores,
        key_value,
        mut rng,
        time,
        mut platform,
        interface,
        image_confirmed,
        config,
    } = setup;
    assert_tables_fit(&resources.core);
    resources.beats = Beats::new();
    resources.board = BoardCell::new();
    let board = &resources.board;
    let beats = &resources.beats;

    let (link, port, permission) = resources.port.split();
    let gate = RadioGate::new(permission, board.supply());
    let arbiter = resources.flash.insert(FlashArbiter::new(flash, gate));
    let kv_part = arbiter.partition(kv_store::used(&key_value))?;
    // Cannot fail if `stores` is from `store_ranges`.
    stores.others.push(key_value).map_err(|_| BadRange)?;
    let saver = resources.saver.insert(Saver::new(open(arbiter, stores)?));

    platform.feed_watchdog();
    let (kind, radio_reboots) = take_kept(&mut platform);
    let conditions = Conditions {
        config,
        image_confirmed,
        time: None,
        airtime: None,
        radio: RadioState::Starting,
        start: kind,
        sleep: None,
    };
    let now = time.now();
    let Started {
        boot,
        report: storage,
    } = {
        let platform = RefCell::new(&mut platform);
        let core = &mut resources.core;
        let mut restore = |record: amigo_core::event::RecordValue<'_>| core.restore(record);
        let pause = Duration::from_micros(RETRY_PAUSE.as_micros() as u64);
        resources.loading.run(
            || {
                saver.start(
                    conditions,
                    rng.as_mut().ok(),
                    &mut restore,
                    now,
                    async || platform.borrow_mut().pause(pause),
                )
            },
            || platform.borrow_mut().feed_watchdog(),
        )
    };

    let random = boot.random;
    let public_keys = boot
        .keys
        .each_ref()
        .map(|keys| keys.as_ref().map(|keys| *keys.public()));
    let has_keys = public_keys.iter().any(Option::is_some);
    let is_safe = storage.safe_mode || storage.reset_failed;
    let starts = storage.starts;
    let core = new_core(
        &mut resources.logic,
        &mut resources.core,
        boot,
        rng,
        time.now(),
    );
    let report = StartReport {
        kind,
        storage,
        left_out: core.left_out(),
        random,
        has_keys,
        public_keys,
    };
    platform.log(time.now(), LogLine::Started(&report));

    let (console, console_port) = resources.console.port();
    let (mesh, apps, values) = if is_safe {
        (None, None, None)
    } else {
        let requests = interface.kv_requests();
        if let Some(requests) = requests {
            requests.open();
        }
        let values = requests.map(|requests| (requests, kv_part));
        let (mesh, apps) = interface.split(kind, board);
        (Some(mesh), Some(apps), values)
    };
    let task = MeshTask::new(Parts {
        logic: core,
        apps,
        radio: link,
        saver,
        console,
        board,
        beats,
        time: time.clone(),
        platform,
        radio_reboots,
        may_transmit: random && has_keys,
        starts,
    });
    let common = SafeNode {
        report,
        board,
        beats,
        console: console_port,
        radio: RadioRunner {
            parts: radio,
            port,
            time: time.clone(),
            calibrated,
        },
        runner: MeshRunner {
            task,
            saver,
            time,
            values,
        },
    };
    Ok(match mesh {
        Some(mesh) => Boot::Normal(Node { mesh, common }),
        None => Boot::Safe(common),
    })
}

/// Why the node has started, and how often in a row because of the radio. What says that the last
/// restart was planned is used up, so that a crash from now on is seen as one.
fn take_kept(platform: &mut impl Platform) -> (StartKind, u8) {
    let cause = platform.reset_cause();
    let kept = match cause {
        ResetCause::PowerOn => Kept::default(),
        _ => platform.kept(),
    };
    platform.keep(Kept {
        planned: None,
        ..kept
    });
    (start_kind(cause, kept.planned), kept.radio_reboots)
}

fn open<D: FlashDriver>(
    arbiter: &'static FlashArbiter<Raw, D, RadioGate<'static, Raw, TxToken>>,
    stores: Partitions<Range<u32>>,
) -> Result<Partitions<StorePart<D>>, BadRange> {
    let mut others = Vec::new();
    for range in stores.others {
        // Cannot fail: both lists have the same room.
        let _ = others.push(arbiter.partition(range)?);
    }
    Ok(Partitions {
        core_a: arbiter.partition(stores.core_a)?,
        core_b: arbiter.partition(stores.core_b)?,
        last_known_good: arbiter.partition(stores.last_known_good)?,
        contacts: arbiter.partition(stores.contacts)?,
        diagnostics: arbiter.partition(stores.diagnostics)?,
        others,
    })
}

/// `boot` says itself if there was no noise. Then the numbers are never used for anything secret.
///
/// Never inlined, so that the stack that this needs is not added to that of the whole start.
#[inline(never)]
fn new_core<
    'r,
    const CONTACTS: usize,
    const CLIENTS: usize,
    const SEEN: usize,
    const TX: usize,
    const RX: usize,
    const INBOX: usize,
    const NEIGHBOURS: usize,
    const REGIONS: usize,
    const CHANNELS: usize,
    const SENT: usize,
>(
    place: &'r mut Option<Core<'r>>,
    tables: &'r mut CoreResources<
        CONTACTS,
        CLIENTS,
        SEEN,
        TX,
        RX,
        INBOX,
        NEIGHBOURS,
        REGIONS,
        CHANNELS,
        SENT,
    >,
    boot: BootState,
    rng: Result<ChaCha20Rng, NoNoise>,
    now: Instant,
) -> &'r mut Core<'r> {
    let rng = rng.unwrap_or_else(|NoNoise| ChaCha20Rng::from_seed([0; 32]));
    place.insert(Core::new(tables, boot, rng, now))
}

// ---- Loading ----

/// Polls a future until it is done. Everything that the start of a node waits for is ready at
/// once, or blocks.
fn drive<F: Future>(mut future: core::pin::Pin<&mut F>, mut between: impl FnMut()) -> F::Output {
    let mut context = core::task::Context::from_waker(core::task::Waker::noop());
    loop {
        if let core::task::Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        between();
    }
}

/// Where the future that loads everything is. On the chip it is too large for the stack.
#[cfg(not(feature = "esp32s3"))]
struct LoadingSpace(());

#[cfg(not(feature = "esp32s3"))]
impl LoadingSpace {
    const fn new() -> Self {
        Self(())
    }

    fn run<F: Future>(&mut self, make: impl FnOnce() -> F, between: impl FnMut()) -> F::Output {
        drive(core::pin::pin!(make()), between)
    }
}

#[cfg(feature = "esp32s3")]
use chip::LoadingSpace;
#[cfg(feature = "esp32s3")]
pub use chip::{Esp32S3, Logger, after_panic};

#[cfg(feature = "esp32s3")]
mod chip {
    use core::future::Future;
    use core::mem::MaybeUninit;
    use core::pin::Pin;
    use core::sync::atomic::{AtomicBool, Ordering};

    use amigo_radio::{Duration, Instant};
    use esp_hal::peripherals::{LPWR, RTC_TIMER};
    use esp_hal::rtc_cntl::sleep::{LowPower, RtcSleepConfig};
    use esp_hal::rtc_cntl::{Rtc, SocResetReason};
    use esp_hal::system::{reset_reason, software_reset};

    use super::{Kept, Platform, ResetCause, drive};
    use crate::mesh_task::LogLine;
    use crate::watchdog;

    const SPACE: usize = 10 * 1024;

    #[repr(C, align(8))]
    pub(super) struct LoadingSpace(MaybeUninit<[u8; SPACE]>);

    impl LoadingSpace {
        pub(super) const fn new() -> Self {
            Self(MaybeUninit::uninit())
        }

        pub(super) fn run<F: Future>(
            &mut self,
            make: impl FnOnce() -> F,
            between: impl FnMut(),
        ) -> F::Output {
            /// Drops the future also if it panics.
            struct Loaded<'a, F>(&'a mut F);

            impl<F> Drop for Loaded<'_, F> {
                fn drop(&mut self) {
                    // SAFETY: `place` has written it, and nobody uses it after this.
                    unsafe { core::ptr::drop_in_place(self.0) }
                }
            }

            /// Apart, so that what is made on the stack here is gone before the future runs.
            #[inline(never)]
            fn place<F>(space: &mut MaybeUninit<[u8; SPACE]>, make: impl FnOnce() -> F) -> &mut F {
                const {
                    assert!(size_of::<F>() <= SPACE, "the future does not fit");
                    assert!(align_of::<F>() <= align_of::<LoadingSpace>());
                }
                let space = space.as_mut_ptr().cast::<F>();
                // SAFETY: size and alignment are checked above, and the space is borrowed for as
                // long as the result.
                unsafe {
                    space.write(make());
                    &mut *space
                }
            }

            let loaded = Loaded(place(&mut self.0, make));
            // SAFETY: it stays where it is until `loaded` drops it.
            let future = unsafe { Pin::new_unchecked(&mut *loaded.0) };
            drive(future, between)
        }
    }

    /// Kept over every restart but a power cut. After that it holds anything.
    #[esp_hal::ram(unstable(rtc_fast, persistent))]
    static mut KEPT: [u32; Kept::WORDS] = [0; Kept::WORDS];

    /// How long the chip sleeps when it is off, because it needs something that ends the sleep.
    const OFF_FOR: esp_hal::time::Duration = esp_hal::time::Duration::from_hours(365 * 24);

    /// Takes lines for the log. It must not wait.
    pub type Logger = fn(Instant, LogLine<'_>);

    /// The chip, with its watchdog running.
    pub struct Esp32S3 {
        rtc: Rtc<'static>,
        sleep: LowPower<'static>,
        cause: ResetCause,
        logger: Logger,
    }

    impl Esp32S3 {
        /// To be called right after `esp_hal::init`, which has stopped the watchdog that the
        /// bootloader had started.
        pub fn new(timer: RTC_TIMER<'static>, power: LPWR<'static>, logger: Logger) -> Self {
            let mut rtc = Rtc::new(timer);
            watchdog::arm(&mut rtc.rwdt, watchdog::TIMEOUT);
            Self {
                rtc,
                sleep: LowPower::new(power),
                cause: cause(reset_reason()),
                logger,
            }
        }
    }

    fn cause(reason: Option<SocResetReason>) -> ResetCause {
        use SocResetReason::*;
        match reason {
            Some(CoreDeepSleep) => ResetCause::DeepSleep,
            Some(CoreSw | CpuSw) => ResetCause::Software,
            Some(CoreUsbUart | CoreUsbJtag) => ResetCause::Usb,
            Some(
                CoreMwdt0 | CoreMwdt1 | CoreRtcWdt | CpuMwdt0 | CpuMwdt1 | CpuRtcWdt | SysRtcWdt
                | SysSuperWdt,
            ) => ResetCause::Watchdog,
            _ => ResetCause::PowerOn,
        }
    }

    impl Platform for Esp32S3 {
        fn reset_cause(&self) -> ResetCause {
            self.cause
        }

        fn kept(&self) -> Kept {
            let memory = &raw const KEPT;
            // SAFETY: only a platform uses this memory, and there is only one RTC_TIMER to make
            // one from. Any bits are valid.
            Kept::decode(unsafe { memory.read_volatile() })
        }

        fn keep(&mut self, kept: Kept) {
            let memory = &raw mut KEPT;
            // SAFETY: as in `kept`.
            unsafe { memory.write_volatile(kept.encode()) }
        }

        fn feed_watchdog(&mut self) {
            self.rtc.rwdt.feed();
        }

        fn pause(&mut self, time: Duration) {
            let time = esp_hal::time::Duration::from_micros(time.as_micros());
            esp_hal::delay::Delay::new().delay(time);
        }

        fn restart(&mut self) {
            software_reset()
        }

        fn power_off(&mut self) {
            self.sleep
                .set_wakeup_deadline(esp_hal::time::Instant::now() + OFF_FOR);
            self.sleep.sleep_deep(RtcSleepConfig::deep())
        }

        fn log(&mut self, now: Instant, line: LogLine<'_>) {
            (self.logger)(now, line);
        }
    }

    /// For the message of a panic to reach the computer.
    const LAST_WORDS: esp_hal::time::Duration = esp_hal::time::Duration::from_millis(200);

    /// For the panic handler of a program: lets `report` print, and restarts the chip. The next
    /// start counts as a crash.
    ///
    /// Nothing else runs on this processor core meanwhile. A panic in `report` restarts the chip
    /// at once, and if `report` hangs, the watchdog does it after
    /// [`PANIC_TIMEOUT`](watchdog::PANIC_TIMEOUT), also if it was not running before.
    pub fn after_panic(report: impl FnOnce()) -> ! {
        static HAS_BEGUN: AtomicBool = AtomicBool::new(false);

        esp_hal::xtensa_lx::interrupt::disable();
        if HAS_BEGUN.swap(true, Ordering::AcqRel) {
            software_reset()
        }
        // SAFETY: nothing else on this core uses it any more, and others only feed the watchdog.
        let timer = unsafe { RTC_TIMER::steal() };
        watchdog::arm(&mut Rtc::new(timer).rwdt, watchdog::PANIC_TIMEOUT);

        let memory = &raw mut KEPT;
        // SAFETY: as in `Platform::keep`. If this has interrupted it, the check is wrong, and the
        // memory counts as empty.
        unsafe {
            let kept = Kept::decode(memory.read_volatile());
            memory.write_volatile(kept.crashed().encode());
        }

        report();
        esp_hal::delay::Delay::new().delay(LAST_WORDS);
        software_reset()
    }

    // The runners are made in one thread and run in others.
    const _: () = {
        use super::{MeshRunner, NoApps, RadioRunner};
        use crate::radio_task::EmbassyTime;
        use crate::storage::driver::EspFlash;

        const fn is_send<T: Send>() {}
        is_send::<RadioRunner<(), EmbassyTime>>();
        is_send::<MeshRunner<NoApps, EspFlash<'static>, EmbassyTime, Esp32S3, 200, 400>>();
    };
}
