//! Neighbours and discovery.

use amigo_proto::{
    Buf, BuildError, DiscoverRequest, DiscoverResponse, DiscoveredKey, NodeType, Packet,
    PathHashSize, PathRef, PayloadType, Position, PublicKey, Route,
};
use amigo_radio::{Db, Duration, Instant};
use rand_chacha::rand_core::Rng;

use crate::advert::{role, sender};
use crate::config::BootState;
use crate::core::{Ctx, Rx, RxOrigin};
use crate::event::{Action, Area, Body, FailReason, Outcome, RouteChoice, SendRequest};
use crate::settings::RelayMode;
use crate::types::{
    EpochSecs, IdentitySlot, InboxKind, InboxRow, InboxSender, InboxState, RxSlot, SendToken,
    ShortBytes, Trust, TxExpects, TxOwner, TxSlot, Uptime,
};
use crate::{reply, roles, send, timing};

/// How long answers to a search are accepted (`simple_repeater/MyMesh.cpp:988`).
const SEARCH_TIME: Duration = Duration::from_secs(60);
const SEARCHES: usize = 4;
/// Searches that one identity answers in [`WINDOW`] (`simple_repeater/MyMesh.cpp:1006`).
const ANSWERS: u8 = 4;
const WINDOW: Duration = Duration::from_secs(120);

/// What this module keeps.
#[derive(Debug)]
pub struct State {
    /// By [`IdentitySlot`]: endpoint, relay.
    limits: [Limit; 2],
    searches: [Option<Search>; SEARCHES],
}

/// The window begins with the first search after the last window, and a search that is over the
/// limit does not make it longer.
#[derive(Clone, Copy, Debug, Default)]
struct Limit {
    since: Option<Instant>,
    used: u8,
}

/// One of ours.
#[derive(Clone, Copy, Debug)]
struct Search {
    tag: u32,
    until: Instant,
    types: u8,
    from: IdentitySlot,
    /// An application gets the answers.
    report: bool,
}

impl State {
    pub fn new(_boot: &BootState, _now: Instant) -> Self {
        Self {
            limits: [Limit::default(); 2],
            searches: [None; SEARCHES],
        }
    }
}

impl Limit {
    fn allow(&mut self, now: Instant) -> bool {
        if self.since.is_none_or(|since| since + WINDOW <= now) {
            *self = Self {
                since: Some(now),
                used: 0,
            };
        }
        let allowed = self.used < ANSWERS;
        self.used = self.used.saturating_add(1);
        allowed
    }
}

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(_state: &State) -> Option<Instant> {
    // A search that is over is noticed when the next one or an answer comes.
    None
}

/// Does one thing that is due.
pub fn on_timer(_ctx: &mut Ctx<'_, '_>) {}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(_ctx: &mut Ctx<'_, '_>, _area: Area) {}

/// A control packet: a search, or an answer to ours. Copies are not left out.
pub fn on_control(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, data: &[u8]) {
    if let Ok(request) = DiscoverRequest::parse(data) {
        for slot in IdentitySlot::ALL {
            // Without room there is no answer. The other node searches again.
            let _ = answer(ctx, rx, slot, &request);
        }
    } else if let Ok(response) = DiscoverResponse::parse(data) {
        on_answer(ctx, rx, &response);
    }
}

/// `simple_repeater/MyMesh.cpp:924-952`, `simple_sensor/SensorMesh.cpp:808-839`
fn answer(
    ctx: &mut Ctx<'_, '_>,
    rx: &Rx<'_>,
    slot: IdentitySlot,
    request: &DiscoverRequest,
) -> Result<(), FailReason> {
    let RxOrigin::Air(link) = rx.from else {
        return Ok(());
    };
    let (node_type, key) = sender(ctx, slot)?;
    if !is_findable(ctx, slot, node_type) {
        return Ok(());
    }
    let [endpoint, relay] = &mut ctx.m.neighbour.limits;
    let limit = match slot {
        IdentitySlot::Endpoint => endpoint,
        IdentitySlot::Relay => relay,
    };
    // A search for other types counts as well.
    if !limit.allow(ctx.now) {
        return Ok(());
    }
    let since = EpochSecs(request.since.unwrap_or(0));
    if !request.asks(node_type) || ctx.cfg.settings().discovery_modified < since {
        return Ok(());
    }
    let [a, b, c, d, e, f, g, h, ..] = key.0;
    let response = DiscoverResponse {
        node_type,
        snr: one_byte(rx.snr),
        tag: request.tag,
        key: match request.short_key {
            true => DiscoveredKey::Short([a, b, c, d, e, f, g, h]),
            false => DiscoveredKey::Full(key),
        },
    };
    let payload = response.to_payload().map_err(|_| FailReason::TooLarge)?;
    let payload = payload.as_slice();
    let nowhere = PathRef::empty(PathHashSize::One);
    let packet = Packet::new(Route::Direct, PayloadType::Control, nowhere, payload);
    let packet = packet.map_err(|_| FailReason::TooLarge)?;
    let lora = ctx.cfg.radio().lora;
    let delay = timing::discovery_delay(&packet, &lora, ctx.cfg.settings()).pick(ctx.rng);
    let sending = reply::Sending {
        owner: TxOwner::Reply,
        way: reply::Way::ZeroHop,
        delay,
        expects: TxExpects::Nothing,
        sign: false,
    };
    let sent = reply::plain(ctx, PayloadType::Control, payload, &sending)?;
    if let Some(row) = ctx.tx.rows.get_mut(sent) {
        row.link = link;
    }
    Ok(())
}

/// A repeater without any advert timer wants to stay hidden. A chat node never answers.
fn is_findable(ctx: &Ctx<'_, '_>, slot: IdentitySlot, node_type: NodeType) -> bool {
    let settings = ctx.cfg.settings();
    let identity = settings.identity(slot);
    match node_type {
        NodeType::REPEATER => {
            roles::relay_mode(&ctx.m.roles, settings) == RelayMode::On
                && (identity.advert_interval != 0 || identity.flood_advert_interval != 0)
        }
        NodeType::SENSOR => true,
        _ => false,
    }
}

/// A signal strength as it is on air.
pub(crate) fn one_byte(Db(quarters): Db) -> i8 {
    let limited = quarters.clamp(i8::MIN.into(), i8::MAX.into());
    i8::try_from(limited).unwrap_or_default()
}

fn on_answer(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, response: &DiscoverResponse) {
    let DiscoveredKey::Full(key) = response.key else {
        return;
    };
    let now = ctx.now;
    let mut searches = ctx.m.neighbour.searches.iter().flatten();
    let Some(search) = searches.find(|one| one.tag == response.tag && one.until > now) else {
        return;
    };
    let search = *search;
    let mut own = IdentitySlot::ALL
        .into_iter()
        .filter_map(|slot| ctx.cfg.ids().get(slot));
    if own.any(|keys| *keys.public() == key) || !asked(&search, response.node_type) {
        return;
    }
    if role(ctx, IdentitySlot::Relay).is_some()
        && ctx
            .neighbours
            .heard_discovery(&key, response.node_type, rx.snr, now)
    {
        ctx.changed(Area::Neighbours);
    }
    if search.report {
        let found = Found {
            identity: search.from,
            node_type: response.node_type,
            key,
            name: &[],
            position: None,
            their_snr: Some(Db(response.snr.into())),
            sent_at: None,
            tag: search.tag,
        };
        report(ctx, rx, &found);
    }
}

fn asked(search: &Search, node_type: NodeType) -> bool {
    let request = DiscoverRequest {
        short_key: false,
        types: search.types,
        tag: search.tag,
        since: None,
    };
    request.asks(node_type)
}

/// An application searches for nodes. This gives the token an outcome at once, or a packet of
/// [`TxOwner::Send`](crate::TxOwner::Send) that expects nothing. [`send`](crate::send) ends it
/// when it is sent. Answers are accepted for some time after that.
pub fn on_send(ctx: &mut Ctx<'_, '_>, request: &SendRequest<'_>) {
    if let Err(why) = try_send(ctx, request) {
        ctx.outcome(request.token, Outcome::Failed(why));
    }
}

fn try_send(ctx: &mut Ctx<'_, '_>, request: &SendRequest<'_>) -> Result<(), FailReason> {
    let Body::Discover { types } = request.body else {
        return Err(FailReason::NotAllowed);
    };
    if send::in_use(ctx, request.token) {
        return Err(FailReason::Duplicate);
    }
    let is_near = matches!(
        request.options.route,
        RouteChoice::Auto | RouteChoice::ZeroHop
    );
    if types == 0 || !is_near {
        return Err(FailReason::NotAllowed);
    }
    let slot = search(ctx, request.from, types, Some(request.token))?;
    let deadline = request.options.deadline;
    if let Some(row) = ctx.tx.rows.get_mut(slot) {
        row.deadline = deadline.map(|deadline| Uptime::at(ctx.now + deadline));
    }
    Ok(())
}

/// Searches for repeaters, for the command `discover.neighbors`. Nothing is reported later.
pub fn discover(ctx: &mut Ctx<'_, '_>) -> Result<(), FailReason> {
    search(
        ctx,
        IdentitySlot::Relay,
        1 << NodeType::REPEATER.bits(),
        None,
    )
    .map(drop)
}

/// Without a token it is for a command. It takes the place of the last one for a command, whose
/// answers do not count any more (`simple_repeater/MyMesh.cpp:979-995`).
fn search(
    ctx: &mut Ctx<'_, '_>,
    from: IdentitySlot,
    types: u8,
    token: Option<SendToken>,
) -> Result<TxSlot, FailReason> {
    sender(ctx, from)?;
    let tag = random_tag(ctx);
    let request = DiscoverRequest {
        short_key: false,
        types,
        tag,
        since: Some(0),
    };
    let payload = request.to_payload().map_err(|_| FailReason::TooLarge)?;
    let now = ctx.now;
    let report = token.is_some();
    let searches = &ctx.m.neighbour.searches;
    let last = searches
        .iter()
        .position(|search| !report && search.is_some_and(|search| !search.report));
    let is_free = |search: &Option<Search>| search.is_none_or(|search| search.until <= now);
    let place = last.or_else(|| searches.iter().position(is_free));
    let place = place.ok_or(FailReason::QueueFull)?;
    let sending = reply::Sending {
        owner: token.map_or(TxOwner::Reply, TxOwner::Send),
        way: reply::Way::ZeroHop,
        delay: Duration::ZERO,
        expects: TxExpects::Nothing,
        sign: false,
    };
    let slot = reply::plain(ctx, PayloadType::Control, payload.as_slice(), &sending)?;
    if let Some(place) = ctx.m.neighbour.searches.get_mut(place) {
        *place = Some(Search {
            tag,
            until: now + SEARCH_TIME,
            types,
            from,
            report,
        });
    }
    Ok(slot)
}

/// Never 0, which some programs take for no tag.
pub(crate) fn random_tag(ctx: &mut Ctx<'_, '_>) -> u32 {
    loop {
        let tag = ctx.rng.next_u32();
        if tag != 0 {
            return tag;
        }
    }
}

// ---- What applications get ----

/// A node that was heard, for an application.
pub(crate) struct Found<'a> {
    pub identity: IdentitySlot,
    pub node_type: NodeType,
    pub key: PublicKey,
    pub name: &'a [u8],
    pub position: Option<Position>,
    pub their_snr: Option<Db>,
    pub sent_at: Option<EpochSecs>,
    /// Of our search.
    pub tag: u32,
}

/// Delivers a node that was found. Without room it is left out: the next advert or answer brings
/// it again. One action at most.
pub(crate) fn report(ctx: &mut Ctx<'_, '_>, rx: &Rx<'_>, found: &Found<'_>) {
    let mut data = Buf::<{ InboxRow::DATA }>::new();
    let mut fill = || {
        data.extend(found.name)?;
        data.extend(&found.key.0)?;
        if let Some(position) = found.position {
            data.extend(&position.latitude.to_le_bytes())?;
            data.extend(&position.longitude.to_le_bytes())?;
        }
        Ok::<_, BuildError>(())
    };
    let (Ok(()), Ok(name_len)) = (fill(), u8::try_from(found.name.len())) else {
        return;
    };
    let kind = InboxKind::Discovered {
        node_type: found.node_type,
        their_snr: found.their_snr,
    };
    let row = unproven(rx, found.identity, kind, data.as_slice()).map(|row| InboxRow {
        tag: found.tag,
        sent_at: found.sent_at,
        name_len,
        ..row
    });
    if let Some(slot) = row.and_then(|row| keep(ctx, row)) {
        ctx.out.push(Action::Deliver(slot));
    }
}

/// A row for something that nobody has proved to have sent. `None` if the data is too long.
pub(crate) fn unproven(
    rx: &Rx<'_>,
    identity: IdentitySlot,
    kind: InboxKind,
    data: &[u8],
) -> Option<InboxRow> {
    let hops = if rx.flood { rx.path.count() } else { 0 };
    Some(InboxRow {
        state: InboxState::Delivered,
        identity,
        link: match rx.from {
            RxOrigin::Air(link) => Some(link),
            RxOrigin::Internal => None,
        },
        trust: Trust::Unproven,
        from: InboxSender::Unknown,
        channel: None,
        kind,
        sent_at: None,
        tag: 0,
        snr: rx.snr,
        rssi: rx.rssi,
        hops: u8::try_from(hops).unwrap_or(u8::MAX),
        flooded: rx.flood,
        admin_session: false,
        reply: None,
        name_len: 0,
        data: ShortBytes::new(data)?,
    })
}

/// Puts it in an empty row of the inbox, if there is one.
pub(crate) fn keep(ctx: &mut Ctx<'_, '_>, row: InboxRow) -> Option<RxSlot> {
    let free = (0..=u8::MAX)
        .zip(ctx.inbox.values())
        .find_map(|(index, row)| row.is_none().then_some(index))?;
    ctx.inbox.put(free, row)
}

#[cfg(test)]
mod tests;
