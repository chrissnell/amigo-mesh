//! How the node is, whom it knows, and when that changes.
//!
//! ```no_run
//! # use amigo_mesh::handle::{Mesh, SubscribeError};
//! # async fn screen(mesh: Mesh) -> Result<(), SubscribeError> {
//! let mut changes = mesh.changes()?;
//! loop {
//!     let changed = changes.next().await; // The first time, this is everything.
//!     if changed.contacts {
//!         let mut contacts = mesh.contacts();
//!         while let Some(contact) = contacts.next().await {
//!             // Draw `contact.name`.
//!         }
//!     }
//!     if changed.status {
//!         // Draw `mesh.status()`.
//!     }
//! }
//! # }
//! ```

use core::fmt;
use core::future::poll_fn;
use core::task::{Poll, Waker};
use core::time::Duration;

use amigo_core::config::StartKind;
use amigo_core::settings::IdentitySettings;
use amigo_core::{ChannelId, ChannelRow, EpochSecs, ShortStr, TimeSource};
use amigo_proto::{MAX_ADVERT_DATA, NodeType, PublicKey};
use amigo_radio::RadioState;

use crate::handle::shared::wake;
use crate::handle::{Answer, LISTENERS, Mesh, Question};
use crate::send::Outgoing;
use crate::subscribe::SubscribeError;

// ---- Status ----

/// How the node is. A copy, from when it was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Status {
    /// Of this node. `None` if it has no keys, and then it cannot send.
    pub key: Option<PublicKey>,
    /// Of this node, as others see it.
    pub name: ShortStr<{ Status::NAME }>,
    pub radio: Radio,
    /// How often the radio was repaired since the start. A short repair shows only here, and wakes
    /// nobody who waits for [`Mesh::changes`].
    pub radio_repairs: u32,
    /// `None` if it is unknown.
    pub battery_millivolts: Option<u16>,
    /// There is a power supply, so the battery does not matter.
    pub external_power: bool,
    /// Something could not be saved, and still is not. Until it is, the node refuses commands.
    pub storage_fault: bool,
    /// Where the time came from, see [`Mesh::time`].
    pub time_source: TimeSource,
    /// A change of the radio, its power or the region is on trial for this long. After that, the
    /// node goes back to the old value unless somebody confirms the new one.
    pub trial_left: Option<Duration>,
    /// Why the node started. After a crash, an application may want to do less.
    pub start: StartKind,
}

impl Status {
    /// Longest name in bytes.
    pub const NAME: usize = IdentitySettings::NAME;

    pub(crate) const STARTING: Self = Self {
        key: None,
        name: ShortStr::EMPTY,
        radio: Radio::Starting,
        radio_repairs: 0,
        battery_millivolts: None,
        external_power: false,
        storage_fault: false,
        time_source: TimeSource::Unknown,
        trial_left: None,
        start: StartKind::PowerOn,
    };

    /// Longest text that this node can send to a channel, in bytes. Its name takes a part of
    /// each.
    pub fn channel_text_limit(&self) -> usize {
        Outgoing::MAX_TEXT - self.name.as_str().len() - 2
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Radio {
    Starting,
    Ready,
    /// It has stopped and is being repaired. Messages wait.
    Recovering,
    /// It does not work. Messages fail with
    /// [`RadioFailed`](crate::send::FailReason::RadioFailed). The node tries it again every few
    /// minutes.
    Failed,
}

impl From<RadioState> for Radio {
    fn from(state: RadioState) -> Self {
        match state {
            RadioState::Starting => Self::Starting,
            RadioState::Ready { .. } => Self::Ready,
            RadioState::Recovering => Self::Recovering,
            RadioState::Failed => Self::Failed,
        }
    }
}

// ---- Contacts and channels ----

/// A node that messages can be sent to.
#[derive(Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Contact {
    pub key: PublicKey,
    /// What the node calls itself. Two can have the same name. It is empty if it could not be
    /// read.
    pub name: ShortStr<{ Contact::NAME }>,
    /// Such as [`NodeType::CHAT`] or [`NodeType::SENSOR`].
    pub node_type: NodeType,
}

impl Contact {
    /// Longest name in bytes.
    pub const NAME: usize = MAX_ADVERT_DATA - 1;
}

/// Without the name.
impl fmt::Debug for Contact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Contact({:?})", self.key)
    }
}

/// A channel that this node is in.
#[derive(Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Channel {
    pub id: ChannelId,
    pub name: ShortStr<{ Channel::NAME }>,
}

impl Channel {
    /// Longest name in bytes.
    pub const NAME: usize = ChannelRow::NAME;
}

/// Without the name, because the key of a channel like `#name` follows from it.
impl fmt::Debug for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Channel({:?})", self.id)
    }
}

/// All contacts, one at a time. See [`Mesh::contacts`].
#[derive(Clone, Debug)]
pub struct Contacts {
    mesh: Mesh,
    row: u16,
}

/// All channels, one at a time. See [`Mesh::channels`].
#[derive(Clone, Debug)]
pub struct Channels {
    mesh: Mesh,
    row: u16,
}

impl Contacts {
    /// The next one, or `None` after the last.
    pub async fn next(&mut self) -> Option<Contact> {
        match self.mesh.ask(Question::ContactFrom(self.row)).await {
            Answer::Contact(Some((row, contact))) => {
                self.row = u16::from(row) + 1;
                Some(contact)
            }
            _ => None,
        }
    }
}

impl Channels {
    /// The next one, or `None` after the last.
    pub async fn next(&mut self) -> Option<Channel> {
        match self.mesh.ask(Question::ChannelFrom(self.row)).await {
            Answer::Channel(Some(channel)) => {
                self.row = u16::from(channel.id.0) + 1;
                Some(channel)
            }
            _ => None,
        }
    }
}

impl Mesh {
    /// How the node is now.
    pub fn status(&self) -> Status {
        self.with(|tables| Some(tables.common.status))
            .unwrap_or(Status::STARTING)
    }

    /// The time, or `None` until the node has learned it. That can be so again after each start. It
    /// can also jump, when somebody sets it. See [`Status::time_source`].
    pub fn time(&self) -> Option<EpochSecs> {
        self.with(|tables| tables.common.time)
    }

    /// The contacts, in no special order. There can be hundreds, and each is read from flash when
    /// it is asked for.
    ///
    /// The list may change meanwhile. Who is in it all the time comes exactly once.
    pub fn contacts(&self) -> Contacts {
        Contacts {
            mesh: *self,
            row: 0,
        }
    }

    /// The contact with this key, for example for the name of a sender.
    pub async fn contact(&self, key: PublicKey) -> Option<Contact> {
        match self.ask(Question::Contact(key)).await {
            Answer::Contact(found) => found.map(|(_, contact)| contact),
            _ => None,
        }
    }

    /// The channels. As for [`contacts`](Self::contacts), the list may change meanwhile.
    pub fn channels(&self) -> Channels {
        Channels {
            mesh: *self,
            row: 0,
        }
    }

    /// The channel with this number, for example for the name of the channel of a message.
    pub async fn channel(&self, id: ChannelId) -> Option<Channel> {
        match self.ask(Question::ChannelFrom(id.0.into())).await {
            Answer::Channel(found) => found.filter(|channel| channel.id == id),
            _ => None,
        }
    }

    /// The channel with exactly this name. Look again when [`changes`](Self::changes) tells of
    /// channels: the operator can remove it, and add it with another number.
    pub async fn channel_named(&self, name: &str) -> Option<Channel> {
        let name = ShortStr::new(name)?;
        match self.ask(Question::ChannelNamed(name)).await {
            Answer::Channel(found) => found,
            _ => None,
        }
    }

    /// Says when something changes that a screen may show. At most 4 can listen on a node. They take
    /// no places of subscriptions.
    pub fn changes(&self) -> Result<Changes, SubscribeError> {
        let place = self.with(|tables| {
            let mut places = tables.common.listeners.iter_mut().enumerate();
            let (place, listener) = places.find(|(_, listener)| !listener.used)?;
            listener.used = true;
            listener.changed = Changed::ALL;
            Some(place)
        });
        let place = place.ok_or(SubscribeError::NoSlot)?;
        Ok(Changes { mesh: *self, place })
    }
}

// ---- Changes ----

/// What has changed since the last time. It says where to look, not what is new there, so a slow
/// screen shows the newest state and has no backlog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Changed {
    /// See [`Mesh::contacts`].
    pub contacts: bool,
    /// See [`Mesh::channels`].
    pub channels: bool,
    /// See [`Mesh::status`].
    pub status: bool,
    /// A message has its outcome, also one of this application or of another. See
    /// [`Ticket::try_outcome`](crate::send::Ticket::try_outcome).
    pub sends: bool,
}

impl Changed {
    const ALL: Self = Self {
        contacts: true,
        channels: true,
        status: true,
        sends: true,
    };
}

/// See [`Mesh::changes`].
#[must_use = "dropped, it listens no more"]
pub struct Changes {
    mesh: Mesh,
    place: usize,
}

pub(crate) struct Listener {
    used: bool,
    changed: Changed,
    waker: Option<Waker>,
}

impl Listener {
    pub(crate) const FREE: Self = Self {
        used: false,
        changed: Changed::ALL,
        waker: None,
    };
}

impl Changes {
    /// Waits until something has changed since the last call. The first call returns at once,
    /// with everything. No change is lost if this is dropped before it returns.
    pub async fn next(&mut self) -> Changed {
        poll_fn(|cx| {
            let mut waker = Some(cx.waker().clone());
            let changed = self.mesh.with(|tables| {
                let Some(listener) = tables.common.listeners.get_mut(self.place) else {
                    return Changed::default();
                };
                let changed = core::mem::take(&mut listener.changed);
                if changed == Changed::default() {
                    core::mem::swap(&mut listener.waker, &mut waker);
                }
                changed
            });
            if changed == Changed::default() {
                Poll::Pending
            } else {
                Poll::Ready(changed)
            }
        })
        .await
    }
}

impl Drop for Changes {
    fn drop(&mut self) {
        let _old = self.mesh.with(|tables| {
            let listener = tables.common.listeners.get_mut(self.place)?;
            core::mem::replace(listener, Listener::FREE).waker
        });
    }
}

impl fmt::Debug for Changes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Changes")
    }
}

/// A part of [`Changed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Area {
    Contacts,
    Channels,
    Status,
    Sends,
}

/// The side of the mesh task.
impl Mesh {
    /// Tells everyone who listens, one lock at a time.
    pub(crate) fn changed(self, area: Area) {
        for place in 0..LISTENERS {
            let waker = self.with(|tables| {
                let listener = tables.common.listeners.get_mut(place)?;
                let changed = &mut listener.changed;
                *match area {
                    Area::Contacts => &mut changed.contacts,
                    Area::Channels => &mut changed.channels,
                    Area::Status => &mut changed.status,
                    Area::Sends => &mut changed.sends,
                } = true;
                listener.waker.take()
            });
            wake(waker);
        }
    }

    /// `is_news`: wake those who listen.
    pub(crate) fn set_status(self, status: Status, is_news: bool) {
        self.with(|tables| tables.common.status = status);
        if is_news {
            self.changed(Area::Status);
        }
    }
}
