//! Sizes: how much the core keeps, and the memory for it.

use core::mem::size_of;

use amigo_radio::Duration;

use crate::types::{
    ChannelRow, ClientEntry, ContactEntry, InboxRow, NeighbourRow, OldPath, PendingReply,
    RegionMeta, RegionRow, RowStore, Rows, RxRow, SeenRow, SentRow, SignerList, TxRow,
};

/// Actions that one call of the core can ask for. If more is due, it asks to be called again.
pub const MAX_ACTIONS: usize = 16;
/// Longest reply to a text command in bytes, without the prefix. With it, this is the longest
/// text that fits in a packet.
pub const MAX_COMMAND_REPLY: usize = 159;
/// Longest prefix that a reply repeats.
pub const COMMAND_PREFIX: usize = 3;
/// Requests of applications that wait for an answer at the same time.
pub const PENDING_REPLIES: usize = 4;
/// Time for an application to answer. Then the core confirms the request without an answer.
pub const REPLY_TIME: Duration = Duration::from_secs(8);
/// Ports that applications can listen on at the same time, without the core's own.
pub const PORTS: usize = 8;
/// Time to answer a [`Question`](crate::event::Question). Then the command gets an error.
pub const ANSWER_TIME: Duration = Duration::from_secs(3);
/// The same for [`Question::FactoryReset`](crate::event::Question::FactoryReset), because
/// erasing is slow.
pub const ERASE_TIME: Duration = Duration::from_secs(60);
/// Messages held for nodes that sleep.
pub const HELD_MESSAGES: usize = 8;
/// Values that applications can supply for telemetry.
pub const TELEMETRY_VALUES: usize = 16;
/// Named settings of sensors that applications can supply.
pub const SENSOR_SETTINGS: usize = 8;
/// Longest name of one in bytes.
pub const SENSOR_NAME: usize = 15;
/// Longest value of one in bytes. With its name it fits in one reply, which also has a line in
/// front and up to 16 bytes behind.
pub const SENSOR_VALUE: usize = 47;

/// Clients whose path from before a new one is kept.
pub const OLD_PATHS: usize = 4;

/// Limit for [`CoreResources`] in its default size. It is what that needs, so nothing can grow
/// unnoticed.
pub const MAX_TABLE_BYTES: usize = 57_864;

/// The memory for all tables. The application makes one, in a `static`, and lends it to the core.
///
/// Fill in what storage has before the core starts. Rows never move.
///
/// The number of a row is one byte, so more than 256 rows do not compile:
///
/// ```
/// use amigo_core::CoreResources;
/// let most = CoreResources::<256>::new();
/// let most_channels = CoreResources::<1, 1, 1, 1, 1, 1, 1, 1, 256, 1>::new();
/// ```
/// ```compile_fail
/// use amigo_core::CoreResources;
/// let too_many = CoreResources::<257>::new();
/// ```
///
/// ```compile_fail
/// use amigo_core::CoreResources;
/// let too_many_channels = CoreResources::<1, 1, 1, 1, 1, 1, 1, 1, 257, 1>::new();
/// ```
pub struct CoreResources<
    const CONTACTS: usize = 200,
    const CLIENTS: usize = 32,
    const SEEN: usize = 512,
    const TX: usize = 16,
    const RX: usize = 8,
    const INBOX: usize = 4,
    const NEIGHBOURS: usize = 50,
    const REGIONS: usize = 32,
    const CHANNELS: usize = 16,
    const SENT: usize = 64,
> {
    contacts: RowStore<ContactEntry, CONTACTS>,
    clients: RowStore<ClientEntry, CLIENTS>,
    seen: [Option<SeenRow>; SEEN],
    tx: RowStore<TxRow, TX>,
    rx: RowStore<RxRow, RX>,
    inbox: RowStore<InboxRow, INBOX>,
    neighbours: [Option<NeighbourRow>; NEIGHBOURS],
    regions: [Option<RegionRow>; REGIONS],
    channels: [Option<ChannelRow>; CHANNELS],
    sent: [SentRow; SENT],
    old_paths: [Option<OldPath>; OLD_PATHS],
    region_meta: RegionMeta,
    signers: SignerList,
}

/// The tables, without their sizes in the type.
pub struct Tables<'r> {
    pub contacts: Rows<'r, ContactEntry>,
    pub clients: Rows<'r, ClientEntry>,
    pub seen: &'r mut [Option<SeenRow>],
    pub tx: Rows<'r, TxRow>,
    pub rx: Rows<'r, RxRow>,
    pub inbox: Rows<'r, InboxRow>,
    pub neighbours: &'r mut [Option<NeighbourRow>],
    pub regions: &'r mut [Option<RegionRow>],
    pub channels: &'r mut [Option<ChannelRow>],
    pub sent: &'r mut [SentRow],
    pub old_paths: &'r mut [Option<OldPath>],
    pub region_meta: &'r mut RegionMeta,
    pub signers: &'r mut SignerList,
}

impl<
    const CONTACTS: usize,
    const CLIENTS: usize,
    const SEEN: usize,
    const TX: usize,
    const RX: usize,
    const INBOX: usize,
    const NEIGHBOURS: usize,
    const REGIONS: usize,
    const CHANNELS: usize,
    const SENT: usize,
> CoreResources<CONTACTS, CLIENTS, SEEN, TX, RX, INBOX, NEIGHBOURS, REGIONS, CHANNELS, SENT>
{
    /// The other tables with numbered rows check this themselves.
    const CHANNELS_HAVE_NUMBERS: () = assert!(CHANNELS <= 256, "the number of a row is one byte");

    /// Empty tables.
    pub const fn new() -> Self {
        let () = Self::CHANNELS_HAVE_NUMBERS;
        Self {
            contacts: RowStore::new(),
            clients: RowStore::new(),
            seen: [None; SEEN],
            tx: RowStore::new(),
            rx: RowStore::new(),
            inbox: RowStore::new(),
            neighbours: [None; NEIGHBOURS],
            regions: [const { None }; REGIONS],
            channels: [const { None }; CHANNELS],
            sent: [SentRow::EMPTY; SENT],
            old_paths: [None; OLD_PATHS],
            region_meta: RegionMeta::EMPTY,
            signers: SignerList::EMPTY,
        }
    }

    pub fn tables(&mut self) -> Tables<'_> {
        Tables {
            contacts: self.contacts.rows(),
            clients: self.clients.rows(),
            seen: &mut self.seen,
            tx: self.tx.rows(),
            rx: self.rx.rows(),
            inbox: self.inbox.rows(),
            neighbours: &mut self.neighbours,
            regions: &mut self.regions,
            channels: &mut self.channels,
            sent: &mut self.sent,
            old_paths: &mut self.old_paths,
            region_meta: &mut self.region_meta,
            signers: &mut self.signers,
        }
    }
}

impl<
    const CONTACTS: usize,
    const CLIENTS: usize,
    const SEEN: usize,
    const TX: usize,
    const RX: usize,
    const INBOX: usize,
    const NEIGHBOURS: usize,
    const REGIONS: usize,
    const CHANNELS: usize,
    const SENT: usize,
> Default
    for CoreResources<CONTACTS, CLIENTS, SEEN, TX, RX, INBOX, NEIGHBOURS, REGIONS, CHANNELS, SENT>
{
    fn default() -> Self {
        Self::new()
    }
}

// Checked in every build, so also for the chip. A row that grows costs memory on every node.
const _: () = {
    assert!(size_of::<Option<ContactEntry>>() <= 148);
    assert!(size_of::<Option<ClientEntry>>() <= 152);
    assert!(size_of::<Option<SeenRow>>() <= 16);
    assert!(size_of::<Option<TxRow>>() <= 320);
    assert!(size_of::<Option<RxRow>>() <= 296);
    assert!(size_of::<Option<InboxRow>>() <= 272);
    assert!(size_of::<Option<NeighbourRow>>() <= 44);
    assert!(size_of::<Option<RegionRow>>() <= 52);
    assert!(size_of::<Option<ChannelRow>>() <= 67);
    assert!(size_of::<SentRow>() <= 8);
    assert!(size_of::<Option<OldPath>>() <= 72);
    assert!(size_of::<CoreResources>() <= MAX_TABLE_BYTES);
    // Not in `CoreResources`.
    assert!(size_of::<Option<PendingReply>>() <= 96);
};
