//! A mesh without a radio, for tests of applications on a computer.
//!
//! The application gets the same [`Mesh`] as on a board. The test decides what it hears and how
//! its messages end. Nothing happens by itself and there is no clock, so a test always does the
//! same.
//!
//! ```
//! use std::pin::pin;
//!
//! use amigo_mesh::fake::{FakeMesh, Incoming, SenderSees};
//! use amigo_mesh::handle::{Filter, Mesh, NodeType, Outcome, Outgoing, PublicKey, Sender};
//!
//! /// The application: it answers one text.
//! async fn run(mesh: Mesh) -> Outcome {
//!     let mut texts = mesh.subscribe(Filter::text().direct()).unwrap();
//!     let message = texts.next().await;
//!     let Sender::Node(key) = message.sender() else { panic!() };
//!     mesh.send_and_wait(Outgoing::text(key, "got it")).await
//! }
//!
//! let friend = PublicKey([7; 32]);
//! let mut fake = FakeMesh::new();
//! fake.add_contact(friend, "Ann", NodeType::CHAT);
//!
//! let mut app = pin!(run(fake.mesh()));
//! assert!(fake.run(app.as_mut()).is_pending());
//! assert_eq!(fake.receive(Incoming::text(friend, "hello")), SenderSees::Delivered);
//! assert!(fake.run(app.as_mut()).is_pending());
//!
//! let sent = fake.take_sent();
//! assert_eq!(sent[0].text(), "got it");
//! fake.end(sent[0].id, Outcome::Delivered);
//! assert!(fake.run(app.as_mut()).is_ready());
//! ```
#![cfg(any(test, feature = "fake"))]

extern crate std;

use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Context, Poll, Waker, ready};
use core::time::Duration;
use std::borrow::ToOwned;
use std::boxed::Box;
use std::collections::BTreeMap;
use std::string::String;
use std::sync::{Arc, Mutex};
use std::task::Wake;
use std::vec::Vec;

use amigo_core::event::{Addressing, Body, Delivery, DeliveryBody, Destination, Sender};
use amigo_core::{
    ChannelId, ContactId, EpochSecs, IdentitySlot, Link, Port, ReplyHandle, SendToken, ShortStr,
    Slot, Trust,
};
use amigo_proto::{NodeType, PublicKey};
use amigo_radio::{Db, Dbm, DelayNs, Instant};

use crate::handle::shared::to_core;
use crate::handle::telemetry::{SettingId, Update};
use crate::handle::{
    Answer, AppResources, Applications, Backend, Bytes, Call, Kv, KvError, Mesh, Operation,
    Question, Reading, ReadingKind, Sleep, StayAwake,
};
use crate::send::{FailReason, MAX_REPLY, Outcome, Outgoing, Reply};
use crate::snapshot::{Area, Channel, Contact, Radio, Status};
use crate::subscribe::{Direction, RawPacket, Received, ReplyError, Signal};

/// Compiles the examples in the guide.
#[cfg(doctest)]
#[doc = include_str!("../../../docs/guide/writing-an-app.md")]
struct Guide;

/// Times that [`FakeMesh::run`] continues an application that always wakes itself.
const MANY_POLLS: u32 = 10_000;

/// The mesh, for one application or for several together. See the [module](self).
pub struct FakeMesh {
    mesh: Mesh,
    /// Makes an empty one with the same sizes.
    empty: fn() -> Mesh,
    contacts: Vec<Contact>,
    channels: Vec<Channel>,
    status: Status,
    time: Option<EpochSecs>,
    queue_full: bool,
    keep_listening: bool,
    stay_awake: Option<StayAwake>,
    asleep: bool,
    now: Instant,
    sent: Vec<Sent>,
    /// What has no outcome yet.
    open: Vec<Open>,
    /// Requests whose sender waits for an answer, by the number in their [`ReplyHandle`].
    waiting: Vec<u16>,
    last_request: u16,
    replies: Vec<Vec<u8>>,
    values: BTreeMap<(u8, u8), (Reading, Option<Duration>)>,
    settings: BTreeMap<String, String>,
    /// Requests to change a setting that have no answer yet.
    asked: BTreeMap<String, SettingId>,
    setting_answers: BTreeMap<String, bool>,
}

/// A message on its way.
struct Open {
    token: SendToken,
    to: SentTo,
    wants_reply: bool,
}

/// A message that the application has sent.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Sent {
    /// For [`FakeMesh::end`].
    pub id: SentId,
    pub to: SentTo,
    /// `None` for a text and for plain data.
    pub port: Option<Port>,
    /// Only for plain data.
    pub data_type: Option<u16>,
    pub signed: bool,
    pub wants_reply: bool,
    /// See [`Outgoing::hold_until_heard`](crate::send::Outgoing::hold_until_heard).
    pub held_for: Option<Duration>,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SentId(SendToken);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SentTo {
    Contact(PublicKey),
    Channel(ChannelId),
}

impl Sent {
    /// Panics if it is not a text.
    pub fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes).expect("not a text")
    }
}

/// The outcome of a message whose receiver has answered, for [`FakeMesh::end`]. Panics if the answer
/// is too long for a packet.
pub fn reply(bytes: &[u8]) -> Outcome {
    Outcome::Replied(Reply::new(bytes, false).expect("longer than any answer"))
}

/// What the sender of a message gets to know from this node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[must_use = "the message may not have reached the application"]
pub enum SenderSees {
    /// That it arrived. An answer of the application comes later, see
    /// [`FakeMesh::take_replies`].
    Delivered,
    /// That no application listens on this port. A signed command needs one with
    /// [`Filter::from_admin`](crate::subscribe::Filter::from_admin).
    NoListener,
    /// That this port needs a signed command.
    Refused,
    /// That the node has no room. The number of a signed command is not used, so the same one can
    /// be sent again.
    Busy,
    /// Nothing. That is so for channels, and for a text that no application wants.
    Nothing,
}

/// A message from another node.
#[derive(Clone, Debug)]
pub struct Incoming {
    from: From,
    port: Option<Port>,
    data_type: Option<u16>,
    signed: bool,
    admin_session: bool,
    reply_limit: Option<u8>,
    /// The start of the key of who wrote it, if the sender is a room.
    author: Option<[u8; 4]>,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
enum From {
    Node(PublicKey),
    Channel(ChannelId, String),
}

impl Incoming {
    /// The longest answer to a request that came directly.
    const REPLY_LIMIT: u8 = MAX_REPLY as u8;

    fn new(from: From, bytes: &[u8]) -> Self {
        Self {
            from,
            port: None,
            data_type: None,
            signed: false,
            admin_session: false,
            reply_limit: None,
            author: None,
            bytes: bytes.to_owned(),
        }
    }

    pub fn text(from: PublicKey, text: &str) -> Self {
        Self::new(From::Node(from), text.as_bytes())
    }

    /// A text that `author` wrote in a room.
    pub fn room_text(room: PublicKey, author: PublicKey, text: &str) -> Self {
        let [a, b, c, d, ..] = author.0;
        Self {
            author: Some([a, b, c, d]),
            ..Self::text(room, text)
        }
    }

    /// A text in a channel, from somebody who calls himself `name`.
    pub fn channel_text(channel: ChannelId, name: &str, text: &str) -> Self {
        Self::new(From::Channel(channel, name.to_owned()), text.as_bytes())
    }

    pub fn data(from: PublicKey, port: Port, bytes: &[u8]) -> Self {
        Self {
            port: Some(port),
            ..Self::new(From::Node(from), bytes)
        }
    }

    /// A command with a good signature from somebody on the list of signers.
    pub fn command(from: PublicKey, port: Port, bytes: &[u8]) -> Self {
        Self {
            signed: true,
            ..Self::data(from, port, bytes)
        }
    }

    pub fn channel_data(channel: ChannelId, port: Port, bytes: &[u8]) -> Self {
        Self {
            port: Some(port),
            ..Self::new(From::Channel(channel, String::new()), bytes)
        }
    }

    /// Data from another MeshCore program.
    pub fn plain_channel_data(channel: ChannelId, data_type: u16, bytes: &[u8]) -> Self {
        Self {
            data_type: Some(data_type),
            ..Self::new(From::Channel(channel, String::new()), bytes)
        }
    }

    /// The sender wants an answer from the application, which comes to
    /// [`FakeMesh::take_replies`]. Only for data and commands to this node.
    pub fn wants_reply(mut self) -> Self {
        self.reply_limit = Some(Self::REPLY_LIMIT);
        self
    }

    /// The same, with less room for the answer. There is less if the request came a long way.
    pub fn wants_short_reply(mut self, limit: u8) -> Self {
        self.reply_limit = Some(limit.min(Self::REPLY_LIMIT));
        self
    }

    /// The sender is logged in here as admin.
    pub fn from_admin_session(mut self) -> Self {
        self.admin_session = true;
        self
    }

    /// Panics if no node could have sent this.
    fn check(&self) {
        let name = match &self.from {
            From::Channel(_, name) => name.len() + 2,
            From::Node(_) => 0,
        };
        let (len, max) = match (&self.from, self.port, self.data_type) {
            (_, None, None) => (name + self.bytes.len(), Outgoing::MAX_TEXT),
            (_, _, Some(_)) => (self.bytes.len(), Outgoing::MAX_PLAIN_DATA),
            (From::Channel(..), ..) => (self.bytes.len(), Outgoing::MAX_CHANNEL_DATA),
            (From::Node(_), ..) if self.signed => (self.bytes.len(), Outgoing::MAX_COMMAND),
            (From::Node(_), ..) => (self.bytes.len(), Outgoing::MAX_DATA),
        };
        assert!(
            len <= max,
            "{len} bytes do not fit in a message of this kind, which has at most {max}"
        );
        let can_ask = matches!(self.from, From::Node(_)) && self.port.is_some();
        assert!(
            can_ask || self.reply_limit.is_none(),
            "only the sender of data or a command to this node can get an answer"
        );
    }

    fn delivery(&self, reply: Option<ReplyHandle>) -> Delivery<'_> {
        let bytes = self.bytes.as_slice();
        let (from, addressing, trust) = match &self.from {
            From::Node(key) => (
                Sender::Contact(ContactId::new(0, 0), *key),
                Addressing::Direct,
                if self.signed {
                    Trust::Signed
                } else {
                    Trust::Contact
                },
            ),
            From::Channel(channel, name) => (
                if self.port.is_none() && self.data_type.is_none() {
                    Sender::Claimed(name.as_bytes())
                } else {
                    Sender::Unknown
                },
                Addressing::Channel(*channel),
                Trust::ChannelMember,
            ),
        };
        let body = match (addressing, self.port, self.data_type) {
            (_, None, None) => match self.author {
                Some(author) => DeliveryBody::RoomText {
                    author,
                    text: bytes,
                },
                None => DeliveryBody::Text(bytes),
            },
            (Addressing::Direct, Some(port), _) => DeliveryBody::Port { port, bytes },
            (_, port, data_type) => DeliveryBody::ChannelData {
                data_type: data_type.unwrap_or_default(),
                port,
                bytes,
            },
        };
        Delivery {
            link: Some(Link::LORA),
            trust,
            from,
            addressing,
            body,
            snr: Db::from_whole(8),
            rssi: Dbm::from_whole(-90),
            reply,
            admin_session: self.admin_session,
            ..Delivery::EMPTY
        }
    }
}

impl FakeMesh {
    /// A node that has just started, with a working radio and without contacts or channels.
    ///
    /// Its memory is never given back, which does not matter in a test.
    pub fn new() -> Self {
        let resources: AppResources<8, 4, 8, 4> = AppResources::new();
        Self::with_resources(Box::leak(Box::new(resources)))
    }

    /// The same with other sizes, for example to see what an application does without room.
    pub fn with_resources<
        const SUBSCRIPTIONS: usize,
        const QUEUE: usize,
        const SENDS: usize,
        const RAW: usize,
    >(
        resources: &'static AppResources<SUBSCRIPTIONS, QUEUE, SENDS, RAW>,
    ) -> Self {
        let empty = || {
            let resources: AppResources<SUBSCRIPTIONS, QUEUE, SENDS, RAW> = AppResources::new();
            Mesh::new(Box::leak(Box::new(resources)))
        };
        Self::start(Mesh::new(resources), empty)
    }

    fn start(mesh: Mesh, empty: fn() -> Mesh) -> Self {
        let status = Status {
            key: Some(PublicKey([0xFA; 32])),
            radio: Radio::Ready,
            ..Status::STARTING
        };
        mesh.set_status(status, true);
        Self {
            mesh,
            empty,
            contacts: Vec::new(),
            channels: Vec::new(),
            status,
            time: None,
            queue_full: false,
            keep_listening: false,
            stay_awake: None,
            asleep: false,
            now: Instant::from_micros(0),
            sent: Vec::new(),
            open: Vec::new(),
            waiting: Vec::new(),
            last_request: 0,
            replies: Vec::new(),
            values: BTreeMap::new(),
            settings: BTreeMap::new(),
            asked: BTreeMap::new(),
            setting_answers: BTreeMap::new(),
        }
    }

    /// The node after a restart or after sleep: it still has its contacts, channels, status and time,
    /// and [`AppResources`] of the same sizes. A real node may have to learn the time again: for that,
    /// call [`set_time`](Self::set_time) with `None`. All else is gone. Drop the applications first, as a
    /// restart does.
    pub fn restart(self) -> Self {
        let mut new = Self::start((self.empty)(), self.empty);
        new.contacts = self.contacts;
        new.channels = self.channels;
        new.set_time(self.time.map(|time| time.0));
        new.set_status(|status| *status = self.status);
        new
    }

    /// The handles for several applications, and the right to put the node to sleep, as `main` gets
    /// them from [`Applications::split`]. Call it once, before the applications run.
    ///
    /// After [`Sleep::shutdown`] has returned a permit, call [`restart`](Self::restart).
    pub fn split<const N: usize>(&self) -> (Sleep, [Mesh; N]) {
        Applications::new(self.mesh).split()
    }

    /// The handle for an application that is alone.
    pub const fn mesh(&self) -> Mesh {
        self.mesh
    }

    /// Lets the application run until it waits for something that is not there yet, and carries
    /// out what it asks of the mesh meanwhile.
    ///
    /// For an application in a `Pin<Box<dyn Future>>`, give it `Pin::new(&mut app)`.
    ///
    /// Panics if it never waits. On a board, such an application would keep the processor awake.
    pub fn run<F: Future>(&mut self, mut app: Pin<&mut F>) -> Poll<F::Output> {
        struct Woken(AtomicBool);
        impl Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let woken = Arc::new(Woken(AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&woken));
        for _ in 0..MANY_POLLS {
            woken.0.store(false, Ordering::Relaxed);
            let result = app.as_mut().poll(&mut Context::from_waker(&waker));
            self.serve();
            if result.is_ready() || !woken.0.load(Ordering::Relaxed) {
                return result;
            }
        }
        panic!("the application never waits");
    }

    // ---- What the node knows ----

    pub fn add_contact(&mut self, key: PublicKey, name: &str, node_type: NodeType) {
        let name = ShortStr::new(name).expect("the name is too long");
        self.contacts.push(Contact {
            key,
            name,
            node_type,
        });
        self.mesh.changed(Area::Contacts);
    }

    pub fn add_channel(&mut self, name: &str) -> ChannelId {
        let id = ChannelId(u8::try_from(self.channels.len()).expect("too many channels"));
        let name = ShortStr::new(name).expect("the name is too long");
        self.channels.push(Channel { id, name });
        self.mesh.changed(Area::Channels);
        id
    }

    /// In seconds since 1970. Until the next call, the time stands still.
    pub fn set_time(&mut self, time: Option<u32>) {
        self.time = time.map(EpochSecs);
        self.mesh.set_time(self.time);
    }

    pub fn set_status(&mut self, change: impl FnOnce(&mut Status)) {
        change(&mut self.status);
        self.mesh.set_status(self.status, true);
    }

    /// With [`Radio::Failed`], what is on its way fails, and so does everything after it.
    pub fn set_radio(&mut self, radio: Radio) {
        self.set_status(|status| status.radio = radio);
        if radio == Radio::Failed {
            self.end_all(FailReason::RadioFailed);
        }
    }

    /// Whether the node has too many packets of others to take a new message. The outcome is
    /// `Failed(QueueFull)` then. For an error of [`Mesh::send`] itself, use
    /// [`with_resources`](Self::with_resources) with few sends.
    pub const fn set_queue_full(&mut self, full: bool) {
        self.queue_full = full;
    }

    // ---- Receiving ----

    /// The node hears a message. The application sees it when it [runs](Self::run) again. A node
    /// that sleeps or has no working radio hears nothing.
    ///
    /// Panics if that cannot happen on a real mesh: the message is too long, or its sender is not
    /// a contact, or the channel is not there. A node cannot read what others send.
    pub fn receive(&mut self, message: Incoming) -> SenderSees {
        message.check();
        match &message.from {
            From::Node(key) => assert!(
                self.contacts.iter().any(|contact| contact.key == *key),
                "the sender is not a contact: call `add_contact` first"
            ),
            From::Channel(id, _) => assert!(
                self.channels.iter().any(|channel| channel.id == *id),
                "there is no such channel: call `add_channel` first"
            ),
        }
        self.wake_up();
        if self.asleep || self.status.radio != Radio::Ready {
            return SenderSees::Nothing;
        }
        let direct = matches!(message.from, From::Node(_));
        if let Some(port) = message.port.filter(|_| direct) {
            // As the core does it, see `Event::PortRoom`.
            let listeners = self.mesh.port_room(port);
            match (message.signed, listeners.room) {
                (true, None) => return SenderSees::NoListener,
                (true, Some(0)) => return SenderSees::Busy,
                (true, Some(_)) => {}
                (false, None) if listeners.signed_only => return SenderSees::NoListener,
                (false, Some(_)) if listeners.signed_only => return SenderSees::Refused,
                (false, _) => {}
            }
            let wants_reply = message.reply_limit.is_some();
            if wants_reply && self.waiting.len() >= amigo_core::limits::PENDING_REPLIES {
                return SenderSees::Busy;
            }
        } else if direct && !self.mesh.text_listeners() {
            return SenderSees::Nothing;
        }

        let reply = message.reply_limit.filter(|_| direct).map(|limit| {
            self.last_request += 1;
            self.waiting.push(self.last_request);
            ReplyHandle {
                row: Slot::new(0, self.last_request),
                identity: IdentitySlot::Endpoint,
                limit,
            }
        });
        let received = Received::from_core(&message.delivery(reply)).expect("too long");
        self.mesh.deliver(&received);
        if direct {
            SenderSees::Delivered
        } else {
            SenderSees::Nothing
        }
    }

    /// The answers of the application, oldest first, each once.
    pub fn take_replies(&mut self) -> Vec<Vec<u8>> {
        core::mem::take(&mut self.replies)
    }

    /// The 8 seconds for an answer are over, for every request that has none.
    pub fn end_reply_time(&mut self) {
        self.waiting.clear();
    }

    /// Puts a packet in the [raw feed](Mesh::raw_feed).
    pub fn hear_raw(&mut self, bytes: &[u8]) {
        let signal = Signal {
            snr: Db::from_whole(8),
            rssi: Dbm::from_whole(-90),
        };
        let packet = RawPacket::new(
            Direction::Heard(signal),
            bytes,
            Duration::from_millis(300),
            Duration::ZERO,
        );
        self.mesh.feed(packet.expect("longer than any packet"));
    }

    // ---- Sending ----

    /// What the application has sent, oldest first, each message once. Messages that failed at
    /// once are not here.
    pub fn take_sent(&mut self) -> Vec<Sent> {
        core::mem::take(&mut self.sent)
    }

    /// Says what became of a message.
    ///
    /// Panics if that is known already, because every message has exactly one outcome. Also if
    /// this kind of message cannot end like this: one to a contact is confirmed, or answered if it
    /// asked for that. One to a channel is relayed or sent. All can fail.
    pub fn end(&mut self, id: SentId, outcome: Outcome) {
        let place = self.open.iter().position(|open| open.token == id.0);
        let open = self.open.remove(place.expect("it has an outcome already"));
        let possible = match (&outcome, open.to) {
            (Outcome::Failed(_), _) => true,
            (Outcome::Replied(_), _) => open.wants_reply,
            (Outcome::Delivered, SentTo::Contact(_)) => true,
            (Outcome::Relayed | Outcome::Sent, SentTo::Channel(_)) => true,
            _ => false,
        };
        assert!(possible, "this message cannot end with {outcome:?}");
        assert!(self.mesh.end_send(open.token, outcome), "the slot is lost");
    }

    /// Whether a message has no outcome yet.
    pub fn is_open(&self, id: SentId) -> bool {
        self.open.iter().any(|open| open.token == id.0)
    }

    fn end_all(&mut self, reason: FailReason) {
        for open in core::mem::take(&mut self.open) {
            self.mesh.end_send(open.token, Outcome::Failed(reason));
        }
    }

    // ---- Telemetry ----

    /// What another node would get for this value.
    pub fn reading(&self, channel: u8, kind: ReadingKind) -> Option<Reading> {
        let (reading, _) = self.values.get(&(channel, kind.code()))?;
        Some(*reading)
    }

    /// What `sensor get` would show.
    pub fn setting(&self, name: &str) -> Option<&str> {
        self.settings.get(name).map(String::as_str)
    }

    /// An admin sends `sensor set`. False if the node refuses it at once.
    pub fn request_setting(&mut self, name: &str, value: &str) -> bool {
        let Some(id) = self.mesh.request_setting(name, value) else {
            return false;
        };
        self.setting_answers.remove(name);
        self.asked.insert(name.to_owned(), id);
        true
    }

    /// The 3 seconds for an answer are over, for every request that has none. The admins are told
    /// that it failed.
    pub fn end_setting_time(&mut self) {
        self.take_setting_answers();
        for id in core::mem::take(&mut self.asked).into_values() {
            self.mesh.end_setting(id);
        }
    }

    /// Whether the application has accepted the change of this setting. `None` while there is no
    /// answer.
    pub fn take_setting_answer(&mut self, name: &str) -> Option<bool> {
        self.take_setting_answers();
        self.setting_answers.remove(name)
    }

    fn take_setting_answers(&mut self) {
        while let Some((id, accepted)) = self.mesh.take_setting_answer() {
            let mut asked = self.asked.iter();
            if let Some(name) = asked.find_map(|(name, of)| (*of == id).then(|| name.clone())) {
                self.asked.remove(&name);
                self.setting_answers.insert(name, accepted);
            }
        }
    }

    // ---- Sleep ----

    /// Lets time pass for [`Sleep::shutdown`] and [`Mesh::can_sleep`]. It sees this when something
    /// [runs](Self::run) again. What an application itself waits for is in [`FakeDelay`], and
    /// [`set_time`](Self::set_time) is the clock.
    pub fn advance(&mut self, time: Duration) {
        self.now += to_core(time);
    }

    /// Lets [`Sleep::shutdown`] go on listening, until this is called with `false`.
    pub const fn keep_listening(&mut self, listen: bool) {
        self.keep_listening = listen;
    }

    /// Refuses sleep for this reason.
    pub const fn refuse_sleep(&mut self, reason: Option<StayAwake>) {
        self.stay_awake = reason;
    }

    // ---- The part of the mesh task ----

    /// If somebody has dropped the permit to sleep.
    fn wake_up(&mut self) {
        if self.mesh.goes_on() {
            self.asleep = false;
        }
    }

    fn serve(&mut self) {
        let mesh = self.mesh;
        self.wake_up();
        while let Some((id, question)) = mesh.take_question(false) {
            let answer = self.answer(question);
            mesh.answer(id, answer);
        }
        while let Some((token, request)) = mesh.take_send() {
            let sent = Sent::from_core(&request.to_core(token));
            self.open.push(Open {
                token,
                to: sent.to,
                wants_reply: sent.wants_reply,
            });
            match self.refuses(&sent) {
                Some(reason) => self.end(sent.id, Outcome::Failed(reason)),
                None => self.sent.push(sent),
            }
        }
        while let Some(token) = mesh.take_cancel() {
            self.end(SentId(token), Outcome::Failed(FailReason::Cancelled));
        }
        while let Some(update) = mesh.take_telemetry() {
            match update {
                Update::Set(channel, reading, max_age) => {
                    let name = (channel, reading.kind().code());
                    self.values.insert(name, (reading, max_age));
                }
                Update::Clear(channel, kind) => {
                    self.values.remove(&(channel, kind.code()));
                }
                Update::Setting(name, value) if value.is_empty() => {
                    self.settings.remove(name.as_str());
                }
                Update::Setting(name, value) => {
                    let (name, value) = (name.as_str().to_owned(), value.as_str().to_owned());
                    self.settings.insert(name, value);
                }
            }
        }
        self.take_setting_answers();
        if mesh.sleep_request(self.now).is_some() {
            if let Some(reason) = self.stay_awake {
                // If nobody waits for it, nothing has changed.
                let _ = mesh.answer_sleep(self.now, Err(reason));
            } else if !self.keep_listening && mesh.answer_sleep(self.now, Ok(())) {
                self.asleep = true;
                self.end_all(FailReason::ShuttingDown);
            }
        }
    }

    fn refuses(&self, sent: &Sent) -> Option<FailReason> {
        if self.asleep {
            return Some(FailReason::ShuttingDown);
        }
        if self.status.radio == Radio::Failed {
            return Some(FailReason::RadioFailed);
        }
        let text = sent.port.is_none() && sent.data_type.is_none();
        match &sent.to {
            SentTo::Channel(_) if text && sent.bytes.len() > self.status.channel_text_limit() => {
                Some(FailReason::TooLarge)
            }
            SentTo::Contact(key) if self.contacts.iter().all(|contact| contact.key != *key) => {
                Some(FailReason::UnknownContact)
            }
            SentTo::Channel(id) if self.channels.iter().all(|channel| channel.id != *id) => {
                Some(FailReason::UnknownChannel)
            }
            _ => self.queue_full.then_some(FailReason::QueueFull),
        }
    }

    fn answer(&mut self, question: Question) -> Answer {
        match question {
            Question::ContactFrom(row) => {
                let contact = self.contacts.get(usize::from(row)).copied();
                Answer::Contact(u8::try_from(row).ok().zip(contact))
            }
            Question::Contact(key) => {
                let mut rows = (0..=u8::MAX).zip(self.contacts.iter().copied());
                Answer::Contact(rows.find(|(_, contact)| contact.key == key))
            }
            Question::ChannelFrom(row) => {
                Answer::Channel(self.channels.get(usize::from(row)).copied())
            }
            Question::ChannelNamed(name) => {
                let mut channels = self.channels.iter().copied();
                Answer::Channel(channels.find(|channel| channel.name == name))
            }
            Question::Reply { to, bytes } => {
                let request = to.row.generation();
                let place = self.waiting.iter().position(|waiting| *waiting == request);
                Answer::Reply(match place {
                    Some(place) => {
                        self.waiting.remove(place);
                        self.replies.push(bytes.as_slice().to_owned());
                        Ok(())
                    }
                    None => Err(ReplyError::TooLate),
                })
            }
        }
    }
}

impl Default for FakeMesh {
    fn default() -> Self {
        Self::new()
    }
}

impl Sent {
    fn from_core(request: &amigo_core::event::SendRequest<'_>) -> Self {
        let data_type = match request.body {
            Body::ChannelData {
                data_type,
                port: None,
                ..
            } => Some(data_type),
            _ => None,
        };
        let (port, signed, wants_reply, bytes) = match request.body {
            Body::Port {
                port,
                bytes,
                want_reply,
            } => (Some(port), false, want_reply, bytes),
            Body::Signed {
                port,
                bytes,
                want_reply,
            } => (Some(port), true, want_reply, bytes),
            Body::ChannelData { port, bytes, .. } => (port, false, false, bytes),
            Body::Text(bytes) => (None, false, false, bytes),
            _ => unreachable!("applications cannot send this"),
        };
        Self {
            id: SentId(request.token),
            to: match request.to {
                Destination::Contact(key) => SentTo::Contact(key),
                Destination::Channel(channel) => SentTo::Channel(channel),
                Destination::Neighbours => unreachable!("applications cannot send there"),
            },
            port,
            data_type,
            signed,
            wants_reply,
            held_for: request
                .options
                .deadline
                .filter(|_| request.options.hold)
                .map(|time| Duration::from_micros(time.as_micros())),
            bytes: bytes.to_owned(),
        }
    }
}

// ---- Storage ----

/// The key-value store, without the limits of a real one on the number of values and their size
/// together. It outlasts the applications and [`FakeMesh::restart`].
#[derive(Clone, Copy)]
pub struct FakeKv(&'static KvState);

#[derive(Default)]
struct KvState {
    values: Mutex<BTreeMap<(String, String), Vec<u8>>>,
    fault: Mutex<Option<KvError>>,
    /// Who waits while it is held. `None` if it is not.
    held: Mutex<Option<Vec<Waker>>>,
}

impl FakeKv {
    /// Longest value.
    pub const MAX_VALUE: usize = Kv::MAX_VALUE;

    /// Empty. Its memory is never given back.
    pub fn new() -> Self {
        Self(Box::leak(Box::default()))
    }

    /// For one application, as `main` does it.
    pub const fn handle(&self, app: &'static str) -> Kv {
        Kv::new(self.0, app)
    }

    /// From now on, reading and saving wait until [`release`](Self::release), as they do for a
    /// moment on a board. What is dropped meanwhile has changed nothing.
    pub fn hold(&self) {
        let mut held = self.0.held.lock().expect("no test panicked");
        held.get_or_insert_default();
    }

    /// Ends [`hold`](Self::hold).
    pub fn release(&self) {
        let held = self.0.held.lock().expect("no test panicked").take();
        held.into_iter().flatten().for_each(Waker::wake);
    }

    /// From now on, everything ends with this error.
    pub fn set_fault(&self, fault: Option<KvError>) {
        *self.0.fault.lock().expect("no test panicked") = fault;
    }
}

impl Default for FakeKv {
    fn default() -> Self {
        Self::new()
    }
}

impl KvState {
    fn poll_ready(&self, cx: &Context<'_>) -> Poll<Result<(), KvError>> {
        if let Some(waiting) = &mut *self.held.lock().expect("no test panicked") {
            waiting.push(cx.waker().clone());
            return Poll::Pending;
        }
        let fault = *self.fault.lock().expect("no test panicked");
        Poll::Ready(fault.map_or(Ok(()), Err))
    }
}

impl Backend for KvState {
    fn poll(
        &self,
        cx: &mut Context<'_>,
        _: &mut Option<u32>,
        call: &mut Call<'_>,
    ) -> Poll<Result<Option<usize>, KvError>> {
        ready!(self.poll_ready(cx))?;
        let mut values = self.values.lock().expect("no test panicked");
        let name = (call.app.to_owned(), call.key.to_owned());
        Poll::Ready(Ok(match (call.operation, &mut call.value) {
            (Operation::Set, Bytes::In(value)) => {
                values.insert(name, value.to_vec());
                None
            }
            (Operation::Remove, _) => {
                values.remove(&name);
                None
            }
            (_, buffer) => {
                let value = values.get(&name);
                if let (Some(value), Bytes::Out(buffer)) = (value, buffer)
                    && let Some(target) = buffer.get_mut(..value.len())
                {
                    target.copy_from_slice(value);
                }
                value.map(Vec::len)
            }
        }))
    }
}

// ---- Time ----

/// A delay that ends when the test says so. Give the application a clone.
///
/// It holds one wait. For an application that waits in two places at the same time, make two:
/// a second wait panics.
#[derive(Clone, Default)]
pub struct FakeDelay(Arc<Mutex<DelayState>>);

#[derive(Default)]
struct DelayState {
    waiting: Option<Duration>,
    ended: bool,
    waker: Option<Waker>,
}

impl FakeDelay {
    pub fn new() -> Self {
        Self::default()
    }

    /// How long the application is waiting, if it is.
    pub fn waiting(&self) -> Option<Duration> {
        self.0.lock().expect("no test panicked").waiting
    }

    /// Ends the wait. The application sees it when it runs again.
    pub fn elapse(&self) {
        let waker = {
            let mut state = self.0.lock().expect("no test panicked");
            state.ended = state.waiting.is_some();
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl DelayNs for FakeDelay {
    async fn delay_ns(&mut self, ns: u32) {
        self.wait(Duration::from_nanos(ns.into())).await;
    }

    async fn delay_us(&mut self, us: u32) {
        self.wait(Duration::from_micros(us.into())).await;
    }

    async fn delay_ms(&mut self, ms: u32) {
        self.wait(Duration::from_millis(ms.into())).await;
    }
}

impl FakeDelay {
    async fn wait(&self, time: Duration) {
        /// Also if the application stops waiting.
        struct Waiting<'a>(&'a FakeDelay);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                *self.0.0.lock().expect("no test panicked") = DelayState::default();
            }
        }
        // The lock must be free before the panic.
        let other = {
            let mut state = self.0.lock().expect("no test panicked");
            let other = state.waiting;
            state.waiting = other.or(Some(time));
            other
        };
        assert!(
            other.is_none(),
            "somebody waits with this `FakeDelay` already: make one for each"
        );
        let waiting = Waiting(self);
        core::future::poll_fn(|cx| {
            let mut state = waiting.0.0.lock().expect("no test panicked");
            if state.ended {
                return Poll::Ready(());
            }
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }
}
