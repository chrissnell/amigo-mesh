//! Permission to change the flash, seen from the side that asks.

use core::fmt;
use core::future::poll_fn;
use core::task::{Context, Poll, Waker};

use embassy_sync::blocking_mutex::raw::RawMutex;

use super::port::{RadioPort, register};

/// Requests that can wait in order. More still get their turn, but ask again and again.
const PLACES: usize = 8;

/// Asks for moments in which the radio can spare the processor. Copies share the same radio.
///
/// While the radio cannot be disturbed anyway, every request is granted at once: before
/// [`RadioTask::run`](super::RadioTask::run) has started, without radio settings, during a
/// repair, and after the radio has failed. Otherwise the radio task grants one at a time.
pub struct FlashPermission<'a, M: RawMutex, T> {
    port: &'a RadioPort<M, T>,
}

impl<M: RawMutex, T> Clone for FlashPermission<'_, M, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M: RawMutex, T> Copy for FlashPermission<'_, M, T> {}

impl<'a, M: RawMutex, T> FlashPermission<'a, M, T> {
    pub(super) fn new(port: &'a RadioPort<M, T>) -> Self {
        Self { port }
    }

    /// Waits for a good moment. No transmission starts until the permit is dropped, so use it
    /// at once, for one operation.
    ///
    /// Several may ask at the same time, and get their turn in the order in which they asked.
    /// Dropping the future withdraws the request.
    pub async fn permit(&self) -> Permit<'a, M, T> {
        let mut request = Request {
            port: self.port,
            ticket: None,
        };
        poll_fn(|cx| request.poll(cx)).await
    }
}

/// Holds off transmissions until it is dropped.
#[must_use = "dropping it gives the permission back"]
pub struct Permit<'a, M: RawMutex, T> {
    port: &'a RadioPort<M, T>,
    epoch: u32,
}

impl<M: RawMutex, T> fmt::Debug for Permit<'_, M, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Permit").finish_non_exhaustive()
    }
}

impl<M: RawMutex, T> Drop for Permit<'_, M, T> {
    fn drop(&mut self) {
        self.port
            .for_runner(|shared| shared.gate.give_back(self.epoch));
    }
}

struct Request<'a, M: RawMutex, T> {
    port: &'a RadioPort<M, T>,
    ticket: Option<u32>,
}

impl<'a, M: RawMutex, T> Request<'a, M, T> {
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Permit<'a, M, T>> {
        let asked = self.ticket.is_some();
        let epoch = self
            .port
            .with(|shared| shared.gate.ask(&mut self.ticket, cx.waker()));
        if let Some(epoch) = epoch {
            return Poll::Ready(Permit {
                port: self.port,
                epoch,
            });
        }
        if self.ticket.is_none() {
            cx.waker().wake_by_ref();
        } else if !asked {
            self.port.for_runner(|_| ());
        }
        Poll::Pending
    }
}

impl<M: RawMutex, T> Drop for Request<'_, M, T> {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket {
            self.port.for_runner(|shared| shared.gate.withdraw(ticket));
        }
    }
}

struct Place {
    /// Names the request.
    ticket: u32,
    /// The lowest is next.
    turn: u32,
    granted: bool,
    waker: Option<Waker>,
}

/// Who waits for the flash, and who has it.
pub(super) struct Gate {
    /// Grants everything at once.
    free: bool,
    out: u32,
    /// Permits from an earlier epoch no longer count.
    epoch: u32,
    next_ticket: u32,
    places: [Option<Place>; PLACES],
}

impl Gate {
    pub(super) const fn new() -> Self {
        Self {
            free: true,
            out: 0,
            epoch: 0,
            next_ticket: 0,
            places: [const { None }; PLACES],
        }
    }

    /// Whether somebody waits who has not been granted a permit.
    pub(super) fn is_wanted(&self) -> bool {
        self.places.iter().flatten().any(|place| !place.granted)
    }

    /// Whether a permit is out, or granted and not yet collected.
    pub(super) fn is_held(&self) -> bool {
        self.out > 0 || self.places.iter().flatten().any(|place| place.granted)
    }

    /// Gives a permit of the returned epoch, or takes a place in the queue if one is left.
    fn ask(&mut self, ticket: &mut Option<u32>, waker: &Waker) -> Option<u32> {
        let mine = self.places.iter_mut().find(|place| match (place, *ticket) {
            (Some(place), Some(ticket)) => place.ticket == ticket,
            (None, None) => true,
            _ => false,
        });
        let granted = matches!(&mine, Some(Some(place)) if place.granted);
        if self.free || granted {
            if ticket.take().is_some()
                && let Some(mine) = mine
            {
                *mine = None;
            }
            self.out = self.out.saturating_add(1);
            return Some(self.epoch);
        }
        match mine {
            Some(Some(place)) => register(&mut place.waker, waker),
            Some(empty) => {
                *ticket = Some(self.next_ticket);
                *empty = Some(Place {
                    ticket: self.next_ticket,
                    turn: self.next_ticket,
                    granted: false,
                    waker: Some(waker.clone()),
                });
                self.next_ticket = self.next_ticket.wrapping_add(1);
            }
            None => {}
        }
        None
    }

    fn withdraw(&mut self, ticket: u32) {
        for place in &mut self.places {
            if place.as_ref().is_some_and(|place| place.ticket == ticket) {
                *place = None;
            }
        }
    }

    fn give_back(&mut self, epoch: u32) {
        if epoch == self.epoch {
            self.out = self.out.saturating_sub(1);
        }
    }

    /// Grants a permit to whoever has waited longest.
    pub(super) fn grant(&mut self) -> Option<Waker> {
        let now = self.next_ticket;
        let first = self
            .places
            .iter_mut()
            .flatten()
            .filter(|place| !place.granted)
            .max_by_key(|place| now.wrapping_sub(place.turn))?;
        first.granted = true;
        first.waker.take()
    }

    /// Turns granting everything at once on or off.
    pub(super) fn set_free(&mut self, free: bool) -> Wakers {
        self.free = free;
        let mut wakers = Wakers::default();
        if free {
            for (place, waker) in self.places.iter_mut().zip(&mut wakers.0) {
                *waker = place.as_mut().and_then(|place| place.waker.take());
            }
        }
        wakers
    }

    /// Stops waiting for permits that did not come back or were not collected. A request that
    /// did not collect its permit goes to the end of the queue.
    pub(super) fn revoke(&mut self) {
        self.out = 0;
        self.epoch = self.epoch.wrapping_add(1);
        for place in self.places.iter_mut().flatten() {
            if place.granted {
                place.granted = false;
                place.turn = self.next_ticket;
                self.next_ticket = self.next_ticket.wrapping_add(1);
            }
        }
    }
}

/// To be woken once the lock is released.
#[derive(Default)]
pub(super) struct Wakers([Option<Waker>; PLACES]);

impl Wakers {
    pub(super) fn wake(self) {
        self.0.into_iter().flatten().for_each(Waker::wake);
    }
}
