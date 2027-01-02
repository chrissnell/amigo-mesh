//! Going to sleep.

use core::fmt;
use core::future::poll_fn;
use core::task::{Poll, Waker};
use core::time::Duration;

use super::Mesh;
use super::shared::wake;

/// The right to put the chip to sleep: everything is saved and the radio is off.
///
/// Give it to the function of the board that sleeps, which never returns. Until then, every
/// message to send fails with [`ShuttingDown`](crate::send::FailReason::ShuttingDown). If this is
/// dropped instead, the node turns its radio on again and goes on.
#[must_use = "dropped, the node stays awake"]
pub struct SleepPermit {
    mesh: Mesh,
    wake_after: Duration,
}

impl Drop for SleepPermit {
    fn drop(&mut self) {
        self.mesh.hand_over(|tables| tables.common.sleep.go_on());
    }
}

impl fmt::Debug for SleepPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SleepPermit({:?})", self.wake_after)
    }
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
    /// The node was ready to sleep, and nobody will put it to sleep any more.
    goes_on: bool,
    waker: Option<Waker>,
}

#[derive(Clone, Copy)]
enum State {
    Awake,
    Asked(SleepRequest),
    /// The application has not seen it yet.
    Answered(Result<(), StayAwake>),
    /// There is a [`SleepPermit`].
    Permitted,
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
        goes_on: false,
        waker: None,
    };

    fn go_on(&mut self) {
        self.goes_on |= matches!(self.state, State::Answered(Ok(())) | State::Permitted);
        self.state = State::Awake;
    }
}

/// Ends the request if the application does not wait any more, also if it has an answer that the
/// application has not seen.
struct Asking(Mesh);

impl Drop for Asking {
    fn drop(&mut self) {
        let _old = self.0.hand_over(|tables| {
            tables.common.sleep.go_on();
            tables.common.sleep.waker.take()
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
    /// If this or the permit is dropped, the node goes on, and turns its radio on again if it was
    /// off already. What was ended in step 2 stays so.
    pub async fn shutdown(
        &self,
        wake_after: Duration,
        listen_at_most: Duration,
    ) -> Result<SleepPermit, StayAwake> {
        SleepPermit::ask(*self, wake_after, listen_at_most).await
    }
}

impl SleepPermit {
    async fn ask(
        mesh: Mesh,
        wake_after: Duration,
        listen_at_most: Duration,
    ) -> Result<Self, StayAwake> {
        let wake_after = wake_after.max(Duration::from_secs(1));
        let free = mesh.hand_over(|tables| {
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
        let asking = Asking(mesh);
        let result = poll_fn(|cx| {
            let mut waker = Some(cx.waker().clone());
            let answer = asking.0.with(|tables| {
                let slot = &mut tables.common.sleep;
                if let State::Answered(answer) = slot.state {
                    slot.state = match answer {
                        Ok(()) => State::Permitted,
                        Err(_) => State::Awake,
                    };
                    return Some(answer);
                }
                core::mem::swap(&mut slot.waker, &mut waker);
                None
            });
            answer.map_or(Poll::Pending, Poll::Ready)
        })
        .await;
        // From here on, the permit does the same.
        core::mem::forget(asking);
        result.map(|()| Self { mesh, wake_after })
    }
}

/// The side of the mesh task.
#[cfg_attr(
    not(any(test, feature = "fake")),
    allow(dead_code, reason = "called by the mesh task")
)]
impl Mesh {
    /// True once after the node was ready to sleep, if it has to go on after all: the radio must be
    /// on again and messages accepted. Look at this before [`sleep_request`](Self::sleep_request),
    /// because the application may have asked again.
    pub(crate) fn goes_on(self) -> bool {
        self.with(|tables| core::mem::take(&mut tables.common.sleep.goes_on))
    }

    /// What an application waits for. `None` as soon as it does not wait any more.
    pub(crate) fn sleep_request(self) -> Option<SleepRequest> {
        self.with(|tables| match tables.common.sleep.state {
            State::Asked(request) => Some(request),
            _ => None,
        })
    }

    /// False if nobody waits for it any more. After `Ok` the node must then go on, as for
    /// [`goes_on`](Self::goes_on).
    #[must_use]
    pub(crate) fn answer_sleep(self, answer: Result<(), StayAwake>) -> bool {
        let (waits, waker) = self.with(|tables| {
            let slot = &mut tables.common.sleep;
            if !matches!(slot.state, State::Asked(_)) {
                return (false, None);
            }
            slot.state = State::Answered(answer);
            (true, slot.waker.take())
        });
        wake(waker);
        waits
    }
}
