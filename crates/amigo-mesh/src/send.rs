//! Sending, and what became of it.
//!
//! | To send | Use | What can be known |
//! |---|---|---|
//! | Text to a contact | [`Outgoing::text`] | Whether it arrived |
//! | Data to the same application on another node | [`Outgoing::data`] | Whether it arrived, and an answer |
//! | A command that proves who sent it | [`Outgoing::command`] | The same |
//! | Text to everyone in a channel | [`Outgoing::channel_text`] | At most that another node passed it on |
//! | Data to everyone in a channel | [`Outgoing::channel_data`] | The same |
//!
//! **To report to one node, send to that contact and not to a channel.** Every relay in reach
//! repeats a message in a channel, and nobody confirms it.
//!
//! [`Mesh::send`] returns a [`Ticket`], and every ticket ends with exactly one [`Outcome`].

use core::fmt;
use core::future::poll_fn;
use core::task::{Poll, Waker};
use core::time::Duration;

use amigo_core::event::{Body, Destination, SendOptions, SendRequest};
use amigo_core::{ChannelId, IdentitySlot, Port, SendToken, ShortBytes};
use amigo_proto::PublicKey;
use amigo_proto::build::{MAX_DATAGRAM, MAX_GROUP_DATA, MAX_TEXT};

use crate::handle::Mesh;
use crate::handle::shared::{few, to_core, wake};

/// In front of an application's bytes: tag, kind, port, flags and length.
const DATA_HEADER: usize = 9;
/// The number of a command and its signature.
const SIGNATURE: usize = 4 + 64;
/// The same in a channel: version, port and counter.
const CHANNEL_HEADER: usize = 7;
/// Tag, status and length.
const REPLY_HEADER: usize = 6;

/// Longest reply, if the request came directly. See
/// [`Message::reply_limit`](crate::subscribe::Message::reply_limit).
pub(crate) const MAX_REPLY: usize = MAX_DATAGRAM - REPLY_HEADER;

/// The kind of channel data that carries a port. MeshCore leaves `0xFF00` to `0xFFFF` free for
/// development.
const PORT_DATA_TYPE: u16 = 0xFF00;

/// A message to send.
///
/// ```
/// # use core::time::Duration;
/// # use amigo_mesh::handle::{Outgoing, Port, PublicKey};
/// # let base = PublicKey([1; 32]);
/// const LEVELS: Port = Port(0xC001);
/// let report = Outgoing::data(base, LEVELS, &[0, 42])
///     .want_reply()
///     .hold_until_heard(Duration::from_secs(3600));
/// ```
#[derive(Clone, Copy)]
#[must_use = "it is not sent before `Mesh::send`"]
pub struct Outgoing<'a> {
    to: Destination,
    kind: Kind,
    hold: Option<Duration>,
    bytes: &'a [u8],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Data {
        port: Port,
        want_reply: bool,
        signed: bool,
    },
    ChannelData(Port),
    PlainData(u16),
    /// An option was used that this kind of message does not have.
    Impossible,
}

impl<'a> Outgoing<'a> {
    /// Longest text in bytes. In a channel, the name of this node and two more bytes take some
    /// of it, see [`Status::channel_text_limit`](crate::snapshot::Status::channel_text_limit).
    pub const MAX_TEXT: usize = MAX_TEXT;
    /// Longest data to a contact.
    pub const MAX_DATA: usize = MAX_DATAGRAM - DATA_HEADER;
    /// Longest command.
    pub const MAX_COMMAND: usize = Self::MAX_DATA - SIGNATURE;
    /// Longest data to a channel.
    pub const MAX_CHANNEL_DATA: usize = MAX_GROUP_DATA - CHANNEL_HEADER;
    /// Longest data to a channel without a port.
    pub const MAX_PLAIN_DATA: usize = MAX_GROUP_DATA;

    /// A text to a contact. Every MeshCore node can read it.
    pub const fn text(to: PublicKey, text: &'a str) -> Self {
        Self::new(Destination::Contact(to), Kind::Text, text.as_bytes())
    }

    /// Bytes for the application that listens on this port on another node.
    pub const fn data(to: PublicKey, port: Port, bytes: &'a [u8]) -> Self {
        let kind = Kind::Data {
            port,
            want_reply: false,
            signed: false,
        };
        Self::new(Destination::Contact(to), kind, bytes)
    }

    /// Like [`data`](Self::data), with a signature. The other node passes it on once, and only if
    /// this node is on its list of signers. Its application asks for this with
    /// [`Filter::from_admin`](crate::subscribe::Filter::from_admin).
    ///
    /// On [`Port::ADMIN`] the other node itself carries out the bytes as a text command, such as
    /// `reboot`. **Every application on this device can do that in its name.**
    pub const fn command(to: PublicKey, port: Port, bytes: &'a [u8]) -> Self {
        let kind = Kind::Data {
            port,
            want_reply: false,
            signed: true,
        };
        Self::new(Destination::Contact(to), kind, bytes)
    }

    /// A text to a channel, with the name of this node in front.
    pub const fn channel_text(to: ChannelId, text: &'a str) -> Self {
        Self::new(Destination::Channel(to), Kind::Text, text.as_bytes())
    }

    /// Bytes for the application that listens on this port, on every node in the channel.
    pub const fn channel_data(to: ChannelId, port: Port, bytes: &'a [u8]) -> Self {
        Self::new(Destination::Channel(to), Kind::ChannelData(port), bytes)
    }

    /// Bytes in the format of another MeshCore program, by its registered number.
    ///
    /// If the same bytes are sent twice, every node takes the second message for a copy of the
    /// first and drops it. So they should have a time or a counter in them.
    pub const fn plain_channel_data(to: ChannelId, data_type: u16, bytes: &'a [u8]) -> Self {
        Self::new(Destination::Channel(to), Kind::PlainData(data_type), bytes)
    }

    const fn new(to: Destination, kind: Kind, bytes: &'a [u8]) -> Self {
        Self {
            to,
            kind,
            hold: None,
            bytes,
        }
    }

    /// Asks the other application for an answer, which makes the outcome [`Outcome::Replied`].
    /// Only for [`data`](Self::data) and [`command`](Self::command).
    pub const fn want_reply(mut self) -> Self {
        if let Kind::Data { port, signed, .. } = self.kind {
            self.kind = Kind::Data {
                port,
                want_reply: true,
                signed,
            };
        } else {
            self.kind = Kind::Impossible;
        }
        self
    }

    /// For a contact that sleeps: keeps the message here until that node is heard, and sends it
    /// then, at most this much later. Only for messages to a contact.
    ///
    /// It is kept in memory, so a restart loses it. Data can have one byte less than usual.
    ///
    /// If you need every item, do not send the same contact some messages with this and some
    /// without. A newer one can overtake one that waits, and the contact then no longer takes the
    /// older one. That one ends with [`FailReason::Expired`] or [`FailReason::Stale`].
    pub const fn hold_until_heard(mut self, limit: Duration) -> Self {
        self.hold = Some(limit);
        self
    }

    fn check(&self) -> Result<Request, FailReason> {
        let max = match self.kind {
            Kind::Text => Self::MAX_TEXT,
            Kind::Data { signed: true, .. } => Self::MAX_COMMAND,
            Kind::Data { .. } => Self::MAX_DATA,
            Kind::ChannelData(_) => Self::MAX_CHANNEL_DATA,
            Kind::PlainData(_) => Self::MAX_PLAIN_DATA,
            Kind::Impossible => return Err(FailReason::NotAllowed),
        };
        let allowed = match self.kind {
            // Other nodes take text commands there, if they are signed.
            Kind::Data {
                port: Port::ADMIN,
                signed,
                ..
            } => signed,
            Kind::Data { port, .. } | Kind::ChannelData(port) => port >= Port::FIRST_FREE,
            _ => true,
        };
        let to_contact = matches!(self.to, Destination::Contact(_));
        if !allowed || (self.hold.is_some() && !to_contact) {
            return Err(FailReason::NotAllowed);
        }
        let bytes = Some(self.bytes).filter(|bytes| bytes.len() <= max);
        Ok(Request {
            to: self.to,
            kind: self.kind,
            hold: self.hold,
            bytes: bytes
                .and_then(ShortBytes::new)
                .ok_or(FailReason::TooLarge)?,
        })
    }
}

/// Without the contents.
impl fmt::Debug for Outgoing<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Outgoing({} bytes)", self.bytes.len())
    }
}

/// A message that was checked, on its way to the mesh task.
#[derive(Clone)]
pub(crate) struct Request {
    to: Destination,
    kind: Kind,
    hold: Option<Duration>,
    bytes: ShortBytes<MAX_GROUP_DATA>,
}

impl Request {
    /// What the core gets.
    pub(crate) fn to_core(&self, token: SendToken) -> SendRequest<'_> {
        let bytes = self.bytes.as_slice();
        let body = match self.kind {
            Kind::Text | Kind::Impossible => Body::Text(bytes),
            Kind::Data {
                port,
                want_reply,
                signed: false,
            } => Body::Port {
                port,
                bytes,
                want_reply,
            },
            Kind::Data {
                port,
                want_reply,
                signed: true,
            } => Body::Signed {
                port,
                bytes,
                want_reply,
            },
            Kind::ChannelData(port) => Body::ChannelData {
                data_type: PORT_DATA_TYPE,
                port: Some(port),
                bytes,
            },
            Kind::PlainData(data_type) => Body::ChannelData {
                data_type,
                port: None,
                bytes,
            },
        };
        SendRequest {
            token,
            from: IdentitySlot::Endpoint,
            to: self.to,
            body,
            options: SendOptions {
                hold: self.hold.is_some(),
                deadline: self.hold.map(to_core),
                ..SendOptions::default()
            },
        }
    }
}

// ---- Outcomes ----

/// How a send ended.
///
/// ```compile_fail
/// # #![deny(unused_must_use)]
/// # use amigo_mesh::handle::{Mesh, Outgoing, PublicKey};
/// # async fn run(mesh: Mesh, base: PublicKey) {
/// mesh.send_and_wait(Outgoing::text(base, "hello")).await; // Nobody looks at the outcome.
/// # }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[must_use = "it says whether the message arrived"]
pub enum Outcome {
    /// The other node has it. That does not mean that its application has done anything with it:
    /// for that, use [`Outgoing::want_reply`].
    Delivered,
    /// The other application answered.
    Replied(Reply),
    /// Another node was heard passing it on. The most that is known of a message to a channel.
    Relayed,
    /// It was sent, and nothing more is known.
    Sent,
    Failed(FailReason),
}

impl Outcome {
    /// Whether the receiver has it for certain.
    pub const fn arrived(&self) -> bool {
        matches!(self, Self::Delivered | Self::Replied(_))
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Delivered => f.write_str("delivered"),
            Self::Replied(_) => f.write_str("answered"),
            Self::Relayed => f.write_str("passed on"),
            Self::Sent => f.write_str("sent"),
            Self::Failed(reason) => reason.fmt(f),
        }
    }
}

/// What the other application answered. `Debug` shows only the length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    bytes: ShortBytes<MAX_REPLY>,
    cut: bool,
}

impl Reply {
    /// `cut`: the answer was longer. `None` if the bytes cannot be from a reply.
    pub(crate) fn new(bytes: &[u8], cut: bool) -> Option<Self> {
        ShortBytes::new(bytes).map(|bytes| Self { bytes, cut })
    }

    pub fn bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }

    /// The answer was longer, and the other node cut it.
    pub const fn was_cut(&self) -> bool {
        self.cut
    }
}

/// Why a message was not sent, or is not known to have arrived. `Display` gives a few words for
/// a screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FailReason {
    /// Nobody confirmed it. It can have arrived all the same.
    NoAck,
    /// The other application did not answer in time.
    NoReply,
    /// Too many messages are on their way from this node. Try again after some time, see
    /// [`Mesh::send`].
    QueueFull,
    /// The legal limit on the time on air is used up for now.
    AirtimeLimit,
    /// Not a contact of this node, or one whose key cannot be used.
    UnknownContact,
    UnknownChannel,
    /// See the limits in [`Outgoing`].
    TooLarge,
    /// The radio does not work. The node tries it again every few minutes.
    RadioFailed,
    /// The node has just started.
    NotReady,
    /// An operator must set the node up first, for example its frequency.
    NotSetUp,
    /// This kind of message cannot be sent like this. That is a mistake in the application.
    NotAllowed,
    /// See [`Ticket::cancel`].
    Cancelled,
    /// The time for which the message was held is over. The contact was never heard, or it did not
    /// answer. So the message may have arrived, and a command may have been carried out.
    Expired,
    /// The battery is too low to send.
    LowPower,
    /// The node is going to sleep or restarts.
    ShuttingDown,
    /// The other node has had a command with this number or a higher one, and refuses this one. If
    /// it was held, it may have been sent before, and may have been carried out. If that does no
    /// harm, send it again: the next one gets a higher number.
    Stale,
    /// No application on the other node listens on this port.
    NoListener,
    /// The other application wants a signed command from somebody on its list.
    Refused,
    /// The other node has no room for it now.
    Busy,
    /// The other node has a version that does not understand it.
    BadVersion,
}

impl From<amigo_core::event::FailReason> for FailReason {
    fn from(reason: amigo_core::event::FailReason) -> Self {
        use amigo_core::event::FailReason as Core;
        match reason {
            Core::NoAck => Self::NoAck,
            Core::NoReply => Self::NoReply,
            Core::QueueFull => Self::QueueFull,
            Core::AirtimeLimit => Self::AirtimeLimit,
            Core::NoKey | Core::UnknownContact => Self::UnknownContact,
            Core::UnknownChannel => Self::UnknownChannel,
            Core::TooLarge => Self::TooLarge,
            Core::RadioFailed => Self::RadioFailed,
            Core::TimeUnknown => Self::NotReady,
            Core::NoFrequency | Core::NoRandom => Self::NotSetUp,
            // The last three cannot happen: applications choose no region, path or token.
            Core::NotAllowed | Core::UnknownRegion | Core::NoPath | Core::Duplicate => {
                Self::NotAllowed
            }
            Core::Cancelled => Self::Cancelled,
            Core::Expired => Self::Expired,
            Core::LowPower => Self::LowPower,
            Core::ShuttingDown => Self::ShuttingDown,
            Core::Stale { .. } => Self::Stale,
            Core::NoListener => Self::NoListener,
            Core::Refused => Self::Refused,
            Core::Busy => Self::Busy,
            Core::BadVersion => Self::BadVersion,
        }
    }
}

impl fmt::Display for FailReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoAck => "no confirmation",
            Self::NoReply => "no answer",
            Self::QueueFull => "too many messages waiting",
            Self::AirtimeLimit => "airtime used up",
            Self::UnknownContact => "unknown contact",
            Self::UnknownChannel => "unknown channel",
            Self::TooLarge => "too long",
            Self::RadioFailed => "radio failed",
            Self::NotReady => "not ready yet",
            Self::NotSetUp => "node is not set up",
            Self::NotAllowed => "not possible",
            Self::Cancelled => "cancelled",
            Self::Expired => "no answer in time",
            Self::LowPower => "battery low",
            Self::ShuttingDown => "shutting down",
            Self::Stale => "newer command was first",
            Self::NoListener => "nobody listens there",
            Self::Refused => "refused",
            Self::Busy => "receiver busy",
            Self::BadVersion => "receiver too old or new",
        })
    }
}

impl core::error::Error for FailReason {}

// ---- Tickets ----

/// A message that is on its way.
///
/// Dropping it does not stop the message. Keep a ticket only as long as its outcome matters,
/// because the number of them is limited.
#[must_use = "its outcome says whether the message arrived"]
pub struct Ticket {
    mesh: Mesh,
    token: SendToken,
}

pub(crate) struct SendSlot {
    /// Of the message that is here now, so that a late outcome does not reach the next one.
    number: u32,
    state: SendState,
    /// There is a ticket.
    wanted: bool,
    cancel: bool,
    waker: Option<Waker>,
}

enum SendState {
    Free,
    /// Not yet taken by the mesh task.
    Asked(Request),
    Open,
    Done(Outcome),
}

impl SendSlot {
    pub(crate) const FREE: Self = Self {
        number: 0,
        state: SendState::Free,
        wanted: false,
        cancel: false,
        waker: None,
    };

    /// The number of the row is in the low byte.
    const fn token(&self, row: u8) -> SendToken {
        SendToken(self.number << 8 | row as u32)
    }
}

/// The send with this token, unless it has ended and its row is used again.
fn find(sends: &mut [SendSlot], token: SendToken) -> Option<&mut SendSlot> {
    let [row, ..] = token.0.to_le_bytes();
    let slot = sends.get_mut(usize::from(row))?;
    (slot.token(row) == token && !matches!(slot.state, SendState::Free)).then_some(slot)
}

impl Mesh {
    /// Hands a message to the mesh. It returns at once.
    ///
    /// An error means that nothing was sent and there is no ticket. It is one of `QueueFull`,
    /// `TooLarge` and `NotAllowed`. All else comes as the outcome of the ticket.
    ///
    /// After `QueueFull`, there is room again when another message has its outcome and its ticket is
    /// dropped. All applications share the places. Try again after some time.
    ///
    /// A ticket can end with `Failed(QueueFull)` too, if the node has too many packets of its own and
    /// of others. **Do not wait for [`changes`](Self::changes) then.** It tells of this outcome as
    /// well, so the application would try again without a pause.
    pub fn send(&self, message: Outgoing<'_>) -> Result<Ticket, FailReason> {
        let request = message.check()?;
        let token = self.hand_over(|tables| {
            let mut rows = (0..=u8::MAX).zip(few(tables.sends));
            let (row, slot) = rows.find(|(_, slot)| matches!(slot.state, SendState::Free))?;
            slot.number = slot.number.wrapping_add(1) & 0x00FF_FFFF;
            slot.state = SendState::Asked(request);
            slot.wanted = true;
            slot.cancel = false;
            Some(slot.token(row))
        });
        let token = token.ok_or(FailReason::QueueFull)?;
        Ok(Ticket { mesh: *self, token })
    }

    /// [`send`](Self::send) and then [`Ticket::outcome`], with the errors of both as an outcome.
    /// It can take a minute or more, and as long as the message may be held.
    ///
    /// If this is dropped, the message is sent all the same, and nobody learns its outcome.
    pub async fn send_and_wait(&self, message: Outgoing<'_>) -> Outcome {
        match self.send(message) {
            Ok(mut ticket) => ticket.outcome().await,
            Err(reason) => Outcome::Failed(reason),
        }
    }
}

impl Ticket {
    /// Waits until it is known what became of the message. Asked again, it returns the same.
    pub async fn outcome(&mut self) -> Outcome {
        poll_fn(|cx| {
            let mut waker = Some(cx.waker().clone());
            let outcome = self.mesh.with(|tables| {
                let slot = find(tables.sends, self.token)?;
                if let SendState::Done(outcome) = &slot.state {
                    return Some(outcome.clone());
                }
                core::mem::swap(&mut slot.waker, &mut waker);
                None
            });
            outcome.map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }

    /// The outcome, if it is known already. [`Mesh::changes`] says when to look.
    pub fn try_outcome(&self) -> Option<Outcome> {
        self.mesh.with(|tables| {
            find(tables.sends, self.token).and_then(|slot| match &slot.state {
                SendState::Done(outcome) => Some(outcome.clone()),
                _ => None,
            })
        })
    }

    /// Stops the message if it has not been sent yet. The outcome is `Failed(Cancelled)` then. If
    /// it is too late, it is what it would have been.
    pub fn cancel(&self) {
        self.mesh.hand_over(|tables| {
            if let Some(slot) = find(tables.sends, self.token) {
                slot.cancel = true;
            }
        });
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let _old = self.mesh.with(|tables| {
            let slot = find(tables.sends, self.token)?;
            slot.wanted = false;
            if matches!(slot.state, SendState::Done(_)) {
                slot.state = SendState::Free;
            }
            slot.waker.take()
        });
    }
}

impl fmt::Debug for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Ticket")
    }
}

/// The side of the mesh task.
impl Mesh {
    /// The next message to send. Every one needs [`end_send`](Self::end_send) later.
    pub(crate) fn take_send(self) -> Option<(SendToken, Request)> {
        self.with(|tables| {
            let mut rows = (0..=u8::MAX).zip(few(tables.sends));
            let (row, slot) = rows.find(|(_, slot)| matches!(slot.state, SendState::Asked(_)))?;
            match core::mem::replace(&mut slot.state, SendState::Open) {
                SendState::Asked(request) => Some((slot.token(row), request)),
                _ => None,
            }
        })
    }

    /// A message to cancel, after [`take_send`](Self::take_send) has returned it.
    pub(crate) fn take_cancel(self) -> Option<SendToken> {
        self.with(|tables| {
            (0..=u8::MAX)
                .zip(few(tables.sends))
                .find_map(|(row, slot)| {
                    let cancel = slot.cancel && matches!(slot.state, SendState::Open);
                    cancel.then(|| {
                        slot.cancel = false;
                        slot.token(row)
                    })
                })
        })
    }

    /// Ends everything that has no outcome yet, also what the mesh task has not taken.
    pub(crate) fn end_all_sends(self, reason: FailReason) {
        while self.take_send().is_some() {}
        let mut row = 0;
        while let Some(open) = self.with(|tables| {
            let slot = tables.sends.get(usize::from(row))?;
            let is_open = matches!(slot.state, SendState::Open);
            Some(is_open.then(|| slot.token(row)))
        }) {
            if let Some(token) = open {
                self.end_send(token, Outcome::Failed(reason));
            }
            let Some(next) = row.checked_add(1) else {
                break;
            };
            row = next;
        }
    }

    /// False if it has ended before.
    pub(crate) fn end_send(self, token: SendToken, outcome: Outcome) -> bool {
        let (ended, waker) = self.with(|tables| {
            let Some(slot) = find(tables.sends, token) else {
                return (false, None);
            };
            if !matches!(slot.state, SendState::Open) {
                return (false, None);
            }
            slot.state = if slot.wanted {
                SendState::Done(outcome)
            } else {
                SendState::Free
            };
            (true, slot.waker.take())
        });
        wake(waker);
        if ended {
            self.changed(crate::snapshot::Area::Sends);
        }
        ended
    }
}
