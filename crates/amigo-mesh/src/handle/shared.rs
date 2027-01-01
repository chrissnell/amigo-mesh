//! The memory between the applications and the mesh task.
//!
//! Each side only leaves something here and wakes the other. All of it is behind one lock, which
//! turns interrupts off, so nothing in it runs code of an application: no filters, no `Debug`, and
//! no wakers, which are cloned before the lock and woken after it.

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use core::time::Duration;

use amigo_core::limits::{SENSOR_SETTINGS, TELEMETRY_VALUES};
use amigo_core::{EpochSecs, ReplyHandle, ShortBytes, ShortStr};
use amigo_proto::PublicKey;
use embassy_sync::blocking_mutex::CriticalSectionMutex;

use super::Mesh;
use super::sleep::SleepSlot;
use super::telemetry::{SettingSlot, ValueSlot};
use crate::send::{MAX_REPLY, SendSlot};
use crate::snapshot::{Channel, Contact, Listener, Status};
use crate::subscribe::{RawPacket, RawState, Received, ReplyError, SubscriptionSlot};

/// Questions that can wait for the mesh task at the same time.
const QUESTIONS: usize = 4;
/// See [`Mesh::changes`].
pub const LISTENERS: usize = 4;

/// The memory for all applications of a node. `main` makes one, in a `static`, and lends it to
/// the node.
///
/// - `SUBSCRIPTIONS`: how many there can be at the same time.
/// - `QUEUE`: messages that wait in each. One takes about 250 bytes.
/// - `SENDS`: messages that are on their way, or whose [`Ticket`](crate::send::Ticket) is still
///   kept. One takes about 220 bytes.
/// - `RAW`: packets that wait in the [raw feed](Mesh::raw_feed). Without any, there is none.
pub struct Resources<
    const SUBSCRIPTIONS: usize = 8,
    const QUEUE: usize = 4,
    const SENDS: usize = 8,
    const RAW: usize = 0,
> {
    memory: CriticalSectionMutex<Memory<SUBSCRIPTIONS, QUEUE, SENDS, RAW>>,
}

struct Memory<const SUBSCRIPTIONS: usize, const QUEUE: usize, const SENDS: usize, const RAW: usize>
{
    subscriptions: [SubscriptionSlot; SUBSCRIPTIONS],
    messages: [[Option<Received>; QUEUE]; SUBSCRIPTIONS],
    sends: [SendSlot; SENDS],
    raw: [Option<RawPacket>; RAW],
    common: Common,
}

/// What does not depend on the sizes that `main` chose.
pub(crate) struct Common {
    pub questions: [QuestionSlot; QUESTIONS],
    pub listeners: [Listener; LISTENERS],
    pub values: [ValueSlot; TELEMETRY_VALUES],
    pub settings: [SettingSlot; SENSOR_SETTINGS],
    pub sleep: SleepSlot,
    pub raw: RawState,
    pub status: Status,
    pub time: Option<EpochSecs>,
    /// The mesh task has not looked since something was left for it.
    pub work: bool,
    pub mesh_task: Option<Waker>,
}

/// Everything, without its sizes in the type.
pub(crate) struct Tables<'a> {
    pub subscriptions: &'a mut [SubscriptionSlot],
    /// The same number of places for each subscription, one after the other.
    pub messages: &'a mut [Option<Received>],
    pub sends: &'a mut [SendSlot],
    pub raw: &'a mut [Option<RawPacket>],
    pub common: &'a mut Common,
}

impl<const SUBSCRIPTIONS: usize, const QUEUE: usize, const SENDS: usize, const RAW: usize>
    Resources<SUBSCRIPTIONS, QUEUE, SENDS, RAW>
{
    const SIZES: () = {
        assert!(SUBSCRIPTIONS <= 255 && QUEUE <= 255, "counted in one byte");
        assert!(QUEUE > 0, "a subscription needs room for a message");
        assert!(SENDS <= 255, "the number of a send is one byte");
    };

    /// Empty.
    pub const fn new() -> Self {
        let () = Self::SIZES;
        Self {
            memory: CriticalSectionMutex::new(Memory {
                subscriptions: [const { SubscriptionSlot::FREE }; SUBSCRIPTIONS],
                messages: [const { [const { None }; QUEUE] }; SUBSCRIPTIONS],
                sends: [const { SendSlot::FREE }; SENDS],
                raw: [const { None }; RAW],
                common: Common {
                    questions: [const { QuestionSlot::FREE }; QUESTIONS],
                    listeners: [const { Listener::FREE }; LISTENERS],
                    values: [const { ValueSlot::FREE }; TELEMETRY_VALUES],
                    settings: [const { SettingSlot::FREE }; SENSOR_SETTINGS],
                    sleep: SleepSlot::AWAKE,
                    raw: RawState::FREE,
                    status: Status::STARTING,
                    time: None,
                    work: false,
                    mesh_task: None,
                },
            }),
        }
    }
}

impl<const SUBSCRIPTIONS: usize, const QUEUE: usize, const SENDS: usize, const RAW: usize> Default
    for Resources<SUBSCRIPTIONS, QUEUE, SENDS, RAW>
{
    fn default() -> Self {
        Self::new()
    }
}

/// Hides the sizes of [`Resources`] from [`Mesh`].
pub(super) trait Cell: Send + Sync {
    /// Calls `f` once, with interrupts off.
    fn with(&self, f: &mut dyn FnMut(Tables<'_>));
}

impl<const SUBSCRIPTIONS: usize, const QUEUE: usize, const SENDS: usize, const RAW: usize> Cell
    for Resources<SUBSCRIPTIONS, QUEUE, SENDS, RAW>
{
    // The only lock of this interface. `f` is always from this crate.
    fn with(&self, f: &mut dyn FnMut(Tables<'_>)) {
        self.memory.lock(|memory| {
            f(Tables {
                subscriptions: &mut memory.subscriptions,
                messages: memory.messages.as_flattened_mut(),
                sends: &mut memory.sends,
                raw: &mut memory.raw,
                common: &mut memory.common,
            });
        });
    }
}

// ---- Questions ----

/// What only the mesh task can answer, because it has the tables.
#[derive(Clone)]
#[cfg_attr(
    not(any(test, feature = "fake")),
    allow(dead_code, reason = "read by the mesh task")
)]
pub(crate) enum Question {
    /// The first contact in this row or a later one.
    ContactFrom(u16),
    Contact(PublicKey),
    /// The same for channels.
    ChannelFrom(u16),
    ChannelNamed(ShortStr<{ Channel::NAME }>),
    Reply {
        to: ReplyHandle,
        bytes: ShortBytes<MAX_REPLY>,
    },
}

#[derive(Clone)]
#[cfg_attr(
    not(any(test, feature = "fake")),
    allow(dead_code, reason = "made by the mesh task")
)]
pub(crate) enum Answer {
    /// With its row.
    Contact(Option<(u8, Contact)>),
    Channel(Option<Channel>),
    Reply(Result<(), ReplyError>),
}

pub(crate) struct QuestionSlot {
    /// Of the question that is here now, so that a late answer does not reach the next one.
    number: u32,
    state: QuestionState,
    waker: Option<Waker>,
}

enum QuestionState {
    Free,
    Asked(Question),
    /// The mesh task has it.
    Taken,
    Answered(Answer),
}

impl QuestionSlot {
    const FREE: Self = Self {
        number: 0,
        state: QuestionState::Free,
        waker: None,
    };
}

/// Names a question.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct QuestionId {
    place: usize,
    number: u32,
}

/// A question until its answer. Dropped before the mesh task has taken it, it was never asked.
struct Ask {
    mesh: Mesh,
    question: Option<Question>,
    id: Option<QuestionId>,
}

impl Future for Ask {
    type Output = Answer;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Answer> {
        let waker = cx.waker().clone();
        let Some(id) = self.id else {
            let question = self.question.clone();
            self.id = self.mesh.hand_over(|tables| {
                let mut places = tables.common.questions.iter_mut().enumerate();
                let (place, slot) =
                    places.find(|(_, slot)| matches!(slot.state, QuestionState::Free))?;
                slot.number = slot.number.wrapping_add(1);
                slot.state = QuestionState::Asked(question?);
                slot.waker = Some(waker);
                Some(QuestionId {
                    place,
                    number: slot.number,
                })
            });
            if self.id.is_none() {
                // The mesh task has a higher priority, so there is room soon.
                cx.waker().wake_by_ref();
            }
            return Poll::Pending;
        };
        let (answer, _old) = self.mesh.with(|tables| {
            let slot = tables.common.questions.get_mut(id.place);
            slot.map_or((None, None), |slot| match &slot.state {
                QuestionState::Answered(answer) => (Some(answer.clone()), None),
                _ => (None, slot.waker.replace(waker)),
            })
        });
        answer.map_or(Poll::Pending, Poll::Ready)
    }
}

impl Drop for Ask {
    fn drop(&mut self) {
        let Some(id) = self.id else { return };
        let _old = self.mesh.with(|tables| {
            let slot = tables.common.questions.get_mut(id.place)?;
            slot.state = QuestionState::Free;
            slot.waker.take()
        });
    }
}

impl Mesh {
    pub(crate) async fn ask(self, question: Question) -> Answer {
        Ask {
            mesh: self,
            question: Some(question),
            id: None,
        }
        .await
    }
}

/// The side of the mesh task.
#[cfg_attr(
    not(any(test, feature = "fake")),
    allow(dead_code, reason = "called by the mesh task")
)]
impl Mesh {
    /// Ready if an application has left something since the last time. The mesh task then looks at
    /// everything: [`port_room`](Self::port_room), [`text_listeners`](Self::text_listeners),
    /// [`sleep_request`](Self::sleep_request) and all `take_` functions.
    #[cfg_attr(not(test), allow(dead_code, reason = "called by the mesh task"))]
    pub(crate) fn poll_work(self, cx: &mut Context<'_>) -> Poll<()> {
        let waker = cx.waker().clone();
        let (work, _old) = self.with(|tables| {
            let old = tables.common.mesh_task.replace(waker);
            (core::mem::take(&mut tables.common.work), old)
        });
        if work { Poll::Ready(()) } else { Poll::Pending }
    }

    pub(crate) fn take_question(self) -> Option<(QuestionId, Question)> {
        self.with(|tables| {
            let mut places = tables.common.questions.iter_mut().enumerate();
            places.find_map(|(place, slot)| {
                let QuestionState::Asked(question) = &slot.state else {
                    return None;
                };
                let question = question.clone();
                slot.state = QuestionState::Taken;
                let number = slot.number;
                Some((QuestionId { place, number }, question))
            })
        })
    }

    /// Nothing happens if nobody waits for it any more.
    pub(crate) fn answer(self, id: QuestionId, answer: Answer) {
        let waker = self.with(|tables| {
            let slot = tables.common.questions.get_mut(id.place)?;
            if slot.number != id.number || !matches!(slot.state, QuestionState::Taken) {
                return None;
            }
            slot.state = QuestionState::Answered(answer);
            slot.waker.take()
        });
        wake(waker);
    }

    pub(crate) fn set_time(self, time: Option<EpochSecs>) {
        self.with(|tables| tables.common.time = time);
    }
}

pub(crate) fn wake(waker: Option<Waker>) {
    if let Some(waker) = waker {
        waker.wake();
    }
}

/// For limits in `core::time`, which applications use, and the core's own type.
pub(crate) fn to_core(time: Duration) -> amigo_radio::Duration {
    amigo_radio::Duration::from_micros(u64::try_from(time.as_micros()).unwrap_or(u64::MAX))
}
