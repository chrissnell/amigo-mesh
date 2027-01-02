//! Small values that outlast a restart.

use core::fmt;
use core::future::poll_fn;
use core::task::{Context, Poll, Waker};

use amigo_core::ShortStr;

use super::Mesh;
use super::shared::{Cell, few, wake};
use crate::kv_store::Item;

/// An application's own values in flash. Each application has its own part, named by `main`, so
/// two can use the same key.
///
/// Every task may have a copy. If several use it at the same time, they wait for each other.
#[derive(Clone, Copy)]
pub struct Kv {
    backend: &'static dyn Backend,
    app: &'static str,
}

/// Why a value was not read or saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KvError {
    /// There is no room. All values are as before. Removing one always works.
    Full,
    /// The key or the name that `main` gave is empty or too long, or the value is. See
    /// [`Kv::MAX_KEY`], [`Kv::MAX_APP`] and [`Kv::MAX_VALUE`].
    TooLong,
    /// The value has this many bytes, which is more than the buffer.
    BufferTooSmall { needed: usize },
    /// The flash does not work, or must not be written now: the supply voltage is too low, or a
    /// factory reset has begun.
    Flash,
    /// More than 12 calls wait already.
    Busy,
}

impl fmt::Display for KvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full => f.write_str("no room"),
            Self::TooLong => f.write_str("key or value too long"),
            Self::BufferTooSmall { needed } => write!(f, "the value has {needed} bytes"),
            Self::Flash => f.write_str("flash failed"),
            Self::Busy => f.write_str("too many calls at the same time"),
        }
    }
}

impl core::error::Error for KvError {}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Get,
    Set,
    Remove,
}

/// What an application asks for.
pub(crate) struct Call<'a> {
    pub operation: Operation,
    pub app: &'static str,
    pub key: &'a str,
    /// What to save, or where a value goes.
    pub value: Bytes<'a>,
}

pub(crate) enum Bytes<'a> {
    In(&'a [u8]),
    Out(&'a mut [u8]),
}

/// What is behind a [`Kv`].
pub(crate) trait Backend: Send + Sync {
    /// Called until it returns `Ready`, and then [`forget`](Self::forget). The length of a value
    /// that was asked for, which is in the buffer if it fits. `number` is the backend's own, and
    /// begins as `None`.
    fn poll(
        &self,
        cx: &mut Context<'_>,
        number: &mut Option<u32>,
        call: &mut Call<'_>,
    ) -> Poll<Result<Option<usize>, KvError>>;

    /// Nobody waits for it any more, before or after its answer.
    fn forget(&self, _number: u32) {}
}

/// Tells the backend when the call ends or is dropped.
struct Waits {
    backend: &'static dyn Backend,
    number: Option<u32>,
}

impl Drop for Waits {
    fn drop(&mut self) {
        if let Some(number) = self.number {
            self.backend.forget(number);
        }
    }
}

impl Kv {
    /// Longest key in bytes.
    pub const MAX_KEY: usize = 16;
    /// Longest value in bytes.
    pub const MAX_VALUE: usize = 256;
    /// Longest name of an application in bytes.
    pub const MAX_APP: usize = 15;

    pub(crate) const fn new(backend: &'static dyn Backend, app: &'static str) -> Self {
        Self { backend, app }
    }

    /// Reads a value into `buffer`. `None` if there is none.
    ///
    /// If the flash is damaged, this can be an older value, or none. What must never be old needs
    /// to be saved under two keys.
    pub async fn get<'b>(
        &self,
        key: &str,
        buffer: &'b mut [u8],
    ) -> Result<Option<&'b [u8]>, KvError> {
        let found = self.call(Operation::Get, key, Bytes::Out(buffer)).await?;
        let Some(needed) = found else {
            return Ok(None);
        };
        let value = buffer.get(..needed);
        value.ok_or(KvError::BufferTooSmall { needed }).map(Some)
    }

    /// Saves a value. After `Ok` it is in flash. If this is dropped or fails, or the power does,
    /// the value is the old one or the new one, and never a mixture.
    ///
    /// It takes a few milliseconds, sometimes about 100, and longer while the node receives or
    /// saves something of its own. What is there already is not written again.
    ///
    /// **Flash wears out.** Save when something has changed, and on average **not more often than
    /// once a minute**, counted over all applications, because they share the same sectors. Flash
    /// chips are made for about 100 000 erases of each sector. In the usual 64 KB that is enough
    /// for 6 million saves in the worst case, which is 12 years with one each minute. If all values
    /// are short, it is enough for many times as many.
    pub async fn set(&self, key: &str, value: &[u8]) -> Result<(), KvError> {
        if value.len() > Self::MAX_VALUE {
            return Err(KvError::TooLong);
        }
        let call = self.call(Operation::Set, key, Bytes::In(value));
        call.await.map(|_| ())
    }

    /// Removes a value, if there is one. This never fails for want of room.
    pub async fn remove(&self, key: &str) -> Result<(), KvError> {
        let call = self.call(Operation::Remove, key, Bytes::In(&[]));
        call.await.map(|_| ())
    }

    async fn call(
        &self,
        operation: Operation,
        key: &str,
        value: Bytes<'_>,
    ) -> Result<Option<usize>, KvError> {
        let fits = |name: &str, most| !name.is_empty() && name.len() <= most;
        if !fits(key, Self::MAX_KEY) || !fits(self.app, Self::MAX_APP) {
            return Err(KvError::TooLong);
        }
        let mut call = Call {
            operation,
            app: self.app,
            key,
            value,
        };
        let mut waits = Waits {
            backend: self.backend,
            number: None,
        };
        poll_fn(|cx| self.backend.poll(cx, &mut waits.number, &mut call)).await
    }
}

impl fmt::Debug for Kv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Kv({})", self.app)
    }
}

// ---- Between the applications and the store ----

/// Calls that wait for the one before them.
const WAITING: usize = 12;

/// The one call that the store works on, with its own copy of everything, and those that wait.
pub(crate) struct KvSlot {
    /// Calls so far. Each has its number, and they take turns in this order.
    calls: u32,
    /// The call that has this place.
    owner: u32,
    state: State,
    app: &'static str,
    key: ShortStr<{ Kv::MAX_KEY }>,
    value: [u8; Kv::MAX_VALUE],
    len: usize,
    waker: Option<Waker>,
    waiting: [Option<(u32, Waker)>; WAITING],
    store: Option<Waker>,
    /// There is somebody who answers.
    is_open: bool,
}

#[derive(Clone, Copy)]
enum State {
    Free,
    Asked(Operation),
    /// The store works on it.
    Taken,
    /// Whether there is a value.
    Answered(Result<bool, KvError>),
}

impl KvSlot {
    pub(super) const CLOSED: Self = Self {
        calls: 0,
        owner: 0,
        state: State::Free,
        app: "",
        key: ShortStr::EMPTY,
        value: [0; Kv::MAX_VALUE],
        len: 0,
        waker: None,
        waiting: [const { None }; WAITING],
        store: None,
        is_open: false,
    };

    fn is_next(&mut self, number: u32) -> bool {
        let mut waiting = few(&mut self.waiting).iter().flatten();
        matches!(self.state, State::Free) && !waiting.any(|(other, _)| *other < number)
    }

    /// The entry must be dropped or woken after the lock.
    fn leave(&mut self, number: u32) -> Option<(u32, Waker)> {
        let is_own = |entry: &&mut Option<(u32, Waker)>| {
            entry
                .as_ref()
                .is_some_and(|(waiting, _)| *waiting == number)
        };
        few(&mut self.waiting).iter_mut().find(is_own)?.take()
    }

    /// Whose turn it is, if the place is free. It keeps its entry until it has the place.
    fn wake_next(&mut self) -> Option<Waker> {
        if !matches!(self.state, State::Free) {
            return None;
        }
        let waiting = few(&mut self.waiting).iter_mut().flatten();
        let (_, waker) = waiting.min_by_key(|(number, _)| *number)?;
        // Its entry still has the turn, without doing anything when it is woken again.
        Some(core::mem::replace(waker, Waker::noop().clone()))
    }

    fn put(&mut self, call: &Call<'_>) -> Option<()> {
        self.app = call.app;
        self.key = ShortStr::new(call.key)?;
        self.len = 0;
        if let Bytes::In(value) = call.value {
            self.value.get_mut(..value.len())?.copy_from_slice(value);
            self.len = value.len();
        }
        Some(())
    }
}

impl<C: Cell> Backend for C {
    fn poll(
        &self,
        cx: &mut Context<'_>,
        number: &mut Option<u32>,
        call: &mut Call<'_>,
    ) -> Poll<Result<Option<usize>, KvError>> {
        let mut waker = Some(cx.waker().clone());
        // Wakers that are not needed any more. They are dropped and woken after the lock.
        let (mut old, mut store) = (None, None);
        let mut result = Poll::Pending;
        self.with(&mut |tables| {
            let slot = &mut tables.common.kv;
            if !slot.is_open {
                result = Poll::Ready(Err(KvError::Flash));
                return;
            }
            let number = *number.get_or_insert_with(|| {
                slot.calls = slot.calls.wrapping_add(1);
                slot.calls
            });
            if slot.owner == number {
                if let State::Answered(answer) = slot.state {
                    result = Poll::Ready(answer.map(|found| found.then_some(slot.len)));
                    if let Bytes::Out(buffer) = &mut call.value
                        && let Some(to) = buffer.get_mut(..slot.len)
                        && let Some(value) = slot.value.get(..slot.len)
                    {
                        to.copy_from_slice(value);
                    }
                } else {
                    core::mem::swap(&mut slot.waker, &mut waker);
                }
            } else if slot.is_next(number) {
                old = slot.leave(number);
                slot.owner = number;
                slot.put(call);
                slot.state = State::Asked(call.operation);
                core::mem::swap(&mut slot.waker, &mut waker);
                store = slot.store.take();
            } else {
                let new = waker.take().map(|waker| (number, waker));
                old = slot.leave(number);
                let mut waiting = few(&mut slot.waiting).iter_mut();
                match waiting.find(|entry| entry.is_none()) {
                    Some(entry) => *entry = new,
                    None => {
                        waker = new.map(|(_, waker)| waker);
                        result = Poll::Ready(Err(KvError::Busy));
                    }
                }
            }
        });
        wake(store);
        drop((old, waker));
        result
    }

    fn forget(&self, number: u32) {
        let (mut old, mut next) = ((None, None), None);
        self.with(&mut |tables| {
            let slot = &mut tables.common.kv;
            old.0 = slot.leave(number);
            if slot.owner == number {
                // If the store works on it, it goes on with its copy, and its answer is thrown
                // away.
                slot.owner = 0;
                slot.state = State::Free;
                old.1 = slot.waker.take();
            }
            next = slot.wake_next();
        });
        wake(next);
        drop(old);
    }
}

/// What applications ask of their store. Only for [`Interface`](crate::start::Interface).
#[derive(Clone, Copy)]
pub struct KvRequests(Mesh);

impl KvRequests {
    pub(crate) const fn new(mesh: Mesh) -> Self {
        Self(mesh)
    }

    /// From now on, calls wait for an answer. Before, they fail.
    pub(crate) fn open(self) {
        self.0.with(|tables| tables.common.kv.is_open = true);
    }

    /// The next call, and its number. What it needs is in `item` then.
    pub(crate) async fn next(self, item: &mut Item) -> (u32, Operation) {
        poll_fn(|cx| {
            let mut waker = Some(cx.waker().clone());
            let call = self.0.with(|tables| {
                let slot = &mut tables.common.kv;
                let State::Asked(operation) = slot.state else {
                    core::mem::swap(&mut slot.store, &mut waker);
                    return None;
                };
                slot.state = State::Taken;
                let value = slot.value.get(..slot.len).unwrap_or_default();
                item.fill(slot.app, slot.key.as_str(), value);
                Some((slot.owner, operation))
            });
            call.map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }

    /// Nothing happens if nobody waits for it any more.
    pub(crate) fn answer(self, number: u32, result: Result<Option<&[u8]>, KvError>) {
        let waker = self.0.with(|tables| {
            let slot = &mut tables.common.kv;
            if slot.owner != number || !matches!(slot.state, State::Taken) {
                return None;
            }
            slot.len = 0;
            if let Ok(Some(value)) = result
                && let Some(to) = slot.value.get_mut(..value.len())
            {
                to.copy_from_slice(value);
                slot.len = value.len();
            }
            slot.state = State::Answered(result.map(|value| value.is_some()));
            slot.waker.take()
        });
        wake(waker);
    }
}

impl fmt::Debug for KvRequests {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KvRequests")
    }
}
