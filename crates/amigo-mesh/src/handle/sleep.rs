//! Going to sleep: what applications report, and what only the main program can do.

use core::fmt;
use core::future::poll_fn;
use core::task::{Poll, Waker};
use core::time::Duration;

use amigo_radio::{Duration as CoreDuration, Instant};

use super::shared::{Tables, few, to_core, wake};
use super::{Kv, Mesh};

/// Most applications on a node.
const APPLICATIONS: usize = 8;
/// The chip cannot sleep for less.
const SHORTEST: CoreDuration = CoreDuration::from_secs(1);

/// What a node gives to the main program, which [splits](Self::split) it. There is one for each
/// node, and no other way to a [`Mesh`].
#[must_use = "nothing else can start an application"]
pub struct Applications(Mesh);

impl Applications {
    pub(crate) const fn new(mesh: Mesh) -> Self {
        Self(mesh)
    }

    /// The saved values of one application. `name` has up to [`Kv::MAX_APP`] bytes, and is saved
    /// with each value: after another name, the application finds nothing. Two applications must not
    /// have the same one. Call this before [`split`](Self::split).
    ///
    /// All applications share the `kv` partition. With the usual 64 KB there is room for 128 values
    /// of any length. A smaller partition has room for 128 short ones, or for fewer long ones.
    ///
    /// If that part of the flash is damaged, values can be lost or older than they were. The node
    /// goes on, and nothing else of it is touched. A factory reset erases all values.
    ///
    /// On a [`FakeMesh`](crate::fake::FakeMesh) every call gives [`KvError::Flash`](super::KvError::Flash).
    /// Use a [`FakeKv`](crate::fake::FakeKv) there.
    #[must_use]
    pub fn kv(&self, name: &'static str) -> Kv {
        Kv::new(self.0.backend(), name)
    }

    /// One [`Mesh`] for each application, and the right to put the node to sleep, which the main
    /// program keeps.
    ///
    /// ```no_run
    /// # use amigo_mesh::handle::{Applications, Mesh};
    /// # async fn run_sign(mesh: Mesh) {}
    /// # async fn run_sensor(mesh: Mesh) {}
    /// # fn main_program(applications: Applications) {
    /// let (sleep, [sign, sensor]) = applications.split();
    /// // run_sign(sign), run_sensor(sensor), and something that uses `sleep`
    /// # }
    /// ```
    ///
    /// **Never give the same one to two applications.** Each counts as busy until it reports
    /// something else, so none can be forgotten. One that says nothing about sleep keeps the node
    /// awake. If the main program sends or receives itself, it takes one too, and reports as well.
    ///
    /// There can be 1 to 8 of them. Another number does not compile.
    pub fn split<const N: usize>(self) -> (Sleep, [Mesh; N]) {
        const { assert!(0 < N && N <= APPLICATIONS, "1 to 8 applications") };
        self.0.with(|tables| {
            tables.common.sleep.reports = [Report::Busy; APPLICATIONS];
            tables.common.sleep.applications = N;
        });
        let meshes = core::array::from_fn(|application| Mesh {
            application,
            ..self.0
        });
        (Sleep(self.0), meshes)
    }
}

impl fmt::Debug for Applications {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Applications")
    }
}

/// What an application has said last.
#[derive(Clone, Copy)]
enum Report {
    Busy,
    /// It can sleep. The mesh task has not seen it yet, so the time begins now.
    New(Option<CoreDuration>),
    /// It can sleep, and wants to be awake again at this time.
    Until(Option<Instant>),
}

/// For applications.
impl Mesh {
    /// Reports that the node must stay awake for this application, until it calls
    /// [`can_sleep`](Self::can_sleep). It is so from the start.
    ///
    /// This takes an earlier report back. It is in time as long as the application still runs and
    /// the main program has no [`SleepPermit`].
    pub fn busy(&self) {
        self.hand_over(|tables| tables.common.sleep.busy(self.application));
    }

    /// Reports that the node can go into deep sleep, as far as this application is concerned. It
    /// must be awake again after `wake_after` at the latest. `None` if that does not matter.
    ///
    /// **Deep sleep is a restart.** Save what you need before you call this. Everything else is
    /// gone: variables, queues, tickets, telemetry. After it, the application starts anew. That can
    /// be earlier than it asked for, because another application had to wake up.
    ///
    /// The node does not sleep at once, and maybe not at all. So go on waiting as usual:
    ///
    /// ```no_run
    /// # use core::time::Duration;
    /// # use amigo_mesh::handle::{Either, Mesh, Message, Subscription, select};
    /// # use embedded_hal_async::delay::DelayNs;
    /// # async fn save() {}
    /// # async fn measure() {}
    /// # async fn carry_out(command: Message) {}
    /// # async fn run(mesh: Mesh, mut delay: impl DelayNs, mut commands: Subscription) {
    /// loop {
    ///     measure().await;
    ///     save().await;
    ///     mesh.can_sleep(Some(Duration::from_secs(900)));
    ///     match select(commands.next(), delay.delay_ms(900_000)).await {
    ///         Either::First(command) => carry_out(command).await,
    ///         Either::Second(()) => mesh.busy(),
    ///     }
    /// }
    /// # }
    /// ```
    ///
    /// The application counts as busy again, until its next report:
    ///
    /// - when it takes a message out of a [`Subscription`](crate::subscribe::Subscription) or a
    ///   request out of a [`SensorSetting`](super::SensorSetting). As long as one waits there, the
    ///   node stays awake too. So none is lost between its arrival and the next report.
    /// - when `wake_after` is over and the node was awake all the time.
    ///
    /// The time counts from this call. The last report stays when the application ends, so call
    /// this before you return. Two tasks of one application share its report.
    pub fn can_sleep(&self, wake_after: Option<Duration>) {
        let new = Report::New(wake_after.map(to_core));
        self.hand_over(|tables| {
            if let Some(report) = tables.common.sleep.reports.get_mut(self.application) {
                *report = new;
            }
        });
    }
}

/// The right to put the node to sleep. Only the main program has it, and there is only one.
///
/// Every application reports with [`Mesh::busy`] and [`Mesh::can_sleep`]. When all agree, the node
/// can sleep until the earliest of their times:
///
/// ```no_run
/// use core::time::Duration;
/// use amigo_mesh::handle::{Sleep, SleepPermit, StayAwake};
/// # use embedded_hal_async::delay::DelayNs;
/// # /// From the board.
/// # fn deep_sleep(permit: SleepPermit) -> ! { loop {} }
///
/// const LISTEN: Duration = Duration::from_secs(30);
/// const LIMIT: Duration = Duration::from_secs(600);
///
/// async fn sleep_when_possible(mut sleep: Sleep, mut delay: impl DelayNs) {
///     loop {
///         let result = match sleep.shutdown(LISTEN, Some(LIMIT)).await {
///             // One of them hangs. This device rather saves its battery.
///             Err(StayAwake::ApplicationBusy { .. }) => {
///                 sleep.shutdown_anyway(LISTEN, Duration::from_secs(900)).await
///             }
///             result => result,
///         };
///         match result {
///             Ok(permit) => deep_sleep(permit),
///             // The node itself must stay awake.
///             Err(_) => delay.delay_ms(60_000).await,
///         }
///     }
/// }
/// ```
pub struct Sleep(Mesh);

impl fmt::Debug for Sleep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Sleep")
    }
}

impl Sleep {
    /// Waits until every application can sleep, and prepares the node for deep sleep. That takes
    /// some seconds:
    ///
    /// 1. The node listens for a while, because other nodes hold messages for it and send them
    ///    when they hear it. `listen_at_most` limits this.
    /// 2. It ends everything that is still on its way, and every [`Ticket`](crate::send::Ticket)
    ///    gets its outcome.
    /// 3. It saves what must be saved, and turns the radio off.
    ///
    /// If an application becomes busy meanwhile, or a message or a request arrives for it, the
    /// sleep is called off, and this waits again.
    ///
    /// `limit` is how long the applications may keep the node awake at a stretch. After that, this
    /// returns [`StayAwake::ApplicationBusy`], and **nothing has changed**: the node and all
    /// applications go on. The main program then decides. It can call this again and stay awake, or
    /// call [`shutdown_anyway`](Self::shutdown_anyway). Without a limit, one that hangs keeps the
    /// node awake until the battery is empty.
    ///
    /// If this or the permit is dropped, the node goes on, and turns its radio on again if it was
    /// off already. What was ended in step 2 stays so.
    pub async fn shutdown(
        &mut self,
        listen_at_most: Duration,
        limit: Option<Duration>,
    ) -> Result<SleepPermit, StayAwake> {
        let limit = limit.map(to_core);
        self.ask(listen_at_most, How::WhenAllCan { limit }).await
    }

    /// The same without asking the applications. The node wakes up after `wake_after`, or earlier
    /// if one of those that can sleep wants it.
    ///
    /// **Applications that are busy lose what they have not saved**, and every message that they
    /// have not read, also signed commands. Further commands and requests to change a setting are
    /// refused from now on, and their senders are told. Commands to the node itself still work
    /// while it listens.
    pub async fn shutdown_anyway(
        &mut self,
        listen_at_most: Duration,
        wake_after: Duration,
    ) -> Result<SleepPermit, StayAwake> {
        let wake_after = to_core(wake_after);
        self.ask(listen_at_most, How::Anyway { wake_after }).await
    }

    async fn ask(&mut self, listen_at_most: Duration, how: How) -> Result<SleepPermit, StayAwake> {
        let mesh = self.0;
        let number = mesh.hand_over(|tables| {
            let slot = &mut tables.common.sleep;
            slot.go_on();
            slot.number = slot.number.wrapping_add(1);
            slot.state = State::Asked(Asked {
                listen_at_most,
                how,
                busy_since: None,
            });
            slot.number
        });
        // Until the answer is here, dropping this does the same as dropping the permit.
        let mut permit = SleepPermit {
            mesh,
            number,
            wake_after: None,
        };
        let wake_after = poll_fn(|cx| {
            let mut waker = Some(cx.waker().clone());
            let answer = mesh.with(|tables| {
                let slot = &mut tables.common.sleep;
                match slot.state {
                    State::Ready { wake_after, .. } => {
                        slot.state = State::Permitted;
                        Some(Ok(wake_after))
                    }
                    State::Refused(reason) => {
                        slot.state = State::Awake;
                        Some(Err(reason))
                    }
                    _ => {
                        core::mem::swap(&mut slot.waker, &mut waker);
                        None
                    }
                }
            });
            answer.map_or(Poll::Pending, Poll::Ready)
        })
        .await?;
        permit.wake_after = wake_after.map(from_core);
        Ok(permit)
    }
}

/// The right to put the chip to sleep: everything is saved and the radio is off.
///
/// Give it to the function of the board that sleeps, which never returns. Until then, every
/// message to send fails with [`ShuttingDown`](crate::send::FailReason::ShuttingDown). If this is
/// dropped instead, the node turns its radio on again and goes on.
#[must_use = "dropped, the node stays awake"]
pub struct SleepPermit {
    mesh: Mesh,
    number: u32,
    wake_after: Option<Duration>,
}

impl Drop for SleepPermit {
    fn drop(&mut self) {
        let _old = self.mesh.hand_over(|tables| {
            let slot = &mut tables.common.sleep;
            // Otherwise the main program has asked again, and this is an old one.
            if slot.number != self.number {
                return None;
            }
            slot.go_on();
            slot.waker.take()
        });
    }
}

impl fmt::Debug for SleepPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SleepPermit({:?})", self.wake_after)
    }
}

impl SleepPermit {
    /// How long to sleep: at least a second, and what has passed since the applications reported
    /// is taken off. `None` if no application wants to be woken. Then only something else can do
    /// it, such as a button.
    pub const fn wake_after(&self) -> Option<Duration> {
        self.wake_after
    }
}

/// Why the node stays awake.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StayAwake {
    /// The limit is over, and an application is still busy.
    ApplicationBusy {
        /// Its place in what [`Applications::split`] returned. There can be others after it.
        place: usize,
    },
    /// The node relays for others.
    Relaying,
    /// The node is not set up to sleep.
    NotAllowed,
    /// The firmware is new and has not proved itself yet. Sleeping would undo the update.
    NewFirmware,
    /// Something could not be saved. Try again later.
    SaveFailed,
}

impl fmt::Display for StayAwake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ApplicationBusy { place } => return write!(f, "application {place} is busy"),
            Self::Relaying => "the node relays",
            Self::NotAllowed => "not set up to sleep",
            Self::NewFirmware => "new firmware is on trial",
            Self::SaveFailed => "saving failed",
        })
    }
}

impl core::error::Error for StayAwake {}

pub(crate) struct SleepSlot {
    reports: [Report; APPLICATIONS],
    applications: usize,
    state: State,
    /// Of the last request, so that an old permit does not end a new one.
    number: u32,
    /// The node was ready to sleep, and nobody will put it to sleep any more.
    goes_on: bool,
    waker: Option<Waker>,
}

#[derive(Clone, Copy)]
enum State {
    Awake,
    Asked(Asked),
    /// The main program has not seen it yet.
    Ready {
        asked: Asked,
        wake_after: Option<CoreDuration>,
    },
    Refused(StayAwake),
    /// There is a [`SleepPermit`].
    Permitted,
}

#[derive(Clone, Copy)]
struct Asked {
    listen_at_most: Duration,
    how: How,
    /// Since when an application keeps the node awake.
    busy_since: Option<Instant>,
}

#[derive(Clone, Copy)]
enum How {
    WhenAllCan { limit: Option<CoreDuration> },
    Anyway { wake_after: CoreDuration },
}

/// What the node has to do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SleepRequest {
    pub listen_at_most: Duration,
    /// As in [`SleepPermit::wake_after`], if it slept now.
    pub wake_after: Option<Duration>,
}

impl SleepSlot {
    pub(crate) const AWAKE: Self = Self {
        reports: [Report::Busy; APPLICATIONS],
        applications: 1,
        state: State::Awake,
        number: 0,
        goes_on: false,
        waker: None,
    };

    fn go_on(&mut self) {
        self.goes_on |= matches!(self.state, State::Ready { .. } | State::Permitted);
        self.state = State::Awake;
    }

    pub(crate) fn busy(&mut self, application: usize) {
        if let Some(report) = self.reports.get_mut(application) {
            *report = Report::Busy;
        }
        if matches!(self.state, State::Ready { .. }) {
            self.take_back();
        }
    }

    /// At the last moment: the main program has no permit yet, and waits on.
    #[cold]
    #[inline(never)]
    fn take_back(&mut self) {
        if let State::Ready { asked, .. } = self.state
            && matches!(asked.how, How::WhenAllCan { .. })
        {
            self.go_on();
            self.state = State::Asked(asked);
        }
    }

    /// The node sleeps without asking the applications, so they must not be given anything that
    /// cannot be lost.
    pub(crate) const fn refuses_commands(&self) -> bool {
        matches!(
            self.state,
            State::Asked(Asked {
                how: How::Anyway { .. },
                ..
            })
        )
    }

    /// From here on, the time of new reports counts.
    fn see_reports(&mut self, now: Instant) {
        for report in few(&mut self.reports) {
            if let Report::New(wake_after) = *report {
                *report = Report::Until(wake_after.map(|time| now + time));
            }
        }
    }

    /// The time until the first application must be awake.
    fn wake_after(&mut self, now: Instant) -> Option<CoreDuration> {
        let mut first = match self.state {
            State::Asked(Asked {
                how: How::Anyway { wake_after },
                ..
            }) => Some(wake_after.max(SHORTEST)),
            _ => None,
        };
        for report in few(&mut self.reports) {
            if let Report::Until(Some(time)) = *report {
                let left = time.since(now);
                if left >= SHORTEST && first.is_none_or(|first| left < first) {
                    first = Some(left);
                }
            }
        }
        first
    }
}

fn from_core(time: CoreDuration) -> Duration {
    Duration::from_micros(time.as_micros())
}

/// Whether this application keeps the node awake.
fn is_busy(tables: &mut Tables<'_>, application: usize, now: Instant) -> bool {
    let said = match tables.common.sleep.reports.get(application) {
        Some(Report::Busy) => true,
        Some(Report::Until(Some(time))) => time.since(now) < SHORTEST,
        _ => false,
    };
    let mut subscriptions = few(tables.subscriptions).iter();
    let mut settings = few(&mut tables.common.settings).iter();
    said || subscriptions.any(|slot| slot.keeps_awake(application))
        || settings.any(|slot| slot.keeps_awake(application))
}

/// The side of the mesh task.
impl Mesh {
    /// True once after the node was ready to sleep, if it has to go on after all: the radio must be
    /// on again and messages accepted. Look at this before [`sleep_request`](Self::sleep_request),
    /// because the main program may have asked again.
    pub(crate) fn goes_on(self) -> bool {
        self.with(|tables| core::mem::take(&mut tables.common.sleep.goes_on))
    }

    /// Whether the node shall prepare to sleep. If this becomes `None` before
    /// [`answer_sleep`](Self::answer_sleep), the sleep is called off and the node goes on.
    ///
    /// Call it each time there is work and at least once a second, also if nobody wants to sleep:
    /// it starts the time of each report and ends a limit.
    pub(crate) fn sleep_request(self, now: Instant) -> Option<SleepRequest> {
        // Mostly it ends here.
        let applications = self.with(|tables| {
            let slot = &mut tables.common.sleep;
            slot.see_reports(now);
            matches!(slot.state, State::Asked(_)).then_some(slot.applications)
        })?;
        // Each in a lock of its own. Whoever reports something else meanwhile wakes the mesh task,
        // which calls this again, and `answer_sleep` looks at all of them at once.
        let busy = (0..applications)
            .find(|application| self.with(|mut tables| is_busy(&mut tables, *application, now)));
        let (request, waker) = self.with(|tables| {
            let slot = &mut tables.common.sleep;
            let State::Asked(asked) = &mut slot.state else {
                return (None, None);
            };
            if let (How::WhenAllCan { limit }, Some(place)) = (asked.how, busy) {
                let since = *asked.busy_since.get_or_insert(now);
                if limit.is_some_and(|limit| now.since(since) >= limit) {
                    slot.state = State::Refused(StayAwake::ApplicationBusy { place });
                    return (None, slot.waker.take());
                }
                return (None, None);
            }
            asked.busy_since = None;
            (Some(asked.listen_at_most), None)
        });
        wake(waker);
        let listen_at_most = request?;
        let wake_after = self.with(|tables| tables.common.sleep.wake_after(now));
        Some(SleepRequest {
            listen_at_most,
            wake_after: wake_after.map(from_core),
        })
    }

    /// `Ok` when everything is saved and the radio is off. False if the node must go on after all,
    /// because nobody waits for the answer, or an application has become busy.
    #[must_use]
    pub(crate) fn answer_sleep(self, now: Instant, answer: Result<(), StayAwake>) -> bool {
        let (taken, waker) = self.with(|mut tables| {
            let State::Asked(asked) = tables.common.sleep.state else {
                return (false, None);
            };
            if answer.is_ok() {
                // All at the same moment. That takes long, but the radio is off.
                tables.common.sleep.see_reports(now);
                let applications = tables.common.sleep.applications;
                if matches!(asked.how, How::WhenAllCan { .. })
                    && (0..applications).any(|place| is_busy(&mut tables, place, now))
                {
                    return (false, None);
                }
            }
            let slot = &mut tables.common.sleep;
            slot.state = match answer {
                Ok(()) => State::Ready {
                    asked,
                    wake_after: slot.wake_after(now),
                },
                Err(reason) => State::Refused(reason),
            };
            (true, slot.waker.take())
        });
        wake(waker);
        taken
    }
}
