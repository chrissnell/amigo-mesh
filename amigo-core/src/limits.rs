//! Sizes: how much the core keeps, and the memory for it.

use core::mem::size_of;

use amigo_radio::Duration;

use crate::types::{
    ChannelRow, ClientEntry, ContactEntry, InboxRow, NeighbourRow, RegionMeta, RegionRow, Row,
    RxRow, SeenRow, SentRow, SignerList, TxRow,
};

/// Actions that one call of the core can ask for. If more is due, it asks to be called again.
pub const MAX_ACTIONS: usize = 16;
/// Longest reply to a text command in bytes, without the prefix (`CommonCLI.cpp`).
pub const MAX_COMMAND_REPLY: usize = 160;
/// Longest prefix that a reply repeats.
pub const COMMAND_PREFIX: usize = 3;
/// Requests of applications that wait for an answer at the same time.
pub const PENDING_REPLIES: usize = 4;
/// Time for an application to answer. Then the core confirms the request without an answer.
pub const REPLY_TIME: Duration = Duration::from_secs(8);
/// Messages held for nodes that sleep.
pub const HELD_MESSAGES: usize = 8;
/// Values that applications can supply for telemetry.
pub const TELEMETRY_VALUES: usize = 16;

/// Limit for the tables in their default sizes, on the chip.
pub const MAX_TABLE_BYTES: usize = 57 * 1024;

/// The memory for all tables. The application makes one, in a `static`, and lends it to the core.
///
/// Fill in what storage has before the core starts. Rows never move.
///
/// The number of a row is one byte, so more than 256 rows do not compile:
///
/// ```
/// use amigo_core::CoreResources;
/// let most = CoreResources::<256>::new();
/// ```
/// ```compile_fail
/// use amigo_core::CoreResources;
/// let too_many = CoreResources::<257>::new();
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
    contacts: [Row<ContactEntry>; CONTACTS],
    clients: [Row<ClientEntry>; CLIENTS],
    seen: [Option<SeenRow>; SEEN],
    tx: [Row<TxRow>; TX],
    rx: [Row<RxRow>; RX],
    inbox: [Row<InboxRow>; INBOX],
    neighbours: [Option<NeighbourRow>; NEIGHBOURS],
    regions: [Option<RegionRow>; REGIONS],
    channels: [Option<ChannelRow>; CHANNELS],
    sent: [SentRow; SENT],
    region_meta: RegionMeta,
    signers: SignerList,
}

/// The tables, without their sizes in the type.
pub struct Tables<'r> {
    pub contacts: &'r mut [Row<ContactEntry>],
    pub clients: &'r mut [Row<ClientEntry>],
    pub seen: &'r mut [Option<SeenRow>],
    pub tx: &'r mut [Row<TxRow>],
    pub rx: &'r mut [Row<RxRow>],
    pub inbox: &'r mut [Row<InboxRow>],
    pub neighbours: &'r mut [Option<NeighbourRow>],
    pub regions: &'r mut [Option<RegionRow>],
    pub channels: &'r mut [Option<ChannelRow>],
    pub sent: &'r mut [SentRow],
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
    /// The number of a row is one byte.
    const ROWS_HAVE_NUMBERS: () = assert!(
        CONTACTS <= 256
            && CLIENTS <= 256
            && TX <= 256
            && RX <= 256
            && INBOX <= 256
            && CHANNELS <= 256,
        "a table can have at most 256 rows"
    );

    /// Empty tables.
    pub const fn new() -> Self {
        let () = Self::ROWS_HAVE_NUMBERS;
        Self {
            contacts: [const { Row::EMPTY }; CONTACTS],
            clients: [const { Row::EMPTY }; CLIENTS],
            seen: [None; SEEN],
            tx: [const { Row::EMPTY }; TX],
            rx: [const { Row::EMPTY }; RX],
            inbox: [const { Row::EMPTY }; INBOX],
            neighbours: [None; NEIGHBOURS],
            regions: [const { None }; REGIONS],
            channels: [const { None }; CHANNELS],
            sent: [SentRow::EMPTY; SENT],
            region_meta: RegionMeta::EMPTY,
            signers: SignerList::EMPTY,
        }
    }

    pub fn tables(&mut self) -> Tables<'_> {
        Tables {
            contacts: &mut self.contacts,
            clients: &mut self.clients,
            seen: &mut self.seen,
            tx: &mut self.tx,
            rx: &mut self.rx,
            inbox: &mut self.inbox,
            neighbours: &mut self.neighbours,
            regions: &mut self.regions,
            channels: &mut self.channels,
            sent: &mut self.sent,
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
    assert!(size_of::<Row<ContactEntry>>() <= 152);
    assert!(size_of::<Row<ClientEntry>>() <= 156);
    assert!(size_of::<Option<SeenRow>>() <= 16);
    assert!(size_of::<Row<TxRow>>() <= 328);
    assert!(size_of::<Row<RxRow>>() <= 304);
    assert!(size_of::<Row<InboxRow>>() <= 288);
    assert!(size_of::<Option<NeighbourRow>>() <= 44);
    assert!(size_of::<Option<RegionRow>>() <= 52);
    assert!(size_of::<Option<ChannelRow>>() <= 67);
    assert!(size_of::<SentRow>() <= 8);
    assert!(size_of::<CoreResources>() <= MAX_TABLE_BYTES);
};
