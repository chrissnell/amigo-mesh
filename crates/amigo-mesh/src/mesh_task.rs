//! The loop that runs the core.
//!
//! [`MeshTask`] passes everything that happens to the [`Logic`] of the node, and carries out what
//! that asks for. Inputs go in this order: how a transmission ended, received frames, results of
//! saves, the state of the radio, commands from the console, requests of applications, and the
//! time. Slow work with keys is done only when nothing waits, one piece at a time.
//!
//! Applications connect through [`Apps`].

use core::future::pending;

use amigo_core::config::StartKind;
use amigo_core::core::Core;
use amigo_core::event::{
    Area, BoardState, ChangeError, CommandReply, Delivery, EditDone, Note, Outcome, PersistError,
    Question, RebootReason, RecordKey, RecordRef, SystemRequest,
};
use amigo_core::limits::MAX_ACTIONS;
use amigo_core::settings::UsbLog;
use amigo_core::{
    Action, Actions, ContactRow, Counters, EditToken, EpochSecs, Event, Link, LocalOrigin, Origin,
    PersistToken, QuestionId, ReplySlot, RxSlot, SendToken, ShortBytes, TxSlot, TxToken,
};
use amigo_proto::PublicKey;
use amigo_radio::airtime::time_on_air;
use amigo_radio::{Access, Dbm, Duration, Frame, Instant, RadioConfig, RadioState};
use embassy_futures::select::{Either, Either3, select, select3};
use embassy_futures::yield_now;
use embedded_storage_async::nor_flash::MultiwriteNorFlash;
use heapless::Deque;

use crate::boot::{HEALTHY_AFTER, MAX_RADIO_REBOOTS, SAFE_MODE_TIME};
use crate::crash::Trace;
use crate::history::{Happened, History};
use crate::radio_task::{HEARTBEAT, Missed, RadioLink, Report as RadioReport, Time, TxResult};
use crate::start::{BoardCell, ConsoleCell, Kept, Platform, RadioReboots, Raw, StartReport};
use crate::storage::flash::FlashError;
use crate::storage::queue::{Flushed, StorageFault};
use crate::storage::record::{Key, MAX_CONTACT_NAME};
use crate::storage::saver::{Notice, ResetError, ResetForm, Saver, Value};
use crate::watchdog::{Beats, Keeper};

/// How long a restart waits for the last transmission and for saves.
pub const RESTART_LIMIT: Duration = Duration::from_secs(5);
/// After a factory reset, so that its reply can still be read.
const RESET_PAUSE: Duration = Duration::from_secs(1);
/// How often to look whether all is saved before a restart.
const FLUSH_LOOK: Duration = Duration::from_millis(20);
/// Calls for a deadline that has passed, before other work gets a turn.
const MOST_TICKS: u32 = 16;
const STATUS_EVERY: Duration = Duration::from_secs(60);
/// How soon to look again whether the settings can be kept as good ones.
const LOOK_AGAIN: Duration = Duration::from_secs(60);
const SUMMARY_EVERY: Duration = Duration::from_secs(5 * 60);
/// Inputs, before the tasks beside this one get a turn.
const MOST_INPUTS: u32 = 64;
/// Slow work, before threads of lower priority get a turn. The last piece may go over it.
pub const MOST_WORK: Duration = Duration::from_millis(100);
/// That turn. Everything but slow work goes on meanwhile.
pub const WORK_PAUSE: Duration = Duration::from_millis(20);

/// The logic of a node: events in, actions out. It is [`Core`], or a stand-in in a test.
///
/// Each function does what the function of [`Core`] with the same name does.
pub trait Logic {
    fn handle(&mut self, now: Instant, event: Event<'_>, out: &mut Actions);
    fn work(&mut self, now: Instant, out: &mut Actions) -> bool;
    fn next_deadline(&self) -> Option<Instant>;
    fn frame(&self, slot: TxSlot) -> &[u8];
    fn delivery(&self, slot: RxSlot) -> Delivery<'_>;
    fn reply(&self, slot: ReplySlot) -> CommandReply<'_>;
    fn record(&self, key: RecordKey) -> RecordRef<'_>;
    /// Those of [`Core::status`].
    fn counters(&self) -> Counters;
    /// Now, as exactly as the node knows it.
    fn calendar(&self) -> EpochSecs;
    /// A change that somebody made from far away is not confirmed yet.
    fn has_trial(&self) -> bool;
}

impl Logic for Core<'_> {
    fn handle(&mut self, now: Instant, event: Event<'_>, out: &mut Actions) {
        self.handle(now, event, out);
    }

    fn work(&mut self, now: Instant, out: &mut Actions) -> bool {
        self.work(now, out)
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.next_deadline()
    }

    fn frame(&self, slot: TxSlot) -> &[u8] {
        self.frame(slot)
    }

    fn delivery(&self, slot: RxSlot) -> Delivery<'_> {
        self.delivery(slot)
    }

    fn reply(&self, slot: ReplySlot) -> CommandReply<'_> {
        self.reply(slot)
    }

    fn record(&self, key: RecordKey) -> RecordRef<'_> {
        self.record(key)
    }

    fn counters(&self) -> Counters {
        self.status().counters
    }

    fn calendar(&self) -> EpochSecs {
        self.status().time.0
    }

    fn has_trial(&self) -> bool {
        self.status().trials.iter().any(Option::is_some)
    }
}

/// The applications, as the mesh task sees them. `L` is the [`Logic`].
///
/// Only [`wait`](Self::wait) may wait. Everything else is called from the loop and returns at
/// once. It copies what it keeps, and runs no code of an application.
#[allow(
    async_fn_in_trait,
    reason = "used with a known type, so callers can see whether its futures are Send"
)]
pub trait Apps<L: ?Sized> {
    /// Waits until [`next`](Self::next) has something, or [`look`](Self::look) is wanted. May be
    /// dropped at any time.
    async fn wait(&mut self);

    /// The next request, as an event for the core. It is handled before this is called again.
    ///
    /// Nothing is taken before the first save of the clock mark has ended, because the core
    /// refuses to send until then.
    fn next(&mut self) -> Option<Event<'_>>;

    /// A frame that was received, before the core judges it. For the raw feed, like the next one.
    fn heard(&mut self, frame: &Frame, airtime: Duration, now: Instant);

    /// A frame of this node that has gone out.
    fn sent(&mut self, frame: &[u8], airtime: Duration, now: Instant);

    fn deliver(&mut self, message: Delivery<'_>);

    /// How a send ended. `reply` is there for [`Outcome::Replied`].
    fn outcome(&mut self, token: SendToken, outcome: Outcome, reply: Option<Delivery<'_>>);

    /// A contact whose name is asked for, until [`name`](Self::name) brings it. The core does not
    /// keep names, so it is read from flash beside [`wait`](Self::wait).
    fn wanted_name(&self) -> Option<(ContactRow, PublicKey)>;

    /// The answer. Names can be any bytes. `None` if there is none that can be read. Meanwhile the
    /// row can have got another contact.
    fn name(&mut self, name: Option<&[u8]>);

    fn edited(&mut self, token: EditToken, result: Result<EditDone, ChangeError>);

    fn changed(&mut self, area: Area);

    /// The reply to a command that came from [`next`](Self::next).
    fn reply(&mut self, reply: CommandReply<'_>);

    /// Somebody wants to change a setting of a sensor: its name, a space, and the value. Answer
    /// with [`Event::Answer`] within [`ANSWER_TIME`](amigo_core::limits::ANSWER_TIME). False if
    /// nobody takes it.
    fn set_sensor(&mut self, question: QuestionId, text: &str) -> bool;

    /// The moment to copy state for display, and to answer questions about it. Called after
    /// everything that has happened.
    fn look(&mut self, now: Instant, logic: &L, facts: &Facts);

    /// The node restarts or goes off within [`RESTART_LIMIT`]. Ends all sends that are open.
    fn closing(&mut self);
}

/// For a node without applications.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoApps;

impl<L: ?Sized> Apps<L> for NoApps {
    async fn wait(&mut self) {
        pending().await
    }

    fn next(&mut self) -> Option<Event<'_>> {
        None
    }

    fn heard(&mut self, _: &Frame, _: Duration, _: Instant) {}

    fn sent(&mut self, _: &[u8], _: Duration, _: Instant) {}

    fn deliver(&mut self, _: Delivery<'_>) {}

    fn outcome(&mut self, _: SendToken, _: Outcome, _: Option<Delivery<'_>>) {}

    fn wanted_name(&self) -> Option<(ContactRow, PublicKey)> {
        None
    }

    fn name(&mut self, _: Option<&[u8]>) {}

    fn edited(&mut self, _: EditToken, _: Result<EditDone, ChangeError>) {}

    fn changed(&mut self, _: Area) {}

    fn reply(&mut self, _: CommandReply<'_>) {}

    fn set_sensor(&mut self, _: QuestionId, _: &str) -> bool {
        false
    }

    fn look(&mut self, _: Instant, _: &L, _: &Facts) {}

    fn closing(&mut self) {}
}

/// State of the node that the core does not know, for display. At most a second old.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub radio: RadioReport,
    pub storage_fault: Option<StorageFault>,
    /// See [`Saver::given_up`].
    pub given_up: u32,
    /// Restarts in a row because of the radio.
    pub radio_reboots: u8,
}

/// Something for the log.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum LogLine<'a> {
    Started(&'a StartReport),
    /// The setting for the log, when the loop starts and when it has changed.
    Level(UsbLog),
    /// Once a minute, from the level [`UsbLog::Packets`] on.
    Status {
        /// Since the clock started.
        uptime: Duration,
        battery_millivolts: Option<u16>,
        /// From the last check of the radio.
        noise_floor: Option<Dbm>,
        /// Faults of the radio, and how often it was reset, since the start.
        radio_faults: u32,
        radio_resets: u32,
        storage_fault: Option<StorageFault>,
        /// See [`Saver::given_up`].
        records_given_up: u32,
    },
    Note(Note),
    /// Once in 5 minutes, from the level [`UsbLog::Info`] on.
    Summary {
        /// What was counted in this time.
        counters: &'a Counters,
        time: Duration,
    },
    /// A whole packet, at the level [`UsbLog::Details`]. A received one comes after the
    /// [`Note`](Self::Note) about it, unless that has to wait, and a sent one before it.
    Frame {
        bytes: &'a [u8],
        is_sent: bool,
    },
    /// The radio cannot be repaired. `reboot` is false if that did not help before.
    RadioGaveUp {
        reboot: bool,
    },
    StorageFault(Option<StorageFault>),
    /// See [`Saver::given_up`].
    RecordsGivenUp(u32),
    /// A fault in the core: see [`Actions::lost`].
    ActionsLost(u32),
    FactoryReset(Result<(), ResetError>),
    Restarting(RebootReason),
    PoweringOff,
    /// The node has run normally for [`HEALTHY_AFTER`]. So many crashes are forgotten.
    CrashesForgotten(u8),
    /// The time in safe mode is over. The node restarts, and tries to start normally.
    SafeModeEnds,
}

/// What the loop has to tell the core after the actions of this call.
#[derive(Clone, Copy)]
enum Later {
    TxFailed(TxToken),
    TxBusy(TxToken),
    NotSaved(PersistToken, PersistError),
    Answer(QuestionId, Result<&'static str, ()>),
    Crash(QuestionId),
    Events(QuestionId),
}

#[derive(Clone, Copy)]
enum Way {
    Restart(RebootReason),
    PowerOff,
}

struct Leaving {
    way: Way,
    at: Instant,
    /// Set once the saves have been asked for.
    until: Option<Instant>,
}

/// When to do slow work. This loop runs above the applications, so they stand still while it is busy.
#[derive(Default)]
struct Pace {
    /// The start of the first piece of work since the last pause.
    busy_since: Option<Instant>,
    /// Since then, all waits together.
    waited: Duration,
    pause_until: Option<Instant>,
}

impl Pace {
    fn may_work(&mut self, now: Instant) -> bool {
        if let Some(until) = self.pause_until {
            if now < until {
                return false;
            }
            *self = Self::default();
        }
        if self
            .busy_since
            .is_some_and(|from| now.since(from) >= MOST_WORK)
        {
            self.pause_until = Some(now + WORK_PAUSE);
            return false;
        }
        true
    }

    fn worked(&mut self, from: Instant) {
        self.busy_since.get_or_insert(from);
    }

    fn waited(&mut self, time: Duration) {
        self.waited += time;
        if self.waited >= WORK_PAUSE {
            *self = Self::default();
        }
    }
}

/// What the loop is made of. All but the first two are shared with other parts of the node.
pub struct Parts<'a, L, A, F, T, P, const CONTACTS: usize, const CONTACT_KEYS: usize> {
    /// Only lent, because it is large and the rest is moved several times.
    pub logic: &'a mut L,
    /// `None` in safe mode.
    pub apps: Option<A>,
    pub radio: RadioLink<'a, Raw, TxToken>,
    pub saver: &'a Saver<Raw, F, CONTACTS, CONTACT_KEYS>,
    pub console: &'a ConsoleCell,
    pub board: &'a BoardCell,
    pub beats: &'a Beats,
    pub time: T,
    pub platform: P,
    pub start: StartKind,
    /// False if the node has no keys or no random numbers. Then nothing is ever sent.
    pub may_transmit: bool,
    pub history: History,
}

/// Runs the core.
pub struct MeshTask<'a, L, A, F, T, P, const CONTACTS: usize, const CONTACT_KEYS: usize> {
    parts: Parts<'a, L, A, F, T, P, CONTACTS, CONTACT_KEYS>,
    out: Actions,
    /// Empty whenever the core is called with something else, so one call always has room.
    later: Deque<Later, MAX_ACTIONS>,
    missed: Missed,
    /// A frame is with the radio.
    sending: bool,
    /// The same frame, in the core, which keeps it until it gets the result.
    on_air: Option<TxSlot>,
    /// The last settings for the radio.
    radio: Option<RadioConfig>,

    opening: bool,
    /// The first save of the clock mark. Applications wait for it.
    clock_mark: Option<PersistToken>,

    pace: Pace,
    keeper: Keeper,
    reboots: RadioReboots,
    radio_state: RadioState,
    since: Instant,
    /// When to copy the settings to the last known good ones. `None` if that is done.
    good_at: Option<Instant>,
    look_at: Instant,
    board: BoardState,
    board_changed: bool,
    facts: Facts,
    actions_lost: u32,
    /// The last one that was logged.
    log_level: Option<UsbLog>,
    /// When to log the next [`LogLine::Status`], if the level asks for it.
    status_at: Instant,
    /// The same for [`LogLine::Summary`]: when the last one was, and what was counted until then.
    summary_from: (Instant, Counters),

    erasing: Option<QuestionId>,
    leaving: Option<Leaving>,
    gone: bool,
}

impl<'a, L, A, F, E, T, P, const CONTACTS: usize, const CONTACT_KEYS: usize>
    MeshTask<'a, L, A, F, T, P, CONTACTS, CONTACT_KEYS>
where
    L: Logic,
    A: Apps<L>,
    F: MultiwriteNorFlash<Error = FlashError<E>>,
    T: Time,
    P: Platform,
{
    pub fn new(parts: Parts<'a, L, A, F, T, P, CONTACTS, CONTACT_KEYS>) -> Self {
        let now = parts.time.now();
        Self {
            reboots: RadioReboots::new(parts.history.starts.radio_reboots),
            radio_state: RadioState::Starting,
            since: now,
            good_at: Some(now + HEALTHY_AFTER),
            parts,
            out: Actions::new(),
            later: Deque::new(),
            missed: Missed::default(),
            sending: false,
            on_air: None,
            radio: None,
            opening: false,
            clock_mark: None,
            pace: Pace::default(),
            keeper: Keeper::default(),
            look_at: now,
            board: BoardState::default(),
            board_changed: false,
            facts: Facts::default(),
            actions_lost: 0,
            log_level: None,
            status_at: now,
            summary_from: (now, Counters::default()),
            erasing: None,
            leaving: None,
            gone: false,
        }
    }

    /// Runs for ever. [`Saver::run`] must run beside it.
    pub async fn run(&mut self) -> ! {
        // The core begins with what it has to say: the first settings of the radio, and the clock
        // mark that must be saved before anything is sent.
        self.opening = true;
        self.tell(Event::Tick);
        self.opening = false;
        self.watch_log_level();
        self.note_start();
        loop {
            if self.gone {
                pending::<()>().await;
            }
            if self.turn() {
                yield_now().await;
            } else {
                self.wait().await;
            }
        }
    }

    /// Takes all that waits, and then does one piece of slow work. False if there was nothing.
    fn turn(&mut self) -> bool {
        let (mut inputs, mut ticks) = (0, 0);
        loop {
            self.look_around();
            if inputs < MOST_INPUTS && self.input() {
                inputs += 1;
                continue;
            }
            let now = self.parts.time.now();
            let is_due = self
                .parts
                .logic
                .next_deadline()
                .is_some_and(|due| due <= now);
            if !is_due || ticks == MOST_TICKS || inputs == MOST_INPUTS {
                break;
            }
            ticks += 1;
            self.tell(Event::Tick);
        }
        let now = self.parts.time.now();
        let worked = inputs < MOST_INPUTS && self.pace.may_work(now) && {
            let worked = self.parts.logic.work(now, &mut self.out);
            if worked {
                self.pace.worked(now);
            }
            self.carry_out();
            worked
        };
        self.leave_if_ready();
        let Parts {
            logic, apps, time, ..
        } = &mut self.parts;
        if let Some(apps) = apps {
            apps.look(time.now(), logic, &self.facts);
        }
        worked || inputs > 0 || ticks > 0
    }

    async fn wait(&mut self) {
        let Parts {
            logic,
            apps,
            radio,
            saver,
            console,
            time,
            ..
        } = &mut self.parts;
        let from = time.now();
        let mut until = self.look_at;
        if let Some(pause) = self.pace.pause_until {
            until = until.min(pause);
        }
        if let Some(due) = logic.next_deadline() {
            until = until.min(due);
        }
        if let Some(leaving) = &self.leaving {
            until = until.min(match leaving.until {
                Some(limit) => limit.min(time.now() + FLUSH_LOOK),
                None => leaving.at,
            });
        }
        let is_open = self.clock_mark.is_none();
        let apps = async {
            let Some(apps) = apps else {
                return pending().await;
            };
            let wanted = apps.wanted_name();
            let requests = async {
                if is_open {
                    apps.wait().await;
                } else {
                    pending().await
                }
            };
            let Some((row, key)) = wanted else {
                return requests.await;
            };
            // Anything else that happens drops the reading. It begins again in the next pause.
            let name = read_name(saver, time, row, &key);
            if let Either::Second(name) = select(requests, name).await {
                apps.name(name.as_ref().map(ShortBytes::as_slice));
            }
        };
        let others = select3(apps, console.called(), time.wait_until(until));
        let first = select3(radio.wait(), saver.next_notice(), others).await;
        self.pace.waited(time.now().since(from));
        if let Either3::Second(notice) = first {
            self.notice(notice);
        }
    }

    /// Handles the most urgent input. False if none waits.
    fn input(&mut self) -> bool {
        if let Some(later) = self.later.pop_front() {
            let text;
            self.tell(match later {
                Later::TxFailed(token) => Event::TxFailed(token),
                Later::TxBusy(token) => Event::ChannelBusy(token),
                Later::NotSaved(token, error) => Event::Persisted {
                    token,
                    result: Err(error),
                },
                Later::Answer(question, text) => Event::Answer { question, text },
                Later::Crash(question) => {
                    let crash = self.parts.history.crash.as_ref();
                    text = crash.map(|crash| crash.line.clone()).unwrap_or_default();
                    let text = if text.is_empty() { "-none-" } else { &text };
                    Event::Answer {
                        question,
                        text: Ok(text),
                    }
                }
                Later::Events(question) => {
                    let now = self.parts.logic.calendar();
                    text = self.parts.history.events.text(now);
                    Event::Answer {
                        question,
                        text: Ok(&text),
                    }
                }
            });
            if let Later::NotSaved(token, _) = later {
                self.open_for_apps(token);
            }
            return true;
        }
        if let Some((token, result)) = self.parts.radio.take_result() {
            self.sending = false;
            self.show_sent(result);
            self.tell(match result {
                TxResult::Sent => Event::TxDone(token),
                TxResult::Failed => Event::TxFailed(token),
                TxResult::Busy => Event::ChannelBusy(token),
            });
            return true;
        }
        if let Some(heard) = self.parts.radio.take_frame() {
            let now = self.parts.time.now();
            if let Some(apps) = &mut self.parts.apps {
                apps.heard(&heard.frame, heard.airtime, now);
            }
            self.tell(Event::Received {
                link: Link::LORA,
                bytes: heard.frame.bytes(),
                snr: heard.frame.snr,
                rssi: heard.frame.rssi,
                airtime: heard.airtime,
            });
            // Afterwards, so that the packet does not wait for the log.
            if self.log_level == Some(UsbLog::Details) {
                self.log(LogLine::Frame {
                    bytes: heard.frame.bytes(),
                    is_sent: false,
                });
            }
            return true;
        }
        if self.tell_missed() {
            return true;
        }
        if let Some(notice) = self.parts.saver.try_notice() {
            self.notice(notice);
            return true;
        }
        if self.parts.radio.take_reboot_request() {
            self.radio_gave_up();
            return true;
        }
        if let Some(state) = self.parts.radio.take_state() {
            self.watch_radio(state);
            self.tell(Event::RadioState(state));
            return true;
        }
        if core::mem::take(&mut self.board_changed) {
            self.tell(Event::Board(self.board));
            return true;
        }
        if self.parts.board.take_confirmed() {
            self.happened(Happened::ImageAccepted);
            self.tell(Event::ImageConfirmed);
            return true;
        }
        if self.parts.board.take_refused() {
            self.happened(Happened::ImageRefused);
            self.leave(Way::Restart(RebootReason::ImageCheck), Duration::ZERO);
            return true;
        }
        self.tell_request()
    }

    /// Before the core gets the result, because the frame is gone afterwards.
    fn show_sent(&mut self, result: TxResult) {
        let Parts {
            logic,
            apps,
            time,
            platform,
            ..
        } = &mut self.parts;
        let (Some(slot), TxResult::Sent) = (self.on_air.take(), result) else {
            return;
        };
        let (bytes, now) = (logic.frame(slot), time.now());
        if let (Some(radio), Some(apps)) = (&self.radio, apps) {
            apps.sent(bytes, time_on_air(&radio.lora, bytes.len()), now);
        }
        if self.log_level == Some(UsbLog::Details) {
            let is_sent = true;
            platform.log(now, LogLine::Frame { bytes, is_sent });
        }
    }

    /// One event for each frame that the core did not get, as it counts them. The first has the
    /// time of all.
    fn tell_missed(&mut self) -> bool {
        if let Some(missed) = self.parts.radio.take_missed() {
            self.missed.damaged = self
                .missed
                .damaged
                .saturating_add(missed.damaged)
                .saturating_add(missed.dropped);
            self.missed.damaged_airtime += missed.damaged_airtime + missed.dropped_airtime;
        }
        if self.missed.damaged == 0 {
            return false;
        }
        self.missed.damaged -= 1;
        let airtime = core::mem::replace(&mut self.missed.damaged_airtime, Duration::ZERO);
        self.tell(Event::Damaged {
            link: Link::LORA,
            airtime,
        });
        true
    }

    /// Something from the console or an application.
    fn tell_request(&mut self) -> bool {
        let from = LocalOrigin::Usb;
        if self.parts.console.take_more() {
            self.tell(Event::CommandMore(from));
            return true;
        }
        if let Some(line) = self.parts.console.take_line() {
            self.tell(Event::Command { from, line: &line });
            return true;
        }
        if self.clock_mark.is_some() {
            return false;
        }
        let Parts {
            logic, apps, time, ..
        } = &mut self.parts;
        let Some(event) = apps.as_mut().and_then(Apps::next) else {
            return false;
        };
        logic.handle(time.now(), event, &mut self.out);
        self.carry_out();
        true
    }

    fn tell(&mut self, event: Event<'_>) {
        let now = self.parts.time.now();
        self.parts.logic.handle(now, event, &mut self.out);
        self.carry_out();
    }

    // ---- Actions ----

    /// Carries out all actions of the last call, in order. What their slots name is gone at the
    /// next call, so everything is copied out here.
    fn carry_out(&mut self) {
        for at in 0..MAX_ACTIONS {
            let Some(action) = self.out.iter().nth(at) else {
                break;
            };
            self.act(action);
        }
        self.out.clear();
        let lost = self.out.lost();
        if lost != self.actions_lost {
            self.actions_lost = lost;
            self.log(LogLine::ActionsLost(lost));
        }
    }

    fn act(&mut self, action: Action) {
        let now = self.parts.time.now();
        let Parts {
            logic,
            apps,
            radio,
            saver,
            console,
            ..
        } = &mut self.parts;
        match action {
            Action::Transmit {
                token,
                slot,
                access,
                ..
            } => self.transmit(token, slot, access),
            Action::Configure { config, .. } => {
                self.radio = Some(config);
                radio.configure(config);
            }
            Action::Persist { token, key, class } => {
                if self.opening && key == RecordKey::ClockMark {
                    self.clock_mark = Some(token);
                }
                let meta = match key {
                    RecordKey::ContactMeta(_) => match logic.record(key) {
                        RecordRef::ContactMeta(meta) => meta,
                        _ => None,
                    },
                    _ => None,
                };
                if let Err(error) = saver.request(now, token, key, class, meta.as_ref()) {
                    self.add_later(Later::NotSaved(token, error));
                }
            }
            Action::CommandReply(slot) => {
                let reply = logic.reply(slot);
                match (reply.to, apps) {
                    (Origin::Application, Some(apps)) => apps.reply(reply),
                    (Origin::Application, None) => {}
                    // Replies to the mesh are packets, and do not come here.
                    _ => console.put_reply(&reply),
                }
            }
            Action::System(request) => match request {
                SystemRequest::Reboot { reason, after } => self.leave(Way::Restart(reason), after),
                SystemRequest::PowerOff => self.leave(Way::PowerOff, Duration::ZERO),
                // The core has lowered its mark, and has asked for the save.
                SystemRequest::ClockReset => {}
            },
            Action::Note(note) => {
                if let Some(what) = Happened::from_note(&note) {
                    self.happened(what);
                }
                self.log(LogLine::Note(note));
            }
            Action::Ask { question, about } => self.ask(question, about),
            Action::Deliver(slot) => {
                if let Some(apps) = apps {
                    apps.deliver(logic.delivery(slot));
                }
            }
            Action::Outcome { token, outcome } => {
                if let Some(apps) = apps {
                    let reply = match outcome {
                        Outcome::Replied(slot) => Some(logic.delivery(slot)),
                        _ => None,
                    };
                    apps.outcome(token, outcome, reply);
                }
            }
            Action::Changed(area) => {
                if let Some(apps) = apps {
                    apps.changed(area);
                }
                if matches!(
                    area,
                    Area::Settings | Area::Regions | Area::Channels | Area::Radio
                ) {
                    self.good_at = Some(now + HEALTHY_AFTER);
                }
                if area == Area::Settings {
                    self.watch_log_level();
                }
            }
            Action::Edited { token, result } => {
                if let Some(apps) = apps {
                    apps.edited(token, result);
                }
            }
        }
    }

    fn transmit(&mut self, token: TxToken, slot: TxSlot, access: Access) {
        let is_leaving = self
            .leaving
            .as_ref()
            .is_some_and(|leaving| leaving.until.is_some());
        if !self.parts.may_transmit {
            self.add_later(Later::TxFailed(token));
        } else if is_leaving {
            self.add_later(Later::TxBusy(token));
        } else {
            let frame = self.parts.logic.frame(slot);
            if self.parts.radio.transmit(token, frame, access).is_ok() {
                self.sending = true;
                self.on_air = Some(slot);
            } else {
                self.add_later(Later::TxFailed(token));
            }
        }
    }

    fn ask(&mut self, question: QuestionId, about: Question) {
        let is_taken = match about {
            Question::FactoryReset if self.erasing.is_none() => {
                self.parts.saver.request_reset(ResetForm::Everything);
                self.erasing = Some(question);
                true
            }
            Question::SetSensor(slot) => {
                let Parts { logic, apps, .. } = &mut self.parts;
                let text = logic.reply(slot).text;
                apps.as_mut()
                    .is_some_and(|apps| apps.set_sensor(question, text))
            }
            Question::FactoryReset => false,
            Question::Crash => return self.add_later(Later::Crash(question)),
            Question::Events => return self.add_later(Later::Events(question)),
            Question::ClearCrash => {
                // The records stay, and are not shown any more.
                let history = &mut self.parts.history;
                if let Some(crash) = history.crash.take() {
                    history.starts.cleared = crash.rev;
                    self.save_starts();
                }
                return self.add_later(Later::Answer(question, Ok("OK")));
            }
        };
        if !is_taken {
            self.add_later(Later::Answer(question, Err(())));
        }
    }

    fn add_later(&mut self, later: Later) {
        // It has room for everything that one call can ask for, and is empty before each call.
        let added = self.later.push_back(later);
        debug_assert!(added.is_ok(), "more answers than actions");
    }

    // ---- Storage ----

    fn notice(&mut self, notice: Notice) {
        match notice {
            Notice::Persisted { token, result } => {
                self.tell(Event::Persisted { token, result });
                self.open_for_apps(token);
            }
            Notice::Wanted(key) => {
                let Parts {
                    logic,
                    saver,
                    history,
                    ..
                } = &self.parts;
                match key {
                    Key::Core(record) => saver.supply(key, Value::Core(logic.record(record))),
                    Key::Boot => saver.supply(key, Value::Boot(&history.starts)),
                    Key::Event(row) => {
                        if let Some(event) = history.events.row(row) {
                            saver.supply(key, Value::Event(event));
                        }
                    }
                    // Only saved while the node starts.
                    Key::Format | Key::Reset | Key::Crash(_) => {}
                }
            }
            Notice::Reset(result) => {
                self.log(LogLine::FactoryReset(result));
                if let Some(question) = self.erasing.take() {
                    let text = result.map(|()| "File system erase: OK").map_err(|_| ());
                    self.add_later(Later::Answer(question, text));
                }
                if result != Err(ResetError::Unreadable) {
                    self.leave(Way::Restart(RebootReason::Command), RESET_PAUSE);
                }
            }
        }
    }

    fn open_for_apps(&mut self, saved: PersistToken) {
        if self.clock_mark == Some(saved) {
            self.clock_mark = None;
        }
    }

    // ---- Regular checks ----

    /// Once a second: reports to the watchdog, and looks at what nobody announces.
    fn look_around(&mut self) {
        let now = self.parts.time.now();
        if now < self.look_at {
            return;
        }
        self.look_at = now + HEARTBEAT;
        self.keeper.mesh_runs();
        if self.parts.radio.take_heartbeat() {
            self.keeper.radio_runs();
        }
        if self.keeper.is_due(now, self.parts.beats) {
            self.parts.platform.feed_watchdog();
        }
        let late = self.keeper.late(now);
        let since_power = self.parts.history.since_power;
        let trace = Trace::of(now, since_power, self.radio_state, late);
        self.parts.platform.set_trace(trace);

        let radio = self.parts.radio.report();
        if self.reboots.repairs(now, radio.repairs()) {
            self.radio_is_healthy();
        }
        self.look_at_health(now);

        let facts = Facts {
            radio,
            storage_fault: self.parts.saver.fault(),
            given_up: self.parts.saver.given_up(),
            radio_reboots: self.reboots.count(),
        };
        let before = core::mem::replace(&mut self.facts, facts);
        if facts.storage_fault != before.storage_fault {
            self.log(LogLine::StorageFault(facts.storage_fault));
        }
        if facts.given_up != before.given_up {
            self.log(LogLine::RecordsGivenUp(facts.given_up));
        }
        let board = BoardState {
            radio_faults: radio.counters.faults,
            radio_resets: radio.counters.resets,
            storage_fault: facts.storage_fault.is_some(),
            ..self.parts.board.state()
        };
        if board != self.board {
            self.board = board;
            self.board_changed = true;
        }
        if self.log_level >= Some(UsbLog::Packets) && now >= self.status_at {
            self.status_at = now + STATUS_EVERY;
            self.log(LogLine::Status {
                uptime: now.since(Instant::from_micros(0)),
                battery_millivolts: board.battery_millivolts,
                noise_floor: radio.health.and_then(|health| health.noise_floor),
                radio_faults: board.radio_faults,
                radio_resets: board.radio_resets,
                storage_fault: facts.storage_fault,
                records_given_up: facts.given_up,
            });
        }
        if self.log_level >= Some(UsbLog::Info) {
            self.sum_up(now);
        }
    }

    fn sum_up(&mut self, now: Instant) {
        let (from, before) = &self.summary_from;
        let time = now.since(*from);
        if time < SUMMARY_EVERY {
            return;
        }
        let all = self.parts.logic.counters();
        let counters = &all.since(before);
        self.summary_from = (now, all);
        self.log(LogLine::Summary { counters, time });
    }

    fn watch_log_level(&mut self) {
        let RecordRef::Settings(settings) = self.parts.logic.record(RecordKey::Settings) else {
            return;
        };
        let level = settings.usb_log;
        if self.log_level != Some(level) {
            self.log_level = Some(level);
            let now = self.parts.time.now();
            self.status_at = now + STATUS_EVERY;
            self.summary_from = (now, self.parts.logic.counters());
            self.log(LogLine::Level(level));
        }
    }

    fn watch_radio(&mut self, state: RadioState) {
        let now = self.parts.time.now();
        self.radio_state = state;
        if self.reboots.state(now, state) {
            self.radio_is_healthy();
        }
    }

    fn radio_is_healthy(&mut self) {
        if self.parts.history.starts.radio_reboots >= MAX_RADIO_REBOOTS {
            self.happened(Happened::RadioWorks);
        }
        self.parts.history.starts.radio_reboots = self.reboots.count();
        self.save_starts();
    }

    fn radio_gave_up(&mut self) {
        let reboot = self.reboots.ask();
        self.log(LogLine::RadioGaveUp { reboot });
        if reboot {
            // The restart waits for this to be saved.
            self.parts.history.starts.radio_reboots = self.reboots.count();
            self.save_starts();
            self.leave(Way::Restart(RebootReason::Radio), Duration::ZERO);
        } else {
            self.happened(Happened::RadioFailed);
            self.parts.radio.refuse_reboot();
        }
    }

    // ---- Starts and crashes ----

    fn note_start(&mut self) {
        let past = self.parts.history.starts.past();
        match self.parts.start {
            // For the operator it is no start.
            StartKind::Wake => {}
            StartKind::Crash if past.safe_mode => self.happened(Happened::SafeMode(past.crashes)),
            // It has a record of its own.
            StartKind::Crash => {}
            kind => self.happened(Happened::Started(kind)),
        }
    }

    /// Forgets crashes when the node runs well, ends safe mode when it is time, and keeps settings
    /// that have proved themselves.
    fn look_at_health(&mut self, now: Instant) {
        let History {
            starts,
            storage_failed,
            ..
        } = &mut self.parts.history;
        let ran = now.since(self.since);
        if starts.safe_mode {
            let is_over = ran >= SAFE_MODE_TIME && !*storage_failed;
            if is_over && self.leaving.is_none() && !self.parts.logic.has_trial() {
                self.log(LogLine::SafeModeEnds);
                self.happened(Happened::NormalTry);
                self.leave(Way::Restart(RebootReason::Command), Duration::ZERO);
            }
            return;
        }
        if *storage_failed {
            return;
        }
        if starts.crashes > 0 && ran >= HEALTHY_AFTER {
            let crashes = core::mem::take(&mut starts.crashes);
            self.log(LogLine::CrashesForgotten(crashes));
            self.save_starts();
        }
        if self.good_at.is_some_and(|at| now >= at) {
            self.good_at = (!self.keep_good_settings(now)).then_some(now + LOOK_AGAIN);
        }
    }

    /// Copies what the node has worked with. False if that has to wait.
    fn keep_good_settings(&self, now: Instant) -> bool {
        let Parts { logic, saver, .. } = &self.parts;
        let RecordRef::Settings(settings) = logic.record(RecordKey::Settings) else {
            return false;
        };
        // New values for the radio can wait for a restart, and temporary ones be in use.
        let is_in_use = settings.radio.frequency.is_none()
            || self.radio.as_ref().is_some_and(|radio| {
                settings.radio.frequency == Some(radio.frequency)
                    && settings.radio.lora == radio.lora
            });
        is_in_use
            && !logic.has_trial()
            && [RecordKey::Settings, RecordKey::Regions, RecordKey::Channels]
                .into_iter()
                .all(|key| saver.request_last_known_good(now, key).is_ok())
    }

    /// Keeps the record of starts in memory at once, and in flash within seconds.
    fn save_starts(&mut self) {
        self.keep(None);
        self.save_own(Key::Boot);
    }

    fn keep(&mut self, planned: Option<RebootReason>) {
        self.parts.platform.keep(Some(Kept {
            past: self.parts.history.starts.past(),
            planned,
            panicked: false,
        }));
    }

    fn happened(&mut self, what: Happened) {
        let time = self.parts.logic.calendar();
        let row = self.parts.history.events.add(time, what);
        self.save_own(Key::Event(row));
    }

    fn save_own(&self, key: Key) {
        let now = self.parts.time.now();
        if let Some(class) = key.own_class() {
            // If there is no room, it is saved with the next change, or not at all. The node can
            // do without.
            let _ = self.parts.saver.request_own(now, key, class);
        }
    }

    fn log(&mut self, line: LogLine<'_>) {
        let now = self.parts.time.now();
        self.parts.platform.log(now, line);
    }

    // ---- Restarting ----

    /// Plans to restart or to go off. The earliest plan counts.
    fn leave(&mut self, way: Way, after: Duration) {
        let at = self.parts.time.now() + after;
        let is_first = self
            .leaving
            .as_ref()
            .is_none_or(|leaving| leaving.until.is_none() && at < leaving.at);
        if is_first {
            self.leaving = Some(Leaving {
                way,
                at,
                until: None,
            });
        }
    }

    /// Once it is time: lets the last transmission end, saves everything, and goes.
    fn leave_if_ready(&mut self) {
        let now = self.parts.time.now();
        let Some(leaving) = &mut self.leaving else {
            return;
        };
        if now < leaving.at {
            return;
        }
        let Some(until) = leaving.until else {
            leaving.until = Some(now + RESTART_LIMIT);
            self.parts.saver.flush(now);
            if let Some(apps) = &mut self.parts.apps {
                apps.closing();
            }
            return;
        };
        let way = leaving.way;
        let is_done = !self.sending && self.parts.saver.flushed() != Flushed::NotYet;
        if self.gone || (!is_done && now < until) {
            return;
        }
        self.gone = true;
        match way {
            Way::Restart(reason) => {
                self.log(LogLine::Restarting(reason));
                self.keep(Some(reason));
                self.parts.platform.restart();
            }
            Way::PowerOff => {
                self.log(LogLine::PoweringOff);
                self.parts.platform.power_off();
            }
        }
    }
}

/// Reads the name of a contact, once no save waits for the flash.
async fn read_name<F, E, const CONTACTS: usize, const CONTACT_KEYS: usize>(
    saver: &Saver<Raw, F, CONTACTS, CONTACT_KEYS>,
    time: &impl Time,
    row: ContactRow,
    key: &PublicKey,
) -> Option<ShortBytes<MAX_CONTACT_NAME>>
where
    F: MultiwriteNorFlash<Error = FlashError<E>>,
{
    loop {
        let now = time.now();
        let save_waits = match saver.next_due() {
            Some(due) => due <= now,
            // One is being written, and there can be others behind it.
            None => saver.flushed() == Flushed::NotYet,
        };
        if !save_waits {
            break;
        }
        time.wait_until(now + FLUSH_LOOK).await;
    }
    let name = saver.name(row, key, |meta| ShortBytes::new(meta.name));
    name.await.flatten()
}

/// Runs the loop, and beside it the task that writes to flash.
pub(crate) async fn run_with_storage<
    L,
    A,
    F,
    E,
    T,
    P,
    const CONTACTS: usize,
    const CONTACT_KEYS: usize,
>(
    task: &mut MeshTask<'_, L, A, F, T, P, CONTACTS, CONTACT_KEYS>,
) -> !
where
    L: Logic,
    A: Apps<L>,
    F: MultiwriteNorFlash<Error = FlashError<E>>,
    T: Time + Clone,
    P: Platform,
{
    let (saver, time) = (task.parts.saver, task.parts.time.clone());
    match select(task.run(), saver.run(&time)).await {
        embassy_futures::select::Either::First(never) => never,
        embassy_futures::select::Either::Second(never) => never,
    }
}
