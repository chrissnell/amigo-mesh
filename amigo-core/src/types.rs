//! Identifiers, small values and table rows.

use core::fmt;
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;

use amigo_proto::{
    AckCode, ChannelHash, NodeType, PacketHash, PathBuf, PublicKey, RegionKey, SharedSecret,
};
use amigo_radio::{Db, Dbm, Duration, Instant};

use crate::settings::Trial;

// ---- Rows by number ----

/// One use of a table row.
///
/// The generation changes when the row is used again, so an old slot finds nothing, instead of
/// what is there now.
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "record", serde(bound = ""))]
pub struct Slot<T> {
    index: u8,
    generation: u16,
    #[cfg_attr(feature = "record", serde(skip))]
    row: PhantomData<fn() -> T>,
}

impl<T> Slot<T> {
    pub const fn new(index: u8, generation: u16) -> Self {
        Self {
            index,
            generation,
            row: PhantomData,
        }
    }

    pub const fn index(self) -> u8 {
        self.index
    }

    pub const fn generation(self) -> u16 {
        self.generation
    }

    /// The row, unless it is empty or in use for something else by now.
    pub fn find(self, rows: &[Row<T>]) -> Option<&T> {
        let row = rows.get(usize::from(self.index))?;
        row.value
            .as_ref()
            .filter(|_| row.generation == self.generation)
    }
}

// By hand, because derives would ask the same of `T`.
impl<T> Clone for Slot<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Slot<T> {}

impl<T> PartialEq for Slot<T> {
    fn eq(&self, other: &Self) -> bool {
        (self.index, self.generation) == (other.index, other.generation)
    }
}

impl<T> Eq for Slot<T> {}

impl<T> Hash for Slot<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.index, self.generation).hash(state);
    }
}

impl<T> fmt::Debug for Slot<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Slot({}, generation {})", self.index, self.generation)
    }
}

/// Where a table keeps a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row<T> {
    /// Changes each time `value` is taken out.
    pub generation: u16,
    pub value: Option<T>,
}

impl<T> Row<T> {
    pub const EMPTY: Self = Self {
        generation: 0,
        value: None,
    };
}

/// An outgoing packet.
pub type TxSlot = Slot<TxRow>;
/// An opened message or a reply, waiting to be read.
pub type RxSlot = Slot<InboxRow>;
/// An answer to a text command.
pub type ReplySlot = Slot<ReplyText>;
/// A contact, for as long as it is in the table.
pub type ContactId = Slot<ContactEntry>;
/// A client, for as long as it is in the table.
pub type ClientId = Slot<ClientEntry>;

/// Marks the slots of command replies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyText {}

/// The number of a contact's row. It names the record in storage, whoever is in the row.
/// The contents are a [`ContactEntry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct ContactRow(pub u8);

/// The number of a client's row. It names the record in storage, whoever is in the row.
/// The contents are a [`ClientEntry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct ClientRow(pub u8);

/// The number of a channel's row. If the row gets another key, the number stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct ChannelId(pub u8);

/// The number of a signer's row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct SignerId(pub u8);

/// A region's own number, which is not that of its row (`RegionMap.cpp:166`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct RegionId(pub u16);

impl RegionId {
    /// Stands for floods without a region, and is the parent of the outermost regions.
    pub const WILDCARD: Self = Self(0);
}

// ---- Tokens ----

/// Names one [`Action::Transmit`](crate::Action::Transmit).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct TxToken(pub u32);

/// Names one send. The caller chooses it, different from all that have no outcome yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct SendToken(pub u32);

/// Names one [`Action::Persist`](crate::Action::Persist).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct PersistToken {
    /// Who gets the result.
    pub owner: PersistOwner,
    pub number: u32,
}

/// The module that asked for a save.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum PersistOwner {
    /// The clock mark.
    Core,
    Change,
    /// Contacts, learned from adverts and paths.
    Contacts,
    Signer,
    Server,
    Command,
    Trial,
}

/// Names one change of the configuration, from its check until it is saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChangeId(pub u32);

/// The right to answer one request, once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct ReplyHandle {
    pub row: RxSlot,
    /// The identity that was asked, and that answers.
    pub identity: IdentitySlot,
    /// Bytes that fit in the reply. It depends on how the request came.
    pub limit: u8,
}

// ---- Who, where and when ----

/// A radio, or later another way to reach nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Link(pub u8);

impl Link {
    pub const LORA: Self = Self(0);
}

/// Which of a node's identities.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum IdentitySlot {
    /// Sends and receives messages: a companion or a sensor.
    Endpoint,
    /// Relays: a repeater.
    Relay,
}

impl IdentitySlot {
    pub const ALL: [Self; 2] = [Self::Endpoint, Self::Relay];
}

/// Who asks for a change, or gives a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Origin {
    Usb,
    /// The firmware that this library is part of.
    Application,
    /// Over the mesh, logged in with MeshCore's admin password.
    StockAdmin(ClientId),
    /// Over the mesh, in a signed command.
    Signed(SignerId),
    /// The end of a trial that nobody confirmed.
    TrialRevert,
}

impl Origin {
    /// Whether a mistake can cut off the one who made it.
    pub const fn is_remote(self) -> bool {
        matches!(self, Self::StockAdmin(_) | Self::Signed(_))
    }
}

/// The application that a message is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct Port(pub u16);

impl Port {
    /// Text commands.
    pub const ADMIN: Self = Self(0);
    /// The ports below this one belong to this library.
    pub const FIRST_FREE: Self = Self(16);
}

/// Seconds since 1970.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct EpochSecs(pub u32);

/// Where the time came from. Compare with [`rank`](Self::rank).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum TimeSource {
    /// Counted on from the last saved time.
    #[default]
    Unknown,
    /// Another node.
    Mesh,
    /// A person, through a command.
    Operator,
    /// A time server.
    Network,
    Gps,
}

impl TimeSource {
    /// Higher is better. An operator and a time server count the same.
    pub const fn rank(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Mesh => 1,
            Self::Operator | Self::Network => 2,
            Self::Gps => 3,
        }
    }
}

/// How sure it is who sent a message, from least to most.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Trust {
    Unproven,
    /// Somebody who has the channel's key.
    ChannelMember,
    /// Somebody who has the contact's key. MeshCore proves this with two bytes only.
    Contact,
    /// A listed signer, by signature, and not a repeat.
    Signed,
}

// ---- Short texts ----

/// A text of at most `N` bytes. `N` is at most 255.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShortStr<const N: usize> {
    len: u8,
    bytes: [u8; N],
}

impl<const N: usize> ShortStr<N> {
    const FITS: () = assert!(N <= 255, "the length is one byte");

    pub const EMPTY: Self = {
        let () = Self::FITS;
        Self {
            len: 0,
            bytes: [0; N],
        }
    };

    /// `None` if the text is too long. It is never cut.
    pub fn new(text: &str) -> Option<Self> {
        let mut new = Self::EMPTY;
        new.len = u8::try_from(text.len()).ok()?;
        new.bytes
            .get_mut(..text.len())?
            .copy_from_slice(text.as_bytes());
        Some(new)
    }

    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..usize::from(self.len))
            .and_then(|bytes| core::str::from_utf8(bytes).ok())
            .unwrap_or_default()
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Both must be ASCII, or it would not stay a text.
    pub(crate) fn replace_ascii(&mut self, from: u8, to: u8) {
        debug_assert!(from.is_ascii() && to.is_ascii());
        for byte in &mut self.bytes {
            if *byte == from {
                *byte = to;
            }
        }
    }
}

impl<const N: usize> Default for ShortStr<N> {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl<const N: usize> fmt::Debug for ShortStr<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}

impl<const N: usize> fmt::Display for ShortStr<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}

#[cfg(feature = "record")]
impl<const N: usize> serde::Serialize for ShortStr<N> {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(self.as_str())
    }
}

#[cfg(feature = "record")]
impl<'de, const N: usize> serde::Deserialize<'de> for ShortStr<N> {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let text = <alloc::string::String as serde::Deserialize>::deserialize(from)?;
        Self::new(&text).ok_or_else(|| serde::de::Error::custom("text is too long"))
    }
}

/// A login password, as it is stored. `Debug` hides it.
#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct StoredPassword(ShortStr<{ StoredPassword::MAX }>);

impl StoredPassword {
    /// Senders cut a password to this many bytes (`BaseChatMesh.cpp:633`).
    pub const MAX: usize = 15;

    /// `None` if it is empty or too long.
    pub fn new(password: &str) -> Option<Self> {
        ShortStr::new(password)
            .filter(|text| !text.is_empty())
            .map(Self)
    }

    /// The password itself. Never log it.
    pub fn reveal(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for StoredPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StoredPassword(..)")
    }
}

// ---- Keys ----

/// A node's own key pair. Not `Copy`, and `Debug` hides the private key.
#[derive(Clone, PartialEq, Eq)]
pub struct IdentityKeys {
    /// In MeshCore's form: the scalar, then the prefix for signing.
    pub(crate) private: [u8; 64],
    pub(crate) public: PublicKey,
}

impl IdentityKeys {
    pub const fn public(&self) -> &PublicKey {
        &self.public
    }

    /// The private key itself, for storage and for export over USB.
    pub const fn reveal_private(&self) -> &[u8; 64] {
        &self.private
    }
}

impl fmt::Debug for IdentityKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IdentityKeys({}, ..)", self.public)
    }
}

/// Length of a channel's key. It decides what a channel's hash is calculated from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChannelKeyLen {
    Bytes16,
    Bytes32,
}

// ---- Table rows ----

/// A node that the endpoint identity can write to.
///
/// Its name and position are only in storage. [`ContactRow`] is the number of the row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContactEntry {
    pub key: PublicKey,
    /// `None` until it is first needed, because it takes slow work.
    pub secret: Option<SharedSecret>,
    /// `None` if unknown, so that messages are flooded.
    pub path: Option<PathBuf>,
    pub node_type: NodeType,
    pub flags: ContactFlags,
    /// Time in the newest advert, by the contact's clock.
    pub last_advert: EpochSecs,
    /// Time in the newest request of an application, by the contact's clock.
    pub last_request: EpochSecs,
    /// By our clock for outgoing timestamps, which never goes back, even over a restart.
    /// So this is also the order of eviction, oldest first.
    pub last_heard: EpochSecs,
}

/// What a contact may do, and whether it may be evicted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ContactFlags(pub u8);

impl ContactFlags {
    /// Never evicted. This bit and the next three are MeshCore's (`ContactInfo.h`).
    pub const FAVOURITE: Self = Self(0x01);
    /// May read battery and temperature.
    pub const TELEMETRY_BASE: Self = Self(0x02);
    /// May read the position.
    pub const TELEMETRY_LOCATION: Self = Self(0x04);
    /// May read other sensors.
    pub const TELEMETRY_ENVIRONMENT: Self = Self(0x08);
    /// Never evicted. MeshCore uses 0x10 for something else.
    pub const ADMIN: Self = Self(0x40);
    /// An application writes to it, so it is never evicted.
    pub const IN_USE: Self = Self(0x80);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

/// A node that has logged in, or was given rights. [`ClientRow`] is the number of the row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientEntry {
    pub key: PublicKey,
    /// `None` after our own key has changed, until it is calculated again.
    pub secret: Option<SharedSecret>,
    /// `None` if unknown, so that replies are flooded.
    pub path: Option<PathBuf>,
    /// The identity that it is a client of. Rights over one give none over the other.
    pub identity: IdentitySlot,
    pub permissions: Permissions,
    /// Logged in with the guest or read-only password. Such a row is never saved.
    pub shared_login: bool,
    /// Belongs to a listed signer, so it is never evicted.
    pub pinned: bool,
    /// Wrong passwords since `failures_since`.
    pub failures: u8,
    /// Seconds since start.
    pub failures_since: u32,
    /// Time in the newest login or text, by the client's clock.
    pub last_command: EpochSecs,
    /// Time in the newest request, by the client's clock.
    pub last_request: EpochSecs,
    /// Like [`ContactEntry::last_heard`], and for the same use.
    pub last_active: EpochSecs,
}

/// MeshCore's permission byte (`ClientACL.h`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Permissions(pub u8);

impl Permissions {
    /// The role is in the two low bits. On a sensor, the others say which alerts are wanted.
    pub const fn role(self) -> ClientRole {
        match self.0 & 0b11 {
            0 => ClientRole::Guest,
            1 => ClientRole::ReadOnly,
            2 => ClientRole::ReadWrite,
            _ => ClientRole::Admin,
        }
    }
}

/// What a client may do, from least to most.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClientRole {
    Guest,
    ReadOnly,
    ReadWrite,
    Admin,
}

/// A packet that was seen before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeenRow {
    pub hash: PacketHash,
    /// Seconds since start.
    pub at: u32,
    pub state: SeenState,
}

/// What became of a packet when it was first seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SeenState {
    /// We sent it.
    Own,
    Relayed,
    /// Opened by us, or handled in another way that a later copy must not repeat.
    Handled,
    /// A later copy may be relayed, if the settings say so.
    NotRelayed(NotRelayed),
}

/// Why a packet was not relayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NotRelayed {
    /// Relaying is paused, disabled or not allowed.
    Off,
    HopLimit,
    PathFull,
    Loop,
    /// The region is unknown or denied.
    Region,
    /// The outgoing table is full.
    QueueFull,
    Airtime,
    /// Not to be relayed by its kind, or it is damaged.
    Invalid,
}

/// A packet to send, from its first draft until its last acknowledgement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxRow {
    pub state: TxState,
    pub owner: TxOwner,
    pub link: Link,
    /// Lower goes first.
    pub priority: u8,
    /// Breaks ties: lower goes first.
    pub order: u32,
    /// Whose secret it is encrypted with.
    pub peer: Option<PeerId>,
    pub region: RegionChoice,
    pub attempt: u8,
    /// Attempts that are still allowed after this one.
    pub attempts_left: u8,
    /// Acknowledgements that end it, up to that of this attempt. Zero if there is none.
    pub acks: [AckCode; 4],
    /// The frame, or its plain text while in [`TxState::Preparing`].
    pub bytes: FrameBytes,
}

/// Where an outgoing packet is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxState {
    /// Waits for a shared secret or a signature.
    Preparing,
    Waiting {
        not_before: Instant,
    },
    /// Counts as failed if there is still no result at `give_up`.
    Transmitting {
        token: TxToken,
        give_up: Instant,
    },
    AwaitingAck {
        until: Instant,
    },
}

/// Who gets the result of an outgoing packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxOwner {
    Relay,
    Reply,
    Advert(IdentitySlot),
    Send(SendToken),
}

/// A row that holds a shared secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PeerId {
    Contact(ContactId),
    Client(ClientId),
}

/// The region that a flood is sent in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum RegionChoice {
    /// The node's default region.
    #[default]
    Default,
    /// No region, even if there is a default.
    None,
    Named(RegionId),
}

/// The bytes of one packet.
#[derive(Clone, PartialEq, Eq)]
pub struct FrameBytes {
    len: u8,
    bytes: [u8; amigo_radio::MAX_FRAME],
}

impl FrameBytes {
    /// `None` if it is longer than a radio can send.
    pub fn new(frame: &[u8]) -> Option<Self> {
        let mut bytes = [0; amigo_radio::MAX_FRAME];
        bytes.get_mut(..frame.len())?.copy_from_slice(frame);
        let len = u8::try_from(frame.len()).ok()?;
        Some(Self { len, bytes })
    }

    pub fn as_slice(&self) -> &[u8] {
        self.bytes.get(..usize::from(self.len)).unwrap_or_default()
    }
}

impl fmt::Debug for FrameBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FrameBytes({} bytes)", self.len)
    }
}

/// A received packet that waits for its delay or for slow work with keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RxRow {
    /// `None` if it comes from our own other identity.
    pub link: Option<Link>,
    pub wait: RxWait,
    /// Breaks ties: lower goes first.
    pub order: u32,
    pub hash: PacketHash,
    pub snr: Db,
    pub rssi: Dbm,
    pub frame: FrameBytes,
}

/// What a received packet waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxWait {
    /// The delay that lets a better copy go first.
    Until(Instant),
    /// The check of a signed command's signature.
    Command(SignerId),
    /// The secret we share with a known node.
    Secret(PeerId),
    /// The secret we share with the sender of an anonymous request.
    Anonymous,
    /// The check of an advert's signature.
    Advert,
    /// Nothing: it is from our own other identity, and is handled next.
    Internal,
}

/// An opened message, until it is delivered and answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxRow {
    pub state: InboxState,
    pub identity: IdentitySlot,
    pub link: Link,
    pub trust: Trust,
    pub from: InboxSender,
    /// `None` if it was sent to us alone.
    pub channel: Option<ChannelId>,
    pub kind: InboxKind,
    pub sent_at: Option<EpochSecs>,
    /// The request's tag, which a reply repeats.
    pub tag: u32,
    pub snr: Db,
    pub rssi: Dbm,
    pub hops: u8,
    pub flooded: bool,
    pub admin_session: bool,
    /// Bytes that fit in a reply. `None` if none is possible, or it was sent.
    pub reply_limit: Option<u8>,
    /// Bytes of a name at the start of `data`.
    pub name_len: u8,
    pub len: u8,
    pub data: [u8; InboxRow::DATA],
}

impl InboxRow {
    /// The longest is a finished trace: 43 hops of 4 bytes, and 44 signal strengths.
    pub const DATA: usize = 216;
}

/// How far a message in the inbox is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxState {
    /// Not delivered before its number is saved.
    Saving(PersistToken),
    /// Announced. The caller reads it before it calls the core again.
    Delivered,
    /// Delivered. After this time, the core confirms it without an answer.
    AwaitingReply { until: Instant },
}

/// Who sent a message in the inbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxSender {
    /// The row has the key. If it is gone, so is the way to answer.
    Peer(PeerId),
    /// The data starts with a name that anybody could have written.
    Claimed,
    Unknown,
}

/// What a message in the inbox is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxKind {
    Text,
    /// A text of a room: the first four bytes of the author's key are in front.
    RoomText,
    CommandReply,
    Port(Port),
    ChannelData {
        data_type: u16,
        port: Option<Port>,
    },
    Response {
        more: bool,
    },
    Trace {
        hash_size: amigo_proto::TraceHashSize,
    },
    Raw,
    /// The data starts with the name. Then come the key and, if known, the position as two
    /// numbers of four bytes, low byte first.
    Discovered {
        node_type: NodeType,
        their_snr: Option<Db>,
    },
}

/// A repeater in direct reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NeighbourRow {
    pub key: PublicKey,
    /// Time in its newest advert, by its clock.
    pub last_advert: EpochSecs,
    /// Seconds since start, so that a change of the clock does not matter.
    pub heard_at: u32,
    pub heard_in: NeighbourSource,
    pub snr: Db,
}

/// The packet in which a neighbour was last heard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NeighbourSource {
    Advert,
    /// An answer to our search. It has no time in it.
    Discovery,
}

/// A region.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegionRow {
    pub id: RegionId,
    pub parent: RegionId,
    /// Calculated from the name, and not saved.
    pub key: RegionKey,
    pub name: ShortStr<{ RegionRow::NAME }>,
    pub allow_floods: bool,
}

impl RegionRow {
    /// Longest name in bytes (`RegionMap.h:18`).
    pub const NAME: usize = 30;
}

/// What belongs to the region table as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionMeta {
    /// Relay floods that have no region.
    pub wildcard_floods: bool,
    pub home: RegionId,
    /// For floods that start here. `None` sends them without a region.
    pub default: Option<RegionId>,
    /// The number that the next new region gets.
    pub next_id: u16,
    /// Of `default`.
    pub trial: Option<Trial<Option<RegionId>>>,
}

impl RegionMeta {
    /// Of a node without regions.
    pub const EMPTY: Self = Self {
        wildcard_floods: true,
        home: RegionId::WILDCARD,
        default: None,
        next_id: 1,
        trial: None,
    };
}

/// A channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelRow {
    /// Zero after the first 16 bytes, if the key is that short.
    pub secret: SharedSecret,
    pub key_len: ChannelKeyLen,
    pub hash: ChannelHash,
    pub name: ShortStr<{ ChannelRow::NAME }>,
}

impl ChannelRow {
    /// Longest name in bytes.
    pub const NAME: usize = 32;
}

/// Start of the hash over the check bytes and encrypted contents of a packet that we sent.
/// Such a packet sent back to us would open, because both directions share one key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SentRow(pub [u8; 8]);

impl SentRow {
    /// Matches nothing. A real hash of zeros is not worth a byte in each row.
    pub const EMPTY: Self = Self([0; 8]);
}

/// Someone who may give signed commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignerRow {
    pub key: PublicKey,
    pub source: SignerSource,
    /// Kept after removal, so that old commands stay refused if the key is added again.
    pub removed: bool,
    pub last_number: u32,
    /// Start of the signature of the command with `last_number`, to recognise a retry.
    pub last_signature: [u8; 4],
}

/// Who put a signer on the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SignerSource {
    /// A command. It can also be removed by one.
    Operator,
    /// The application's own code.
    Code,
}

/// Everyone who may give signed commands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SignerList {
    pub rows: [Option<SignerRow>; SignerList::ROWS],
    /// Numbers up to this one are refused. Above 0 once the list was lost.
    pub floor: u32,
}

impl SignerList {
    pub const ROWS: usize = 8;

    pub const EMPTY: Self = Self {
        rows: [None; Self::ROWS],
        floor: 0,
    };
}

/// Outgoing timestamps stay below this time, so that they never repeat after a restart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClockMark {
    pub time: EpochSecs,
    pub source: TimeSource,
}

// ---- State that survives sleep ----

/// Transmissions of the last hour, for the legal limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AirtimeSnapshot {
    /// One per minute, in units of 4 ms.
    pub bins: [u16; Self::BINS],
    /// The bin of the current minute.
    pub position: u16,
}

impl AirtimeSnapshot {
    pub const BINS: usize = 61;
}

/// What the core needs again after deep sleep, or after a restart that kept the memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleepSnapshot {
    /// What is left of MeshCore's airtime budget.
    pub budget: Duration,
    /// Time since `budget` was last filled up.
    pub budget_age: Duration,
    /// The newest packets, so that they are not relayed or delivered again.
    pub seen: [Option<SeenRow>; Self::SEEN],
    /// Time until the next local and flooded advert, by identity. `None` if turned off.
    pub adverts: [AdvertTimers; 2],
    /// Of the settings or the default region.
    pub trial: Option<TrialSnapshot>,
    pub last_timestamp: EpochSecs,
}

impl SleepSnapshot {
    pub const SEEN: usize = 64;
}

/// Time until the next adverts of one identity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdvertTimers {
    pub local: Option<Duration>,
    pub flood: Option<Duration>,
}

/// How far a running trial is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrialSnapshot {
    /// Time awake that is left to confirm it.
    pub left: Duration,
    /// Who has logged in during this trial, and must now also send a command.
    pub login: Option<ClientRow>,
}
