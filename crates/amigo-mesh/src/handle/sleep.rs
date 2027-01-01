//! Going to sleep.

use core::fmt;
use core::future::poll_fn;
use core::task::{Poll, Waker};
use core::time::Duration;

use super::Mesh;
use super::shared::wake;

/// The right to put the chip to sleep: everything is saved and the radio is off.
///
/// Give it to the function of the board that sleeps. Until then, every message to send fails with
/// [`ShuttingDown`](crate::send::FailReason::ShuttingDown).
#[derive(Debug, PartialEq, Eq)]
#[must_use = "the radio stays off until the chip has slept or restarts"]
pub struct SleepPermit {
    wake_after: Duration,
}

impl SleepPermit {
    /// How long to sleep. At least a second, because the chip cannot sleep for less.
    pub const fn wake_after(&self) -> Duration {
        self.wake_after
    }
}

/// Why the node stays awake.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StayAwake {
    /// A signed command or a request to change a setting has arrived and waits for the
    /// application. Carry it out, and then ask again.
    CommandWaits,
    /// The node relays for others.
    Relaying,
    /// `main` did not say that this node sleeps.
    NotAllowed,
    /// The firmware is new and has not proved itself yet. Sleeping would undo the update.
    NewFirmware,
    /// Something could not be saved. Try again later.
    SaveFailed,
    /// Somebody else has asked already.
    Busy,
}

impl fmt::Display for StayAwake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CommandWaits => "a command waits",
            Self::Relaying => "the node relays",
            Self::NotAllowed => "not set up to sleep",
            Self::NewFirmware => "new firmware is on trial",
            Self::SaveFailed => "saving failed",
            Self::Busy => "asked already",
        })
    }
}

impl core::error::Error for StayAwake {}

pub(crate) struct SleepSlot {
    state: State,
    waker: Option<Waker>,
}

#[derive(Clone, Copy)]
enum State {
    Awake,
    Asked(SleepRequest),
    Answered(Result<(), StayAwake>),
}

/// What [`Mesh::shutdown`] was called with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "fake")),
    allow(dead_code, reason = "read by the mesh task")
)]
pub(crate) struct SleepRequest {
    pub wake_after: Duration,
    pub listen_at_most: Duration,
}

impl SleepSlot {
    pub(crate) const AWAKE: Self = Self {
        state: State::Awake,
        waker: None,
    };
}

/// Ends the request if the application does not wait any more.
struct Asking(Mesh);

impl Drop for Asking {
    fn drop(&mut self) {
        let _old = self.0.hand_over(|tables| {
            core::mem::replace(&mut tables.common.sleep, SleepSlot::AWAKE).waker
        });
    }
}

impl Mesh {
    /// Prepares the node for deep sleep of this length. It takes some seconds:
    ///
    /// 1. The node listens for a while, because other nodes hold messages for it and send them
    ///    when they hear it. `listen_at_most` limits this.
    /// 2. It ends everything that is still on its way, and every [`Ticket`](crate::send::Ticket)
    ///    gets its outcome.
    /// 3. It saves what must be saved, and turns the radio off.
    ///
    /// If a signed command or a request to change a setting arrives, this returns
    /// [`StayAwake::CommandWaits`] at once, so that none is lost. Other messages that wait in a
    /// [`Subscription`](crate::subscribe::Subscription) are lost. So the end of a battery
    /// application looks like this:
    ///
    /// ```no_run
    /// # use core::time::Duration;
    /// # use amigo_mesh::handle::{Mesh, Message, SleepPermit, StayAwake, Subscription};
    /// # async fn carry_out(command: Message) {}
    /// # async fn end(mesh: Mesh, mut commands: Subscription) -> Result<SleepPermit, StayAwake> {
    /// loop {
    ///     while let Some(command) = commands.try_next() {
    ///         carry_out(command).await;
    ///     }
    ///     match mesh.shutdown(Duration::from_secs(900), Duration::from_secs(30)).await {
    ///         Err(StayAwake::CommandWaits) => {}
    ///         result => return result,
    ///     }
    /// }
    /// # }
    /// ```
    ///
    /// If this is dropped before it returns, the node goes on as before.
    pub async fn shutdown(
        &self,
        wake_after: Duration,
        listen_at_most: Duration,
    ) -> Result<SleepPermit, StayAwake> {
        let wake_after = wake_after.max(Duration::from_secs(1));
        let free = self.hand_over(|tables| {
            let free = matches!(tables.common.sleep.state, State::Awake);
            if free {
                tables.common.sleep.state = State::Asked(SleepRequest {
                    wake_after,
                    listen_at_most,
                });
            }
            free
        });
        if !free {
            return Err(StayAwake::Busy);
        }
        let asking = Asking(*self);
        let result = poll_fn(|cx| {
            let waker = cx.waker().clone();
            let (answer, _old) = asking.0.with(|tables| {
                let slot = &mut tables.common.sleep;
                match slot.state {
                    State::Answered(answer) => (Some(answer), None),
                    _ => (None, slot.waker.replace(waker)),
                }
            });
            answer.map_or(Poll::Pending, Poll::Ready)
        })
        .await;
        result.map(|()| SleepPermit { wake_after })
    }
}

/// The side of the mesh task.
#[cfg_attr(
    not(any(test, feature = "fake")),
    allow(dead_code, reason = "called by the mesh task")
)]
impl Mesh {
    /// What an application waits for. `None` as soon as it does not wait any more.
    pub(crate) fn sleep_request(self) -> Option<SleepRequest> {
        self.with(|tables| match tables.common.sleep.state {
            State::Asked(request) => Some(request),
            _ => None,
        })
    }

    pub(crate) fn answer_sleep(self, answer: Result<(), StayAwake>) {
        let waker = self.with(|tables| {
            let slot = &mut tables.common.sleep;
            if !matches!(slot.state, State::Asked(_)) {
                return None;
            }
            slot.state = State::Answered(answer);
            slot.waker.take()
        });
        wake(waker);
    }
}
