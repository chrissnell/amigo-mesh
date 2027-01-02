//! Receiving.
//!
//! An application gets only what it subscribes to. A [`Filter`] says what that is, and a
//! [`Subscription`] is a queue of it. Several can receive the same message, and none changes what
//! the node relays or what another one gets.
//!
//! A queue has a fixed length. If an application is slow, its own oldest messages go, and
//! [`Subscription::missed`] counts them. Signed commands are different. They go only to
//! subscriptions with [`Filter::from_admin`], which keep them until they are read or the
//! subscription ends. If there is no room for one, its sender is told so, and can send it again.

use core::fmt;
use core::future::poll_fn;
use core::task::{Poll, Waker};
use core::time::Duration;

use amigo_core::event::{Addressing, Delivery, DeliveryBody, Sender as CoreSender};
use amigo_core::{ChannelId, EpochSecs, Port, ReplyHandle, ShortBytes, Trust};
use amigo_proto::PublicKey;
use amigo_radio::{Db, Dbm, MAX_FRAME};

use crate::handle::shared::{few, wake};
use crate::handle::{Answer, Mesh, Question, Tables};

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
///
/// If two parts rule each other out, [`Mesh::subscribe`] fails with
/// [`NothingMatches`](SubscribeError::NothingMatches).
///
/// **The sender of a message to this node gets a confirmation as soon as an application receives
/// this kind of message or this port**, also if the other parts of its filter leave the message
/// out. The node does not know those parts when it confirms. There is one exception: if everybody who
/// listens on a port has [`from_admin`](Self::from_admin), the node refuses data without a signature,
/// and its sender is told so.
#[derive(Clone, Copy)]
#[must_use = "it does nothing before `Mesh::subscribe`"]
pub struct Filter<M = Everything> {
    rule: Rule,
    matches: M,
}

/// Lets everything through: a [`Filter`] without [`matching`](Filter::matching).
#[derive(Clone, Copy, Debug)]
pub struct Everything;

/// What can be in a [`Filter`]: [`Everything`], and functions from `&Message` to `bool`.
pub trait Matches {
    #[doc(hidden)]
    fn matches(&mut self, message: &Message) -> bool;
}

impl Matches for Everything {
    fn matches(&mut self, _: &Message) -> bool {
        true
    }
}

impl<F: FnMut(&Message) -> bool> Matches for F {
    fn matches(&mut self, message: &Message) -> bool {
        self(message)
    }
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
    /// Two different values were asked for in one place.
    contradicts: bool,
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
    /// The node confirms a text that is sent to it only if an application receives such texts, with
    /// any filter but [`channel`](Self::channel) and [`on_channel`](Self::on_channel).
    pub const fn text() -> Self {
        Self::new(Kind::Text)
    }

    /// Data for one port, from contacts and in channels. **Anyone who has the key of a channel can
    /// send it there.** To leave that out, add [`direct`](Self::direct).
    ///
    /// Signed commands for the port do not come here, but only to
    /// [`from_admin`](Self::from_admin). An application that takes both has two subscriptions.
    pub const fn port(port: Port) -> Self {
        Self::new(Kind::Port(port))
    }

    /// Data in channels from other MeshCore programs, by its registered number. There can be
    /// zeros after its end.
    pub const fn data(data_type: u16) -> Self {
        Self::new(Kind::Data(data_type))
    }

    const fn new(kind: Kind) -> Self {
        Self {
            rule: Rule {
                kind,
                contact: None,
                channel: None,
                addressed: None,
                trust: Trust::Unproven,
                admin: None,
                contradicts: false,
            },
            matches: Everything,
        }
    }

    /// Only messages for which `matches` returns true.
    ///
    /// It runs in [`Subscription::next`], so in the application's own task. What it rejects has
    /// taken a place in the queue until then, and its sender has got a confirmation. A command
    /// that it rejects is used up, so for [`from_admin`](Self::from_admin) it is better to read
    /// every command and answer it.
    ///
    /// There can be only one:
    ///
    /// ```compile_fail
    /// # use amigo_mesh::handle::{Filter, Message};
    /// let short = |message: &Message| message.bytes().len() < 9;
    /// let open = |message: &Message| message.text() == "open";
    /// Filter::text().matching(short).matching(open);
    /// ```
    pub fn matching<N: FnMut(&Message) -> bool>(self, matches: N) -> Filter<N> {
        Filter {
            rule: self.rule,
            matches,
        }
    }
}

/// Sets a part that had no value or the same one. False if it had another.
fn narrow<T: PartialEq>(part: &mut Option<T>, value: T) -> bool {
    match part {
        Some(old) => *old == value,
        None => {
            *part = Some(value);
            true
        }
    }
}

impl<M> Filter<M> {
    /// Only what this contact sends to us. If it is a room, this is what its members write.
    ///
    /// Not with [`from_admin`](Self::from_admin): a command from another signer would be confirmed
    /// and then given to nobody. Look at [`Message::sender`] instead, and answer.
    pub fn contact(mut self, key: PublicKey) -> Self {
        self.rule.contradicts |= !narrow(&mut self.rule.contact, key);
        self
    }

    /// Only this channel. If the operator gives it another key, it stays this channel.
    pub fn channel(mut self, channel: ChannelId) -> Self {
        self.rule.contradicts |= !narrow(&mut self.rule.channel, channel);
        self
    }

    /// Only what is sent to this node alone, so nothing from channels and rooms.
    pub fn direct(mut self) -> Self {
        self.rule.contradicts |= !narrow(&mut self.rule.addressed, Addressed::ToUs);
        self
    }

    /// Only what is sent to a channel.
    pub fn on_channel(mut self) -> Self {
        self.rule.contradicts |= !narrow(&mut self.rule.addressed, Addressed::ToChannel);
        self
    }

    /// Only if it is at least this sure who sent it. [`Trust::Signed`] is the same as
    /// [`from_admin`](Self::from_admin).
    pub fn trust(mut self, least: Trust) -> Self {
        self.rule.trust = self.rule.trust.max(least);
        if least == Trust::Signed {
            self.from_admin()
        } else {
            self
        }
    }

    /// Only signed commands from somebody on this node's list of signers, each of them once. For
    /// [`port`](Filter::port) only. Use this for anything that must not be done by a stranger.
    ///
    /// The queue drops none as long as the subscription lives. While it is full, the node refuses
    /// further commands, and their senders are told. So read it even while the application is busy
    /// with other things.
    pub fn from_admin(mut self) -> Self {
        self.rule.contradicts |= !narrow(&mut self.rule.admin, Admin::Signed);
        self
    }

    /// Only texts from a contact that is logged in here as admin. For [`text`](Filter::text)
    /// only.
    ///
    /// **This is weaker than [`from_admin`](Self::from_admin)**: it rests on a password, and on a
    /// check of two bytes. But the official MeshCore apps can send such a text, and no signature.
    pub fn from_admin_session(mut self) -> Self {
        self.rule.contradicts |= !narrow(&mut self.rule.admin, Admin::Session);
        self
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
        let channel_only = self.only_channels() || matches!(self.kind, Kind::Data(_));
        let kind_fits = match self.admin {
            Some(Admin::Signed) => matches!(self.kind, Kind::Port(_)),
            Some(Admin::Session) => self.kind == Kind::Text && self.trust < Trust::Signed,
            None => self.kind != Kind::Text || self.trust < Trust::Signed,
        };
        if self.contradicts || (direct_only && channel_only) || !kind_fits {
            return Err(SubscribeError::NothingMatches);
        }
        if self.admin == Some(Admin::Signed) && self.contact.is_some() {
            return Err(SubscribeError::OneSigner);
        }
        Ok(())
    }

    fn accepts(&self, message: &Received) -> bool {
        let addressed = match self.addressed {
            None => true,
            Some(Addressed::ToUs) => {
                message.channel.is_none() && !matches!(message.from, From::Room(..))
            }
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
                // Only who keeps every command may have one.
                None => message.trust != Trust::Signed,
                Some(Admin::Signed) => message.trust == Trust::Signed,
                Some(Admin::Session) => message.admin_session,
            }
    }

    fn only_channels(&self) -> bool {
        self.channel.is_some() || self.addressed == Some(Addressed::ToChannel)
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
#[non_exhaustive]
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
    /// The sender does not wait for an answer, because it did not use
    /// [`want_reply`](crate::send::Outgoing::want_reply). Use [`Mesh::send`] to write to it.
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

    /// How sure it is who sent it. For a text from a room, this is at most
    /// [`Trust::ChannelMember`], because only the room is known and not its author.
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
    ///
    /// If this is dropped before it returns, the answer may have been sent or not. To answer again
    /// does no harm.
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
        let of_room = matches!(from, From::Room(..));
        let mut contents = [0; MAX_CONTENTS];
        let all = contents.get_mut(..name.len() + bytes.len())?;
        let (front, back) = all.split_at_mut_checked(name.len())?;
        front.copy_from_slice(name);
        back.copy_from_slice(bytes);
        Some(Self {
            kind,
            from,
            trust: if of_room {
                delivery.trust.min(Trust::ChannelMember)
            } else {
                delivery.trust
            },
            channel: match delivery.addressing {
                Addressing::Direct => None,
                Addressing::Channel(channel) => Some(channel),
            },
            admin_session: delivery.admin_session && !of_room,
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
    /// [`AppResources`](crate::handle::AppResources). There are never more than 8 different ports.
    NoSlot,
    /// The ports below 16 belong to this library.
    ReservedPort,
    /// The parts of the filter rule each other out, such as a channel and
    /// [`from_admin`](Filter::from_admin).
    NothingMatches,
    /// [`from_admin`](Filter::from_admin) with [`contact`](Filter::contact), which says why not.
    OneSigner,
}

impl fmt::Display for SubscribeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoSlot => "no room for another subscription",
            Self::ReservedPort => "the port belongs to the library",
            Self::NothingMatches => "the filter cannot match anything",
            Self::OneSigner => "commands cannot be limited to one signer",
        })
    }
}

impl core::error::Error for SubscribeError {}

/// Messages that match a filter, in the order in which they came. It ends when it is dropped, and
/// what was still in it is lost.
#[must_use = "dropped, it receives nothing"]
pub struct Subscription<M = Everything> {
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
    /// Of the subscription that is here now, so that a message for the last one does not reach it.
    number: u32,
    first: u8,
    len: u8,
    missed: u32,
    /// The application has a message, and its filter has not seen it yet.
    in_hand: bool,
    /// Whose it is, see [`Applications`](crate::handle::Applications).
    application: usize,
    waker: Option<Waker>,
}

impl SubscriptionSlot {
    pub(crate) const FREE: Self = Self {
        rule: None,
        number: 0,
        first: 0,
        len: 0,
        missed: 0,
        in_hand: false,
        application: 0,
        waker: None,
    };

    /// Whether a message for this application waits. The node must not go to sleep with one.
    pub(crate) fn keeps_awake(&self, application: usize) -> bool {
        self.application == application && (self.len > 0 || self.in_hand)
    }
}

/// A ring of messages. `first` and `len` say where they are. False if the oldest had to go.
fn push<T>(places: &mut [Option<T>], first: &mut u8, len: &mut u8, item: &mut Option<T>) -> bool {
    let size = places.len();
    let mut place = usize::from(*first) + usize::from(*len);
    if place >= size {
        place -= size;
    }
    let full = usize::from(*len) >= size;
    if full {
        // The new one takes the place of the oldest.
        *first = after(*first, size);
    } else {
        *len += 1;
    }
    if let Some(place) = places.get_mut(place) {
        *place = item.take();
    }
    !full
}

fn pop<T>(places: &mut [Option<T>], first: &mut u8, len: &mut u8) -> Option<T> {
    *len = len.checked_sub(1)?;
    let place = usize::from(*first);
    *first = after(*first, places.len());
    places.get_mut(place)?.take()
}

/// The next place in a ring.
fn after(place: u8, size: usize) -> u8 {
    let next = place.saturating_add(1);
    if usize::from(next) < size { next } else { 0 }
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

/// A port that somebody listens on. The core can keep only so many different ones.
#[derive(Clone, Copy)]
pub(crate) struct PortSlot {
    port: Port,
    /// How many subscriptions. The place is free if there are none.
    count: u8,
}

impl PortSlot {
    pub(crate) const FREE: Self = Self {
        port: Port(0),
        count: 0,
    };
}

impl Mesh {
    /// Starts to receive what a filter lets through.
    pub fn subscribe<M: Matches>(
        &self,
        filter: Filter<M>,
    ) -> Result<Subscription<M>, SubscribeError> {
        filter.rule.check()?;
        let port = filter.rule.port();
        // Before the subscription, and given back after it. So there are never more different
        // ports than the core can keep.
        if port.is_some_and(|port| !self.use_port(port)) {
            return Err(SubscribeError::NoSlot);
        }
        let rule = Some(filter.rule);
        let place = self.hand_over(|tables| {
            let mut places = (0..=u8::MAX).zip(few(tables.subscriptions));
            let (place, slot) = places.find(|(_, slot)| slot.rule.is_none())?;
            slot.rule = rule;
            slot.number = slot.number.wrapping_add(1);
            slot.missed = 0;
            slot.application = self.application;
            Some(place)
        });
        let Some(place) = place else {
            if let Some(port) = port {
                self.leave_port(port);
            }
            return Err(SubscribeError::NoSlot);
        };
        Ok(Subscription {
            queue: Queue { mesh: *self, place },
            matches: filter.matches,
        })
    }

    /// False if there are too many others.
    fn use_port(self, port: Port) -> bool {
        self.with(|tables| {
            let mut free = None;
            for slot in few(&mut tables.common.ports) {
                if slot.count == 0 {
                    free = Some(slot);
                } else if slot.port == port {
                    slot.count = slot.count.saturating_add(1);
                    return true;
                }
            }
            free.map(|slot| *slot = PortSlot { port, count: 1 })
                .is_some()
        })
    }

    fn leave_port(self, port: Port) {
        self.with(|tables| {
            let mut slots = few(&mut tables.common.ports).iter_mut();
            if let Some(slot) = slots.find(|slot| slot.count > 0 && slot.port == port) {
                slot.count -= 1;
            }
        });
    }
}

impl<M: Matches> Subscription<M> {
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
            let wanted = self.matches.matches(&message);
            self.queue.seen(wanted);
            if wanted {
                return message;
            }
        }
    }

    /// The next message, if one is waiting.
    pub fn try_next(&mut self) -> Option<Message> {
        loop {
            let message = self.queue.pop(None)?;
            let wanted = self.matches.matches(&message);
            self.queue.seen(wanted);
            if wanted {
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
    fn pop(&self, mut waker: Option<Waker>) -> Option<Message> {
        // Written directly, and not copied again in the lock.
        let mut received = None;
        self.mesh.with(|tables| {
            let count = tables.subscriptions.len();
            let messages = queue_of(tables.messages, count, self.place);
            let Some(slot) = tables.subscriptions.get_mut(usize::from(self.place)) else {
                return;
            };
            slot.in_hand = slot.len > 0;
            if slot.in_hand {
                received = pop(messages, &mut slot.first, &mut slot.len);
            } else if waker.is_some() {
                core::mem::swap(&mut slot.waker, &mut waker);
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

    /// After the filter of the application. With a message, the application has something to do.
    fn seen(&self, wanted: bool) {
        let end = |tables: Tables<'_>| {
            if let Some(slot) = tables.subscriptions.get_mut(usize::from(self.place)) {
                slot.in_hand = false;
            }
            if wanted {
                tables.common.sleep.busy(self.mesh.application);
            }
        };
        if wanted {
            self.mesh.with(end);
        } else {
            // Maybe nothing else keeps the node awake.
            self.mesh.hand_over(end);
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let old = self.mesh.hand_over(|tables| {
            let slot = tables.subscriptions.get_mut(usize::from(self.place))?;
            // The messages stay where they are until others take their places.
            slot.len = 0;
            slot.in_hand = false;
            Some((slot.rule.take(), slot.waker.take()))
        });
        let rule = old.and_then(|(rule, _)| rule);
        if let Some(port) = rule.as_ref().and_then(Rule::port) {
            self.mesh.leave_port(port);
        }
    }
}

/// Who listens on a port, as the core wants to know it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PortRoom {
    /// Free places for signed commands. `None` if nobody takes them.
    pub room: Option<u8>,
    /// Nobody takes data without a signature.
    pub signed_only: bool,
}

impl Default for PortRoom {
    /// Nobody listens.
    fn default() -> Self {
        Self {
            room: None,
            signed_only: true,
        }
    }
}

/// The side of the mesh task.
impl Mesh {
    /// Gives a message to every subscription that wants it. Returns how many do.
    ///
    /// Each gets it under locks of its own, so interrupts are off for one copy at a time. A
    /// signed command must have room with all of them, see [`port_room`](Self::port_room).
    /// Without it, the command is not put in the queue.
    pub(crate) fn deliver(self, message: &Received) -> usize {
        (0..=u8::MAX)
            .zip(0..self.subscriptions())
            .filter(|(place, _)| self.deliver_to(*place, message))
            .count()
    }

    fn deliver_to(self, place: u8, message: &Received) -> bool {
        let found = self.with(|tables| {
            let slot = tables.subscriptions.get(usize::from(place))?;
            Some((slot.number, slot.rule?))
        });
        let Some((number, rule)) = found.filter(|(_, rule)| rule.accepts(message)) else {
            return false;
        };
        let keeps_all = rule.admin == Some(Admin::Signed);
        let mut copy = Some(message.clone());
        let waker = self.with(|tables| {
            let count = tables.subscriptions.len();
            let messages = queue_of(tables.messages, count, place);
            let slot = tables.subscriptions.get_mut(usize::from(place))?;
            // It can have ended since the first lock, and another can be here, which may not want
            // this message.
            if slot.number != number || slot.rule.is_none() {
                return None;
            }
            if keeps_all && usize::from(slot.len) >= messages.len() {
                return None;
            }
            if !push(messages, &mut slot.first, &mut slot.len, &mut copy) {
                slot.missed = slot.missed.saturating_add(1);
            }
            slot.waker.take()
        });
        wake(waker);
        copy.is_none()
    }

    /// How many subscriptions there can be.
    pub(crate) fn subscriptions(self) -> usize {
        self.with(|tables| tables.subscriptions.len())
    }

    /// The port that the subscription in this place is for.
    pub(crate) fn port_of(self, place: usize) -> Option<Port> {
        self.with(|tables| tables.subscriptions.get(place)?.rule?.port())
    }

    /// For [`Event::PortRoom`](amigo_core::Event::PortRoom). It leaves out who listens only in
    /// channels, where nobody is told anything.
    pub(crate) fn port_room(self, port: Port) -> PortRoom {
        self.with(|tables| {
            let size = tables
                .messages
                .len()
                .checked_div(tables.subscriptions.len())
                .unwrap_or(0);
            let mut found = PortRoom::default();
            for slot in few(tables.subscriptions) {
                let rule = slot.rule.as_ref();
                let Some(rule) = rule.filter(|rule| rule.port() == Some(port)) else {
                    continue;
                };
                if rule.admin == Some(Admin::Signed) {
                    let free = size.saturating_sub(usize::from(slot.len));
                    let free = u8::try_from(free).unwrap_or(u8::MAX);
                    found.room = Some(found.room.map_or(free, |lowest| lowest.min(free)));
                } else if !rule.only_channels() {
                    found.signed_only = false;
                }
            }
            if tables.common.sleep.refuses_commands() {
                found.room = found.room.map(|_| 0);
            }
            found
        })
    }

    /// For [`Event::TextListeners`](amigo_core::Event::TextListeners).
    pub(crate) fn text_listeners(self) -> bool {
        self.with(|tables| {
            let slots = few(tables.subscriptions).iter();
            let mut rules = slots.filter_map(|slot| slot.rule.as_ref());
            rules.any(|rule| rule.kind == Kind::Text && !rule.only_channels())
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
#[non_exhaustive]
pub enum Direction {
    /// Every copy of a packet, also of one that was heard before.
    Heard(Signal),
    /// By this node.
    Sent,
}

impl RawPacket {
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

    pub(crate) fn feed(self, packet: RawPacket) {
        let mut packet = Some(packet);
        let waker = self.with(|tables| {
            let state = &mut tables.common.raw;
            if !state.used {
                return None;
            }
            if !push(tables.raw, &mut state.first, &mut state.len, &mut packet) {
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
            let mut waker = Some(cx.waker().clone());
            let mut packet = None;
            self.mesh.with(|tables| {
                let state = &mut tables.common.raw;
                if state.len > 0 {
                    packet = pop(tables.raw, &mut state.first, &mut state.len);
                } else {
                    core::mem::swap(&mut state.waker, &mut waker);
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
            core::mem::replace(state, RawState::FREE).waker
        });
    }
}
