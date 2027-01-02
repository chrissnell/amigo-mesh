//! The memory between the applications and the mesh task.
//!
//! Each side only leaves something here and wakes the other. All of it is behind one lock, which
//! turns interrupts off, so nothing in it runs code of an application: no filters, no `Debug`, and
//! no wakers, which are cloned before the lock and woken after it.
//!
//! How long interrupts are off depends mostly on how much code runs in the lock. It is in flash,
//! and each 32 bytes that are not in the cache take about 2 us, as long as hundreds of
//! instructions. So code in the lock is small: loops are not unrolled, see [`few`], and what can
//! be worked out before or after the lock is.

use core::future::Future;
use core::hint::black_box;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use core::time::Duration;

use amigo_core::limits::{PORTS, SENSOR_SETTINGS, TELEMETRY_VALUES};
use amigo_core::{EpochSecs, ReplyHandle, ShortBytes, ShortStr};
use amigo_proto::PublicKey;
use embassy_sync::blocking_mutex::CriticalSectionMutex;

use super::Mesh;
use super::kv::{Backend, KvSlot};
use super::sleep::SleepSlot;
use super::telemetry::{SettingSlot, ValueSlot};
use crate::send::{MAX_REPLY, SendSlot};
use crate::snapshot::{Channel, Contact, Listener, Status};
use crate::subscribe::{PortSlot, RawPacket, RawState, Received, ReplyError, SubscriptionSlot};

/// Questions that can wait for the mesh task at the same time. The last place is only for
/// [`Question::Reply`], because there is little time for an answer.
pub(crate) const QUESTIONS: usize = 5;
/// Futures that are woken when there is a place for another question. If there are more, they take
/// turns.
const WAITING: usize = 8;
/// See [`Mesh::changes`].
pub const LISTENERS: usize = 4;

/// The memory for all applications of a node. `main` makes one, in a `static`, and lends it to
/// the node.
///
/// **All applications share these places**, and one that keeps them takes them from the others. So
/// add up what each needs at most.
///
/// - `SUBSCRIPTIONS`: how many there can be at the same time, up to 16.
/// - `QUEUE`: messages that wait in each. One takes about 250 bytes.
/// - `SENDS`: messages that are on their way, or whose [`Ticket`](crate::send::Ticket) is still
///   kept. One takes about 220 bytes. A message with
///   [`hold_until_heard`](crate::send::Outgoing::hold_until_heard) keeps its place for as long as
///   it is held, also without a ticket.
/// - `RAW`: packets that wait in the [raw feed](Mesh::raw_feed). Without any, there is none.
pub struct AppResources<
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
    pub waiting: [Option<Waker>; WAITING],
    pub listeners: [Listener; LISTENERS],
    pub ports: [PortSlot; PORTS],
    pub values: [ValueSlot; TELEMETRY_VALUES],
    pub settings: [SettingSlot; SENSOR_SETTINGS],
    pub sleep: SleepSlot,
    pub kv: KvSlot,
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
    AppResources<SUBSCRIPTIONS, QUEUE, SENDS, RAW>
{
    const SIZES: () = {
        // The mesh task goes through all of them each time.
        assert!(SUBSCRIPTIONS <= 16, "at most 16 subscriptions");
        assert!(QUEUE <= 255, "counted in one byte");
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
                    waiting: [const { None }; WAITING],
                    listeners: [const { Listener::FREE }; LISTENERS],
                    ports: [PortSlot::FREE; PORTS],
                    values: [const { ValueSlot::FREE }; TELEMETRY_VALUES],
                    settings: [const { SettingSlot::FREE }; SENSOR_SETTINGS],
                    sleep: SleepSlot::AWAKE,
                    kv: KvSlot::CLOSED,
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
    for AppResources<SUBSCRIPTIONS, QUEUE, SENDS, RAW>
{
    fn default() -> Self {
        Self::new()
    }
}

/// Hides the sizes of [`AppResources`] from [`Mesh`].
pub(super) trait Cell: Backend {
    /// Calls `f` once, with interrupts off.
    fn with(&self, f: &mut dyn FnMut(Tables<'_>));
}

impl<const SUBSCRIPTIONS: usize, const QUEUE: usize, const SENDS: usize, const RAW: usize> Cell
    for AppResources<SUBSCRIPTIONS, QUEUE, SENDS, RAW>
{
    // The only lock of this interface, and interrupts are off in it. No code of an application runs
    // here: `f` is always from this crate and only moves data. Filters run after a message was
    // taken out, and wakers are cloned before the lock, and woken or dropped after it.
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

/// All of `items`, for a loop in the lock. It hides their number from the compiler, which would
/// otherwise write the loop out as a long piece of code.
pub(crate) fn few<T>(items: &mut [T]) -> &mut [T] {
    let len = black_box(items.len());
    items.get_mut(..len).unwrap_or_default()
}

// ---- Questions ----

/// What only the mesh task can answer, because it has the tables.
#[derive(Clone)]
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
        let mut waker = Some(cx.waker().clone());
        let Some(id) = self.id else {
            let question = self.question.clone();
            self.id = self.mesh.hand_over(|tables| {
                let (general, for_replies) = tables.common.questions.split_at_mut(QUESTIONS - 1);
                let (first, places) = match question {
                    Some(Question::Reply { .. }) => (general.len(), for_replies),
                    _ => (0, general),
                };
                let mut places = (first..).zip(few(places));
                let free = places.find(|(_, slot)| matches!(slot.state, QuestionState::Free));
                let Some((place, slot)) = free else {
                    wait_for_place(&mut tables.common.waiting, &mut waker);
                    return None;
                };
                slot.number = slot.number.wrapping_add(1);
                slot.state = QuestionState::Asked(question?);
                core::mem::swap(&mut slot.waker, &mut waker);
                Some(QuestionId {
                    place,
                    number: slot.number,
                })
            });
            if self.id.is_none() {
                // One that had to go, so that it asks again.
                wake(waker.filter(|waker| !waker.will_wake(cx.waker())));
            }
            return Poll::Pending;
        };
        let answer = self.mesh.with(|tables| {
            let slot = tables.common.questions.get_mut(id.place)?;
            if let QuestionState::Answered(answer) = &slot.state {
                return Some(answer.clone());
            }
            core::mem::swap(&mut slot.waker, &mut waker);
            None
        });
        answer.map_or(Poll::Pending, Poll::Ready)
    }
}

/// Puts `waker` into the list, and takes out one for the same task or, if the list is full, the
/// oldest. Not a part of the code around it, because it is rarely needed.
#[cold]
#[inline(never)]
fn wait_for_place(waiting: &mut [Option<Waker>; WAITING], waker: &mut Option<Waker>) {
    let same = |old: &Option<Waker>| match (old, &*waker) {
        (Some(old), Some(new)) => old.will_wake(new),
        _ => false,
    };
    let place = waiting.iter().position(same);
    match place.or_else(|| waiting.iter().position(Option::is_none)) {
        Some(place) => {
            if let Some(place) = waiting.get_mut(place) {
                core::mem::swap(place, waker);
            }
        }
        None => {
            waiting.rotate_left(1);
            let [.., last] = waiting;
            core::mem::swap(last, waker);
        }
    }
}

impl Drop for Ask {
    fn drop(&mut self) {
        let Some(id) = self.id else { return };
        let (_old, waiting) = self.mesh.with(|tables| {
            let old = tables.common.questions.get_mut(id.place).and_then(|slot| {
                slot.state = QuestionState::Free;
                slot.waker.take()
            });
            (old, core::mem::take(&mut tables.common.waiting))
        });
        waiting.into_iter().for_each(wake);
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
impl Mesh {
    /// Ready if an application has left something since the last time. The mesh task then looks at
    /// everything: [`port_room`](Self::port_room), [`text_listeners`](Self::text_listeners),
    /// [`goes_on`](Self::goes_on), [`sleep_request`](Self::sleep_request) and all `take_`
    /// functions.
    pub(crate) fn poll_work(self, cx: &mut Context<'_>) -> Poll<()> {
        let mut waker = Some(cx.waker().clone());
        let work = self.with(|tables| {
            core::mem::swap(&mut tables.common.mesh_task, &mut waker);
            core::mem::take(&mut tables.common.work)
        });
        if work { Poll::Ready(()) } else { Poll::Pending }
    }

    pub(crate) fn take_question(self, only_replies: bool) -> Option<(QuestionId, Question)> {
        let first = if only_replies { QUESTIONS - 1 } else { 0 };
        self.with(|tables| {
            let places = few(&mut tables.common.questions).iter_mut().enumerate();
            let mut places = places.skip(first);
            let (place, slot) =
                places.find(|(_, slot)| matches!(slot.state, QuestionState::Asked(_)))?;
            let number = slot.number;
            match core::mem::replace(&mut slot.state, QuestionState::Taken) {
                QuestionState::Asked(question) => Some((QuestionId { place, number }, question)),
                _ => None,
            }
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
