//! Adverts, ours and those of others.
//!
//! Each identity has two timers, one for each [`Scope`]. What is due, or was asked for, waits here
//! and is made only when it can be sent, so its timestamp is fresh.

use amigo_proto::{
    Advert, AdvertData, Buf, MAX_ADVERT_DATA, NodeType, Packet, PayloadType, Position, PublicKey,
    Signature, hash_input,
};
use amigo_radio::{Duration, Instant};
use sha2::{Digest, Sha256};

use crate::config::{BootState, EndpointKind, StartKind};
use crate::core::{Ctx, FreshContact, Rx, hook};
use crate::event::{
    Action, Area, Destination, FailReason, Note, Outcome, PersistClass, PersistError, RecordKey,
    RouteChoice, SendRequest,
};
use crate::jobs::{Signed, ToSign};
use crate::neighbour::{self, Found};
use crate::sched::TxResult;
use crate::settings::{AdvertPosition, AutoAdd, RelayMode, Settings};
use crate::tables::Full;
use crate::types::{
    AdvertTimers, ContactEntry, ContactId, ContactRow, EpochSecs, IdentitySlot, MetaDigest,
    PersistOwner, PersistToken, RegionChoice, ShortBytes, TxExpects, TxOwner, TxRow, TxSlot,
    TxState, Uptime,
};
use crate::{mailbox, reply, roles, send, server};

/// Before the first advert after a start (`simple_repeater/main.cpp:114`).
const START_DELAY: Duration = Duration::from_secs(16);
/// Before another try, if there was no room or no time yet.
const RETRY: Duration = Duration::from_secs(1);
/// The same while the node has no key or no frequency, which can take for ever.
const SLOW_RETRY: Duration = START_DELAY;
/// Names that are being saved at once.
const SAVING: usize = 8;

/// Whether the signature of an advert is worth checking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Precheck {
    Verify,
    /// We would neither learn from it nor relay it.
    Skip,
}

/// How far an advert goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    ZeroHop,
    Flood,
}

/// What this module keeps.
#[derive(Debug)]
pub struct State {
    /// By [`IdentitySlot`]: endpoint, relay.
    timers: [Timers; 2],
    /// The numbers of the saves of names, and whose they are.
    saving: [Option<(u32, ContactId)>; SAVING],
}

/// Of one identity.
#[derive(Clone, Copy, Debug)]
struct Timers {
    local: Timer,
    flood: Timer,
}

#[derive(Clone, Copy, Debug, Default)]
struct Timer {
    /// `None` if it is off.
    every: Option<Duration>,
    next: Option<Instant>,
    /// An advert that is to be sent then.
    wanted: Option<Instant>,
}

impl State {
    pub fn new(boot: &BootState, now: Instant) -> Self {
        let woke = boot.start == StartKind::Wake;
        let left = boot.sleep.as_ref().filter(|_| woke);
        let [endpoint, relay] = left.map_or([AdvertTimers::default(); 2], |sleep| sleep.adverts);
        let settings = &boot.settings;
        let relays = boot.config.profile.has_relay() && settings.relay != RelayMode::Disabled;
        let sensor = boot.config.profile.endpoint() == Some(EndpointKind::Sensor);
        let timers = |slot, in_use, announces: bool, left: AdvertTimers| {
            let (local, flood) = intervals(settings, slot, in_use);
            let mut timers = Timers {
                local: Timer::new(local, left.local, now),
                flood: Timer::new(flood, left.flood, now),
            };
            if announces && !woke {
                timers.local.want(now + START_DELAY);
            }
            timers
        };
        let has_endpoint = boot.config.profile.endpoint().is_some();
        Self {
            timers: [
                timers(IdentitySlot::Endpoint, has_endpoint, sensor, endpoint),
                timers(IdentitySlot::Relay, relays, relays, relay),
            ],
            saving: [None; SAVING],
        }
    }

    /// Time has passed that no [`Instant`] shows, in a sleep.
    pub fn on_woke(&mut self, slept: Duration) {
        for timers in &mut self.timers {
            for timer in [&mut timers.local, &mut timers.flood] {
                timer.next = timer.next.map(|next| next - slept);
            }
        }
    }

    const fn timer_mut(&mut self, slot: IdentitySlot, scope: Scope) -> &mut Timer {
        let [endpoint, relay] = &mut self.timers;
        let timers = match slot {
            IdentitySlot::Endpoint => endpoint,
            IdentitySlot::Relay => relay,
        };
        match scope {
            Scope::ZeroHop => &mut timers.local,
            Scope::Flood => &mut timers.flood,
        }
    }
}

impl Timers {
    /// A flooded advert restarts both, so that the two do not come together
    /// (`simple_repeater/MyMesh.cpp:1432-1444`).
    fn ring(&mut self, now: Instant) {
        if self.flood.is_due(now) {
            self.flood.want(now);
            self.flood.restart(now);
            self.local.restart(now);
        } else if self.local.is_due(now) {
            self.local.want(now);
            self.local.restart(now);
        }
    }
}

impl Timer {
    /// `left` is what was left of it before a sleep.
    fn new(every: Option<Duration>, left: Option<Duration>, now: Instant) -> Self {
        let next = every.map(|every| now + left.unwrap_or(every).min(every));
        Self {
            every,
            next,
            wanted: None,
        }
    }

    fn is_due(&self, now: Instant) -> bool {
        self.next.is_some_and(|next| next <= now)
    }

    fn restart(&mut self, now: Instant) {
        self.next = self.every.map(|every| now + every);
    }

    /// One that is wanted already stays, or comes earlier.
    fn want(&mut self, at: Instant) {
        self.wanted = Some(self.wanted.map_or(at, |wanted| wanted.min(at)));
    }
}

/// Of the local and the flooded advert.
fn intervals(
    settings: &Settings,
    slot: IdentitySlot,
    in_use: bool,
) -> (Option<Duration>, Option<Duration>) {
    let identity = settings.identity(slot);
    let every = |count: u8, seconds: u64| {
        (in_use && count != 0).then(|| Duration::from_secs(u64::from(count) * seconds))
    };
    (
        every(identity.advert_interval, 60),
        every(identity.flood_advert_interval, 60 * 60),
    )
}

/// What an identity is for others. `None` if the node does not have it or does not use it.
pub(crate) fn role(ctx: &Ctx<'_, '_>, slot: IdentitySlot) -> Option<NodeType> {
    let profile = ctx.node.profile;
    match slot {
        IdentitySlot::Endpoint => profile.endpoint().map(|kind| match kind {
            EndpointKind::Chat => NodeType::CHAT,
            EndpointKind::Sensor => NodeType::SENSOR,
        }),
        IdentitySlot::Relay => {
            let mode = roles::relay_mode(&ctx.m.roles, ctx.cfg.settings());
            (profile.has_relay() && mode != RelayMode::Disabled).then_some(NodeType::REPEATER)
        }
    }
}

/// The key of an identity that may send, or why it may not.
pub(crate) fn sender(
    ctx: &Ctx<'_, '_>,
    slot: IdentitySlot,
) -> Result<(NodeType, PublicKey), FailReason> {
    let role = role(ctx, slot).ok_or(FailReason::NotAllowed)?;
    let keys = ctx.cfg.ids().get(slot).ok_or(FailReason::NoKey)?;
    if !ctx.cfg.has_random() {
        return Err(FailReason::NoRandom);
    }
    if ctx.cfg.radio().frequency.is_none() {
        return Err(FailReason::NoFrequency);
    }
    Ok((role, *keys.public()))
}

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(state: &State) -> Option<Instant> {
    let timers = state.timers.iter().flat_map(|one| [&one.local, &one.flood]);
    timers
        .flat_map(|timer| [timer.next, timer.wanted])
        .flatten()
        .min()
}

/// Does one thing that is due.
pub fn on_timer(ctx: &mut Ctx<'_, '_>) {
    let now = ctx.now;
    let state = &mut ctx.m.advert;
    for timers in &mut state.timers {
        timers.ring(now);
    }
    let all = IdentitySlot::ALL
        .into_iter()
        .flat_map(|slot| [(slot, Scope::ZeroHop), (slot, Scope::Flood)]);
    for (from, scope) in all {
        let timer = state.timer_mut(from, scope);
        if timer.wanted.is_none_or(|wanted| wanted > now) {
            continue;
        }
        timer.wanted = None;
        if is_waiting(ctx, from, scope) {
            return;
        }
        let again = match announce(ctx, from, scope, RegionChoice::Default, None) {
            Err(FailReason::QueueFull | FailReason::TimeUnknown) => RETRY,
            Err(FailReason::NoKey | FailReason::NoFrequency | FailReason::NoRandom) => SLOW_RETRY,
            Ok(_) | Err(_) => return,
        };
        ctx.m.advert.timer_mut(from, scope).want(now + again);
        return;
    }
}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(ctx: &mut Ctx<'_, '_>, _area: Area) {
    for slot in IdentitySlot::ALL {
        let in_use = role(ctx, slot).is_some();
        let (local, flood) = intervals(ctx.cfg.settings(), slot, in_use);
        for (scope, every) in [(Scope::ZeroHop, local), (Scope::Flood, flood)] {
            let timer = ctx.m.advert.timer_mut(slot, scope);
            if timer.every != every {
                timer.every = every;
                timer.restart(ctx.now);
            }
        }
    }
}

// ---- Adverts from others ----

/// Before an advert takes a job.
pub fn precheck(ctx: &Ctx<'_, '_>, rx: &Rx<'_>, advert: &Advert<'_>) -> Precheck {
    let data = advert.data();
    let relays = role(ctx, IdentitySlot::Relay).is_some();
    let relaying = relays && roles::relay_mode(&ctx.m.roles, ctx.cfg.settings()) == RelayMode::On;
    let is_repeater = data.is_some_and(|data| data.node_type == NodeType::REPEATER);
    let is_neighbour = relays && is_repeater && hops(rx) == 0 && !rx.share;
    let has_news = role(ctx, IdentitySlot::Endpoint).is_some()
        && match ctx.contacts.find(&advert.key) {
            Some(id) => {
                let known = ctx.contacts.get(id);
                known.is_some_and(|known| known.last_advert < EpochSecs(advert.timestamp))
            }
            None => data.is_some_and(|data| !data.name.is_empty()),
        };
    if relaying || is_neighbour || has_news {
        Precheck::Verify
    } else {
        Precheck::Skip
    }
}

/// An advert with a valid signature, before it is relayed. This is also where neighbours are
/// learned.
pub fn on_advert(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, advert: &Advert<'_>) {
    if role(ctx, IdentitySlot::Relay).is_some()
        && ctx
            .neighbours
            .heard_advert(advert, hops(rx), rx.share, rx.snr, ctx.now)
    {
        ctx.changed(Area::Neighbours);
    }
    if role(ctx, IdentitySlot::Endpoint).is_some() {
        learn(ctx, rx, advert);
    }
}

fn hops(rx: &Rx<'_>) -> usize {
    if rx.flood { rx.path.count() } else { 0 }
}

/// For the contacts (`BaseChatMesh.cpp:123-203`).
fn learn(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, advert: &Advert<'_>) {
    let Some(data) = advert.data().filter(|data| !data.name.is_empty()) else {
        return;
    };
    let now = ctx.time.steady(ctx.now);
    let sent = EpochSecs(advert.timestamp);
    if let Some(id) = ctx.contacts.find(&advert.key) {
        if ctx.contacts.accept_advert(id, sent, now) {
            hook!(ctx, 0, mailbox::on_heard(&advert.key));
            save(ctx, id, &data);
        }
        return;
    }
    if is_wanted(&ctx.cfg.settings().auto_add, data.node_type, hops(rx)) {
        let contact = ContactEntry {
            last_advert: sent,
            ..ContactEntry::new(advert.key, data.node_type, now)
        };
        match ctx.contacts.insert(contact) {
            Ok(placed) => {
                hook!(ctx, 0, mailbox::on_heard(&advert.key));
                save(ctx, placed.slot(), &data);
                return;
            }
            Err(Full) => ctx.out.push(Action::Note(Note::ContactsFull)),
        }
    }
    let found = Found {
        identity: IdentitySlot::Endpoint,
        node_type: data.node_type,
        key: advert.key,
        name: data.name,
        position: data.position,
        their_snr: None,
        sent_at: Some(sent),
        tag: 0,
    };
    neighbour::report(ctx, rx, &found);
}

/// Types that we do not know are not wanted (`companion_radio/MyMesh.cpp:309-333`).
fn is_wanted(auto_add: &AutoAdd, node_type: NodeType, hops: usize) -> bool {
    let wanted = match node_type {
        NodeType::CHAT => auto_add.chat,
        NodeType::REPEATER => auto_add.repeater,
        NodeType::ROOM => auto_add.room,
        NodeType::SENSOR => auto_add.sensor,
        _ => false,
    };
    wanted && (auto_add.max_hops == 0 || hops < usize::from(auto_add.max_hops))
}

/// Saves a contact that was heard, and its name, type and position if they differ. Three actions
/// at most.
fn save(ctx: &mut Ctx<'_, '_>, id: ContactId, data: &AdvertData<'_>) {
    let Some(contact) = ctx.contacts.get_mut(id) else {
        return;
    };
    let meta = digest(data, contact.meta);
    let is_new = contact.meta != meta;
    contact.meta = meta;
    contact.node_type = data.node_type;
    let key = contact.key;
    let row = ContactRow(id.index());
    ctx.persist(
        PersistOwner::Contacts,
        RecordKey::Contact(row),
        PersistClass::Lazy,
    );
    if !is_new {
        return;
    }
    let Some(name) = ShortBytes::new(data.name) else {
        return;
    };
    *ctx.fresh_contact = Some(FreshContact {
        row,
        key,
        node_type: data.node_type,
        name,
        position: data.position,
    });
    let token = ctx.persist(
        PersistOwner::Contacts,
        RecordKey::ContactMeta(row),
        PersistClass::Lazy,
    );
    let free = ctx.m.advert.saving.iter_mut().find(|save| save.is_none());
    match free {
        Some(free) => *free = Some((token.number, id)),
        // Nobody would notice a failure, so the next advert is saved in any case.
        None => forget_meta(ctx, id),
    }
    ctx.changed(Area::Contacts);
}

fn forget_meta(ctx: &mut Ctx<'_, '_>, id: ContactId) {
    if let Some(contact) = ctx.contacts.get_mut(id) {
        contact.meta = MetaDigest::NONE;
    }
}

/// See [`MetaDigest`]. `old` gives the part for the position if the advert has none.
fn digest(data: &AdvertData<'_>, old: MetaDigest) -> MetaDigest {
    let MetaDigest([_, old_middle, old_end]) = old;
    let [start, middle] = short_hash(&[&[data.node_type.bits()], data.name]);
    let (high, low) = match data.position {
        Some(Position {
            latitude,
            longitude,
        }) => {
            let [first, second] = short_hash(&[&latitude.to_le_bytes(), &longitude.to_le_bytes()]);
            (first >> 4, first << 4 | second >> 4)
        }
        None => (old_middle & 0x0F, old_end),
    };
    MetaDigest([start, middle | high, low])
}

/// The first 12 bits, and then 4 zeros. Never all zero.
fn short_hash(parts: &[&[u8]]) -> [u8; 2] {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part);
    }
    let [first, second, ..] = <[u8; 32]>::from(hash.finalize());
    match [first, second & 0xF0] {
        [0, 0] => [0, 0x10],
        short => short,
    }
}

/// The result of a save for [`PersistOwner::Contacts`](crate::PersistOwner::Contacts), also of a
/// path. After a failure, the next advert has to be saved again, see
/// [`MetaDigest::NONE`](crate::MetaDigest::NONE).
pub fn on_persisted(ctx: &mut Ctx<'_, '_>, token: PersistToken, result: Result<(), PersistError>) {
    // Any other save of a contact is made up for by its next advert, which saves it again.
    let mut saving = ctx.m.advert.saving.iter_mut();
    let saved = saving.find(|save| save.is_some_and(|(number, _)| number == token.number));
    let Some((_, id)) = saved.and_then(Option::take) else {
        return;
    };
    if result.is_ok() || ctx.contacts.get(id).is_none() {
        return;
    }
    forget_meta(ctx, id);
    let row = ContactRow(id.index());
    ctx.out
        .push(Action::Note(Note::SaveFailed(RecordKey::ContactMeta(row))));
    // The saved contact may say that its name is saved.
    ctx.persist(
        PersistOwner::Contacts,
        RecordKey::Contact(row),
        PersistClass::Lazy,
    );
}

// ---- Our adverts ----

/// An application sends our advert. This gives the token an outcome at once, or a packet of
/// [`TxOwner::Send`](crate::TxOwner::Send) that expects nothing. [`send`](crate::send) ends it
/// when it is sent.
///
/// It is not merged with others, so that each token gets the outcome of its own packet.
pub fn on_send(ctx: &mut Ctx<'_, '_>, request: &SendRequest<'_>) {
    if let Err(why) = try_send(ctx, request) {
        ctx.outcome(request.token, Outcome::Failed(why));
    }
}

fn try_send(ctx: &mut Ctx<'_, '_>, request: &SendRequest<'_>) -> Result<(), FailReason> {
    if send::in_use(ctx, request.token) {
        return Err(FailReason::Duplicate);
    }
    let scope = match request.options.route {
        RouteChoice::Auto | RouteChoice::ZeroHop => Scope::ZeroHop,
        RouteChoice::Flood => Scope::Flood,
        RouteChoice::Direct(_) => return Err(FailReason::NotAllowed),
    };
    if request.to != Destination::Neighbours {
        return Err(FailReason::NotAllowed);
    }
    let region = request.options.region;
    let slot = announce(ctx, request.from, scope, region, Some(request))?;
    let deadline = request.options.deadline;
    if let Some(row) = ctx.tx.rows.get_mut(slot) {
        row.deadline = deadline.map(|deadline| Uptime::at(ctx.now + deadline));
    }
    Ok(())
}

/// Sends the advert of an identity, for a command. One that waits already for the same scope is
/// enough.
pub fn request(
    ctx: &mut Ctx<'_, '_>,
    from: IdentitySlot,
    scope: Scope,
    delay: Duration,
) -> Result<(), FailReason> {
    sender(ctx, from)?;
    if !is_waiting(ctx, from, scope) {
        let at = ctx.now + delay;
        ctx.m.advert.timer_mut(from, scope).want(at);
    }
    Ok(())
}

/// Whether an advert that no application has asked for is in the table, and not yet on air.
fn is_waiting(ctx: &Ctx<'_, '_>, from: IdentitySlot, scope: Scope) -> bool {
    ctx.tx.rows.iter().any(|(_, row)| {
        row.owner == TxOwner::Advert(from)
            && matches!(
                row.state,
                TxState::Preparing { .. } | TxState::Waiting { .. }
            )
            && Packet::parse(row.bytes.as_slice())
                .is_ok_and(|packet| packet.route.is_flood() == (scope == Scope::Flood))
    })
}

/// Puts an advert in the table, where it waits for its signature.
fn announce(
    ctx: &mut Ctx<'_, '_>,
    from: IdentitySlot,
    scope: Scope,
    region: RegionChoice,
    request: Option<&SendRequest<'_>>,
) -> Result<TxSlot, FailReason> {
    let (role, key) = sender(ctx, from)?;
    let data = describe(ctx, from, role, &key)?;
    let way = match scope {
        Scope::ZeroHop => reply::Way::ZeroHop,
        Scope::Flood => reply::Way::Flood {
            region,
            hash_size: ctx.cfg.settings().path_hash_size(),
        },
    };
    let EpochSecs(timestamp) = ctx.time.unique(ctx.now)?;
    let unsigned = Signature([0; 64]);
    let payload = Advert::new(key, timestamp, unsigned, data.as_slice())
        .and_then(|advert| advert.to_payload())
        .map_err(|_| FailReason::TooLarge)?;
    let sending = reply::Sending {
        owner: request.map_or(TxOwner::Advert(from), |request| {
            TxOwner::Send(request.token)
        }),
        way,
        delay: Duration::ZERO,
        expects: TxExpects::Nothing,
        sign: true,
    };
    reply::plain(ctx, PayloadType::Advert, payload.as_slice(), &sending)
}

/// What an advert says about us (`CommonCLI.cpp:177-188`).
fn describe(
    ctx: &Ctx<'_, '_>,
    from: IdentitySlot,
    role: NodeType,
    key: &PublicKey,
) -> Result<Buf<MAX_ADVERT_DATA>, FailReason> {
    let settings = ctx.cfg.settings();
    let position = match settings.advert_position {
        AdvertPosition::None => None,
        // MeshCore also sends zeros until its sensor knows better.
        AdvertPosition::Share => Some(
            server::location(&ctx.m.server)
                .map(|location| location.position)
                .unwrap_or_default(),
        ),
        AdvertPosition::Prefs => Some(Position::from_degrees(
            settings.latitude,
            settings.longitude,
        )),
    };
    let name = settings.identity(from).name.as_str();
    let fallback = default_name(key);
    let data = AdvertData {
        node_type: role,
        position,
        feature_1: None,
        feature_2: None,
        name: match name.is_empty() {
            true => &fallback,
            false => name.as_bytes(),
        },
    };
    data.encode().map_err(|_| FailReason::TooLarge)
}

/// Others ignore an advert without a name. This is the one that a new companion gives itself:
/// the start of its key (`companion_radio/MyMesh.cpp`).
fn default_name(key: &PublicKey) -> [u8; 8] {
    let digit = |value: u8| match value {
        0..=9 => b'0' + value,
        _ => b'A' + value - 10,
    };
    let mut name = [0; 8];
    for (digits, byte) in name.as_chunks_mut().0.iter_mut().zip(key.0) {
        *digits = [digit(byte >> 4), digit(byte & 0x0F)];
    }
    name
}

/// What to sign for an advert of ours, whoever owns it. `None` if it is not wanted any more. See
/// [`Job::Sign`](crate::jobs::Job::Sign).
pub fn to_sign(ctx: &Ctx<'_, '_>, slot: TxSlot) -> Option<ToSign> {
    let row = ctx.tx.rows.get(slot)?;
    let packet = Packet::parse(row.bytes.as_slice()).ok()?;
    let advert = Advert::parse(packet.payload).ok()?;
    let by = IdentitySlot::ALL.into_iter().find(|slot| {
        let keys = ctx.cfg.ids().get(*slot);
        keys.is_some_and(|keys| *keys.public() == advert.key)
    })?;
    role(ctx, by)?;
    let message = hash_input::advert_message(&advert.key, advert.timestamp, advert.app_data());
    let bytes = Signed::from_slice(message.ok()?.as_slice()).ok()?;
    Some(ToSign { by, bytes })
}

/// The signature for it. This puts it in its place and calls
/// [`reply::finish`](crate::reply::finish).
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_signed(ctx: &mut Ctx<'_, '_>, slot: TxSlot, signature: &Signature) {
    let Some(row) = ctx.tx.rows.get_mut(slot) else {
        return;
    };
    let result = match signed(row, signature) {
        Some(bytes) => {
            row.bytes = bytes;
            reply::finish(ctx, slot)
        }
        None => Err(FailReason::TooLarge),
    };
    let Err(why) = result else {
        return;
    };
    if let Some(TxOwner::Send(token)) = ctx.tx.rows.take(slot).map(|row| row.owner) {
        ctx.outcome(token, Outcome::Failed(why));
    }
}

fn signed(row: &TxRow, signature: &Signature) -> Option<ShortBytes<{ amigo_radio::MAX_FRAME }>> {
    let packet = Packet::parse(row.bytes.as_slice()).ok()?;
    let mut advert = Advert::parse(packet.payload).ok()?;
    advert.signature = *signature;
    let payload = advert.to_payload().ok()?;
    let packet = Packet {
        payload: payload.as_slice(),
        ..packet
    };
    let mut frame = [0; amigo_radio::MAX_FRAME];
    let len = packet.write(&mut frame).ok()?;
    ShortBytes::new(frame.get(..len)?)
}

/// The time on the radio has ended for a packet of [`TxOwner::Advert`](crate::TxOwner::Advert).
/// Its row is still there, and this frees it.
pub fn on_tx_result(ctx: &mut Ctx<'_, '_>, slot: TxSlot, _result: TxResult) {
    ctx.tx.rows.take(slot);
}

/// Time until the next adverts, for the snapshot before a sleep.
pub fn timers(state: &State, now: Instant) -> [AdvertTimers; 2] {
    state.timers.map(|timers| AdvertTimers {
        local: timers.local.next.map(|next| next.since(now)),
        flood: timers.flood.next.map(|next| next.since(now)),
    })
}

#[cfg(test)]
pub(crate) mod tests;
