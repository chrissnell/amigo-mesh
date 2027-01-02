//! What goes into the core and what comes out.
//!
//! Messages, commands and passwords must not reach a log. So `Debug` shows only the length of
//! anything here that can hold one.

use core::fmt;

use amigo_proto::{
    NodeType, PacketHash, PathRef, Position, PublicKey, SharedSecret, TraceHashSize,
};
use amigo_radio::{Access, Db, Dbm, Duration, RadioConfig, RadioState};

use crate::limits::MAX_ACTIONS;
use crate::region::OldDefault;
use crate::settings::{AccessSettings, Applied, Settings, SettingsChange, SettingsError};
use crate::types::{
    ChannelId, ChannelKeyLen, ChannelRow, ClientEntry, ClientId, ClientRow, ClockMark,
    ContactEntry, ContactId, ContactRow, DropReason, EditToken, EpochSecs, IdentityKeys,
    IdentitySlot, Link, LocalOrigin, Origin, PersistToken, Port, QuestionId, RegionChoice,
    RegionId, RegionMeta, RegionRow, ReplyHandle, ReplySlot, RxSlot, SendToken, SignerList,
    TimeSource, TrialKind, Trust, TxSlot, TxToken,
};

/// Stands in `Debug` for this many bytes that must not be shown.
pub(crate) struct Hidden(pub(crate) usize);

impl fmt::Debug for Hidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} bytes", self.0)
    }
}

// ---- Events ----

/// Something the core must know. It copies what it keeps.
#[derive(Clone, Copy, PartialEq)]
pub enum Event<'a> {
    Received {
        link: Link,
        bytes: &'a [u8],
        snr: Db,
        rssi: Dbm,
        airtime: Duration,
    },
    /// A packet with a bad checksum.
    Damaged {
        link: Link,
        airtime: Duration,
    },
    TxDone(TxToken),
    TxFailed(TxToken),
    /// Not sent, because somebody else is sending.
    ChannelBusy(TxToken),
    Send(SendRequest<'a>),
    Cancel(SendToken),
    Reply(ReplyRequest<'a>),
    /// A text command from the console or from the application. Those from the mesh arrive
    /// in packets.
    Command {
        from: LocalOrigin,
        line: &'a str,
    },
    /// The last reply to this origin said that there is more, and has been printed.
    CommandMore(LocalOrigin),
    /// Who listens on a port for data to this node, and how much more they can take. Sent when any
    /// of it changes. Before the first one, nobody listens. It says nothing about channels, whose
    /// data is always delivered.
    ///
    /// It counts every subscription for the port, also one that filters further. An answer or
    /// confirmation can therefore be sent for data that a filter then leaves out. Signed commands
    /// are never left out.
    PortRoom {
        port: Port,
        /// Free places for signed commands. They go only to the listeners that ask for them, and
        /// must reach each of those, so it is the lowest number among them. `None` if there is
        /// none, also if others listen: then a signed command gets the answer that nobody listens.
        ///
        /// The core counts down for each signed command that it delivers, until the next event.
        /// Without room, it refuses the command before its number is used.
        room: Option<u8>,
        /// Nobody takes data without a signature. Such data is refused if `room` is there, and
        /// otherwise nobody listens at all.
        signed_only: bool,
    },
    /// Whether an application takes texts from contacts. Sent when it changes, and false at the
    /// start. While it is false, the core does not confirm such a text, so that its sender does
    /// not believe that somebody has read it.
    TextListeners(bool),
    Telemetry(TelemetryUpdate<'a>),
    /// State of the board. Sent when any of it changes.
    Board(BoardState),
    /// The application changes the configuration. Answered with [`Action::Edited`].
    Edit {
        token: EditToken,
        edit: Edit<'a>,
    },
    /// The answer to an [`Action::Ask`]: the reply to the command, or `Err` for its error text.
    ///
    /// The longest text is [`MAX_COMMAND_REPLY`](crate::limits::MAX_COMMAND_REPLY) bytes. The
    /// caller cuts at the end of a line. The core cuts one that is still too long at the end of
    /// a line, or of a character. An answer that comes too late is ignored.
    Answer {
        question: QuestionId,
        text: Result<&'a str, ()>,
    },
    TimeSet {
        time: EpochSecs,
        source: TimeSource,
    },
    /// The result of an [`Action::Persist`].
    Persisted {
        token: PersistToken,
        result: Result<(), PersistError>,
    },
    RadioState(RadioState),
    Power(PowerState),
    /// The running firmware has proved itself, and stays after a restart.
    ImageConfirmed,
    /// Time has passed, and nothing else has happened.
    Tick,
}

/// A message to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SendRequest<'a> {
    pub token: SendToken,
    pub from: IdentitySlot,
    pub to: Destination,
    pub body: Body<'a>,
    pub options: SendOptions<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Destination {
    Contact(PublicKey),
    Channel(ChannelId),
    /// Everyone in direct reach. For adverts and discovery. Adverts can also be flooded, see
    /// [`RouteChoice`].
    Neighbours,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Body<'a> {
    Text(&'a [u8]),
    /// A text command for a node where we are admin.
    Command(&'a [u8]),
    Port {
        port: Port,
        bytes: &'a [u8],
        /// Wait for the application's answer, and not only for a confirmation.
        want_reply: bool,
    },
    /// Like `Port`, with a signature that proves who sent it, and protection against repeats.
    Signed {
        port: Port,
        bytes: &'a [u8],
        /// As in `Port`.
        want_reply: bool,
    },
    ChannelData {
        data_type: u16,
        /// With a port, the exact length and a counter are sent too. Without, these are
        /// the plain bytes that other MeshCore programs expect.
        port: Option<Port>,
        bytes: &'a [u8],
    },
    /// One of MeshCore's own requests.
    Request {
        kind: u8,
        bytes: &'a [u8],
    },
    Login {
        password: &'a [u8],
    },
    Advert,
    /// Asks for nodes of these types: bit `1 << type` for each.
    Discover {
        types: u8,
    },
    /// Follows a route and reports the signal at each hop. `route` has the start of the key
    /// of each hop, `hash_size` bytes long.
    Trace {
        route: &'a [u8],
        hash_size: TraceHashSize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SendOptions<'a> {
    pub region: RegionChoice,
    pub route: RouteChoice<'a>,
    /// How often a text or a confirmed message is sent at most. 0 takes the numbers from
    /// [`Settings::text_attempts`].
    ///
    /// 1 to 4 are that many attempts in all. They go in the order of the settings, along the path
    /// and then as floods, and stop early or repeat the last kind to reach the number. More than
    /// 4 counts as 4, because there are only four attempt numbers.
    pub attempts: u8,
    /// Until a reply arrives, or how long to hold the message.
    pub deadline: Option<Duration>,
    /// Keep the message until its receiver is heard. For nodes that sleep.
    ///
    /// Without an answer it is sent again the next time, with the same time or number, so that it
    /// is not delivered twice. But a receiver takes no data and no command that is older than what
    /// it has. So if one that is not held goes to the same receiver in between, the held one can
    /// be lost. It then ends with [`FailReason::Expired`] or [`FailReason::Stale`]. If every item
    /// counts, do not mix held and not held ones to one receiver.
    pub hold: bool,
    /// Ask the receiver to confirm. Without it, the outcome is `Relayed` or `Sent`.
    pub confirm: bool,
}

impl Default for SendOptions<'_> {
    fn default() -> Self {
        Self {
            region: RegionChoice::Default,
            route: RouteChoice::Auto,
            attempts: 0,
            deadline: None,
            hold: false,
            confirm: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RouteChoice<'a> {
    /// The known path. Without one, or if it does not work any more, a flood.
    #[default]
    Auto,
    Flood,
    Direct(PathRef<'a>),
    /// Only to nodes in direct reach.
    ZeroHop,
}

/// An application's answer to a request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ReplyRequest<'a> {
    pub to: ReplyHandle,
    pub bytes: &'a [u8],
}

/// A value of the application, which the core reports when it is asked.
#[derive(Clone, Copy, PartialEq)]
pub enum TelemetryUpdate<'a> {
    Set {
        /// From 2. Channel 1 belongs to the node, and 0 marks the end of a reply.
        channel: u8,
        reading: Reading,
        category: Category,
        /// Afterwards it is left out. `None` keeps it until it is replaced.
        max_age: Option<Duration>,
    },
    Clear {
        channel: u8,
        kind: ReadingKind,
    },
    /// Where the node is, from a sensor. `None` if it does not know any more.
    Location(Option<Location>),
    /// A named setting of a sensor, for the command `sensor list`. An empty value removes it.
    ///
    /// It is dropped, and never cut, if it is longer than
    /// [`SENSOR_NAME`](crate::limits::SENSOR_NAME) or
    /// [`SENSOR_VALUE`](crate::limits::SENSOR_VALUE), or if there are
    /// [`SENSOR_SETTINGS`](crate::limits::SENSOR_SETTINGS) others already. What is known stays.
    SensorSetting {
        name: &'a str,
        value: &'a str,
    },
}

/// State of the board that changes without the core. `None` is unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct BoardState {
    pub battery_millivolts: Option<u16>,
    /// In °C.
    pub chip_temperature: Option<f32>,
    /// Connected to a computer.
    pub usb: Option<bool>,
    pub solar_charging: Option<bool>,
    pub external_power: bool,
    pub charging: bool,
    /// Faults of the radio, and how often it was reset, since the start.
    pub radio_faults: u32,
    pub radio_resets: u32,
    /// Something could not be saved, and still is not.
    pub storage_fault: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Location {
    pub position: Position,
    /// In metres.
    pub altitude: f32,
}

/// Who may read a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Category {
    /// Everyone who may ask at all.
    Base,
    Location,
    Environment,
}

macro_rules! readings {
    ($($(#[$doc:meta])* $name:ident($value:ty) = $code:literal,)+) => {
        /// A measured value (`LPPDataHelpers.h:5`).
        #[derive(Clone, Copy, Debug, PartialEq)]
        #[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
        #[non_exhaustive]
        pub enum Reading { $($(#[$doc])* $name($value),)+ }

        /// The kinds of [`Reading`], with the numbers they have on air.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
        #[repr(u8)]
        #[non_exhaustive]
        pub enum ReadingKind { $($name = $code,)+ }

        impl Reading {
            pub const fn kind(&self) -> ReadingKind {
                match self { $(Self::$name(_) => ReadingKind::$name,)+ }
            }
        }

        impl ReadingKind {
            /// The number on air.
            pub const fn code(self) -> u8 {
                match self { $(Self::$name => $code,)+ }
            }
        }
    };
}

readings! {
    Analog(f32) = 2,
    Generic(u32) = 100,
    Presence(bool) = 102,
    /// In °C.
    Temperature(f32) = 103,
    /// In percent.
    Humidity(f32) = 104,
    /// In hPa.
    Pressure(f32) = 115,
    /// In V.
    Voltage(f32) = 116,
    /// In A.
    Current(f32) = 117,
    Percentage(u8) = 120,
    /// In m.
    Altitude(f32) = 121,
    /// In m.
    Distance(f32) = 130,
    Gps(Location) = 136,
}

/// What the power supply allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum PowerState {
    Normal,
    /// The battery is low: relay nothing.
    NoRelay,
    /// The battery is lower: send nothing.
    NoTransmit,
    /// End all sends. The node goes to sleep.
    PrepareSleep {
        /// From now until it wakes, at the latest. Timestamps are reserved for longer than this.
        wake_after: Duration,
    },
    /// `None` if it is unknown how long the node slept.
    Woke {
        slept: Option<Duration>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum PersistError {
    Full,
    Flash,
    /// Writing is not allowed, for example after damage or in safe mode.
    Refused,
}

// ---- Actions ----

/// Something the caller must do. Contents are fetched by slot, before the next call of the core.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Action {
    /// Answer with one of `TxDone`, `TxFailed` and `ChannelBusy`.
    Transmit {
        link: Link,
        token: TxToken,
        slot: TxSlot,
        access: Access,
    },
    Configure {
        link: Link,
        config: RadioConfig,
    },
    /// Give a message to the applications.
    Deliver(RxSlot),
    /// Save a record. Answer with `Persisted`.
    Persist {
        token: PersistToken,
        key: RecordKey,
        class: PersistClass,
    },
    /// How a send ended. Exactly one for each.
    Outcome {
        token: SendToken,
        outcome: Outcome,
    },
    CommandReply(ReplySlot),
    Changed(Area),
    System(SystemRequest),
    /// For the log. Nothing depends on it.
    Note(Note),
    /// Something that only the caller knows or can do. Answer with [`Event::Answer`], within
    /// [`ANSWER_TIME`](crate::limits::ANSWER_TIME) or, for a factory reset,
    /// [`ERASE_TIME`](crate::limits::ERASE_TIME).
    Ask {
        question: QuestionId,
        about: Question,
    },
    /// How an [`Event::Edit`] ended. Exactly one for each.
    Edited {
        token: EditToken,
        result: Result<EditDone, ChangeError>,
    },
}

/// What an edit did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum EditDone {
    Settings(Applied),
    /// The channel's row, also if the core chose it.
    Channel(ChannelId),
}

/// Something worth a line in the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Note {
    /// From the level [`Packets`](crate::settings::UsbLog::Packets) of the log on, like the next
    /// one.
    Packet {
        hash: PacketHash,
        header: u8,
        hops: u8,
        /// `None` for a packet that we sent, like the next one.
        snr: Option<Db>,
        rssi: Option<Dbm>,
        airtime: Duration,
        fate: Fate,
    },
    /// A packet with a bad checksum.
    Damaged {
        airtime: Duration,
    },
    /// From the level [`Details`](crate::settings::UsbLog::Details) of the log on, like the next
    /// two. How long a packet that was relayed had waited, from the decision to relay it until the
    /// radio got it. Comes after the packet itself.
    Waited {
        hash: PacketHash,
        waited: Duration,
    },
    /// A received packet was a repeat of one that we had sent or relayed. Comes after the packet
    /// itself.
    Repeat {
        hash: PacketHash,
        of: Repeated,
    },
    /// Whether the signature of an advert is good. Only of those that were checked.
    Signature {
        hash: PacketHash,
        good: bool,
    },
    TrialBegan(TrialKind),
    TrialKept(TrialKind),
    TrialReverted {
        kind: TrialKind,
        why: RevertReason,
    },
    /// See [`BootState::signers_lost`](crate::BootState::signers_lost).
    SignersLost,
    /// A new contact found no row that may be evicted, like the next one for a client.
    ContactsFull,
    ClientsFull,
    /// A telemetry value found no place, because there are
    /// [`TELEMETRY_VALUES`](crate::limits::TELEMETRY_VALUES) others. Said once, and again only
    /// after one has found a place, like the next one.
    TelemetryFull,
    /// A setting of a sensor found no place, or it was too long. See
    /// [`TelemetryUpdate::SensorSetting`].
    SensorSettingsFull,
    /// The keys of our two identities start with the same byte, so only one can be used.
    KeysClash,
    SaveFailed(RecordKey),
}

/// Why a trial ended with the old value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum RevertReason {
    /// Nobody confirmed it in time.
    TimeOut,
    /// The node restarted. Waking from sleep is no restart.
    Restart,
    Command,
}

/// What became of a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Fate {
    /// Handled here, or kept for later.
    Heard,
    /// To be relayed, whether or not it was also handled here.
    Relayed,
    Dropped(DropReason),
    Sent,
}

/// Which packet of ours came back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Repeated {
    /// One that this node made.
    Own,
    /// A flood that it relayed, or is about to.
    Flood(Through),
    /// The same with a direct packet. Relays leave no mark in its path.
    Direct,
}

/// Whether a repeated flood was passed on by somebody who had it from us.
///
/// It was if its path begins with the whole path that we sent, which ends with our own prefix, and
/// goes on after that. A prefix is 1 to 3 bytes of a key. So another relay whose key begins with the
/// same bytes, and that heard the packet from the same node as we did, looks the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Through {
    Us,
    Others,
    /// Our prefix is in its path, but it is not known any more, or not yet, what we sent.
    Unknown,
}

/// What a command needs from the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Question {
    /// The last crash.
    Crash,
    ClearCrash,
    /// The newest lines of the event log.
    Events,
    /// Change a setting of a sensor. The slot's text is its name, a space and the value.
    SetSensor(ReplySlot),
    /// Erase everything that was saved.
    FactoryReset,
}

/// How urgent a save is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum PersistClass {
    /// Something waits for the result.
    Critical,
    /// Within seconds.
    Prompt,
    /// Some time.
    Lazy,
}

/// What has changed, for screens and the like.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Area {
    Contacts,
    Channels,
    Clients,
    Neighbours,
    Regions,
    Settings,
    Radio,
    Messages,
    Identity,
    Time,
    Power,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum SystemRequest {
    /// Finish all saves first.
    Reboot {
        reason: RebootReason,
        after: Duration,
    },
    /// Finish all saves first.
    PowerOff,
    /// Lower the clock mark.
    ClockReset,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum RebootReason {
    Command,
    Radio,
    Settings,
    ImageCheck,
}

/// How a send ended.
///
/// Only [`Replied`](Self::Replied) shows that a command was carried out. A signed command can also
/// be [`Delivered`](Self::Delivered) if the other node accepted it and then lost power before it
/// did anything: it never carries out the same command again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Outcome {
    /// The receiver has it.
    Delivered,
    /// Read the answer like a delivery.
    Replied(RxSlot),
    /// A relay was heard to repeat it. Nobody confirmed it.
    Relayed,
    /// It was sent, and nothing more is known.
    Sent,
    Failed(FailReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum FailReason {
    NoAck,
    NoReply,
    QueueFull,
    AirtimeLimit,
    NoKey,
    UnknownContact,
    UnknownChannel,
    UnknownRegion,
    NoPath,
    TooLarge,
    RadioFailed,
    NoFrequency,
    TimeUnknown,
    NotAllowed,
    /// The token is in use.
    Duplicate,
    Cancelled,
    /// Held for as long as allowed. Either the receiver was never heard, or the message was sent
    /// and nobody answered. So it may have arrived, and a command may have been carried out.
    ///
    /// Data also ends like this if newer data to the same receiver went in between, see
    /// [`SendOptions::hold`].
    Expired,
    LowPower,
    ShuttingDown,
    /// The receiver has accepted a command with this number or a higher one already, and now
    /// refuses this one. If it was sent before, it may have arrived then and been carried out. The
    /// next command gets a higher number.
    Stale {
        last: u32,
    },
    /// Nothing on the other node takes messages for this port.
    NoListener,
    /// The port needs a signature, or we are not a listed signer there.
    Refused,
    /// The other node has no room for it now.
    Busy,
    /// Our node had no noise for random numbers when it started, so it sends nothing.
    NoRandom,
    /// The other node does not know this version of the format.
    BadVersion,
}

/// What one call of the core asks for, in order.
#[derive(Clone, Debug)]
pub struct Actions {
    items: [Option<Action>; MAX_ACTIONS],
    len: usize,
    lost: u32,
}

impl Actions {
    pub const fn new() -> Self {
        Self {
            items: [None; MAX_ACTIONS],
            len: 0,
            lost: 0,
        }
    }

    /// Room that is left. The core stops before it is used up.
    pub const fn room(&self) -> usize {
        MAX_ACTIONS.saturating_sub(self.len)
    }

    /// Without room, the action is lost and counted. That is a fault in the core.
    pub fn push(&mut self, action: Action) {
        debug_assert!(self.room() > 0, "too many actions in one call: {action:?}");
        if let Some(item) = self.items.get_mut(self.len) {
            *item = Some(action);
            self.len += 1;
        } else {
            self.lost = self.lost.saturating_add(1);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = Action> + '_ {
        self.items.iter().flatten().copied()
    }

    /// Makes room for the next call.
    pub fn clear(&mut self) {
        self.items = [None; MAX_ACTIONS];
        self.len = 0;
    }

    /// Actions lost since the start. Not reset by [`clear`](Self::clear).
    pub const fn lost(&self) -> u32 {
        self.lost
    }
}

impl Default for Actions {
    fn default() -> Self {
        Self::new()
    }
}

// ---- What a slot holds ----

/// A message for the applications.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Delivery<'a> {
    pub identity: IdentitySlot,
    /// `None` if it comes from our own other identity, and in [`EMPTY`](Self::EMPTY). Then there
    /// is no signal to report, and `snr` and `rssi` are 0.
    pub link: Option<Link>,
    pub trust: Trust,
    pub from: Sender<'a>,
    pub addressing: Addressing,
    pub body: DeliveryBody<'a>,
    /// By the sender's clock.
    pub sent_at: Option<EpochSecs>,
    pub snr: Db,
    pub rssi: Dbm,
    pub hops: u8,
    pub flooded: bool,
    /// Can be used once. `None` if no answer is possible.
    pub reply: Option<ReplyHandle>,
    /// From a contact who is logged in here as admin.
    pub admin_session: bool,
}

impl Delivery<'_> {
    /// What an outdated slot gives.
    pub const EMPTY: Self = Self {
        identity: IdentitySlot::Endpoint,
        link: None,
        trust: Trust::Unproven,
        from: Sender::Unknown,
        addressing: Addressing::Direct,
        body: DeliveryBody::Text(&[]),
        sent_at: None,
        snr: Db(0),
        rssi: Dbm(0),
        hops: 0,
        flooded: false,
        reply: None,
        admin_session: false,
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sender<'a> {
    Contact(ContactId, PublicKey),
    Client(ClientId, PublicKey),
    /// This identity of our own node, with its key.
    Own(IdentitySlot, PublicKey),
    /// The name in a channel message. Anybody in the channel can write any name.
    Claimed(&'a [u8]),
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Addressing {
    /// To us alone.
    Direct,
    Channel(ChannelId),
}

#[derive(Clone, Copy, PartialEq)]
pub enum DeliveryBody<'a> {
    Text(&'a [u8]),
    /// A text that a room passes on. `author` is the start of the writer's key, and unproven.
    RoomText {
        author: [u8; 4],
        text: &'a [u8],
    },
    /// What another node answers to a text command.
    CommandReply(&'a [u8]),
    Port {
        port: Port,
        bytes: &'a [u8],
    },
    ChannelData {
        data_type: u16,
        /// `None` if these are the plain bytes of another MeshCore program. Then there can be
        /// zeros after the end.
        port: Option<Port>,
        bytes: &'a [u8],
    },
    Response {
        tag: u32,
        bytes: &'a [u8],
        /// The answer was longer, and was cut.
        more: bool,
    },
    Trace {
        tag: u32,
        hash_size: TraceHashSize,
        hashes: &'a [u8],
        /// In quarter dB, signed: one for each hop, then ours.
        snrs: &'a [u8],
    },
    /// A packet in a format of its own.
    Raw(&'a [u8]),
    /// A node from its advert, if it did not become a contact, or from its answer to a search.
    Discovered {
        node_type: NodeType,
        key: PublicKey,
        /// Empty if it is not known.
        name: &'a [u8],
        position: Option<Position>,
        /// How well it heard us. `None` for an advert.
        their_snr: Option<Db>,
    },
}

/// An answer to a text command.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CommandReply<'a> {
    pub to: Origin,
    pub text: &'a str,
    /// Print `  -> ` in front, as MeshCore's console does.
    pub framed: bool,
    /// Send [`Event::CommandMore`] for the next part.
    pub more: bool,
}

impl CommandReply<'_> {
    /// What an outdated slot gives.
    pub const EMPTY: Self = Self {
        to: Origin::Usb,
        text: "",
        framed: false,
        more: false,
    };
}

// ---- Records ----

/// Names a record in storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum RecordKey {
    Identity(IdentitySlot),
    Settings,
    Access,
    Regions,
    Channels,
    Signers,
    ClockMark,
    Client(ClientRow),
    /// The newest timestamps of all clients.
    Replay,
    Contact(ContactRow),
    /// Only in the core until the next call, because it does not keep names.
    ContactMeta(ContactRow),
}

/// A record to save. If it is part of a change, this is the new value, which nothing uses yet.
#[derive(Clone, Copy, Debug)]
pub enum RecordRef<'a> {
    /// `None` if there is no such identity.
    Identity(Option<IdentityRecord<'a>>),
    /// Without its fields `access` and `rules`.
    Settings(&'a Settings),
    Access(&'a AccessSettings),
    Regions {
        meta: &'a RegionMeta,
        rows: &'a [Option<RegionRow>],
    },
    Channels {
        rows: &'a [Option<ChannelRow>],
        /// Replaces the row with this number.
        changed: Option<(ChannelId, Option<&'a ChannelRow>)>,
    },
    Signers(&'a SignerList),
    ClockMark(ClockMark),
    /// `None` is saved as an empty row, so that an older one cannot come back.
    Client(Option<&'a ClientEntry>),
    /// Save `last_command` and `last_request` of each row.
    Replay(&'a [Option<ClientEntry>]),
    /// `None` is saved as an empty row.
    Contact(Option<&'a ContactEntry>),
    /// `None` if the core has been called since it was announced.
    ContactMeta(Option<ContactMeta<'a>>),
}

#[derive(Clone, Copy, Debug)]
pub struct IdentityRecord<'a> {
    pub keys: &'a IdentityKeys,
    pub created: EpochSecs,
}

/// What an advert says about a contact. Save the whole of it when it is announced: the core has
/// compared it with [`ContactEntry::meta`] before.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ContactMeta<'a> {
    /// To notice a name that belongs to an earlier contact in the same row.
    pub key: PublicKey,
    pub node_type: NodeType,
    /// Often UTF-8, but any bytes are possible.
    pub name: &'a [u8],
    /// `None` if the advert has none. Then the saved one stays, if it is from the same key.
    pub position: Option<Position>,
}

/// A record from storage, to put in the tables before the core starts. Identities, settings
/// and the clock mark are in [`BootState`](crate::BootState) instead.
#[derive(Clone, Copy, Debug)]
pub enum RecordValue<'a> {
    Regions {
        meta: RegionMeta,
        rows: &'a [StoredRegion<'a>],
    },
    Channel(ChannelId, &'a ChannelRow),
    Signers(&'a SignerList),
    Client(ClientRow, &'a ClientEntry),
    Replay {
        row: ClientRow,
        last_command: EpochSecs,
        last_request: EpochSecs,
    },
    Contact(ContactRow, &'a ContactEntry),
}

/// A region as it is saved. Its key is calculated from the name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredRegion<'a> {
    pub id: RegionId,
    pub parent: RegionId,
    pub name: &'a str,
    pub allow_floods: bool,
}

// ---- Changes other than settings ----

/// A change of the region table. It is not saved until that is asked for, as in MeshCore.
#[derive(Clone, Copy, Debug)]
pub enum RegionEdit<'a> {
    /// Adds a region that allows floods, or moves a known one.
    Put {
        name: &'a str,
        parent: RegionId,
    },
    Remove(RegionId),
    /// Also for the wildcard.
    AllowFloods(RegionId, bool),
    Home(RegionId),
    /// Replaces the whole table. Home is reset, and the default as this says.
    Replace(&'a [Option<RegionRow>], OldDefault),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegionError {
    Full,
    /// Empty, too long, or with characters that are not allowed.
    BadName,
    /// The name starts with `$`.
    Private,
    UnknownParent,
    /// The parent is below the region itself.
    Loop,
    NotFound,
    /// Other regions are below it.
    NotEmpty,
    /// Not possible for the wildcard.
    Wildcard,
}

/// A change that the running application makes. It cannot change contacts or signers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Edit<'a> {
    Settings(SettingsChange<'a>),
    Channel(ChannelEdit<'a>),
}

/// A change of the channel table.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChannelEdit<'a> {
    Set {
        /// `None` takes the first empty row.
        row: Option<ChannelId>,
        name: &'a str,
        secret: &'a SharedSecret,
        key_len: ChannelKeyLen,
    },
    Remove(ChannelId),
}

/// Why the configuration was not changed. The old one stays in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum ChangeError {
    /// Another change is still being saved.
    Busy,
    Settings(SettingsError),
    Save(PersistError),
    ChannelsFull,
    UnknownChannel,
    /// Empty or too long.
    BadChannelName,
    UnknownRegion,
    /// The key starts with the same byte as that of this other identity.
    KeyClash(IdentitySlot),
    NoTrial,
    /// The node had no noise for random numbers when it started, so it creates no keys.
    NoRandom,
}

impl From<SettingsError> for ChangeError {
    fn from(error: SettingsError) -> Self {
        Self::Settings(error)
    }
}

// ---- `Debug` without contents ----

impl fmt::Debug for Event<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Received {
                link,
                bytes,
                snr,
                rssi,
                airtime,
            } => f
                .debug_struct("Received")
                .field("link", link)
                .field("bytes", &Hidden(bytes.len()))
                .field("snr", snr)
                .field("rssi", rssi)
                .field("airtime", airtime)
                .finish(),
            Self::Damaged { link, airtime } => f
                .debug_struct("Damaged")
                .field("link", link)
                .field("airtime", airtime)
                .finish(),
            Self::TxDone(token) => f.debug_tuple("TxDone").field(token).finish(),
            Self::TxFailed(token) => f.debug_tuple("TxFailed").field(token).finish(),
            Self::ChannelBusy(token) => f.debug_tuple("ChannelBusy").field(token).finish(),
            Self::Send(request) => request.fmt(f),
            Self::Cancel(token) => f.debug_tuple("Cancel").field(token).finish(),
            Self::Reply(reply) => reply.fmt(f),
            Self::Command { from, line } => f
                .debug_struct("Command")
                .field("from", from)
                .field("line", &Hidden(line.len()))
                .finish(),
            Self::CommandMore(from) => f.debug_tuple("CommandMore").field(from).finish(),
            Self::TextListeners(any) => f.debug_tuple("TextListeners").field(any).finish(),
            Self::PortRoom {
                port,
                room,
                signed_only,
            } => f
                .debug_struct("PortRoom")
                .field("port", port)
                .field("room", room)
                .field("signed_only", signed_only)
                .finish(),
            Self::Telemetry(update) => f.debug_tuple("Telemetry").field(update).finish(),
            Self::Board(state) => state.fmt(f),
            Self::Edit { token, edit } => f
                .debug_struct("Edit")
                .field("token", token)
                .field("edit", edit)
                .finish(),
            Self::Answer { question, text } => f
                .debug_struct("Answer")
                .field("question", question)
                .field("text", &text.map(|text| Hidden(text.len())))
                .finish(),
            Self::TimeSet { time, source } => f
                .debug_struct("TimeSet")
                .field("time", time)
                .field("source", source)
                .finish(),
            Self::Persisted { token, result } => f
                .debug_struct("Persisted")
                .field("token", token)
                .field("result", result)
                .finish(),
            Self::RadioState(state) => f.debug_tuple("RadioState").field(state).finish(),
            Self::Power(state) => f.debug_tuple("Power").field(state).finish(),
            Self::ImageConfirmed => f.write_str("ImageConfirmed"),
            Self::Tick => f.write_str("Tick"),
        }
    }
}

impl fmt::Debug for Body<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(bytes) => f.debug_tuple("Text").field(&Hidden(bytes.len())).finish(),
            Self::Command(bytes) => f
                .debug_tuple("Command")
                .field(&Hidden(bytes.len()))
                .finish(),
            Self::Port {
                port,
                bytes,
                want_reply,
            } => f
                .debug_struct("Port")
                .field("port", port)
                .field("bytes", &Hidden(bytes.len()))
                .field("want_reply", want_reply)
                .finish(),
            Self::Signed {
                port,
                bytes,
                want_reply,
            } => f
                .debug_struct("Signed")
                .field("port", port)
                .field("bytes", &Hidden(bytes.len()))
                .field("want_reply", want_reply)
                .finish(),
            Self::ChannelData {
                data_type,
                port,
                bytes,
            } => f
                .debug_struct("ChannelData")
                .field("data_type", data_type)
                .field("port", port)
                .field("bytes", &Hidden(bytes.len()))
                .finish(),
            Self::Request { kind, bytes } => f
                .debug_struct("Request")
                .field("kind", kind)
                .field("bytes", &Hidden(bytes.len()))
                .finish(),
            // Not even the length of a password.
            Self::Login { .. } => f.write_str("Login"),
            Self::Advert => f.write_str("Advert"),
            Self::Discover { types } => f.debug_struct("Discover").field("types", types).finish(),
            Self::Trace { route, hash_size } => f
                .debug_struct("Trace")
                .field("route", route)
                .field("hash_size", hash_size)
                .finish(),
        }
    }
}

impl fmt::Debug for ReplyRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplyRequest")
            .field("to", &self.to)
            .field("bytes", &Hidden(self.bytes.len()))
            .finish()
    }
}

impl fmt::Debug for TelemetryUpdate<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Set {
                channel,
                reading,
                category,
                max_age,
            } => f
                .debug_struct("Set")
                .field("channel", channel)
                .field("reading", reading)
                .field("category", category)
                .field("max_age", max_age)
                .finish(),
            Self::Clear { channel, kind } => f
                .debug_struct("Clear")
                .field("channel", channel)
                .field("kind", kind)
                .finish(),
            Self::Location(location) => f.debug_tuple("Location").field(location).finish(),
            Self::SensorSetting { name, value } => f
                .debug_struct("SensorSetting")
                .field("name", name)
                .field("value", &Hidden(value.len()))
                .finish(),
        }
    }
}

impl fmt::Debug for ChannelEdit<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Set {
                row,
                name,
                secret,
                key_len,
            } => f
                .debug_struct("Set")
                .field("row", row)
                .field("name", &Hidden(name.len()))
                .field("secret", secret)
                .field("key_len", key_len)
                .finish(),
            Self::Remove(row) => f.debug_tuple("Remove").field(row).finish(),
        }
    }
}

impl fmt::Debug for ContactMeta<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContactMeta")
            .field("key", &self.key)
            .field("node_type", &self.node_type)
            .field("name", &Hidden(self.name.len()))
            .field("position", &self.position)
            .finish()
    }
}

impl fmt::Debug for Sender<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Contact(id, key) => f.debug_tuple("Contact").field(id).field(key).finish(),
            Self::Client(id, key) => f.debug_tuple("Client").field(id).field(key).finish(),
            Self::Own(slot, key) => f.debug_tuple("Own").field(slot).field(key).finish(),
            Self::Claimed(name) => f.debug_tuple("Claimed").field(&Hidden(name.len())).finish(),
            Self::Unknown => f.write_str("Unknown"),
        }
    }
}

impl fmt::Debug for DeliveryBody<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(bytes) => f.debug_tuple("Text").field(&Hidden(bytes.len())).finish(),
            Self::RoomText { author, text } => f
                .debug_struct("RoomText")
                .field("author", author)
                .field("text", &Hidden(text.len()))
                .finish(),
            Self::CommandReply(bytes) => f
                .debug_tuple("CommandReply")
                .field(&Hidden(bytes.len()))
                .finish(),
            Self::Port { port, bytes } => f
                .debug_struct("Port")
                .field("port", port)
                .field("bytes", &Hidden(bytes.len()))
                .finish(),
            Self::ChannelData {
                data_type,
                port,
                bytes,
            } => f
                .debug_struct("ChannelData")
                .field("data_type", data_type)
                .field("port", port)
                .field("bytes", &Hidden(bytes.len()))
                .finish(),
            Self::Response { tag, bytes, more } => f
                .debug_struct("Response")
                .field("tag", tag)
                .field("bytes", &Hidden(bytes.len()))
                .field("more", more)
                .finish(),
            Self::Trace {
                tag,
                hash_size,
                hashes,
                snrs,
            } => f
                .debug_struct("Trace")
                .field("tag", tag)
                .field("hash_size", hash_size)
                .field("hashes", hashes)
                .field("snrs", snrs)
                .finish(),
            Self::Raw(bytes) => f.debug_tuple("Raw").field(&Hidden(bytes.len())).finish(),
            Self::Discovered {
                node_type,
                key,
                name,
                position,
                their_snr,
            } => f
                .debug_struct("Discovered")
                .field("node_type", node_type)
                .field("key", key)
                .field("name", &Hidden(name.len()))
                .field("position", position)
                .field("their_snr", their_snr)
                .finish(),
        }
    }
}

impl fmt::Debug for CommandReply<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandReply")
            .field("to", &self.to)
            .field("text", &Hidden(self.text.len()))
            .field("framed", &self.framed)
            .field("more", &self.more)
            .finish()
    }
}

/// Events that own their contents, so that hosts can save them and play them again.
///
/// **A recording holds passwords, keys and messages in clear.** Record only test data, never a
/// node that somebody uses.
#[cfg(feature = "record")]
pub mod owned {
    use alloc::borrow::ToOwned;
    use alloc::string::String;
    use alloc::vec::Vec;
    use core::fmt;

    use amigo_proto::{PathBuf, SharedSecret, TraceHashSize};
    use amigo_radio::{Db, Dbm, Duration, RadioState};
    use serde::{Deserialize, Serialize};

    use super::{
        BoardState, Body, Category, ChannelEdit, Destination, Edit, Event, Location, PersistError,
        PowerState, Reading, ReadingKind, ReplyRequest, RouteChoice, SendOptions, SendRequest,
        TelemetryUpdate,
    };
    use crate::settings::{SettingOf, SettingsChange};
    use crate::types::{
        ChannelId, ChannelKeyLen, EditToken, EpochSecs, IdentitySlot, Link, LocalOrigin,
        PersistToken, Port, QuestionId, RegionChoice, ReplyHandle, SendToken, TimeSource, TxToken,
    };

    /// See [`Event`]. `Debug` hides the contents, as it does there, but serialising does not:
    /// **a recording holds passwords and keys in clear, so record only test data.**
    #[derive(Clone, PartialEq, Serialize, Deserialize)]
    pub enum OwnedEvent {
        Received {
            link: Link,
            bytes: Vec<u8>,
            snr: Db,
            rssi: Dbm,
            airtime: Duration,
        },
        Damaged {
            link: Link,
            airtime: Duration,
        },
        TxDone(TxToken),
        TxFailed(TxToken),
        ChannelBusy(TxToken),
        Send {
            token: SendToken,
            from: IdentitySlot,
            to: Destination,
            body: OwnedBody,
            options: OwnedSendOptions,
        },
        Cancel(SendToken),
        Reply {
            to: ReplyHandle,
            bytes: Vec<u8>,
        },
        Command {
            from: LocalOrigin,
            line: String,
        },
        CommandMore(LocalOrigin),
        PortRoom {
            port: Port,
            room: Option<u8>,
            signed_only: bool,
        },
        TextListeners(bool),
        Telemetry(OwnedTelemetryUpdate),
        Board(BoardState),
        Edit {
            token: EditToken,
            edit: OwnedEdit,
        },
        Answer {
            question: QuestionId,
            text: Result<String, ()>,
        },
        TimeSet {
            time: EpochSecs,
            source: TimeSource,
        },
        Persisted {
            token: PersistToken,
            result: Result<(), PersistError>,
        },
        RadioState(RadioState),
        Power(PowerState),
        ImageConfirmed,
        Tick,
    }

    /// See [`Edit`].
    #[derive(Clone, PartialEq, Serialize, Deserialize)]
    pub enum OwnedEdit {
        Settings(Vec<SettingOf<String>>),
        Channel(OwnedChannelEdit),
    }

    /// See [`ChannelEdit`].
    #[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub enum OwnedChannelEdit {
        Set {
            row: Option<ChannelId>,
            name: String,
            secret: SharedSecret,
            key_len: ChannelKeyLen,
        },
        Remove(ChannelId),
    }

    /// See [`Body`].
    #[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub enum OwnedBody {
        Text(Vec<u8>),
        Command(Vec<u8>),
        Port {
            port: Port,
            bytes: Vec<u8>,
            want_reply: bool,
        },
        Signed {
            port: Port,
            bytes: Vec<u8>,
            want_reply: bool,
        },
        ChannelData {
            data_type: u16,
            port: Option<Port>,
            bytes: Vec<u8>,
        },
        Request {
            kind: u8,
            bytes: Vec<u8>,
        },
        Login {
            password: Vec<u8>,
        },
        Advert,
        Discover {
            types: u8,
        },
        Trace {
            route: Vec<u8>,
            hash_size: TraceHashSize,
        },
    }

    /// See [`SendOptions`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct OwnedSendOptions {
        pub region: RegionChoice,
        pub route: OwnedRouteChoice,
        pub attempts: u8,
        pub deadline: Option<Duration>,
        pub hold: bool,
        pub confirm: bool,
    }

    /// See [`RouteChoice`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum OwnedRouteChoice {
        Auto,
        Flood,
        Direct(PathBuf),
        ZeroHop,
    }

    /// See [`TelemetryUpdate`].
    #[derive(Clone, PartialEq, Serialize, Deserialize)]
    pub enum OwnedTelemetryUpdate {
        Set {
            channel: u8,
            reading: Reading,
            category: Category,
            max_age: Option<Duration>,
        },
        Clear {
            channel: u8,
            kind: ReadingKind,
        },
        Location(Option<Location>),
        SensorSetting {
            name: String,
            value: String,
        },
    }

    impl fmt::Debug for OwnedEvent {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.with(|event| event.fmt(f))
        }
    }

    impl fmt::Debug for OwnedEdit {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.with(|edit| edit.fmt(f))
        }
    }

    impl fmt::Debug for OwnedChannelEdit {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.borrow().fmt(f)
        }
    }

    impl fmt::Debug for OwnedBody {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.borrow().fmt(f)
        }
    }

    impl fmt::Debug for OwnedTelemetryUpdate {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.borrow().fmt(f)
        }
    }

    impl From<Event<'_>> for OwnedEvent {
        fn from(event: Event<'_>) -> Self {
            match event {
                Event::Received {
                    link,
                    bytes,
                    snr,
                    rssi,
                    airtime,
                } => Self::Received {
                    link,
                    bytes: bytes.to_vec(),
                    snr,
                    rssi,
                    airtime,
                },
                Event::Damaged { link, airtime } => Self::Damaged { link, airtime },
                Event::TxDone(token) => Self::TxDone(token),
                Event::TxFailed(token) => Self::TxFailed(token),
                Event::ChannelBusy(token) => Self::ChannelBusy(token),
                Event::Send(SendRequest {
                    token,
                    from,
                    to,
                    body,
                    options,
                }) => Self::Send {
                    token,
                    from,
                    to,
                    body: body.into(),
                    options: options.into(),
                },
                Event::Cancel(token) => Self::Cancel(token),
                Event::Reply(ReplyRequest { to, bytes }) => Self::Reply {
                    to,
                    bytes: bytes.to_vec(),
                },
                Event::Command { from, line } => Self::Command {
                    from,
                    line: line.to_owned(),
                },
                Event::CommandMore(from) => Self::CommandMore(from),
                Event::TextListeners(any) => Self::TextListeners(any),
                Event::PortRoom {
                    port,
                    room,
                    signed_only,
                } => Self::PortRoom {
                    port,
                    room,
                    signed_only,
                },
                Event::Telemetry(update) => Self::Telemetry(update.into()),
                Event::Board(state) => Self::Board(state),
                Event::Edit { token, edit } => Self::Edit {
                    token,
                    edit: edit.into(),
                },
                Event::Answer { question, text } => Self::Answer {
                    question,
                    text: text.map(ToOwned::to_owned),
                },
                Event::TimeSet { time, source } => Self::TimeSet { time, source },
                Event::Persisted { token, result } => Self::Persisted { token, result },
                Event::RadioState(state) => Self::RadioState(state),
                Event::Power(state) => Self::Power(state),
                Event::ImageConfirmed => Self::ImageConfirmed,
                Event::Tick => Self::Tick,
            }
        }
    }

    impl OwnedEvent {
        /// Calls `f` with the event. It cannot be returned, because a group of settings is
        /// borrowed from a temporary list.
        pub fn with<R>(&self, f: impl FnOnce(Event<'_>) -> R) -> R {
            let event = match self {
                Self::Received {
                    link,
                    bytes,
                    snr,
                    rssi,
                    airtime,
                } => Event::Received {
                    link: *link,
                    bytes,
                    snr: *snr,
                    rssi: *rssi,
                    airtime: *airtime,
                },
                Self::Damaged { link, airtime } => Event::Damaged {
                    link: *link,
                    airtime: *airtime,
                },
                Self::TxDone(token) => Event::TxDone(*token),
                Self::TxFailed(token) => Event::TxFailed(*token),
                Self::ChannelBusy(token) => Event::ChannelBusy(*token),
                Self::Send {
                    token,
                    from,
                    to,
                    body,
                    options,
                } => Event::Send(SendRequest {
                    token: *token,
                    from: *from,
                    to: *to,
                    body: body.borrow(),
                    options: options.borrow(),
                }),
                Self::Cancel(token) => Event::Cancel(*token),
                Self::Reply { to, bytes } => Event::Reply(ReplyRequest { to: *to, bytes }),
                Self::Command { from, line } => Event::Command { from: *from, line },
                Self::CommandMore(from) => Event::CommandMore(*from),
                Self::TextListeners(any) => Event::TextListeners(*any),
                Self::PortRoom {
                    port,
                    room,
                    signed_only,
                } => Event::PortRoom {
                    port: *port,
                    room: *room,
                    signed_only: *signed_only,
                },
                Self::Telemetry(update) => Event::Telemetry(update.borrow()),
                Self::Board(state) => Event::Board(*state),
                Self::Edit { token, edit } => {
                    let token = *token;
                    return edit.with(|edit| f(Event::Edit { token, edit }));
                }
                Self::Answer { question, text } => Event::Answer {
                    question: *question,
                    text: text.as_deref().map_err(|error| *error),
                },
                Self::TimeSet { time, source } => Event::TimeSet {
                    time: *time,
                    source: *source,
                },
                Self::Persisted { token, result } => Event::Persisted {
                    token: *token,
                    result: *result,
                },
                Self::RadioState(state) => Event::RadioState(*state),
                Self::Power(state) => Event::Power(*state),
                Self::ImageConfirmed => Event::ImageConfirmed,
                Self::Tick => Event::Tick,
            };
            f(event)
        }
    }

    impl From<Edit<'_>> for OwnedEdit {
        fn from(edit: Edit<'_>) -> Self {
            match edit {
                Edit::Settings(SettingsChange(settings)) => Self::Settings(
                    settings
                        .iter()
                        .map(|setting| setting.map(|text| (*text).to_owned()))
                        .collect(),
                ),
                Edit::Channel(edit) => Self::Channel(edit.into()),
            }
        }
    }

    impl OwnedEdit {
        /// Calls `f` with the edit, see [`OwnedEvent::with`].
        pub fn with<R>(&self, f: impl FnOnce(Edit<'_>) -> R) -> R {
            match self {
                Self::Settings(settings) => {
                    let settings: Vec<_> = settings
                        .iter()
                        .map(|setting| setting.map(String::as_str))
                        .collect();
                    f(Edit::Settings(SettingsChange(&settings)))
                }
                Self::Channel(edit) => f(Edit::Channel(edit.borrow())),
            }
        }
    }

    impl From<ChannelEdit<'_>> for OwnedChannelEdit {
        fn from(edit: ChannelEdit<'_>) -> Self {
            match edit {
                ChannelEdit::Set {
                    row,
                    name,
                    secret,
                    key_len,
                } => Self::Set {
                    row,
                    name: name.to_owned(),
                    secret: secret.clone(),
                    key_len,
                },
                ChannelEdit::Remove(row) => Self::Remove(row),
            }
        }
    }

    impl OwnedChannelEdit {
        pub fn borrow(&self) -> ChannelEdit<'_> {
            match self {
                Self::Set {
                    row,
                    name,
                    secret,
                    key_len,
                } => ChannelEdit::Set {
                    row: *row,
                    name,
                    secret,
                    key_len: *key_len,
                },
                Self::Remove(row) => ChannelEdit::Remove(*row),
            }
        }
    }

    impl From<Body<'_>> for OwnedBody {
        fn from(body: Body<'_>) -> Self {
            match body {
                Body::Text(bytes) => Self::Text(bytes.to_vec()),
                Body::Command(bytes) => Self::Command(bytes.to_vec()),
                Body::Port {
                    port,
                    bytes,
                    want_reply,
                } => Self::Port {
                    port,
                    bytes: bytes.to_vec(),
                    want_reply,
                },
                Body::Signed {
                    port,
                    bytes,
                    want_reply,
                } => Self::Signed {
                    port,
                    bytes: bytes.to_vec(),
                    want_reply,
                },
                Body::ChannelData {
                    data_type,
                    port,
                    bytes,
                } => Self::ChannelData {
                    data_type,
                    port,
                    bytes: bytes.to_vec(),
                },
                Body::Request { kind, bytes } => Self::Request {
                    kind,
                    bytes: bytes.to_vec(),
                },
                Body::Login { password } => Self::Login {
                    password: password.to_vec(),
                },
                Body::Advert => Self::Advert,
                Body::Discover { types } => Self::Discover { types },
                Body::Trace { route, hash_size } => Self::Trace {
                    route: route.to_vec(),
                    hash_size,
                },
            }
        }
    }

    impl OwnedBody {
        pub fn borrow(&self) -> Body<'_> {
            match self {
                Self::Text(bytes) => Body::Text(bytes),
                Self::Command(bytes) => Body::Command(bytes),
                Self::Port {
                    port,
                    bytes,
                    want_reply,
                } => Body::Port {
                    port: *port,
                    bytes,
                    want_reply: *want_reply,
                },
                Self::Signed {
                    port,
                    bytes,
                    want_reply,
                } => Body::Signed {
                    port: *port,
                    bytes,
                    want_reply: *want_reply,
                },
                Self::ChannelData {
                    data_type,
                    port,
                    bytes,
                } => Body::ChannelData {
                    data_type: *data_type,
                    port: *port,
                    bytes,
                },
                Self::Request { kind, bytes } => Body::Request { kind: *kind, bytes },
                Self::Login { password } => Body::Login { password },
                Self::Advert => Body::Advert,
                Self::Discover { types } => Body::Discover { types: *types },
                Self::Trace { route, hash_size } => Body::Trace {
                    route,
                    hash_size: *hash_size,
                },
            }
        }
    }

    impl From<SendOptions<'_>> for OwnedSendOptions {
        fn from(options: SendOptions<'_>) -> Self {
            Self {
                region: options.region,
                route: match options.route {
                    RouteChoice::Auto => OwnedRouteChoice::Auto,
                    RouteChoice::Flood => OwnedRouteChoice::Flood,
                    RouteChoice::Direct(path) => OwnedRouteChoice::Direct(path.into()),
                    RouteChoice::ZeroHop => OwnedRouteChoice::ZeroHop,
                },
                attempts: options.attempts,
                deadline: options.deadline,
                hold: options.hold,
                confirm: options.confirm,
            }
        }
    }

    impl OwnedSendOptions {
        pub fn borrow(&self) -> SendOptions<'_> {
            SendOptions {
                region: self.region,
                route: match &self.route {
                    OwnedRouteChoice::Auto => RouteChoice::Auto,
                    OwnedRouteChoice::Flood => RouteChoice::Flood,
                    OwnedRouteChoice::Direct(path) => RouteChoice::Direct(path.as_ref()),
                    OwnedRouteChoice::ZeroHop => RouteChoice::ZeroHop,
                },
                attempts: self.attempts,
                deadline: self.deadline,
                hold: self.hold,
                confirm: self.confirm,
            }
        }
    }

    impl From<TelemetryUpdate<'_>> for OwnedTelemetryUpdate {
        fn from(update: TelemetryUpdate<'_>) -> Self {
            match update {
                TelemetryUpdate::Set {
                    channel,
                    reading,
                    category,
                    max_age,
                } => Self::Set {
                    channel,
                    reading,
                    category,
                    max_age,
                },
                TelemetryUpdate::Clear { channel, kind } => Self::Clear { channel, kind },
                TelemetryUpdate::Location(location) => Self::Location(location),
                TelemetryUpdate::SensorSetting { name, value } => Self::SensorSetting {
                    name: name.to_owned(),
                    value: value.to_owned(),
                },
            }
        }
    }

    impl OwnedTelemetryUpdate {
        pub fn borrow(&self) -> TelemetryUpdate<'_> {
            match self {
                Self::Set {
                    channel,
                    reading,
                    category,
                    max_age,
                } => TelemetryUpdate::Set {
                    channel: *channel,
                    reading: *reading,
                    category: *category,
                    max_age: *max_age,
                },
                Self::Clear { channel, kind } => TelemetryUpdate::Clear {
                    channel: *channel,
                    kind: *kind,
                },
                Self::Location(location) => TelemetryUpdate::Location(*location),
                Self::SensorSetting { name, value } => {
                    TelemetryUpdate::SensorSetting { name, value }
                }
            }
        }
    }
}
