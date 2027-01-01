//! Receiving.
//!
//! An application gets only what it subscribes to. A [`Filter`] says what that is, and a
//! [`Subscription`] is a queue of it. Several can receive the same message, and none changes what
//! the node relays or what another one gets.
//!
//! A queue has a fixed length. If an application is slow, its own oldest messages go, and
//! [`Subscription::missed`] counts them. Only signed commands never go: if there is no room for
//! one, its sender is told so, and can send it again.

use core::fmt;
use core::future::poll_fn;
use core::task::{Poll, Waker};
use core::time::Duration;

use amigo_core::event::{Addressing, Delivery, DeliveryBody, Sender as CoreSender};
use amigo_core::limits::PORTS;
use amigo_core::{ChannelId, EpochSecs, Port, ReplyHandle, ShortBytes, Trust};
use amigo_proto::PublicKey;
use amigo_radio::{Db, Dbm, MAX_FRAME};

use crate::handle::shared::wake;
use crate::handle::{Answer, Mesh, Question};

/// Longest contents of a packet, with the name in front of a text in a channel.
const MAX_CONTENTS: usize = 172;

// ---- Filters ----

/// What an application wants to receive. It begins with one of [`text`](Self::text),
/// [`port`](Self::port) and [`data`](Self::data), and each further method leaves out more.
///
/// ```
/// # use amigo_mesh::handle::{ChannelId, Filter, Port, Trust};
/// # let sign_channel = ChannelId(0);
/// Filter::text().channel(sign_channel);
/// Filter::port(Port(0xC001)).from_admin();
/// Filter::text().direct().matching(|message| message.text().starts_with('!'));
/// ```
#[derive(Clone, Copy)]
#[must_use = "it does nothing before `Mesh::subscribe`"]
pub struct Filter<M = fn(&Message) -> bool> {
    rule: Rule,
    matches: M,
}

/// The part of a filter that the mesh task checks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rule {
    kind: Kind,
    contact: Option<PublicKey>,
    channel: Option<ChannelId>,
    addressed: Option<Addressed>,
    trust: Trust,
    admin: Option<Admin>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Text,
    Port(Port),
    Data(u16),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Addressed {
    ToUs,
    ToChannel,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Admin {
    Signed,
    Session,
}

impl Filter {
    /// Texts, to this node, in its channels and from rooms.
    ///
    /// The node confirms a text that is sent to it only if an application receives such texts.
    pub const fn text() -> Self {
        Self::new(Kind::Text)
    }

    /// Data for one port, from contacts and in channels. **Anyone who has the key of a channel can
    /// send it there.** To leave that out, add [`direct`](Self::direct) or
    /// [`from_admin`](Self::from_admin).
    pub const fn port(port: Port) -> Self {
        Self::new(Kind::Port(port))
    }

    /// Data in channels from other MeshCore programs, by its registered number. There can be
    /// zeros after its end.
    pub const fn data(data_type: u16) -> Self {
        Self::new(Kind::Data(data_type))
    }

    const fn new(kind: Kind) -> Self {
        const fn everything(_: &Message) -> bool {
            true
        }
        Self {
            rule: Rule {
                kind,
                contact: None,
                channel: None,
                addressed: None,
                trust: Trust::Unproven,
                admin: None,
            },
            matches: everything,
        }
    }
}

impl<M> Filter<M> {
    /// Only what this contact sends to us. If it is a room, this is what its members write.
    pub fn contact(mut self, key: PublicKey) -> Self {
        self.rule.contact = Some(key);
        self
    }

    /// Only this channel. If the operator gives it another key, it stays this channel.
    pub fn channel(mut self, channel: ChannelId) -> Self {
        self.rule.channel = Some(channel);
        self
    }

    /// Only what is sent to this node alone.
    pub fn direct(mut self) -> Self {
        self.rule.addressed = Some(Addressed::ToUs);
        self
    }

    /// Only what is sent to a channel.
    pub fn on_channel(mut self) -> Self {
        self.rule.addressed = Some(Addressed::ToChannel);
        self
    }

    /// Only if it is at least this sure who sent it. [`Trust::Signed`] is the same as
    /// [`from_admin`](Self::from_admin).
    pub fn trust(mut self, least: Trust) -> Self {
        self.rule.trust = least;
        if least == Trust::Signed {
            self.rule.admin = Some(Admin::Signed);
        }
        self
    }

    /// Only signed commands from somebody on this node's list of signers, each of them once. For
    /// [`port`](Filter::port) only. Use this for anything that must not be done by a stranger.
    ///
    /// The queue never drops one. While it is full, the node refuses further commands, and their
    /// senders are told. So read it even while the application is busy with other things.
    pub fn from_admin(mut self) -> Self {
        self.rule.admin = Some(Admin::Signed);
        self
    }

    /// Only texts from a contact that is logged in here as admin. For [`text`](Filter::text)
    /// only.
    ///
    /// **This is weaker than [`from_admin`](Self::from_admin)**: it rests on a password, and on a
    /// check of two bytes. But the official MeshCore apps can send such a text, and no signature.
    pub fn from_admin_session(mut self) -> Self {
        self.rule.admin = Some(Admin::Session);
        self
    }

    /// Only messages for which `matches` returns true.
    ///
    /// It runs in [`Subscription::next`], so in the application's own task. What it rejects has
    /// taken a place in the queue until then, and its sender may have got a confirmation.
    pub fn matching<N: FnMut(&Message) -> bool>(self, matches: N) -> Filter<N> {
        Filter {
            rule: self.rule,
            matches,
        }
    }
}

impl Rule {
    fn check(&self) -> Result<(), SubscribeError> {
        if let Kind::Port(port) = self.kind
            && port < Port::FIRST_FREE
        {
            return Err(SubscribeError::ReservedPort);
        }
        let direct_only = self.contact.is_some()
            || self.admin.is_some()
            || self.trust >= Trust::Contact
            || self.addressed == Some(Addressed::ToUs);
        let channel_only = self.channel.is_some()
            || self.addressed == Some(Addressed::ToChannel)
            || matches!(self.kind, Kind::Data(_));
        let kind_fits = match self.admin {
            Some(Admin::Signed) => matches!(self.kind, Kind::Port(_)),
            Some(Admin::Session) => self.kind == Kind::Text && self.trust < Trust::Signed,
            None => self.kind != Kind::Text || self.trust < Trust::Signed,
        };
        if (direct_only && channel_only) || !kind_fits {
            return Err(SubscribeError::NothingMatches);
        }
        Ok(())
    }

    fn accepts(&self, message: &Received) -> bool {
        let addressed = match self.addressed {
            None => true,
            Some(Addressed::ToUs) => message.channel.is_none(),
            Some(Addressed::ToChannel) => message.channel.is_some(),
        };
        let from = match message.from {
            From::Node(key) | From::Room(key, _) => Some(key),
            From::Claimed | From::Unknown => None,
        };
        addressed
            && self.kind == message.kind
            && (self.contact.is_none() || self.contact == from)
            && (self.channel.is_none() || self.channel == message.channel)
            && self.trust <= message.trust
            && match self.admin {
                None => true,
                Some(Admin::Signed) => message.trust == Trust::Signed,
                Some(Admin::Session) => message.admin_session,
            }
    }

    const fn port(&self) -> Option<Port> {
        match self.kind {
            Kind::Port(port) => Some(port),
            _ => None,
        }
    }
}

// ---- Messages ----

/// A received message. `Debug` does not show what it says.
pub struct Message {
    mesh: Mesh,
    received: Received,
}

/// A message without the way to answer it.
#[derive(Clone)]
pub(crate) struct Received {
    kind: Kind,
    from: From,
    trust: Trust,
    channel: Option<ChannelId>,
    admin_session: bool,
    sent_at: Option<EpochSecs>,
    signal: Option<Signal>,
    reply: Option<ReplyHandle>,
    /// The name in front of a text in a channel.
    name_len: u8,
    contents: ShortBytes<MAX_CONTENTS>,
}

#[derive(Clone, Copy)]
enum From {
    Node(PublicKey),
    Room(PublicKey, [u8; 4]),
    Claimed,
    Unknown,
}

/// Who sent a message. See also [`Message::trust`].
#[derive(Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Sender<'a> {
    /// The node with this key.
    Node(PublicKey),
    /// Somebody who wrote this in a room, which is a node that passes texts on to its members.
    Room {
        /// The key of the room. A text to it is for all its members.
        room: PublicKey,
        /// The start of the key of who wrote it. Only the room can know if that is true.
        author: [u8; 4],
    },
    /// Somebody in a channel, who calls himself this. **Anybody in the channel can write any
    /// name.**
    Claimed(&'a str),
    Unknown,
}

/// Without the name.
impl fmt::Debug for Sender<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Node(key) => f.debug_tuple("Node").field(key).finish(),
            Self::Room { room, author } => f
                .debug_struct("Room")
                .field("room", room)
                .field("author", author)
                .finish(),
            Self::Claimed(name) => write!(f, "Claimed({} bytes)", name.len()),
            Self::Unknown => f.write_str("Unknown"),
        }
    }
}

/// How well the last transmission of a packet was heard here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signal {
    pub snr: Db,
    pub rssi: Dbm,
}

/// Why an answer was not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ReplyError {
    /// The longest answer to this message is `limit` bytes.
    TooLarge { limit: usize },
    /// The sender does not wait for an answer. Use [`Mesh::send`] to write to it.
    NotAsked,
    /// The sender waits no longer, or has an answer already.
    TooLate,
}

impl fmt::Display for ReplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { limit } => write!(f, "longer than {limit} bytes"),
            Self::NotAsked => f.write_str("no answer wanted"),
            Self::TooLate => f.write_str("too late"),
        }
    }
}

impl core::error::Error for ReplyError {}

/// The start of some bytes, as far as they are a text.
fn readable(bytes: &[u8]) -> &str {
    bytes.utf8_chunks().next().map_or("", |chunk| chunk.valid())
}

impl Message {
    /// The contents. Of a text in a channel, without the name of its sender.
    pub fn bytes(&self) -> &[u8] {
        let (_, contents) = self.parts();
        contents
    }

    /// The contents as a text, up to the first byte that is not UTF-8.
    pub fn text(&self) -> &str {
        readable(self.bytes())
    }

    pub fn sender(&self) -> Sender<'_> {
        match self.received.from {
            From::Node(key) => Sender::Node(key),
            From::Room(room, author) => Sender::Room { room, author },
            From::Claimed => Sender::Claimed(readable(self.parts().0)),
            From::Unknown => Sender::Unknown,
        }
    }

    /// How sure it is who sent it.
    pub const fn trust(&self) -> Trust {
        self.received.trust
    }

    /// `None` if it was sent to this node alone.
    pub const fn channel(&self) -> Option<ChannelId> {
        self.received.channel
    }

    /// When it was sent, by the clock of the sender, which can be wrong.
    pub const fn sent_at(&self) -> Option<EpochSecs> {
        self.received.sent_at
    }

    /// `None` if it did not come by radio.
    pub const fn signal(&self) -> Option<Signal> {
        self.received.signal
    }

    /// The longest answer in bytes, or `None` if the sender does not wait for one. It is different
    /// for each message: between 91 and 161, depending on the way it came.
    pub fn reply_limit(&self) -> Option<usize> {
        let reply = self.received.reply.as_ref();
        reply.map(|reply| usize::from(reply.limit))
    }

    /// Answers the sender, once, and within 8 seconds.
    ///
    /// `Ok` means that the answer is on its way. Whether it arrives is not known here, but if it
    /// does not, the sender asks again, and the node repeats the answer by itself.
    pub async fn reply(&self, bytes: &[u8]) -> Result<(), ReplyError> {
        let to = self.received.reply.ok_or(ReplyError::NotAsked)?;
        let limit = usize::from(to.limit);
        let bytes = Some(bytes).filter(|bytes| bytes.len() <= limit);
        let bytes = bytes
            .and_then(ShortBytes::new)
            .ok_or(ReplyError::TooLarge { limit })?;
        match self.mesh.ask(Question::Reply { to, bytes }).await {
            Answer::Reply(result) => result,
            _ => Err(ReplyError::TooLate),
        }
    }

    fn parts(&self) -> (&[u8], &[u8]) {
        let contents = self.received.contents.as_slice();
        contents
            .split_at_checked(usize::from(self.received.name_len))
            .unwrap_or((&[], contents))
    }
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Message")
            .field("sender", &self.sender())
            .field("trust", &self.trust())
            .field("channel", &self.channel())
            .field("len", &self.bytes().len())
            .finish()
    }
}

impl Received {
    /// Of what the core delivers. `None` for what applications cannot subscribe to.
    #[cfg_attr(
        not(any(test, feature = "fake")),
        allow(dead_code, reason = "called by the mesh task")
    )]
    pub(crate) fn from_core(delivery: &Delivery<'_>) -> Option<Self> {
        let (kind, bytes) = match delivery.body {
            DeliveryBody::Text(text) | DeliveryBody::RoomText { text, .. } => (Kind::Text, text),
            DeliveryBody::Port { port, bytes }
            | DeliveryBody::ChannelData {
                port: Some(port),
                bytes,
                ..
            } => (Kind::Port(port), bytes),
            DeliveryBody::ChannelData {
                data_type,
                port: None,
                bytes,
            } => (Kind::Data(data_type), bytes),
            _ => return None,
        };
        let (from, name): (_, &[u8]) = match delivery.from {
            CoreSender::Contact(_, key) | CoreSender::Client(_, key) | CoreSender::Own(_, key) => {
                let from = match delivery.body {
                    DeliveryBody::RoomText { author, .. } => From::Room(key, author),
                    _ => From::Node(key),
                };
                (from, &[])
            }
            CoreSender::Claimed(name) => (From::Claimed, name),
            CoreSender::Unknown => (From::Unknown, &[]),
        };
        let mut contents = [0; MAX_CONTENTS];
        let all = contents.get_mut(..name.len() + bytes.len())?;
        let (front, back) = all.split_at_mut_checked(name.len())?;
        front.copy_from_slice(name);
        back.copy_from_slice(bytes);
        Some(Self {
            kind,
            from,
            trust: delivery.trust,
            channel: match delivery.addressing {
                Addressing::Direct => None,
                Addressing::Channel(channel) => Some(channel),
            },
            admin_session: delivery.admin_session,
            sent_at: delivery.sent_at,
            signal: delivery.link.map(|_| Signal {
                snr: delivery.snr,
                rssi: delivery.rssi,
            }),
            reply: delivery.reply,
            name_len: u8::try_from(name.len()).ok()?,
            contents: ShortBytes::new(all)?,
        })
    }
}

// ---- Subscriptions ----

/// Why there is no subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SubscribeError {
    /// All places are in use. `main` chooses their number with
    /// [`Resources`](crate::handle::Resources). There are never more than 8 different ports.
    NoSlot,
    /// The ports below 16 belong to this library.
    ReservedPort,
    /// The parts of the filter rule each other out, such as a channel and
    /// [`from_admin`](Filter::from_admin).
    NothingMatches,
}

impl fmt::Display for SubscribeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoSlot => "no room for another subscription",
            Self::ReservedPort => "the port belongs to the library",
            Self::NothingMatches => "the filter cannot match anything",
        })
    }
}

impl core::error::Error for SubscribeError {}

/// Messages that match a filter, in the order in which they came. It ends when it is dropped, and
/// what was still in it is lost.
#[must_use = "dropped, it receives nothing"]
pub struct Subscription<M = fn(&Message) -> bool> {
    queue: Queue,
    matches: M,
}

/// A place in the table, until it is dropped.
struct Queue {
    mesh: Mesh,
    place: u8,
}

pub(crate) struct SubscriptionSlot {
    /// `None` if the place is free.
    rule: Option<Rule>,
    first: u8,
    len: u8,
    missed: u32,
    waker: Option<Waker>,
}

impl SubscriptionSlot {
    pub(crate) const FREE: Self = Self {
        rule: None,
        first: 0,
        len: 0,
        missed: 0,
        waker: None,
    };
}

/// A ring of messages. `first` and `len` say where they are.
fn push<T>(places: &mut [Option<T>], first: &mut u8, len: &mut u8, item: T) -> bool {
    let size = places.len();
    if size == 0 {
        return false;
    }
    let full = usize::from(*len) >= size;
    if full {
        let _oldest = pop(places, first, len);
    }
    let place = (usize::from(*first) + usize::from(*len)) % size;
    if let Some(place) = places.get_mut(place) {
        *place = Some(item);
        *len += 1;
    }
    !full
}

fn pop<T>(places: &mut [Option<T>], first: &mut u8, len: &mut u8) -> Option<T> {
    *len = len.checked_sub(1)?;
    let item = places.get_mut(usize::from(*first))?.take();
    *first = if usize::from(*first) + 1 < places.len() {
        *first + 1
    } else {
        0
    };
    item
}

/// The places of one subscription in the table of messages.
fn queue_of(
    messages: &mut [Option<Received>],
    subscriptions: usize,
    place: u8,
) -> &mut [Option<Received>] {
    let size = messages.len().checked_div(subscriptions).unwrap_or(0);
    let start = usize::from(place) * size;
    messages.get_mut(start..start + size).unwrap_or_default()
}

/// Whether somebody listens on `port` already, and how many different ports there are.
fn ports(subscriptions: &[SubscriptionSlot], port: Port) -> (bool, usize) {
    let of = |slot: &SubscriptionSlot| slot.rule.as_ref().and_then(Rule::port);
    let first = |(place, slot): &(usize, &SubscriptionSlot)| {
        let before = subscriptions.iter().take(*place);
        of(slot).is_some() && !before.into_iter().any(|other| of(other) == of(slot))
    };
    (
        subscriptions.iter().any(|slot| of(slot) == Some(port)),
        subscriptions.iter().enumerate().filter(first).count(),
    )
}

impl Mesh {
    /// Starts to receive what a filter lets through.
    pub fn subscribe<M: FnMut(&Message) -> bool>(
        &self,
        filter: Filter<M>,
    ) -> Result<Subscription<M>, SubscribeError> {
        filter.rule.check()?;
        let place = self.hand_over(|tables| {
            if let Some(port) = filter.rule.port() {
                // The core can keep only so many different ones.
                let (known, different) = ports(tables.subscriptions, port);
                if !known && different >= PORTS {
                    return None;
                }
            }
            let mut places = (0..=u8::MAX).zip(tables.subscriptions);
            let (place, slot) = places.find(|(_, slot)| slot.rule.is_none())?;
            slot.rule = Some(filter.rule);
            slot.missed = 0;
            Some(place)
        });
        let place = place.ok_or(SubscribeError::NoSlot)?;
        Ok(Subscription {
            queue: Queue { mesh: *self, place },
            matches: filter.matches,
        })
    }
}

impl<M: FnMut(&Message) -> bool> Subscription<M> {
    /// Waits for the next message. Nothing is lost if this is dropped before it returns.
    pub async fn next(&mut self) -> Message {
        loop {
            let queue = &self.queue;
            let message = poll_fn(|cx| {
                queue
                    .pop(Some(cx.waker().clone()))
                    .map_or(Poll::Pending, Poll::Ready)
            })
            .await;
            if (self.matches)(&message) {
                return message;
            }
        }
    }

    /// The next message, if one is waiting.
    pub fn try_next(&mut self) -> Option<Message> {
        loop {
            let message = self.queue.pop(None)?;
            if (self.matches)(&message) {
                return Some(message);
            }
        }
    }
}

impl<M> Subscription<M> {
    /// How many messages were dropped since this was last asked, because the queue was full.
    /// Always 0 with [`from_admin`](Filter::from_admin).
    pub fn missed(&mut self) -> u32 {
        let place = usize::from(self.queue.place);
        self.queue.mesh.with(|tables| {
            let slot = tables.subscriptions.get_mut(place);
            slot.map_or(0, |slot| core::mem::take(&mut slot.missed))
        })
    }
}

impl<M> fmt::Debug for Subscription<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Subscription")
    }
}

impl Queue {
    /// Without a message, `waker` is kept for the next one.
    fn pop(&self, waker: Option<Waker>) -> Option<Message> {
        let (received, _old) = self.mesh.with(|tables| {
            let count = tables.subscriptions.len();
            let messages = queue_of(tables.messages, count, self.place);
            let Some(slot) = tables.subscriptions.get_mut(usize::from(self.place)) else {
                return (None, None);
            };
            match pop(messages, &mut slot.first, &mut slot.len) {
                None if waker.is_some() => (None, core::mem::replace(&mut slot.waker, waker)),
                received => (received, None),
            }
        });
        let received = received?;
        if received.trust == Trust::Signed {
            // There is room for another command.
            self.mesh.hand_over(|_| ());
        }
        Some(Message {
            mesh: self.mesh,
            received,
        })
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let _old = self.mesh.hand_over(|tables| {
            let count = tables.subscriptions.len();
            let messages = queue_of(tables.messages, count, self.place);
            let slot = tables.subscriptions.get_mut(usize::from(self.place))?;
            while pop(messages, &mut slot.first, &mut slot.len).is_some() {}
            slot.rule = None;
            slot.waker.take()
        });
    }
}

/// Who listens on a port, as the core wants to know it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PortRoom {
    /// Free places for signed commands. `None` if nobody listens.
    pub room: Option<u8>,
    pub signed_only: bool,
}

/// The side of the mesh task.
#[cfg_attr(
    not(any(test, feature = "fake")),
    allow(dead_code, reason = "called by the mesh task")
)]
impl Mesh {
    /// Gives a message to every subscription that wants it. Returns how many do.
    ///
    /// Each gets it under a lock of its own, so interrupts are off for one copy at a time. A
    /// signed command must have room with all of them, see [`port_room`](Self::port_room).
    /// Without it, the command is not put in the queue.
    pub(crate) fn deliver(self, message: &Received) -> usize {
        (0..=u8::MAX)
            .take_while(|place| {
                self.with(|tables| usize::from(*place) < tables.subscriptions.len())
            })
            .filter(|place| {
                let (wanted, waker) = self.with(|tables| {
                    let count = tables.subscriptions.len();
                    let messages = queue_of(tables.messages, count, *place);
                    let Some(slot) = tables.subscriptions.get_mut(usize::from(*place)) else {
                        return (false, None);
                    };
                    let Some(rule) = slot.rule.as_ref().filter(|rule| rule.accepts(message)) else {
                        return (false, None);
                    };
                    let keeps_all = rule.admin == Some(Admin::Signed);
                    if keeps_all && usize::from(slot.len) >= messages.len() {
                        return (false, None);
                    }
                    if !push(messages, &mut slot.first, &mut slot.len, message.clone()) {
                        slot.missed = slot.missed.saturating_add(1);
                    }
                    (true, slot.waker.take())
                });
                wake(waker);
                wanted
            })
            .count()
    }

    /// For [`Event::PortRoom`](amigo_core::Event::PortRoom).
    pub(crate) fn port_room(self, port: Port) -> PortRoom {
        self.with(|tables| {
            let size = tables
                .messages
                .len()
                .checked_div(tables.subscriptions.len())
                .unwrap_or(0);
            let mut found = PortRoom::default();
            let mut others = false;
            for slot in tables.subscriptions {
                let Some(rule) = slot.rule.filter(|rule| rule.port() == Some(port)) else {
                    continue;
                };
                let mut room = u8::MAX;
                if rule.admin == Some(Admin::Signed) {
                    let free = size.saturating_sub(usize::from(slot.len));
                    room = u8::try_from(free).unwrap_or(u8::MAX);
                } else {
                    others = true;
                }
                found.room = Some(found.room.map_or(room, |lowest| lowest.min(room)));
            }
            found.signed_only = found.room.is_some() && !others;
            found
        })
    }

    /// For [`Event::TextListeners`](amigo_core::Event::TextListeners).
    pub(crate) fn text_listeners(self) -> bool {
        self.with(|tables| {
            let mut rules = tables.subscriptions.iter().filter_map(|slot| slot.rule);
            rules.any(|rule| {
                rule.kind == Kind::Text
                    && rule.channel.is_none()
                    && rule.addressed != Some(Addressed::ToChannel)
            })
        })
    }

    /// Whether a signed command waits to be read. The node must not go to sleep with one.
    pub(crate) fn command_waits(self) -> bool {
        self.with(|tables| {
            tables.subscriptions.iter().any(|slot| {
                let signed = slot.rule.and_then(|rule| rule.admin) == Some(Admin::Signed);
                signed && slot.len > 0
            })
        })
    }
}

// ---- Raw feed ----

/// A packet as it is on air, encrypted. For gateways and for debugging.
#[derive(Clone)]
pub struct RawPacket {
    pub direction: Direction,
    /// Time on air.
    pub airtime: Duration,
    /// Since the node started.
    pub at: Duration,
    bytes: ShortBytes<MAX_FRAME>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Every copy of a packet, also of one that was heard before.
    Heard(Signal),
    /// By this node.
    Sent,
}

impl RawPacket {
    #[cfg_attr(
        not(any(test, feature = "fake")),
        allow(dead_code, reason = "called by the mesh task")
    )]
    pub(crate) fn new(
        direction: Direction,
        bytes: &[u8],
        airtime: Duration,
        at: Duration,
    ) -> Option<Self> {
        ShortBytes::new(bytes).map(|bytes| Self {
            direction,
            airtime,
            at,
            bytes,
        })
    }

    pub fn bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

/// Every packet that the node hears and sends. There can be one, and only if `main` gave it room.
/// Like a [`Subscription`], it drops its oldest packets when it is full.
#[must_use = "dropped, it receives nothing"]
pub struct RawFeed {
    mesh: Mesh,
}

pub(crate) struct RawState {
    used: bool,
    first: u8,
    len: u8,
    missed: u32,
    waker: Option<Waker>,
}

impl RawState {
    pub(crate) const FREE: Self = Self {
        used: false,
        first: 0,
        len: 0,
        missed: 0,
        waker: None,
    };
}

impl Mesh {
    /// See [`RawFeed`].
    pub fn raw_feed(&self) -> Result<RawFeed, SubscribeError> {
        let free = self.with(|tables| {
            let state = &mut tables.common.raw;
            let free = !state.used && !tables.raw.is_empty();
            state.used |= free;
            free
        });
        // Not made unless it is free: dropping one ends the feed.
        if free {
            Ok(RawFeed { mesh: *self })
        } else {
            Err(SubscribeError::NoSlot)
        }
    }

    #[cfg_attr(
        not(any(test, feature = "fake")),
        allow(dead_code, reason = "called by the mesh task")
    )]
    pub(crate) fn feed(self, packet: RawPacket) {
        let waker = self.with(|tables| {
            let state = &mut tables.common.raw;
            if !state.used {
                return None;
            }
            if !push(tables.raw, &mut state.first, &mut state.len, packet) {
                state.missed = state.missed.saturating_add(1);
            }
            state.waker.take()
        });
        wake(waker);
    }
}

impl RawFeed {
    /// Waits for the next packet. Nothing is lost if this is dropped before it returns.
    pub async fn next(&mut self) -> RawPacket {
        poll_fn(|cx| {
            let waker = cx.waker().clone();
            let (packet, _old) = self.mesh.with(|tables| {
                let state = &mut tables.common.raw;
                match pop(tables.raw, &mut state.first, &mut state.len) {
                    None => (None, state.waker.replace(waker)),
                    packet => (packet, None),
                }
            });
            packet.map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }

    /// See [`Subscription::missed`].
    pub fn missed(&mut self) -> u32 {
        self.mesh
            .with(|tables| core::mem::take(&mut tables.common.raw.missed))
    }
}

impl Drop for RawFeed {
    fn drop(&mut self) {
        let _old = self.mesh.with(|tables| {
            let state = &mut tables.common.raw;
            while pop(tables.raw, &mut state.first, &mut state.len).is_some() {}
            core::mem::replace(state, RawState::FREE).waker
        });
    }
}
