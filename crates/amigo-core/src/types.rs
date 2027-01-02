//! Identifiers, small values and table rows.

use core::fmt;
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;
use core::num::NonZeroU32;

use amigo_proto::{
    AckCode, ChannelHash, NodeType, PacketHash, PathBuf, PathHashSize, PublicKey, RegionKey,
    SharedSecret,
};
use amigo_radio::{Db, Dbm, Duration, Instant, RadioState};

use crate::event::{CommandReply, Hidden, PowerState};
use crate::limits::{COMMAND_PREFIX, MAX_COMMAND_REPLY};
use crate::settings::{RelayMode, Trial};

// ---- Rows by number ----

/// One use of a table row.
///
/// The generation changes when the row is used again, so an old slot finds nothing, instead of
/// what is there now. It repeats after 65,536 uses of the row, and then a very old slot finds
/// the wrong thing. So do not keep a slot for longer than the work it belongs to.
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

/// The memory for a table whose rows are named by [`Slot`].
///
/// The generations are apart from the values, because beside each value they would cost up to
/// 8 bytes for each row.
#[derive(Debug)]
pub struct RowStore<T, const N: usize> {
    generations: [u16; N],
    values: [Option<T>; N],
}

impl<T, const N: usize> RowStore<T, N> {
    const ROWS_HAVE_NUMBERS: () = assert!(N <= 256, "the number of a row is one byte");

    /// An empty table. More than 256 rows do not compile.
    pub const fn new() -> Self {
        let () = Self::ROWS_HAVE_NUMBERS;
        Self {
            generations: [0; N],
            values: [const { None }; N],
        }
    }

    /// See [`Rows::get`]. For reading, this needs no `&mut`.
    pub fn get(&self, slot: Slot<T>) -> Option<&T> {
        find(&self.generations, &self.values, slot)
    }

    pub const fn rows(&mut self) -> Rows<'_, T> {
        Rows {
            generations: &mut self.generations,
            values: &mut self.values,
        }
    }
}

impl<T, const N: usize> Default for RowStore<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

/// A table, without its size in the type.
///
/// A value leaves its row only through [`take`](Self::take) and [`put`](Self::put), and both
/// change the generation. So no slot can find the next value in the row by mistake.
#[derive(Debug)]
pub struct Rows<'r, T> {
    generations: &'r mut [u16],
    values: &'r mut [Option<T>],
}

impl<T> Rows<'_, T> {
    /// All rows, by number.
    pub const fn values(&self) -> &[Option<T>] {
        self.values
    }

    /// The slot of the value that is in a row now.
    pub fn slot(&self, index: u8) -> Option<Slot<T>> {
        let row = usize::from(index);
        self.values.get(row)?.as_ref()?;
        Some(Slot::new(index, *self.generations.get(row)?))
    }

    /// Every value with its slot.
    pub fn iter(&self) -> impl Iterator<Item = (Slot<T>, &T)> {
        (0..=u8::MAX)
            .zip(self.generations.iter())
            .zip(self.values.iter())
            .filter_map(|((index, generation), value)| {
                Some((Slot::new(index, *generation), value.as_ref()?))
            })
    }

    /// The value, unless the row is empty or in use for something else by now.
    pub fn get(&self, slot: Slot<T>) -> Option<&T> {
        find(self.generations, self.values, slot)
    }

    /// See [`get`](Self::get). To put in another value, use [`put`](Self::put).
    pub fn get_mut(&mut self, slot: Slot<T>) -> Option<&mut T> {
        let row = self.current(slot)?;
        self.values.get_mut(row).and_then(Option::as_mut)
    }

    /// Fills a row. What was in it is dropped. `None` if there is no such row.
    pub fn put(&mut self, index: u8, value: T) -> Option<Slot<T>> {
        if let Some(old) = self.slot(index) {
            self.take(old);
        }
        *self.values.get_mut(usize::from(index))? = Some(value);
        self.slot(index)
    }

    /// Empties a row, unless it is in use for something else by now.
    pub fn take(&mut self, slot: Slot<T>) -> Option<T> {
        let row = self.current(slot)?;
        let value = self.values.get_mut(row)?.take()?;
        let generation = self.generations.get_mut(row)?;
        *generation = generation.wrapping_add(1);
        Some(value)
    }

    fn current(&self, slot: Slot<T>) -> Option<usize> {
        current(self.generations, slot)
    }
}

/// The row of a slot, unless it is in use for something else by now.
fn current<T>(generations: &[u16], slot: Slot<T>) -> Option<usize> {
    let row = usize::from(slot.index);
    (generations.get(row) == Some(&slot.generation)).then_some(row)
}

fn find<'a, T>(generations: &[u16], values: &'a [Option<T>], slot: Slot<T>) -> Option<&'a T> {
    values.get(current(generations, slot)?)?.as_ref()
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

/// An answer to a text command, until it is read.
#[derive(Clone, PartialEq, Eq)]
pub struct ReplyText {
    pub to: Origin,
    pub text: ShortStr<{ ReplyText::MAX }>,
    pub framed: bool,
    pub more: bool,
}

impl ReplyText {
    /// With the prefix that a reply repeats.
    pub const MAX: usize = MAX_COMMAND_REPLY + COMMAND_PREFIX;

    pub fn as_reply(&self) -> CommandReply<'_> {
        CommandReply {
            to: self.to,
            text: self.text.as_str(),
            framed: self.framed,
            more: self.more,
        }
    }
}

/// Without the text, which can be a password.
impl fmt::Debug for ReplyText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_reply().fmt(f)
    }
}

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

/// Names one [`Event::Edit`](crate::Event::Edit). The caller chooses it, different from all that
/// have no result yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct EditToken(pub u32);

/// Names one [`Action::Ask`](crate::Action::Ask).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct QuestionId(pub u32);

/// Names one change of the configuration, from its check until it is saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChangeId(pub u32);

/// The right to answer one request, once. It ends when its [`PendingReply`] does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub struct ReplyHandle {
    pub row: Slot<PendingReply>,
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

/// Who gives a command at the node itself. A command from the mesh arrives in a packet, so nobody
/// can claim here to be an admin or a signer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum LocalOrigin {
    Usb,
    /// The firmware that this library is part of.
    Application,
}

impl From<LocalOrigin> for Origin {
    fn from(origin: LocalOrigin) -> Self {
        match origin {
            LocalOrigin::Usb => Self::Usb,
            LocalOrigin::Application => Self::Application,
        }
    }
}

/// Who asks for a change, or gives a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum Origin {
    Usb,
    /// The firmware that this library is part of.
    Application,
    /// Over the mesh, logged in with MeshCore's admin password.
    StockAdmin {
        client: ClientId,
        /// Where it is logged in.
        identity: IdentitySlot,
    },
    /// Over the mesh, in a command signed by somebody on the list of signers. A signer is trusted
    /// with the whole node: on one that relays and also has an endpoint, a command to either
    /// identity may change both. No other origin from the mesh may do that.
    Signed {
        signer: SignerId,
        /// Where the command was sent to. The signature covers it, but it does not limit what
        /// the command may change.
        identity: IdentitySlot,
    },
    /// The end of a trial that nobody confirmed.
    TrialRevert,
}

impl Origin {
    /// Whether a mistake can cut off the one who made it.
    pub const fn is_remote(self) -> bool {
        matches!(self, Self::StockAdmin { .. } | Self::Signed { .. })
    }

    /// Whether it may change what belongs to one identity, such as its name, its passwords and
    /// the rights of its clients. An admin by password has no rights over the other identity.
    pub fn may_change(self, slot: IdentitySlot) -> bool {
        match self {
            Self::StockAdmin { identity, .. } => identity == slot,
            Self::Signed { .. } | Self::Usb | Self::Application | Self::TrialRevert => true,
        }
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

/// Seconds since start, rounded up. Never 0, so that an `Option` of it needs no more memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uptime(NonZeroU32);

impl Uptime {
    /// Stays at its highest value after 136 years.
    pub fn at(now: Instant) -> Self {
        let seconds = now.as_micros().div_ceil(1_000_000);
        let seconds = u32::try_from(seconds).unwrap_or(u32::MAX);
        Self(NonZeroU32::new(seconds).unwrap_or(NonZeroU32::MIN))
    }

    pub const fn as_secs(self) -> u32 {
        self.0.get()
    }
}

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
#[non_exhaustive]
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

    /// As much of the start of `text` as fits. No character is cut in two.
    pub fn cut(text: &str) -> Self {
        let (start, _) = text
            .split_at_checked(text.floor_char_boundary(N))
            .unwrap_or_default();
        Self::new(start).unwrap_or(Self::EMPTY)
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
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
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
    /// Of the name, type and position that were saved last.
    pub meta: MetaDigest,
    /// Time in the newest advert, by the contact's clock.
    pub last_advert: EpochSecs,
    /// Time in the newest request of an application, by the contact's clock.
    pub last_request: EpochSecs,
    /// By our clock for outgoing timestamps, which never goes back, even over a restart.
    /// So this is also the order of eviction, oldest first.
    pub last_heard: EpochSecs,
}

/// Shows whether an advert has something new, without reading storage.
///
/// The first 12 bits are for name and type, the others for the position. Each is the start of a
/// SHA-256 hash, or 1 if that is 0. An advert without a position leaves the second part as it
/// is, so a node that sends adverts with and without one in turn does not cause a save each
/// time. One change in 4,096 is missed, until the next change.
///
/// If the save fails, set it to [`NONE`](Self::NONE), so that the next advert is saved again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MetaDigest(pub [u8; 3]);

impl MetaDigest {
    /// Nothing was saved.
    pub const NONE: Self = Self([0; 3]);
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
    /// Those that an application may set. The core sets the others.
    pub const SETTABLE: Self = Self::FAVOURITE
        .with(Self::TELEMETRY_BASE)
        .with(Self::TELEMETRY_LOCATION)
        .with(Self::TELEMETRY_ENVIRONMENT);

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

/// The path to a client from before a new one, until the first packet along the new one has
/// arrived. If it does not, this one is used again.
///
/// Only a few are kept. If there are more, the oldest new path counts as good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OldPath {
    pub client: ClientId,
    pub path: PathBuf,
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
    /// Seconds since start, or 0 if it is from before.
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
    NotRelayed(DropReason),
}

macro_rules! drop_reasons {
    ($($(#[$doc:meta])* $name:ident,)+) => {
        /// Why nothing more was done with a received packet.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
        pub enum DropReason { $($(#[$doc])* $name,)+ }

        impl DropReason {
            /// In the order of [`Counters::dropped`].
            pub const ALL: &'static [Self] = &[$(Self::$name,)+];
            pub const COUNT: usize = Self::ALL.len();
        }
    };
}

drop_reasons! {
    /// Its contents cannot be read.
    Malformed,
    /// For another node, and not to be relayed by its kind or route.
    NotForUs,
    /// A repeat. MeshCore's status counts the two kinds apart.
    DuplicateFlood,
    DuplicateDirect,
    /// Our own packet, sent back to us.
    Reflected,
    /// It did not open with any key, and was not relayed either. One that was relayed is no
    /// drop: most likely it was for somebody else.
    BadCheck,
    BadSignature,
    /// Too many of its kind at this time.
    OverLimit,
    /// No room to wait for its delay or for slow work with keys.
    HeldFull,
    /// Relaying is paused, disabled or not allowed.
    RelayOff,
    HopLimit,
    PathFull,
    Loop,
    /// The region is unknown or denied.
    Region,
    /// The outgoing table is full.
    QueueFull,
    Airtime,
    /// It was to be relayed, but the radio did not send it.
    RadioFailed,
}

/// A packet to send, from its first draft until its last acknowledgement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxRow {
    pub state: TxState,
    pub owner: TxOwner,
    /// Has no meaning if `peer` is [`PeerId::Own`]: such a packet never goes on air.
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
    /// The next attempt may take another route: a path learned since, or a flood. If false, the
    /// sender chose the route.
    pub auto_route: bool,
    pub expects: TxExpects,
    /// Gives up then, from the sender's options.
    pub deadline: Option<Uptime>,
    /// Acknowledgements that end it, or the tags of a request, up to that of this attempt.
    /// Zero if there is none.
    pub acks: [AckCode; 4],
    /// The whole packet. In [`TxState::Preparing`], its header, region codes and path are
    /// there already, with the final payload type, route and hash size. After them is the
    /// payload before encryption, without padding, and the region codes are still zero.
    ///
    /// What the draft waits for follows from its payload:
    ///
    /// - An advert, or a signed answer that a command's number is too old: the signature. Its 64
    ///   bytes are there from the start. In the answer they are the last ones, also inside a
    ///   path return, and begin with the port, low byte first: the signature covers the port,
    ///   but the answer has no field for it. The secret is known, as it opened the command.
    /// - A signed command: first the signature, then the secret. The signature is added at the
    ///   end. Without it, the payload is exactly as long as its header and data length say, and
    ///   with it 64 bytes longer.
    /// - Anything else: the secret.
    pub bytes: ShortBytes<{ amigo_radio::MAX_FRAME }>,
}

/// Where an outgoing packet is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxState {
    /// Waits for a shared secret or a signature.
    Preparing {
        /// For the state after this one.
        not_before: Instant,
    },
    Waiting {
        not_before: Instant,
        /// Since when only the legal limit on the time on air holds it back.
        blocked_since: Option<Uptime>,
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

/// What ends a send well.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TxExpects {
    /// That it was sent.
    Nothing,
    /// That a relay repeats it.
    Echo,
    /// An acknowledgement.
    Ack,
    /// An answer.
    Reply,
}

/// Another node that we share a secret with, or our own other identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PeerId {
    /// The row has the secret, like the next one.
    Contact(ContactId),
    Client(ClientId),
    /// This identity of our own node, when the other one writes to it or hears from it. It has no
    /// row, and the core keeps the secret of the two.
    Own(IdentitySlot),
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

/// At most `N` bytes. `N` is at most 255. `Debug` shows only the length, because they can be
/// a message.
#[derive(Clone, PartialEq, Eq)]
pub struct ShortBytes<const N: usize> {
    len: u8,
    bytes: [u8; N],
}

impl<const N: usize> ShortBytes<N> {
    const FITS: () = assert!(N <= 255, "the length is one byte");

    /// `None` if there are too many. They are never cut.
    pub fn new(bytes: &[u8]) -> Option<Self> {
        let () = Self::FITS;
        let mut all = [0; N];
        all.get_mut(..bytes.len())?.copy_from_slice(bytes);
        let len = u8::try_from(bytes.len()).ok()?;
        Some(Self { len, bytes: all })
    }

    pub fn as_slice(&self) -> &[u8] {
        self.bytes.get(..usize::from(self.len)).unwrap_or_default()
    }
}

impl<const N: usize> fmt::Debug for ShortBytes<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} bytes", self.len)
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
    pub frame: ShortBytes<{ amigo_radio::MAX_FRAME }>,
}

/// What a received packet waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxWait {
    /// The delay that lets a better copy go first.
    Until(Instant),
    /// The check of a signed command's signature.
    Command(SignerId),
    /// The check of a contact's signature on its answer to a signed command of ours.
    Answer(ContactId),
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
    /// `None` if it comes from our own other identity. Then there is no signal to report, and
    /// `snr` and `rssi` are 0.
    pub link: Option<Link>,
    pub trust: Trust,
    pub from: InboxSender,
    /// `None` if it was sent to us alone.
    pub channel: Option<ChannelId>,
    pub kind: InboxKind,
    pub sent_at: Option<EpochSecs>,
    /// Of a request, response or trace. A reply repeats that of its request.
    pub tag: u32,
    pub snr: Db,
    pub rssi: Dbm,
    pub hops: u8,
    pub flooded: bool,
    pub admin_session: bool,
    /// `None` if no answer is possible.
    pub reply: Option<ReplyHandle>,
    /// Bytes of a name at the start of `data`.
    pub name_len: u8,
    pub data: ShortBytes<{ InboxRow::DATA }>,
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
    /// Announced. The caller reads it before it calls the core again, and then the row is free,
    /// also if an answer is still awaited.
    Delivered,
}

/// What the core needs to answer a request after its [`InboxRow`] is gone.
///
/// The core keeps [`PENDING_REPLIES`](crate::limits::PENDING_REPLIES) of them. If there is no
/// free one, it refuses the request as busy, before it uses the number of a signed command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingReply {
    /// Who asked. If the row of a contact or client is gone, so is the way to answer.
    /// [`PeerId::Own`] is always there.
    pub peer: PeerId,
    /// The identity that was asked.
    pub identity: IdentitySlot,
    /// `None` if our own other identity asked. Then the reply does not go on air either.
    pub link: Option<Link>,
    pub port: Port,
    /// The request's tag, which the reply repeats.
    pub tag: u32,
    /// Bytes that fit in the reply.
    pub limit: u8,
    /// Then the core confirms the request without an answer. It is set when the request is
    /// delivered, and does not count while a signed command is still being saved.
    pub until: Instant,
    /// The path that the request came by, if it was flooded. The reply tells it to the sender.
    pub flooded: Option<PathBuf>,
    /// For the reply, if it is flooded. Like the next one, it is filled together with the row,
    /// because the packet that it follows from is gone when the reply is sent.
    ///
    /// A repeater or sensor stores the region of a flooded request, if it knows the region and
    /// allows floods in it, and [`RegionChoice::None`] for a flood without a region, if it allows
    /// those. A first region code of 0 also counts as no region (`RegionMap.cpp:191`). In all
    /// other cases, and always for a chat identity, it is [`RegionChoice::Default`].
    pub region: RegionChoice,
    /// Of the paths in a flooded reply. A repeater or sensor stores the size that the request
    /// used, also if that was not flooded. A chat identity stores that of its own settings, see
    /// [`Settings::path_hash_size`](crate::Settings::path_hash_size).
    pub hash_size: PathHashSize,
    /// The sender asked for an answer of the application. If not, this is a signed command that is
    /// being saved, and it is confirmed as soon as it is delivered.
    pub want_reply: bool,
}

/// Who sent a message in the inbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboxSender {
    /// The row of a contact or client has the key. If it is gone, so is the way to answer.
    /// [`PeerId::Own`] has no row and is always there.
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

/// A channel. `Debug` hides its name, because the key of a channel like `#name` follows from it.
#[derive(Clone, PartialEq, Eq)]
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

impl fmt::Debug for ChannelRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelRow")
            .field("secret", &self.secret)
            .field("key_len", &self.key_len)
            .field("hash", &self.hash)
            .field("name", &Hidden(self.name.as_str().len()))
            .finish()
    }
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
    /// How long the current minute has lasted, in milliseconds. Without it, a node that sleeps
    /// every few seconds would never get to the next one, and fall silent.
    pub minute_age: u16,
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
    /// The newest packets, oldest first, so that they are not relayed or delivered again.
    pub seen: [Option<SeenBefore>; Self::SEEN],
    /// Time until the next local and flooded advert, by identity. `None` if turned off.
    pub adverts: [AdvertTimers; 2],
    /// By [`TrialKind`]: radio, power, default region. All can run at once.
    pub trials: [Option<TrialSnapshot>; 3],
    pub last_timestamp: EpochSecs,
}

impl SleepSnapshot {
    pub const SEEN: usize = 64;
}

/// A packet that was seen before the node slept.
///
/// It has no time, because that of [`SeenRow::at`] ends with the start it was counted from.
/// Loaded with 0 there and in this order, these are the first to make room for new ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeenBefore {
    pub hash: PacketHash,
    pub state: SeenState,
}

/// Time until the next adverts of one identity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdvertTimers {
    pub local: Option<Duration>,
    pub flood: Option<Duration>,
}

/// What can be on trial.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum TrialKind {
    Radio,
    Power,
    DefaultRegion,
}

/// How far a running trial is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrialSnapshot {
    /// Time awake that is left to confirm it.
    pub left: Duration,
    /// Who has logged in during this trial, and must now also send a command.
    pub login: Option<ClientRow>,
}

// ---- State for reading ----

/// How the node is, apart from its tables and settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub radio: RadioState,
    pub power: PowerState,
    pub relay: RelayMode,
    /// There is always one for outgoing packets. If the real time is not known, its source is
    /// [`TimeSource::Unknown`], and it counts on from the last saved time or from the build's.
    pub time: (EpochSecs, TimeSource),
    /// The limit on the time on air in an hour that is in force, in per mille. `None` if there is
    /// none, because it is turned off or none is known for the frequency.
    pub legal_limit: Option<u16>,
    /// By [`TrialKind`], as in [`SleepSnapshot::trials`].
    pub trials: [Option<TrialSnapshot>; 3],
    /// Outgoing packets that are not sent yet.
    pub queue: u8,
    /// See [`BootState::signers_lost`](crate::BootState::signers_lost).
    pub signers_lost: bool,
    /// See [`BootState::random`](crate::BootState::random).
    pub random: bool,
    pub counters: Counters,
}

/// Counted since the start, or since a command cleared them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub received_flood: u32,
    pub received_direct: u32,
    /// Packets with a bad checksum. They are in no other counter.
    pub damaged: u32,
    pub sent_flood: u32,
    pub sent_direct: u32,
    /// Those of the sent ones that were relayed, and how many of these were floods.
    pub relayed: u32,
    pub relayed_flood: u32,
    /// Floods that we relayed and that another node has passed on after us, each counted once. See
    /// [`Through::Us`](crate::event::Through::Us). Only counted from the level
    /// [`Info`](crate::settings::UsbLog::Info) of the log on.
    pub came_back: u32,
    /// Sent although the channel never became free.
    pub forced: u32,
    pub tx_airtime: Duration,
    pub rx_airtime: Duration,
    /// Results of a transmission with an unknown or old token. They are ignored.
    pub late_tokens: u32,
    /// Transmissions without any result in time. They count as failed.
    pub lost_results: u32,
    /// Faults, as MeshCore's status reports them.
    pub errors: u16,
    /// By [`IdentitySlot`]: packets whose first byte is that of the identity, but which no key
    /// opened. Also those that were then relayed, which [`DropReason::BadCheck`] leaves out.
    pub failed_checks: [u32; 2],
    /// The place of a reason is `reason as usize`.
    pub dropped: [u32; DropReason::COUNT],
}

impl Counters {
    /// What was counted after `earlier`. All of it if they were cleared since.
    #[must_use]
    pub fn since(&self, earlier: &Self) -> Self {
        const fn one(now: u32, before: u32) -> u32 {
            match now.checked_sub(before) {
                Some(more) => more,
                None => now,
            }
        }
        fn all<const N: usize>(now: [u32; N], before: [u32; N]) -> [u32; N] {
            let mut before = before.into_iter();
            now.map(|now| one(now, before.next().unwrap_or(0)))
        }
        let time = |now: Duration, before: Duration| {
            let left = now.as_micros().checked_sub(before.as_micros());
            left.map_or(now, Duration::from_micros)
        };
        Self {
            received_flood: one(self.received_flood, earlier.received_flood),
            received_direct: one(self.received_direct, earlier.received_direct),
            damaged: one(self.damaged, earlier.damaged),
            sent_flood: one(self.sent_flood, earlier.sent_flood),
            sent_direct: one(self.sent_direct, earlier.sent_direct),
            relayed: one(self.relayed, earlier.relayed),
            relayed_flood: one(self.relayed_flood, earlier.relayed_flood),
            came_back: one(self.came_back, earlier.came_back),
            forced: one(self.forced, earlier.forced),
            tx_airtime: time(self.tx_airtime, earlier.tx_airtime),
            rx_airtime: time(self.rx_airtime, earlier.rx_airtime),
            late_tokens: one(self.late_tokens, earlier.late_tokens),
            lost_results: one(self.lost_results, earlier.lost_results),
            errors: self.errors,
            failed_checks: all(self.failed_checks, earlier.failed_checks),
            dropped: all(self.dropped, earlier.dropped),
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::format;

    use super::*;

    #[test]
    fn keys_print_no_private_bytes() {
        let keys = IdentityKeys {
            private: [0xAB; 64],
            public: PublicKey([0x11; 32]),
        };
        for text in [format!("{keys:?}"), format!("{keys:#?}")] {
            assert!(text.contains("1111"), "{text}");
            // As hex, and as the decimal numbers of a derived `Debug`.
            assert!(!text.contains("ab") && !text.contains("171"), "{text}");
        }
    }
}
