//! The node itself: events in, actions out.
//!
//! [`Core`] owns everything and decides who handles an event. The work is done by functions in
//! the modules of this crate, which get a [`Ctx`]. Which function is called when is written at
//! each of them.
//!
//! **Actions are limited.** One call has room for [`MAX_ACTIONS`] of them. So each function that
//! is called from here may push only as many as its description says: [`HOOK_ACTIONS`] if it says
//! nothing, [`MANY_ACTIONS`], [`FEW_ACTIONS`], or none. What it calls in other modules counts too,
//! except for [`reply`](crate::reply), which pushes none. Whoever has more to do keeps it in its state, and returns a
//! time that has passed from `next_deadline`. Then its `on_timer` is called soon, and does one
//! item each time.

use amigo_proto::{NodeType, PacketHash, PathRef, Position, PublicKey};
use amigo_radio::{Db, Dbm, Instant, RadioState};
use rand_chacha::ChaCha20Rng;

use crate::airtime::legal_limit;
use crate::change::{self, Config};
use crate::command::{self, Answered, CommandId, Reply, Style};
use crate::config::{BootState, NodeConfig};
use crate::event::{
    Action, Actions, Area, BoardState, Body, CommandReply, ContactMeta, Delivery, Event,
    FailReason, Outcome, PersistClass, PersistError, PowerState, RecordKey, RecordRef, SendRequest,
};
use crate::jobs::{self, Jobs};
use crate::limits::{CoreResources, MAX_ACTIONS};
use crate::region::Regions;
use crate::sched::{self, Outgoing, TxResult};
use crate::settings::Settings;
use crate::tables::{Channels, Clients, Contacts, Neighbours, Seen, Sent};
use crate::types::{
    AirtimeSnapshot, ChannelId, ChannelRow, ClientId, ContactEntry, ContactId, ContactRow,
    Counters, IdentityKeys, IdentitySlot, InboxRow, InboxState, Link, LocalOrigin, OldPath, Origin,
    PeerId, PersistOwner, PersistToken, RegionId, ReplyHandle, ReplySlot, ReplyText, RowStore,
    Rows, RxSlot, SendToken, ShortBytes, ShortStr, SignerList, SleepSnapshot, Status, TxSlot,
    TxToken,
};
use crate::{
    ack, advert, app, mailbox, neighbour, path, pipeline, roles, send, server, signer, trace, trial,
};

mod fill;
pub mod time;

pub use fill::LeftOut;
pub use time::{TimeRefused, TimeState};

// ---- How many actions ----

/// The most actions of a function that is called from here, unless it says something else.
pub const HOOK_ACTIONS: usize = 4;
/// The same for functions that are called beside others for one event.
pub const FEW_ACTIONS: usize = 2;
/// The same for functions that hand a command or message on to another module.
pub const MANY_ACTIONS: usize = 8;
/// Kept free for what follows after every event: the next transmission.
pub const PUMP_ACTIONS: usize = 2;
/// The most actions for one received packet, with all that the modules add.
pub const RECEIVE_ACTIONS: usize = MAX_ACTIONS - PUMP_ACTIONS;

// The longest rows of functions for one event. The pipeline adds two notes for the log.
const _: () = {
    // A text or request that `server` takes, or a request for `app`.
    assert!(MANY_ACTIONS + 2 <= RECEIVE_ACTIONS);
    // A text: `ack::on_text`, `app::on_text` and `ack::confirm`.
    assert!(2 * FEW_ACTIONS + HOOK_ACTIONS + 2 <= RECEIVE_ACTIONS);
    // A path with something else: `path::on_path`, then `ack::on_ack` or `send::on_response`.
    assert!(FEW_ACTIONS + HOOK_ACTIONS + 2 <= RECEIVE_ACTIONS);
    // An advert has one note more, about its signature, and a repeat one about what it repeats.
    assert!(HOOK_ACTIONS + 3 <= RECEIVE_ACTIONS);
    assert!(2 * FEW_ACTIONS + 3 <= RECEIVE_ACTIONS);
    // `server::on_text` and `signer::on_persisted`: `command::on_line`, `trial::on_confirm`, and
    // what they need themselves.
    assert!(HOOK_ACTIONS + 2 * FEW_ACTIONS <= MANY_ACTIONS);
    // A secret: `send::on_secret` for some packets, `on_secret` of `server` and `signer`.
    assert!((jobs::SECRETS_TOLD + 2) * FEW_ACTIONS <= RECEIVE_ACTIONS);
    // The end of a change, with what the modules add.
    assert!(change::CHANGE_ACTIONS + PUMP_ACTIONS <= MAX_ACTIONS);
    // The power: `roles`, `send` and `mailbox`, and the clock mark.
    assert!(3 * FEW_ACTIONS + 1 + PUMP_ACTIONS <= MAX_ACTIONS);
};

/// Calls a function of a module, and checks in debug builds that it keeps to its limit.
macro_rules! hook {
    ($ctx:ident, $most:expr, $module:ident :: $function:ident ( $($arg:expr),* $(,)? )) => {{
        let before = $ctx.out.room();
        let result = $module::$function($ctx, $($arg),*);
        #[cfg(test)]
        $crate::core::tests::called(
            concat!(stringify!($module), "::", stringify!($function)),
            $ctx.out,
            before.saturating_sub($most),
        );
        debug_assert!(
            before.saturating_sub($ctx.out.room()) <= $most,
            concat!(stringify!($module), "::", stringify!($function), " pushed too many actions"),
        );
        result
    }};
}
pub(crate) use hook;

// ---- What the functions of the modules get ----

/// Everything that a module may use, for one call.
///
/// Each part is a borrow of its own, so a module can read the settings while it changes a
/// contact.
pub struct Ctx<'c, 'r> {
    pub now: Instant,
    /// What the application fixes in code.
    pub node: &'c NodeConfig,
    pub time: &'c mut TimeState,
    pub rng: &'c mut ChaCha20Rng,
    /// Settings, identities, regions and channels. To change them, see [`change`].
    pub cfg: &'c mut Config<'r>,
    pub contacts: &'c mut Contacts<'r>,
    pub clients: &'c mut Clients<'r>,
    pub neighbours: &'c mut Neighbours<'r>,
    pub old_paths: &'c mut [Option<OldPath>],
    /// Only [`signer`] changes it.
    pub signers: &'c mut SignerList,
    /// Messages for the applications. A row is free again when the core is called after
    /// [`InboxState::Delivered`].
    pub inbox: &'c mut Rows<'r, InboxRow>,
    pub seen: &'c mut Seen<'r>,
    /// What we have encrypted, to recognise it if somebody sends it back.
    pub sent: &'c mut Sent<'r>,
    /// Outgoing packets.
    pub tx: &'c mut Outgoing<'r>,
    /// Received packets that wait, and slow work with keys.
    pub jobs: &'c mut Jobs<'r>,
    pub health: &'c mut Health,
    /// Set it together with [`RecordKey::ContactMeta`]. It is gone at the next call.
    pub fresh_contact: &'c mut Option<FreshContact>,
    replies: &'c mut Replies,
    numbers: &'c mut u32,
    pub out: &'c mut Actions,
    /// The state of each module. A module changes only its own.
    pub m: &'c mut ModuleStates,
}

impl Ctx<'_, '_> {
    /// A number that no token or identifier had before, apart from a wrap after 4 billion.
    pub const fn number(&mut self) -> u32 {
        *self.numbers = self.numbers.wrapping_add(1);
        *self.numbers
    }

    /// Asks for a save. The result comes to `on_persisted` of the owner.
    pub fn persist(
        &mut self,
        owner: PersistOwner,
        key: RecordKey,
        class: PersistClass,
    ) -> PersistToken {
        let token = PersistToken {
            owner,
            number: self.number(),
        };
        self.out.push(Action::Persist { token, key, class });
        token
    }

    pub fn changed(&mut self, area: Area) {
        self.out.push(Action::Changed(area));
    }

    /// How a send ended. The only way to say so, because a message that was held can be held again
    /// after a failure. One action.
    pub fn outcome(&mut self, token: SendToken, outcome: Outcome) {
        if hook!(self, 0, mailbox::on_outcome(token, outcome)) == Handled::No {
            self.out.push(Action::Outcome { token, outcome });
        }
    }

    /// The reply to a command that was [`Answered::Later`]. It goes back to where the command
    /// came from: to `on_command_done` of [`server`] or [`signer`], or out of the core.
    ///
    /// An empty reply also has to be given. Nothing is sent then.
    pub fn command_done(&mut self, id: CommandId, to: Origin, reply: &Reply, style: Style) {
        match to {
            Origin::Usb | Origin::Application => self.show(to, reply, style),
            Origin::StockAdmin { .. } => {
                hook!(self, FEW_ACTIONS, server::on_command_done(id, reply));
            }
            Origin::Signed { .. } => {
                hook!(self, FEW_ACTIONS, signer::on_command_done(id, reply));
            }
            Origin::TrialRevert => {}
        }
    }

    /// Stores the text for an action that names it. It can be read until the next call.
    /// `None` if [`REPLIES`] others are there already.
    pub fn store_reply(&mut self, to: Origin, reply: &Reply, style: Style) -> Option<ReplySlot> {
        let text = ReplyText {
            to,
            text: ShortStr::new(reply.as_str())?,
            framed: style.framed,
            more: style.more,
        };
        let mut rows = self.replies.rows();
        let free = (0..=u8::MAX)
            .zip(rows.values())
            .find_map(|(row, used)| used.is_none().then_some(row))?;
        rows.put(free, text)
    }

    fn show(&mut self, to: Origin, reply: &Reply, style: Style) {
        if reply.as_str().is_empty() && !style.more {
            return;
        }
        if let Some(slot) = self.store_reply(to, reply, style) {
            self.out.push(Action::CommandReply(slot));
        }
    }
}

/// Texts for [`Action::CommandReply`] and [`Question::SetSensor`](crate::event::Question) in one
/// call: one from the event and one from a timer.
pub const REPLIES: usize = 2;
type Replies = RowStore<ReplyText, REPLIES>;

/// How the node is, as far as it is no module's own.
#[derive(Clone, Debug)]
pub struct Health {
    pub radio: RadioState,
    pub power: PowerState,
    pub board: BoardState,
    /// See [`BootState::signers_lost`].
    pub signers_lost: bool,
    /// Of the packet received last.
    pub last_signal: Option<(Db, Dbm)>,
    pub counters: Counters,
}

/// What an advert says about a contact, until it is saved. See [`ContactMeta`].
#[derive(Clone, Debug)]
pub struct FreshContact {
    pub row: ContactRow,
    pub key: PublicKey,
    pub node_type: NodeType,
    pub name: ShortBytes<{ amigo_proto::MAX_ADVERT_DATA }>,
    pub position: Option<Position>,
}

/// Whether a function took something, so that nobody else gets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Handled {
    Yes,
    No,
}

/// Facts about a received packet.
#[derive(Clone, Copy, Debug)]
pub struct Rx<'a> {
    pub from: RxOrigin,
    /// The identity that it is for. `None` if it is for everybody.
    pub to: Option<IdentitySlot>,
    pub hash: PacketHash,
    pub flood: bool,
    /// The path that it has taken, if it is a flood. Else the hops that were left. Its hash size
    /// is also that of a direct packet without hops.
    pub path: PathRef<'a>,
    /// The region by which a flood came. [`RegionId::WILDCARD`] for none. `None` if the region is
    /// unknown or denied, and for every direct packet.
    pub region: Option<RegionId>,
    /// Region codes of 0 and 0: somebody passes on a contact.
    pub share: bool,
    /// 0 for a packet from our own other identity, like the next one.
    pub snr: Db,
    pub rssi: Dbm,
    /// The whole packet, to keep it for a job.
    pub frame: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxOrigin {
    Air(Link),
    /// Our own other identity. It was never on air.
    Internal,
}

/// Who sent a packet that one of our keys opened. One key can be several of these at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    pub key: PublicKey,
    /// Only for a packet to the endpoint, which alone has contacts.
    pub contact: Option<ContactId>,
    /// A client of the identity that the packet is for.
    pub client: Option<ClientId>,
    /// This other identity of our own node.
    pub own: Option<IdentitySlot>,
}

impl Peer {
    pub fn ids(&self) -> impl Iterator<Item = PeerId> {
        let contact = self.contact.map(PeerId::Contact);
        let client = self.client.map(PeerId::Client);
        let own = self.own.map(PeerId::Own);
        [own, contact, client].into_iter().flatten()
    }

    /// Whether a packet to `id` went to this node.
    pub fn is(&self, id: PeerId) -> bool {
        self.ids().any(|own| own == id)
    }
}

// ---- The modules ----

/// What the core asks of each module.
struct Module {
    next_deadline: fn(&ModuleStates, &Outgoing<'_>) -> Option<Instant>,
    on_timer: fn(&mut Ctx<'_, '_>),
    on_settings: fn(&mut Ctx<'_, '_>, Area),
}

macro_rules! modules {
    ($($module:ident $(with $tx:ident)?),+ $(,)?) => {
        /// The state that each module keeps.
        #[derive(Debug)]
        pub struct ModuleStates {
            $(pub $module: $module::State,)+
        }

        impl ModuleStates {
            fn new(boot: &BootState, now: Instant) -> Self {
                Self { $($module: $module::State::new(boot, now),)+ }
            }
        }

        const MODULES: &[Module] = &[$(Module {
            next_deadline: |m, _tx| modules!(@deadline $module m _tx $($tx)?),
            on_timer: |ctx| hook!(ctx, HOOK_ACTIONS, $module::on_timer()),
            on_settings: |ctx, area| hook!(ctx, 0, $module::on_settings(area)),
        },)+];
    };
    (@deadline $module:ident $m:ident $all:ident) => { $module::next_deadline(&$m.$module) };
    (@deadline $module:ident $m:ident $all:ident $tx:ident) => {
        $module::next_deadline(&$m.$module, $all)
    };
}

modules! {
    send with tx, ack, path, advert, neighbour, trace, server, app, signer, command, roles,
    mailbox, trial,
}

/// Tells every module that something else is in use now.
pub(crate) fn settings_changed(ctx: &mut Ctx<'_, '_>, area: Area) {
    for module in MODULES {
        (module.on_settings)(ctx, area);
    }
}

// ---- The core ----

/// The logic of a node.
///
/// Call [`handle`](Self::handle) for every event, [`work`](Self::work) when nothing else is to
/// do, and `handle` with [`Event::Tick`] when [`next_deadline`](Self::next_deadline) has passed.
/// Carry out all actions of one call before the next one: what their slots name can be read until
/// then.
pub struct Core<'r> {
    now: Instant,
    node: NodeConfig,
    time: TimeState,
    rng: ChaCha20Rng,
    cfg: Config<'r>,
    contacts: Contacts<'r>,
    clients: Clients<'r>,
    neighbours: Neighbours<'r>,
    old_paths: &'r mut [Option<OldPath>],
    signers: &'r mut SignerList,
    inbox: Rows<'r, InboxRow>,
    seen: Seen<'r>,
    sent: Sent<'r>,
    tx: Outgoing<'r>,
    jobs: Jobs<'r>,
    health: Health,
    fresh_contact: Option<FreshContact>,
    replies: Replies,
    numbers: u32,
    modules: ModuleStates,
    left_out: LeftOut,
    /// The module whose timer is looked at first in the next call, so that a busy one cannot use
    /// up the room of the others.
    first: usize,
}

impl<'r> Core<'r> {
    /// Put what storage has into the tables before, with
    /// [`restore`](CoreResources::restore). The contacts, channels and signers of
    /// [`NodeConfig`] are added here, after those, so that none is there twice and a signer keeps
    /// its last number. See [`left_out`](Self::left_out) for those without room.
    ///
    /// `rng` must be seeded with real noise, unless [`BootState::random`] says otherwise.
    pub fn new<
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
    >(
        resources: &'r mut CoreResources<
            CONTACTS,
            CLIENTS,
            SEEN,
            TX,
            RX,
            INBOX,
            NEIGHBOURS,
            REGIONS,
            CHANNELS,
            SENT,
        >,
        mut boot: BootState,
        rng: ChaCha20Rng,
        now: Instant,
    ) -> Self {
        let tables = resources.tables();
        let sleep = boot.sleep.as_ref();
        let time = TimeState::new(
            boot.time,
            boot.clock_mark,
            sleep.map(|sleep| sleep.last_timestamp),
            boot.config.build_time,
            now,
        );
        let mut contacts = Contacts::new(tables.contacts);
        let mut left_out = LeftOut {
            contacts: fill::contacts(&mut contacts, boot.config.contacts),
            signers: fill::signers(tables.signers, boot.config.signers, time.steady(now)),
            channels: 0,
        };
        if !roles::is_allowed(&boot.settings.rules) {
            let [_, relay] = &mut boot.keys;
            *relay = None;
        }
        let channels = boot.config.channels;
        Self {
            now,
            time,
            rng,
            contacts,
            clients: Clients::new(tables.clients),
            neighbours: Neighbours::new(tables.neighbours),
            old_paths: tables.old_paths,
            signers: tables.signers,
            inbox: tables.inbox,
            seen: Seen::new(tables.seen, sleep.map_or(&[], |sleep| &sleep.seen)),
            sent: Sent::new(tables.sent),
            tx: Outgoing::new(tables.tx, &boot, now),
            jobs: Jobs::new(tables.rx),
            health: Health {
                radio: boot.radio,
                power: PowerState::Normal,
                board: BoardState::default(),
                signers_lost: boot.signers_lost,
                last_signal: None,
                counters: Counters::default(),
            },
            fresh_contact: None,
            replies: Replies::new(),
            numbers: 0,
            modules: ModuleStates::new(&boot, now),
            first: 0,
            node: boot.config,
            cfg: Config::new(boot, tables.regions, tables.region_meta, {
                let mut rows = Channels::new(tables.channels);
                left_out.channels = fill::channels(&mut rows, channels);
                rows
            }),
            left_out,
        }
    }

    /// Tells the core what has happened. `out` must be empty: clear it after each call.
    pub fn handle(&mut self, now: Instant, event: Event<'_>, out: &mut Actions) {
        let first = self.first;
        let ctx = &mut self.begin(now, out);
        on_event(ctx, event);
        let first = run_timers(ctx, first);
        hook!(ctx, PUMP_ACTIONS, sched::pump());
        self.first = first;
    }

    /// Does one piece of slow work, if there is any: at most one public-key operation, which can
    /// take 66 ms on the chip. False if there was nothing to do. `out` must be empty.
    pub fn work(&mut self, now: Instant, out: &mut Actions) -> bool {
        let ctx = &mut self.begin(now, out);
        let worked = hook!(ctx, RECEIVE_ACTIONS, jobs::run());
        if worked {
            hook!(ctx, PUMP_ACTIONS, sched::pump());
        }
        worked
    }

    /// When to call [`handle`](Self::handle) with [`Event::Tick`], if nothing happens before. If
    /// this has passed already, do it at once: there was more to do than fits in one call.
    pub fn next_deadline(&self) -> Option<Instant> {
        let of_modules = MODULES
            .iter()
            .map(|module| (module.next_deadline)(&self.modules, &self.tx));
        of_modules
            .chain([
                self.tx.next_deadline(),
                self.jobs.next_deadline(),
                self.time.next_deadline(),
                self.cfg.is_due().then_some(self.now),
            ])
            .flatten()
            .min()
    }

    fn begin<'c>(&'c mut self, now: Instant, out: &'c mut Actions) -> Ctx<'c, 'r> {
        debug_assert!(
            out.room() == MAX_ACTIONS,
            "the last actions are still there"
        );
        self.now = self.now.max(now);
        self.fresh_contact = None;
        for row in 0..=u8::MAX {
            let mut replies = self.replies.rows();
            if let Some(read) = replies.slot(row) {
                replies.take(read);
            }
            let read = self.inbox.slot(row).filter(|slot| {
                let message = self.inbox.get(*slot);
                message.is_some_and(|message| message.state == InboxState::Delivered)
            });
            if let Some(read) = read {
                self.inbox.take(read);
            }
        }
        Ctx {
            now: self.now,
            node: &self.node,
            time: &mut self.time,
            rng: &mut self.rng,
            cfg: &mut self.cfg,
            contacts: &mut self.contacts,
            clients: &mut self.clients,
            neighbours: &mut self.neighbours,
            old_paths: self.old_paths,
            signers: self.signers,
            inbox: &mut self.inbox,
            seen: &mut self.seen,
            sent: &mut self.sent,
            tx: &mut self.tx,
            jobs: &mut self.jobs,
            health: &mut self.health,
            fresh_contact: &mut self.fresh_contact,
            replies: &mut self.replies,
            numbers: &mut self.numbers,
            out,
            m: &mut self.modules,
        }
    }

    // ---- What the slots of an action name ----

    /// The packet of an [`Action::Transmit`]. Empty for an outdated slot, like the next three.
    pub fn frame(&self, slot: TxSlot) -> &[u8] {
        let row = self.tx.rows.get(slot);
        row.map_or(&[], |row| row.bytes.as_slice())
    }

    /// The message of an [`Action::Deliver`] or an [`Outcome::Replied`].
    pub fn delivery(&self, slot: RxSlot) -> Delivery<'_> {
        self.inbox.get(slot).map_or(Delivery::EMPTY, |row| {
            app::delivery(row, &self.cfg, &self.contacts, &self.clients)
        })
    }

    /// The tag of the request, response, trace or search that this message belongs to, or 0.
    pub fn delivery_tag(&self, slot: RxSlot) -> u32 {
        self.inbox.get(slot).map_or(0, |row| row.tag)
    }

    /// The text of an [`Action::CommandReply`].
    pub fn reply(&self, slot: ReplySlot) -> CommandReply<'_> {
        let text = self.replies.get(slot);
        text.map_or(CommandReply::EMPTY, ReplyText::as_reply)
    }

    /// What to save for an [`Action::Persist`]. During a change, it is the new value.
    pub fn record(&self, key: RecordKey) -> RecordRef<'_> {
        match key {
            RecordKey::Identity(_)
            | RecordKey::Settings
            | RecordKey::Access
            | RecordKey::Regions
            | RecordKey::Channels => self.cfg.record(key),
            RecordKey::Signers => {
                RecordRef::Signers(signer::to_save(&self.modules.signer, self.signers))
            }
            RecordKey::ClockMark => RecordRef::ClockMark(self.time.mark()),
            RecordKey::Client(row) => {
                let client = self.clients.in_row(row);
                RecordRef::Client(client.and_then(|id| self.clients.get(id)))
            }
            RecordKey::Replay => RecordRef::Replay(self.clients.values()),
            RecordKey::Contact(row) => RecordRef::Contact(self.contact(row).map(|(_, row)| row)),
            RecordKey::ContactMeta(row) => {
                let fresh = self.fresh_contact.as_ref().filter(|fresh| fresh.row == row);
                RecordRef::ContactMeta(fresh.map(|fresh| ContactMeta {
                    key: fresh.key,
                    node_type: fresh.node_type,
                    name: fresh.name.as_slice(),
                    position: fresh.position,
                }))
            }
        }
    }

    // ---- State for reading ----

    /// The key that others know an identity by. `None` if there is no such identity.
    pub fn public_key(&self, slot: IdentitySlot) -> Option<&PublicKey> {
        self.cfg.ids().get(slot).map(IdentityKeys::public)
    }

    /// The region table in use. A change that is still being saved is not in it.
    pub const fn regions(&self) -> Regions<'_> {
        self.cfg.regions()
    }

    /// Operations with public keys since the start: tens of milliseconds each on the chip. Wraps
    /// around.
    pub const fn key_operations(&self) -> u32 {
        self.jobs.operations()
    }

    /// For each table with a fixed size, its name, the rows in use, and all of them.
    pub fn tables(&self) -> [(&'static str, usize, usize); 6] {
        fn used<T>(name: &'static str, rows: &[Option<T>]) -> (&'static str, usize, usize) {
            (name, rows.iter().flatten().count(), rows.len())
        }
        [
            used("outgoing", self.tx.rows.values()),
            used("held", self.jobs.held.values()),
            used("inbox", self.inbox.values()),
            used("contacts", self.contacts.values()),
            used("clients", self.clients.values()),
            used("channels", self.cfg.channels().values()),
        ]
    }

    pub fn status(&self) -> Status {
        let settings = self.cfg.settings();
        let radio = self.cfg.radio();
        Status {
            radio: self.health.radio,
            power: self.health.power,
            relay: roles::relay_mode(&self.modules.roles, settings),
            time: (self.time.calendar(self.now), self.time.source()),
            legal_limit: radio.frequency.and_then(|frequency| {
                legal_limit(settings.legal_limit, frequency, radio.lora.bandwidth)
            }),
            trials: trial::snapshot(&self.modules.trial, self.now),
            queue: self.tx.queued(),
            signers_lost: self.health.signers_lost,
            random: self.cfg.has_random(),
            counters: self.health.counters,
        }
    }

    /// How much of [`NodeConfig`] found no room in the tables. Anything but 0 is a mistake in the
    /// application, and belongs in the log.
    pub const fn left_out(&self) -> LeftOut {
        self.left_out
    }

    /// Those in use. A change that is still being saved is not in them.
    pub const fn settings(&self) -> &Settings {
        self.cfg.settings()
    }

    /// What the application fixed in code.
    pub const fn node(&self) -> &NodeConfig {
        &self.node
    }

    pub fn contact(&self, row: ContactRow) -> Option<(ContactId, &ContactEntry)> {
        let id = self.contacts.in_row(row)?;
        Some((id, self.contacts.get(id)?))
    }

    pub fn channel(&self, row: ChannelId) -> Option<&ChannelRow> {
        self.cfg.channels().get(row)
    }

    /// By its whole name, with or without `#`.
    pub fn region(&self, name: &str) -> Option<RegionId> {
        self.cfg.regions().find(name)
    }

    /// Whether an answer to this request would still be sent.
    pub fn awaits_reply(&self, to: ReplyHandle) -> bool {
        app::awaits_reply(&self.modules.app, to)
    }

    /// Writes down what must survive a sleep or a restart.
    pub fn snapshot(&self, now: Instant, sleep: &mut SleepSnapshot, airtime: &mut AirtimeSnapshot) {
        self.tx.snapshot(now, sleep, airtime);
        self.seen.save(&mut sleep.seen);
        sleep.adverts = advert::timers(&self.modules.advert, now);
        sleep.trials = trial::snapshot(&self.modules.trial, now);
        sleep.last_timestamp = self.time.last_unique();
    }
}

/// Calls the timer of each module that is due, as long as there is room. Returns the module to
/// begin with the next time.
fn run_timers(ctx: &mut Ctx<'_, '_>, first: usize) -> usize {
    // First, so that a `Tick` always has room for it.
    if ctx.out.room() >= RECEIVE_ACTIONS + PUMP_ACTIONS
        && let Some(held) = ctx.jobs.next_due(ctx.now)
    {
        hook!(ctx, RECEIVE_ACTIONS, pipeline::resume(held));
    }
    if ctx.cfg.is_due() && ctx.out.room() >= change::ANNOUNCE_ACTIONS + PUMP_ACTIONS {
        hook!(ctx, change::ANNOUNCE_ACTIONS, change::announce());
    }
    if ctx.out.room() > PUMP_ACTIONS {
        hook!(ctx, 1, time::on_timer());
    }
    let dropped = ctx.tx.next_deadline().is_some_and(|due| due <= ctx.now);
    #[cfg(test)]
    let dropped = dropped || tests::all_due();
    if dropped && ctx.out.room() > HOOK_ACTIONS + PUMP_ACTIONS {
        hook!(ctx, HOOK_ACTIONS + 1, sched::on_timer());
    }
    for step in 0..MODULES.len() {
        let at = (first + step) % MODULES.len();
        if ctx.out.room() < HOOK_ACTIONS + PUMP_ACTIONS {
            return at;
        }
        let Some(module) = MODULES.get(at) else {
            break;
        };
        let due = (module.next_deadline)(ctx.m, ctx.tx).is_some_and(|due| due <= ctx.now);
        #[cfg(test)]
        let due = due || tests::all_due();
        if due {
            (module.on_timer)(ctx);
        }
    }
    first
}

fn on_event(ctx: &mut Ctx<'_, '_>, event: Event<'_>) {
    match event {
        Event::Received {
            link,
            bytes,
            snr,
            rssi,
            airtime,
        } => {
            ctx.health.last_signal = Some((snr, rssi));
            let signal = (snr, rssi);
            hook!(
                ctx,
                RECEIVE_ACTIONS,
                pipeline::admit(link, bytes, signal, airtime)
            );
        }
        Event::Damaged { link, airtime } => {
            hook!(ctx, FEW_ACTIONS, pipeline::on_damaged(link, airtime));
        }
        Event::TxDone(token) => on_tx_result(ctx, token, TxResult::Done),
        Event::TxFailed(token) => on_tx_result(ctx, token, TxResult::Failed),
        Event::ChannelBusy(token) => hook!(ctx, 0, sched::on_busy(token)),
        Event::Send(request) => on_send(ctx, &request),
        Event::Cancel(token) => {
            if hook!(ctx, FEW_ACTIONS, mailbox::on_cancel(token)) == Handled::No {
                hook!(ctx, FEW_ACTIONS, send::on_cancel(token));
            }
        }
        Event::Reply(reply) => hook!(ctx, HOOK_ACTIONS, app::on_reply(&reply)),
        Event::Command { from, line } => on_command(ctx, from, line),
        Event::CommandMore(from) => hook!(ctx, HOOK_ACTIONS, command::on_more(from)),
        Event::PortRoom {
            port,
            room,
            signed_only,
        } => hook!(ctx, 0, app::on_port_room(port, room, signed_only)),
        Event::TextListeners(any) => hook!(ctx, 0, app::on_text_listeners(any)),
        Event::Telemetry(update) => hook!(ctx, FEW_ACTIONS, server::on_telemetry(&update)),
        Event::Board(state) => ctx.health.board = state,
        Event::Edit { token, edit } => hook!(ctx, 1, change::on_edit(token, edit)),
        Event::Answer { question, text } => {
            hook!(ctx, HOOK_ACTIONS, command::on_answer(question, text));
        }
        Event::TimeSet { time, source } => hook!(ctx, 1, time::on_time_set(time, source)),
        Event::Persisted { token, result } => on_persisted(ctx, token, result),
        Event::RadioState(state) => {
            ctx.health.radio = state;
            hook!(ctx, HOOK_ACTIONS, send::on_radio_state(state));
            ctx.changed(Area::Radio);
        }
        Event::Power(state) => on_power(ctx, state),
        Event::ImageConfirmed => ctx.cfg.confirm_image(),
        Event::Tick => {}
    }
}

fn on_tx_result(ctx: &mut Ctx<'_, '_>, token: TxToken, result: TxResult) {
    // The result for its owner, and two notes for the log.
    hook!(ctx, HOOK_ACTIONS + 2, sched::on_result(token, result));
}

fn on_send(ctx: &mut Ctx<'_, '_>, request: &SendRequest<'_>) {
    if !ctx.cfg.has_random() {
        // Others could guess what makes its packets secret and unique.
        ctx.outcome(request.token, Outcome::Failed(FailReason::NoRandom));
        return;
    }
    match request.body {
        Body::Advert => hook!(ctx, HOOK_ACTIONS, advert::on_send(request)),
        Body::Discover { .. } => hook!(ctx, HOOK_ACTIONS, neighbour::on_send(request)),
        Body::Trace { .. } => hook!(ctx, HOOK_ACTIONS, trace::on_send(request)),
        _ => {
            if hook!(ctx, FEW_ACTIONS, mailbox::offer(request)) == Handled::No {
                hook!(ctx, HOOK_ACTIONS, send::on_send(request));
            }
        }
    }
}

fn on_command(ctx: &mut Ctx<'_, '_>, from: LocalOrigin, line: &str) {
    let mut reply = Reply::new("");
    let origin = from.into();
    let answered = hook!(
        ctx,
        HOOK_ACTIONS,
        command::on_line(origin, None, line, &mut reply)
    );
    if let Answered::Now(style) = answered {
        ctx.show(origin, &reply, style);
    }
}

fn on_persisted(ctx: &mut Ctx<'_, '_>, token: PersistToken, result: Result<(), PersistError>) {
    match token.owner {
        PersistOwner::Core => hook!(ctx, 1, time::on_persisted(token, result)),
        PersistOwner::Change => {
            hook!(
                ctx,
                change::CHANGE_ACTIONS,
                change::on_persisted(token, result)
            );
        }
        PersistOwner::Contacts => {
            hook!(ctx, HOOK_ACTIONS, advert::on_persisted(token, result));
        }
        PersistOwner::Signer => hook!(ctx, MANY_ACTIONS, signer::on_persisted(token, result)),
        PersistOwner::Server => hook!(ctx, HOOK_ACTIONS, server::on_persisted(token, result)),
        PersistOwner::Command => {
            hook!(ctx, HOOK_ACTIONS, command::on_persisted(token, result));
        }
        PersistOwner::Trial => hook!(ctx, HOOK_ACTIONS, trial::on_persisted(token, result)),
    }
}

fn on_power(ctx: &mut Ctx<'_, '_>, state: PowerState) {
    ctx.health.power = match state {
        PowerState::Woke { .. } => PowerState::Normal,
        state => state,
    };
    match state {
        PowerState::Woke { slept: Some(slept) } => {
            ctx.tx.on_woke(slept, ctx.now);
            ctx.m.advert.on_woke(slept);
        }
        // Waking then needs no save before the first packet.
        PowerState::PrepareSleep { wake_after } => hook!(ctx, 1, time::reserve(wake_after)),
        _ => {}
    }
    hook!(ctx, FEW_ACTIONS, roles::on_power(state));
    hook!(ctx, FEW_ACTIONS, send::on_power(state));
    hook!(ctx, FEW_ACTIONS, mailbox::on_power(state));
}

#[cfg(test)]
pub(crate) mod tests;
