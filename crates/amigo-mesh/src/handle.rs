//! The handle that applications hold, and everything else that they need. All names are here, and
//! the documentation is in parts: [`send`](crate::send), [`subscribe`](crate::subscribe) and
//! [`snapshot`](crate::snapshot).
//!
//! ```no_run
//! use amigo_mesh::handle::{Filter, Mesh, Outgoing, Sender, SubscribeError};
//!
//! /// Answers every text that is sent to this node.
//! async fn run(mesh: Mesh) -> Result<(), SubscribeError> {
//!     let mut texts = mesh.subscribe(Filter::text().direct())?;
//!     loop {
//!         let message = texts.next().await;
//!         if let Sender::Node(key) = message.sender() {
//!             let outcome = mesh.send_and_wait(Outgoing::text(key, "got it")).await;
//!             // `outcome` says whether it arrived, or why not.
//!         }
//!     }
//! }
//! ```
//!
//! There is no way to make a [`Mesh`]. A node gives [`Applications`] to `main`, unless it started in
//! safe mode, and `main` gives a [`Mesh`] to each application:
//!
//! ```compile_fail
//! let mesh = amigo_mesh::handle::Mesh {};
//! ```

mod kv;
pub(crate) mod shared;
mod sleep;
pub(crate) mod telemetry;

pub use amigo_core::config::StartKind;
pub use amigo_core::{ChannelId, EpochSecs, Port, ShortStr, TimeSource, Trust};
pub use amigo_proto::{NodeType, PublicKey};
pub use amigo_radio::{Db, Dbm};
/// Waits for the first of several futures. All futures of this library may be dropped by it:
/// nothing that was received is lost then. What that means for a message on its way is said at
/// [`Mesh::send_and_wait`] and [`Message::reply`]. A delay starts anew: to keep it in a loop, make it
/// before the loop with [`pin!`](core::pin::pin), and give `as_mut()` to `select`.
pub use embassy_futures::select::{Either, Either3, Either4, select, select3, select4};

pub use crate::send::{FailReason, Outcome, Outgoing, Reply, Ticket};
pub use crate::snapshot::{Changed, Changes, Channel, Channels, Contact, Contacts, Radio, Status};
pub use crate::subscribe::{
    Direction, Everything, Filter, Matches, Message, RawFeed, RawPacket, ReplyError, Sender,
    Signal, SubscribeError, Subscription,
};
pub use kv::{Kv, KvError, KvRequests};
pub use shared::AppResources;
pub use sleep::{Applications, Sleep, SleepPermit, StayAwake};
pub use telemetry::{
    Location, Position, Reading, ReadingKind, SensorSetting, SettingError, SettingRequest,
    Telemetry, TelemetryError, TooLate,
};

pub(crate) use kv::Operation;
#[cfg(any(test, feature = "fake"))]
pub(crate) use kv::{Backend, Bytes, Call};
pub(crate) use shared::{Answer, LISTENERS, Question, Tables};

use shared::Cell;

/// An application's connection to the mesh.
///
/// It is small, and every task of the application may have a copy, whatever its priority. An application cannot
/// hold up the mesh with it: everything that waits for the application waits in a queue of fixed
/// length.
#[derive(Clone, Copy)]
pub struct Mesh {
    cell: &'static dyn Cell,
    /// Its place in what [`Applications::split`] returned.
    pub(crate) application: usize,
}

impl Mesh {
    /// Two nodes must not share the same resources.
    pub(crate) fn new<
        const SUBSCRIPTIONS: usize,
        const QUEUE: usize,
        const SENDS: usize,
        const RAW: usize,
    >(
        resources: &'static AppResources<SUBSCRIPTIONS, QUEUE, SENDS, RAW>,
    ) -> Self {
        Self {
            cell: resources,
            application: 0,
        }
    }

    fn backend(self) -> &'static dyn kv::Backend {
        self.cell
    }

    /// Runs `f` with interrupts off. It must be short, and never call code of the application,
    /// which includes wakers: a second lock inside would panic.
    pub(crate) fn with<R: Default>(self, f: impl FnOnce(Tables<'_>) -> R) -> R {
        let (mut f, mut result) = (Some(f), None);
        self.cell
            .with(&mut |tables| result = f.take().map(|f| f(tables)));
        // `Cell::with` always calls back once.
        result.unwrap_or_default()
    }

    /// The same, for what the mesh task must act on. It is woken afterwards.
    pub(crate) fn hand_over<R: Default>(self, f: impl FnOnce(Tables<'_>) -> R) -> R {
        let (result, waker) = self.with(|tables| {
            tables.common.work = true;
            let waker = tables.common.mesh_task.take();
            (f(tables), waker)
        });
        shared::wake(waker);
        result
    }
}

impl core::fmt::Debug for Mesh {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Mesh")
    }
}

const _: () = {
    const fn can_be_shared<T: Copy + Send + Sync>() {}
    can_be_shared::<Mesh>();
    can_be_shared::<Kv>();
};

#[cfg(test)]
mod tests {
    extern crate std;

    use std::boxed::Box;
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::task::{Context, Wake, Waker};
    use std::time::Duration;

    use amigo_radio::Instant;

    use super::*;

    struct Count(AtomicU32);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn command() -> crate::subscribe::Received {
        use amigo_core::ContactId;
        use amigo_core::event::{Addressing, Delivery, DeliveryBody};

        let delivery = Delivery {
            trust: Trust::Signed,
            from: amigo_core::event::Sender::Contact(ContactId::new(0, 0), PublicKey([1; 32])),
            addressing: Addressing::Direct,
            body: DeliveryBody::Port {
                port: Port(0xC000),
                bytes: &[1],
            },
            ..Delivery::EMPTY
        };
        crate::subscribe::Received::from_core(&delivery).unwrap()
    }

    /// Otherwise a message would wait until the mesh task has something else to do.
    #[test]
    fn mesh_task_is_woken_for_everything() {
        let resources: &'static AppResources = Box::leak(Box::new(AppResources::new()));
        let mesh = Mesh::new(resources);
        let count = Arc::new(Count(AtomicU32::new(0)));
        let mesh_task = Waker::from(Arc::clone(&count));
        let wakes = |what: &str, expected: u32| {
            assert_eq!(count.0.swap(0, Ordering::Relaxed), expected, "{what}");
            let cx = &mut Context::from_waker(&mesh_task);
            assert_eq!(mesh.poll_work(cx).is_ready(), expected > 0, "{what}");
            assert!(mesh.poll_work(cx).is_pending(), "{what}");
        };
        let cx = &mut Context::from_waker(Waker::noop());
        let key = PublicKey([1; 32]);
        wakes("nothing", 0);

        let mut commands = mesh.subscribe(Filter::port(Port(0xC000)).from_admin());
        wakes("subscribe", 1);
        assert!(commands.as_mut().unwrap().try_next().is_none());
        wakes("empty queue", 0);
        mesh.deliver(&command());
        assert!(commands.as_mut().unwrap().try_next().is_some());
        wakes("room for a command", 1);
        drop(commands);
        wakes("unsubscribe", 1);

        let ticket = mesh.send(Outgoing::text(key, "hello")).unwrap();
        wakes("send", 1);
        ticket.cancel();
        wakes("cancel", 1);

        {
            let mut question = pin!(mesh.contact(key));
            assert!(question.as_mut().poll(cx).is_pending());
            wakes("question", 1);
            assert!(question.poll(cx).is_pending());
            wakes("same question", 0);
        }

        let telemetry = mesh.telemetry();
        telemetry.set(2, Reading::Percentage(1), None).unwrap();
        wakes("value", 1);
        telemetry.clear(2, ReadingKind::Percentage);
        wakes("no value", 1);
        let mut setting = telemetry.setting("interval", 900).unwrap();
        wakes("setting", 1);
        setting.show(60).unwrap();
        wakes("new value of setting", 1);
        for accept in [true, false] {
            let id = mesh.request_setting("interval", "70").unwrap();
            let request = setting.try_next().unwrap();
            if accept {
                request.accept().unwrap();
            } else {
                drop(request);
            }
            assert!(count.0.swap(0, Ordering::Relaxed) > 0);
            assert!(
                mesh.poll_work(&mut Context::from_waker(&mesh_task))
                    .is_ready()
            );
            assert!(
                mesh.poll_work(&mut Context::from_waker(&mesh_task))
                    .is_pending()
            );
            assert_eq!(mesh.take_setting_answer(), Some((id, accept)));
        }
        drop(setting);
        wakes("end of setting", 1);

        {
            let (mut sleep, [_]) = Applications::new(mesh).split();
            let mut shutdown = pin!(sleep.shutdown(Duration::ZERO, None));
            assert!(shutdown.as_mut().poll(cx).is_pending());
            wakes("shutdown", 1);
            mesh.can_sleep(None);
            wakes("can sleep", 1);
            mesh.busy();
            wakes("busy", 1);
        }
        wakes("end of shutdown", 1);
    }

    /// Counts how many owners a waker has, before and after each lock.
    struct Watched {
        resources: AppResources<8, 4, 8, 1>,
        waker: Arc<Count>,
        dropped: AtomicU32,
    }

    impl Cell for Watched {
        fn with(&self, f: &mut dyn FnMut(Tables<'_>)) {
            self.resources.with(&mut |tables| {
                let before = Arc::strong_count(&self.waker);
                f(tables);
                if Arc::strong_count(&self.waker) < before {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    }

    /// Dropping a waker can run code of the executor, and that must not happen in the lock.
    #[test]
    fn no_waker_is_dropped_in_the_lock() {
        let count = Arc::new(Count(AtomicU32::new(0)));
        let watched: &'static Watched = Box::leak(Box::new(Watched {
            resources: AppResources::new(),
            waker: Arc::clone(&count),
            dropped: AtomicU32::new(0),
        }));
        let mesh = Mesh {
            cell: watched,
            application: 0,
        };
        let waker = Waker::from(count);
        let cx = &mut Context::from_waker(&waker);
        let clean = |what: &str| {
            assert_eq!(watched.dropped.swap(0, Ordering::Relaxed), 0, "{what}");
        };
        let key = PublicKey([1; 32]);

        // Each is polled twice without a result, which replaces the waker, and once with one.
        let mut commands = mesh
            .subscribe(Filter::port(Port(0xC000)).from_admin())
            .unwrap();
        for _ in 0..2 {
            assert!(pin!(commands.next()).poll(cx).is_pending());
        }
        mesh.deliver(&command());
        mesh.deliver(&command());
        assert!(pin!(commands.next()).poll(cx).is_ready());
        assert!(pin!(commands.next()).poll(cx).is_ready());
        assert!(pin!(commands.next()).poll(cx).is_pending());
        drop(commands);
        clean("subscription");

        let mut ticket = mesh.send(Outgoing::text(key, "hello")).unwrap();
        for _ in 0..2 {
            assert!(pin!(ticket.outcome()).poll(cx).is_pending());
        }
        let (token, _) = mesh.take_send().unwrap();
        mesh.end_send(token, Outcome::Delivered);
        assert!(pin!(ticket.outcome()).poll(cx).is_ready());
        drop(ticket);
        clean("ticket");

        // The last ones wait for a place.
        let mut questions: std::vec::Vec<_> =
            (0..16).map(|_| Box::pin(mesh.contact(key))).collect();
        for _ in 0..2 {
            for question in &mut questions {
                assert!(question.as_mut().poll(cx).is_pending());
            }
        }
        while let Some((id, _)) = mesh.take_question(false) {
            mesh.answer(id, Answer::Contact(None));
        }
        assert!(questions[0].as_mut().poll(cx).is_ready());
        drop(questions);
        clean("question");

        let mut changes = mesh.changes().unwrap();
        assert!(pin!(changes.next()).poll(cx).is_ready());
        for _ in 0..2 {
            assert!(pin!(changes.next()).poll(cx).is_pending());
        }
        drop(changes);
        clean("changes");

        let mut setting = mesh.telemetry().setting("interval", 900).unwrap();
        for _ in 0..2 {
            assert!(pin!(setting.next()).poll(cx).is_pending());
        }
        mesh.request_setting("interval", "60").unwrap();
        assert!(pin!(setting.next()).poll(cx).is_ready());
        drop(setting);
        assert!(mesh.take_setting_answer().is_some());
        clean("setting");

        let mut feed = mesh.raw_feed().unwrap();
        let packet = RawPacket::new(Direction::Sent, &[1], Duration::ZERO, Duration::ZERO);
        for _ in 0..2 {
            assert!(pin!(feed.next()).poll(cx).is_pending());
        }
        mesh.feed(packet.unwrap());
        assert!(pin!(feed.next()).poll(cx).is_ready());
        drop(feed);
        clean("raw feed");

        {
            let (mut sleep, [_]) = Applications::new(mesh).split();
            mesh.can_sleep(None);
            let mut shutdown = pin!(sleep.shutdown(Duration::ZERO, None));
            for _ in 0..2 {
                assert!(shutdown.as_mut().poll(cx).is_pending());
            }
            assert!(mesh.answer_sleep(Instant::from_micros(0), Ok(())));
            assert!(shutdown.poll(cx).is_ready());
        }
        clean("sleep");

        for _ in 0..3 {
            let _ = mesh.poll_work(cx);
        }
        clean("mesh task");
    }

    /// The mesh task learns of every way in which nobody puts the node to sleep.
    #[test]
    fn mesh_task_learns_that_the_node_goes_on() {
        use std::task::Poll;

        const START: Instant = Instant::from_micros(0);
        let resources: &'static AppResources = Box::leak(Box::new(AppResources::new()));
        let mesh = Mesh::new(resources);
        let (mut sleep, [_]) = Applications::new(mesh).split();
        mesh.can_sleep(None);
        let cx = &mut Context::from_waker(Waker::noop());

        // Dropped before the answer, which then has nobody to go to.
        {
            let mut asked = pin!(sleep.shutdown(Duration::ZERO, None));
            assert!(asked.as_mut().poll(cx).is_pending());
            assert!(mesh.sleep_request(START).is_some());
        }
        assert!(mesh.sleep_request(START).is_none() && !mesh.goes_on());
        assert!(!mesh.answer_sleep(START, Ok(())));

        // Dropped after it.
        {
            let mut asked = pin!(sleep.shutdown(Duration::ZERO, None));
            assert!(asked.as_mut().poll(cx).is_pending());
            assert!(mesh.answer_sleep(START, Ok(())));
        }
        assert!(mesh.goes_on() && !mesh.goes_on());

        // A refusal changes nothing, seen or not.
        {
            let mut asked = pin!(sleep.shutdown(Duration::ZERO, None));
            assert!(asked.as_mut().poll(cx).is_pending());
            assert!(mesh.answer_sleep(START, Err(StayAwake::Relaying)));
        }
        assert!(!mesh.goes_on());

        // Taken back between the answer and its reader, who waits on.
        let permit = {
            let mut asked = pin!(sleep.shutdown(Duration::ZERO, None));
            assert!(asked.as_mut().poll(cx).is_pending());
            assert!(mesh.answer_sleep(START, Ok(())));
            mesh.busy();
            assert!(asked.as_mut().poll(cx).is_pending());
            assert!(mesh.goes_on() && mesh.sleep_request(START).is_none());
            // Busy again just before the answer.
            assert!(!mesh.answer_sleep(START, Ok(())));
            mesh.can_sleep(None);
            assert!(mesh.answer_sleep(START, Ok(())));
            let Poll::Ready(Ok(permit)) = asked.as_mut().poll(cx) else {
                panic!("no permit");
            };
            permit
        };

        // The main program asks again although it has a permit. Its end changes nothing then.
        assert!(!mesh.goes_on());
        let mut again = pin!(sleep.shutdown(Duration::ZERO, None));
        assert!(again.as_mut().poll(cx).is_pending());
        drop(permit);
        assert!(mesh.goes_on() && mesh.sleep_request(START).is_some());
    }

    /// The handle of an application cannot lose the answer to a request by ending the setting.
    #[test]
    fn accepted_setting_stays_accepted() {
        let resources: &'static AppResources = Box::leak(Box::new(AppResources::new()));
        let mesh = Mesh::new(resources);
        let mut setting = mesh.telemetry().setting("interval", 900).unwrap();
        let id = mesh.request_setting("interval", "60").unwrap();
        setting.try_next().unwrap().accept().unwrap();
        drop(setting);
        assert_eq!(mesh.take_setting_answer(), Some((id, true)));
    }

    /// Runs something else just before one of its locks, as an interrupt can.
    struct Interrupted {
        resources: AppResources<16, 4, 2, 1>,
        /// Locks before that.
        left: AtomicU32,
        other: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl Cell for Interrupted {
        fn with(&self, f: &mut dyn FnMut(Tables<'_>)) {
            if self.left.fetch_sub(1, Ordering::Relaxed) == 0 {
                let other = self.other.lock().unwrap().take();
                if let Some(other) = other {
                    other();
                }
            }
            self.resources.with(f);
        }
    }

    /// Runs `test` once for each lock of the operation that it gives to its second argument,
    /// together with what comes in between.
    fn at_every_lock(test: impl Fn(Mesh, &dyn Fn(Box<dyn FnOnce() + Send>, &mut dyn FnMut()))) {
        for lock in 0..1000 {
            let cell: &'static Interrupted = Box::leak(Box::new(Interrupted {
                resources: AppResources::new(),
                left: AtomicU32::new(u32::MAX),
                other: std::sync::Mutex::new(None),
            }));
            let mesh = Mesh {
                cell,
                application: 0,
            };
            let was_last = std::cell::Cell::new(false);
            test(mesh, &|other, operation| {
                *cell.other.lock().unwrap() = Some(other);
                cell.left.store(lock, Ordering::Relaxed);
                operation();
                cell.left.store(u32::MAX, Ordering::Relaxed);
                // Otherwise it comes after the operation.
                let other = cell.other.lock().unwrap().take();
                if let Some(other) = other {
                    other();
                    was_last.set(true);
                }
            });
            if was_last.get() {
                assert!(lock > 1, "only {lock} locks");
                return;
            }
        }
        panic!("it never ends");
    }

    #[test]
    fn message_does_not_reach_the_next_subscription_in_the_same_place() {
        at_every_lock(|mesh, run| {
            let commands = Filter::port(Port(0xC000)).from_admin();
            let first = mesh.subscribe(commands).unwrap();
            let mut other = mesh.subscribe(commands).unwrap();
            let next = Arc::new(std::sync::Mutex::new(None));
            let to = Arc::clone(&next);
            run(
                Box::new(move || {
                    drop(first);
                    *to.lock().unwrap() = Some(mesh.subscribe(Filter::text()).unwrap());
                }),
                &mut || {
                    mesh.deliver(&command());
                },
            );
            let mut next = next.lock().unwrap().take().unwrap();
            assert!(next.try_next().is_none() && next.missed() == 0);
            assert!(other.try_next().is_some() && other.try_next().is_none());
        });
    }

    #[test]
    fn message_does_not_wait_for_a_later_subscription() {
        at_every_lock(|mesh, run| {
            let commands = Filter::port(Port(0xC000)).from_admin();
            let first = mesh.subscribe(commands).unwrap();
            run(Box::new(move || drop(first)), &mut || {
                mesh.deliver(&command());
            });
            assert!(mesh.subscribe(commands).unwrap().try_next().is_none());
        });
    }

    #[test]
    fn there_are_never_too_many_ports() {
        use amigo_core::limits::PORTS;

        let ports = || (0xC000..).map(|port| Filter::port(Port(port)));
        at_every_lock(|mesh, run| {
            let mut kept: std::vec::Vec<_> = ports()
                .take(PORTS - 1)
                .map(|filter| mesh.subscribe(filter).unwrap())
                .collect();
            let (mut one, two) = (None, Arc::new(std::sync::Mutex::new(None)));
            let to = Arc::clone(&two);
            run(
                Box::new(move || {
                    *to.lock().unwrap() = mesh.subscribe(Filter::port(Port(0xD000))).ok();
                }),
                &mut || one = mesh.subscribe(Filter::port(Port(0xD001))).ok(),
            );
            let two = two.lock().unwrap().take();
            assert!(one.is_some() != two.is_some(), "there is room for one");
            // Another one on a known port always fits.
            kept.push(mesh.subscribe(Filter::port(Port(0xC000))).unwrap());

            drop((kept, one, two));
            let all: std::vec::Vec<_> =
                ports().take(PORTS + 1).map(|f| mesh.subscribe(f)).collect();
            assert!(
                all[..PORTS].iter().all(Result::is_ok),
                "all places are back"
            );
            assert!(all[PORTS].is_err());
        });
    }

    #[test]
    fn port_has_its_place_until_its_last_subscription_ends() {
        use amigo_core::limits::PORTS;

        at_every_lock(|mesh, run| {
            let on = |port| mesh.subscribe(Filter::port(Port(port)));
            let _kept: std::vec::Vec<_> = (1..PORTS as u16).map(|n| on(0xC000 + n)).collect();
            let mut first = on(0xC000).ok();
            let second = Arc::new(std::sync::Mutex::new(None));
            let to = Arc::clone(&second);
            run(
                Box::new(move || {
                    let port = Filter::port(Port(0xC000));
                    *to.lock().unwrap() = Some(mesh.subscribe(port).unwrap());
                }),
                &mut || drop(first.take()),
            );
            assert!(on(0xD000).is_err());
            drop(second.lock().unwrap().take());
            assert!(on(0xD000).is_ok());
        });
    }

    #[test]
    fn subscription_without_a_place_keeps_no_port() {
        let resources: &'static AppResources<1> = Box::leak(Box::new(AppResources::new()));
        let mesh = Mesh::new(resources);
        let on = |port| mesh.subscribe(Filter::port(Port(port)));
        let first = mesh.subscribe(Filter::text()).unwrap();
        for port in 0xC000..0xC020 {
            assert!(on(port).is_err());
        }
        drop(first);
        assert!(on(0xD000).is_ok());
    }

    #[test]
    fn value_that_is_cleared_and_set_again_stays() {
        at_every_lock(|mesh, run| {
            let telemetry = mesh.telemetry();
            let mut core = std::collections::HashMap::new();
            let mut take_all = || {
                while let Some(update) = mesh.take_telemetry() {
                    match update {
                        telemetry::Update::Set(channel, reading, _) => {
                            core.insert(channel, reading);
                        }
                        telemetry::Update::Clear(channel, _) => {
                            core.remove(&channel);
                        }
                        telemetry::Update::Setting(..) => {}
                    }
                }
            };
            for channel in 2..5 {
                telemetry
                    .set(channel, Reading::Percentage(1), None)
                    .unwrap();
            }
            take_all();
            // Now channel 4 moves to a place before its old one.
            telemetry.clear(2, ReadingKind::Percentage);
            telemetry.set(3, Reading::Percentage(2), None).unwrap();
            run(
                Box::new(move || {
                    telemetry.clear(4, ReadingKind::Percentage);
                    telemetry.set(4, Reading::Percentage(3), None).unwrap();
                }),
                &mut take_all,
            );
            take_all();
            assert_eq!(core.len(), 2);
            assert_eq!(core[&3], Reading::Percentage(2));
            assert_eq!(core[&4], Reading::Percentage(3));
        });
    }

    #[test]
    fn nobody_sleeps_while_an_application_is_busy() {
        const START: Instant = Instant::from_micros(0);
        at_every_lock(|mesh, run| {
            let (mut sleep, applications) = Applications::new(mesh).split::<3>();
            for application in applications {
                application.can_sleep(None);
            }
            let cx = &mut Context::from_waker(Waker::noop());
            let mut asked = pin!(sleep.shutdown(Duration::ZERO, None));
            assert!(asked.as_mut().poll(cx).is_pending());
            run(Box::new(move || applications[1].busy()), &mut || {
                if mesh.sleep_request(START).is_some() {
                    let _ = mesh.answer_sleep(START, Ok(()));
                }
            });
            assert!(asked.as_mut().poll(cx).is_pending());
            assert!(mesh.sleep_request(START).is_none());
            applications[1].can_sleep(None);
            assert!(mesh.sleep_request(START).is_some());
            assert!(mesh.answer_sleep(START, Ok(())));
            assert!(asked.poll(cx).is_ready());
        });
    }
}
