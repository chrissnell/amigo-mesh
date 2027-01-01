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
//! There is no way to make a [`Mesh`]. A node gives it to `main`, unless it started in safe mode:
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
/// Waits for the first of several futures. All futures of this library may be dropped by it.
pub use embassy_futures::select::{Either, Either3, Either4, select, select3, select4};

pub use crate::send::{FailReason, Outcome, Outgoing, Reply, Ticket};
pub use crate::snapshot::{Changed, Changes, Channel, Channels, Contact, Contacts, Radio, Status};
pub use crate::subscribe::{
    Direction, Filter, Message, RawFeed, RawPacket, ReplyError, Sender, Signal, SubscribeError,
    Subscription,
};
pub use kv::{Kv, KvError};
pub use shared::Resources;
pub use sleep::{SleepPermit, StayAwake};
pub use telemetry::{
    Location, Position, Reading, ReadingKind, SensorSetting, SettingError, SettingRequest,
    Telemetry, TelemetryError,
};

#[cfg(any(test, feature = "fake"))]
pub(crate) use kv::Backend;
pub(crate) use shared::{Answer, LISTENERS, Question, Tables};

use shared::Cell;

/// An application's connection to the mesh.
///
/// It is small, and every task may have a copy, whatever its priority. An application cannot
/// hold up the mesh with it: everything that waits for the application waits in a queue of fixed
/// length.
#[derive(Clone, Copy)]
pub struct Mesh {
    cell: &'static dyn Cell,
}

impl Mesh {
    /// Two nodes must not share the same resources.
    #[cfg_attr(
        not(any(test, feature = "fake")),
        allow(dead_code, reason = "called when a node starts")
    )]
    pub(crate) fn new<
        const SUBSCRIPTIONS: usize,
        const QUEUE: usize,
        const SENDS: usize,
        const RAW: usize,
    >(
        resources: &'static Resources<SUBSCRIPTIONS, QUEUE, SENDS, RAW>,
    ) -> Self {
        Self { cell: resources }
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
        let resources: &'static Resources = Box::leak(Box::new(Resources::new()));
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
            assert!(mesh.request_setting("interval", "70"));
            let request = setting.try_next().unwrap();
            if accept {
                request.accept();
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
            assert_eq!(mesh.take_setting_answer(), Some(accept));
        }
        drop(setting);
        wakes("end of setting", 1);

        {
            let mut shutdown = pin!(mesh.shutdown(Duration::ZERO, Duration::ZERO));
            assert!(shutdown.as_mut().poll(cx).is_pending());
            wakes("shutdown", 1);
        }
        wakes("end of shutdown", 1);
    }
}
