//! Who gets which event, and how much one call may ask for.

extern crate std;

use std::boxed::Box;
use std::cell::{Cell, RefCell};
use std::vec;
use std::vec::Vec;

use amigo_proto::{NodeType, SharedSecret, TraceHashSize};
use amigo_radio::{Duration, Hertz, LoraParams};
use proptest::prelude::*;
use rand_chacha::rand_core::SeedableRng;

use super::*;
use crate::config::{BoardLimits, Profile, StartKind};
use crate::event::{ChannelEdit, Destination, Edit, Note, ReplyRequest, TelemetryUpdate};
use crate::reply::sender;
use crate::settings::{Rules, SettingOf, SettingsChange};
use crate::types::{
    AdvertTimers, ChannelKeyLen, ClockMark, EditToken, EpochSecs, InboxKind, InboxSender, Port,
    QuestionId, SendToken, SignerRow, SignerSource, Slot, TimeSource, Trust, TxExpects, TxOwner,
    TxRow, TxState,
};

std::thread_local! {
    static CALLS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    static GREEDY: Cell<bool> = const { Cell::new(false) };
    static ALL_DUE: Cell<bool> = const { Cell::new(false) };
}

/// Each `hook!` reports here. A greedy one uses up all actions that it may have.
pub(crate) fn called(name: &'static str, out: &mut Actions, keep: usize) {
    CALLS.with_borrow_mut(|calls| calls.push(name));
    while GREEDY.get() && out.room() > keep {
        out.push(Action::Note(Note::SignersLost));
    }
}

pub(super) fn all_due() -> bool {
    ALL_DUE.get()
}

/// The functions that were called since the last time.
pub(crate) fn take_calls() -> Vec<&'static str> {
    CALLS.take()
}

pub(crate) const BUILD_TIME: EpochSecs = EpochSecs(1_800_000_000);

pub(crate) const RADIO: crate::settings::RadioValues = crate::settings::RadioValues {
    frequency: Some(Hertz(869_525_000)),
    lora: LoraParams {
        bandwidth: Hertz(62_500),
        sf: 8,
        cr: 5,
    },
};

/// A repeater with an endpoint, a frequency, and empty tables.
pub(crate) fn boot() -> BootState {
    let config = NodeConfig {
        profile: Profile::Combined(crate::config::EndpointKind::Chat),
        relay_allowed: true,
        sleeps: false,
        board: BoardLimits {
            min_frequency: Hertz(0),
            max_frequency: Hertz(u32::MAX),
            min_power: Dbm(i16::MIN),
            max_power: Dbm(i16::MAX),
            default_power: Dbm::from_whole(22),
            fem_rx_gain: false,
            fem_tx_gain: false,
            adc_multiplier: false,
        },
        settings: &[],
        channels: &[],
        signers: &[],
        contacts: &[],
        version: "",
        board_name: "",
        build_date: "",
        build_time: BUILD_TIME,
    };
    let mut settings = Settings::new(Rules::new(&config, true));
    settings.radio = RADIO;
    BootState {
        config,
        settings,
        keys: [None, None],
        keys_created: [EpochSecs(0); 2],
        clock_mark: ClockMark {
            time: EpochSecs(BUILD_TIME.0 + 1200),
            source: TimeSource::Gps,
        },
        time: Some((BUILD_TIME, TimeSource::Gps)),
        airtime: None,
        radio: RadioState::Starting,
        start: StartKind::PowerOn,
        sleep: None,
        signers_lost: false,
        random: true,
    }
}

/// A key that is always the same for the same number. `n` is the third byte of the private key, so
/// the first byte of the public one is as good as random.
pub(crate) fn keys(n: u8) -> crate::types::IdentityKeys {
    let mut private = [0x40; 64];
    private[2] = n;
    crate::types::IdentityKeys::from_private(&private).unwrap()
}

/// The same as [`boot`], with keys for both identities, relaying, and no delays.
pub(crate) fn relaying() -> BootState {
    let mut state = boot();
    state.keys = [Some(keys(1)), Some(keys(2))];
    state.settings.relay = crate::settings::RelayMode::On;
    state.settings.tx_delay_factor = 0.0;
    state.settings.direct_tx_delay_factor = 0.0;
    state
}

/// A contact whose secret is known, and his keys.
pub(crate) fn add_contact(node: &mut Node, n: u8) -> (ContactId, crate::types::IdentityKeys) {
    let theirs = keys(n);
    let ours = node.cfg().ids().get(IdentitySlot::Endpoint).unwrap();
    let secret = ours.exchange(theirs.public()).unwrap();
    let mut contact = ContactEntry::new(*theirs.public(), NodeType::CHAT, EpochSecs(0));
    contact.secret = Some(secret);
    let id = node.core.contacts.insert(contact).unwrap().slot();
    (id, theirs)
}

pub(crate) struct Node {
    pub core: Core<'static>,
    pub out: Actions,
    pub now: Instant,
}

impl Node {
    /// A node that has told the radio how to work.
    pub fn new(boot: BootState) -> Self {
        let mut node = Self::just_started(boot);
        node.handle(Event::Tick);
        take_calls();
        node
    }

    /// The same, for tests that own adverts would disturb.
    pub fn without_adverts(mut boot: BootState) -> Self {
        let mut node = Self::new(boot.clone());
        for identity in &mut boot.settings.identities {
            (identity.advert_interval, identity.flood_advert_interval) = (0, 0);
        }
        boot.start = StartKind::Wake;
        node.core.modules.advert = crate::advert::State::new(&boot, node.now);
        node
    }

    pub fn just_started(boot: BootState) -> Self {
        let resources = CoreResources::<4, 4, 8, 4, 4, 2, 4, 4, 4, 8>::new();
        let now = Instant::from_micros(1_000_000);
        let rng = ChaCha20Rng::from_seed([7; 32]);
        Self {
            core: Core::new(Box::leak(Box::new(resources)), boot, rng, now),
            out: Actions::new(),
            now,
        }
    }

    pub fn handle(&mut self, event: Event<'_>) -> Vec<Action> {
        self.core.handle(self.now, event, &mut self.out);
        self.take_actions()
    }

    pub fn cfg(&self) -> &Config<'static> {
        &self.core.cfg
    }

    pub fn pass(&mut self, time: Duration) {
        self.now += time;
    }

    /// A frame from the radio, and what follows at once from it.
    pub fn hear(&mut self, frame: &[u8]) -> Vec<Action> {
        self.handle(Event::Received {
            link: Link::LORA,
            bytes: frame,
            snr: Db::from_whole(8),
            rssi: Dbm::from_whole(-80),
            airtime: Duration::from_millis(100),
        })
    }

    /// The frame and token of the only transmission that is asked for.
    pub fn transmitted(&self, actions: &[Action]) -> Option<(TxToken, Vec<u8>)> {
        let mut sent = actions.iter().filter_map(|action| match action {
            Action::Transmit { token, slot, .. } => Some((*token, self.core.frame(*slot).to_vec())),
            _ => None,
        });
        let first = sent.next();
        assert_eq!(sent.next(), None);
        first
    }

    pub fn row(&self, slot: TxSlot) -> Option<&TxRow> {
        self.core.tx.rows.get(slot)
    }

    pub fn dropped(&self, reason: crate::types::DropReason) -> u32 {
        self.core.health.counters.dropped[reason as usize]
    }

    /// What a module does in a call.
    pub fn with<T>(&mut self, f: impl FnOnce(&mut Ctx<'_, '_>) -> T) -> (T, Vec<Action>) {
        let result = f(&mut self.core.begin(self.now, &mut self.out));
        (result, self.take_actions())
    }

    fn take_actions(&mut self) -> Vec<Action> {
        let actions = self.out.iter().collect();
        self.out.clear();
        assert_eq!(self.out.lost(), 0);
        actions
    }
}

const SECRET: SharedSecret = SharedSecret([3; 32]);

fn send(body: Body<'_>) -> Event<'_> {
    Event::Send(SendRequest {
        token: SendToken(1),
        from: IdentitySlot::Endpoint,
        to: Destination::Neighbours,
        body,
        options: crate::event::SendOptions::default(),
    })
}

fn saved(owner: PersistOwner) -> Event<'static> {
    Event::Persisted {
        token: PersistToken { owner, number: 999 },
        result: Ok(()),
    }
}

/// Every kind of event, with the functions that it must reach, in order.
fn events() -> Vec<(Event<'static>, Vec<&'static str>)> {
    let handle = ReplyHandle {
        row: Slot::new(0, 0),
        identity: IdentitySlot::Endpoint,
        limit: 9,
    };
    let trace = Body::Trace {
        route: &[1],
        hash_size: TraceHashSize::One,
    };
    let edit = ChannelEdit::Set {
        row: None,
        name: "a",
        secret: &SECRET,
        key_len: ChannelKeyLen::Bytes32,
    };
    let second = Duration::from_secs(1);
    let power = vec!["roles::on_power", "send::on_power", "mailbox::on_power"];
    vec![
        (
            Event::Received {
                link: Link::LORA,
                bytes: &[1, 2, 3],
                snr: Db(4),
                rssi: Dbm::from_whole(-90),
                airtime: second,
            },
            vec!["pipeline::admit"],
        ),
        (
            Event::Damaged {
                link: Link::LORA,
                airtime: second,
            },
            vec!["pipeline::on_damaged"],
        ),
        (Event::TxDone(TxToken(1)), vec!["sched::on_result"]),
        (Event::TxFailed(TxToken(1)), vec!["sched::on_result"]),
        (Event::ChannelBusy(TxToken(1)), vec!["sched::on_busy"]),
        (
            send(Body::Text(b"a")),
            vec!["mailbox::offer", "send::on_send"],
        ),
        (send(Body::Advert), vec!["advert::on_send"]),
        (
            send(Body::Discover { types: 4 }),
            vec!["neighbour::on_send"],
        ),
        (send(trace), vec!["trace::on_send"]),
        (
            Event::Cancel(SendToken(1)),
            vec!["mailbox::on_cancel", "send::on_cancel"],
        ),
        (
            Event::Reply(ReplyRequest {
                to: handle,
                bytes: b"a",
            }),
            vec!["app::on_reply"],
        ),
        (
            Event::Command {
                from: LocalOrigin::Usb,
                line: "ver",
            },
            vec!["command::on_line"],
        ),
        (
            Event::CommandMore(LocalOrigin::Usb),
            vec!["command::on_more"],
        ),
        (
            Event::PortRoom {
                port: Port(16),
                room: None,
                signed_only: false,
            },
            vec!["app::on_port_room"],
        ),
        (Event::TextListeners(true), vec!["app::on_text_listeners"]),
        (
            Event::Telemetry(TelemetryUpdate::Location(None)),
            vec!["server::on_telemetry"],
        ),
        (Event::Board(BoardState::default()), vec![]),
        (
            Event::Edit {
                token: EditToken(1),
                edit: Edit::Channel(edit),
            },
            vec!["change::on_edit"],
        ),
        (
            Event::Answer {
                question: QuestionId(1),
                text: Ok("a"),
            },
            vec!["command::on_answer"],
        ),
        (
            Event::TimeSet {
                time: BUILD_TIME,
                source: TimeSource::Gps,
            },
            vec!["time::on_time_set"],
        ),
        (saved(PersistOwner::Core), vec!["time::on_persisted"]),
        (saved(PersistOwner::Change), vec!["change::on_persisted"]),
        (saved(PersistOwner::Contacts), vec!["advert::on_persisted"]),
        (saved(PersistOwner::Signer), vec!["signer::on_persisted"]),
        (saved(PersistOwner::Server), vec!["server::on_persisted"]),
        (saved(PersistOwner::Command), vec!["command::on_persisted"]),
        (saved(PersistOwner::Trial), vec!["trial::on_persisted"]),
        (
            Event::RadioState(RadioState::Failed),
            vec!["send::on_radio_state"],
        ),
        (Event::Power(PowerState::NoRelay), power.clone()),
        (
            Event::Power(PowerState::PrepareSleep { wake_after: second }),
            [vec!["time::reserve"], power].concat(),
        ),
        (Event::ImageConfirmed, vec![]),
        (Event::Tick, vec![]),
    ]
}

#[test]
fn every_event_reaches_its_module() {
    for (event, expected) in events() {
        let mut node = Node::new(boot());
        node.handle(event);
        let calls = take_calls();
        // These two follow after every event.
        let expected = expected
            .into_iter()
            .chain(["time::on_timer", "sched::pump"]);
        // Modules can call others, so there may be more in between.
        let mut calls = calls.iter();
        for name in expected {
            assert!(calls.any(|call| *call == name), "{event:?}: {name}");
        }
    }
}

#[test]
fn events_without_a_module_are_kept() {
    let mut node = Node::new(boot());
    let board = BoardState {
        battery_millivolts: Some(3900),
        ..BoardState::default()
    };
    node.handle(Event::Board(board));
    assert_eq!(node.core.health.board, board);

    let mut state = boot();
    state.settings.rules.image_confirmed = false;
    let mut node = Node::new(state);
    node.handle(Event::ImageConfirmed);
    assert!(node.core.settings().rules.image_confirmed);

    node.handle(Event::Power(PowerState::NoTransmit));
    assert_eq!(node.core.status().power, PowerState::NoTransmit);
    node.handle(Event::RadioState(RadioState::Recovering));
    assert_eq!(node.core.status().radio, RadioState::Recovering);
}

#[test]
fn every_module_has_a_timer_and_hears_of_changes() {
    let mut node = Node::new(boot());
    ALL_DUE.set(true);
    node.handle(Event::Tick);
    ALL_DUE.set(false);
    let timers = take_calls();
    let (_, actions) = node.with(|ctx| settings_changed(ctx, Area::Settings));
    assert_eq!(actions, []);
    let changes = take_calls();
    let modules = [
        "send",
        "ack",
        "path",
        "advert",
        "neighbour",
        "trace",
        "server",
        "app",
        "signer",
        "command",
        "roles",
        "mailbox",
        "trial",
    ];
    assert_eq!(MODULES.len(), modules.len());
    for module in modules {
        let count = |calls: &[&str], function: &str| {
            let name = std::format!("{module}::{function}");
            calls.iter().filter(|call| **call == name).count()
        };
        assert_eq!(count(&timers, "on_timer"), 1, "{module}");
        assert_eq!(count(&changes, "on_settings"), 1, "{module}");
    }
}

/// With every function using up its limit, the timers of a few modules fit in one call. The
/// others must get their turn in the next ones.
#[test]
fn busy_modules_do_not_keep_others_from_their_timers() {
    let mut node = Node::new(boot());
    GREEDY.set(true);
    ALL_DUE.set(true);
    let mut timers = Vec::new();
    for _ in 0..MODULES.len() {
        node.handle(Event::Tick);
        timers.extend(take_calls());
    }
    GREEDY.set(false);
    ALL_DUE.set(false);
    timers.retain(|name| {
        name.ends_with("::on_timer") && !["time::on_timer", "sched::on_timer"].contains(name)
    });
    timers.sort_unstable();
    timers.dedup();
    assert_eq!(timers.len(), MODULES.len());
}

#[test]
fn without_noise_nothing_is_sent() {
    let mut state = boot();
    state.random = false;
    let mut node = Node::new(state);
    for body in [Body::Text(b"a"), Body::Advert] {
        let refused = Action::Outcome {
            token: SendToken(1),
            outcome: Outcome::Failed(FailReason::NoRandom),
        };
        assert_eq!(node.handle(send(body)), [refused]);
    }
}

#[test]
fn radio_is_configured_at_the_start() {
    let mut node = Node::just_started(boot());
    assert!(node.core.next_deadline() <= Some(node.now));
    let actions = node.handle(Event::Tick);
    assert!(matches!(actions[..], [Action::Configure { config, .. }]
            if Some(config.frequency) == RADIO.frequency));
    assert!(node.core.next_deadline() > Some(node.now));
    assert_eq!(node.handle(Event::Tick), []);

    let mut state = boot();
    state.settings.radio.frequency = None;
    let mut node = Node::just_started(state);
    assert_eq!(node.handle(Event::Tick), []);
    assert!(node.core.next_deadline() > Some(node.now));
}

#[test]
fn next_deadline_is_that_of_the_clock_mark() {
    let mut node = Node::new(boot());
    let due = node.now + Duration::from_secs(1200 - 600);
    assert_eq!(node.core.next_deadline(), Some(due));
    node.now = due;
    let actions = node.handle(Event::Tick);
    let [
        Action::Persist {
            token,
            key: RecordKey::ClockMark,
            class: PersistClass::Prompt,
        },
    ] = actions[..]
    else {
        panic!("{actions:?}");
    };
    let new = ClockMark {
        time: EpochSecs(BUILD_TIME.0 + 600 + 1200),
        source: TimeSource::Gps,
    };
    let record = node.core.record(RecordKey::ClockMark);
    assert!(matches!(record, RecordRef::ClockMark(mark) if mark == new));
    assert_eq!(node.core.next_deadline(), None);

    let result = Err(PersistError::Flash);
    node.handle(Event::Persisted { token, result });
    let retry = due + Duration::from_secs(600);
    assert_eq!(node.core.next_deadline(), Some(retry));
    node.now = retry;
    assert!(matches!(
        node.handle(Event::Tick)[..],
        [Action::Persist { .. }]
    ));
}

#[test]
fn sleep_reserves_timestamps_past_its_end() {
    let mut node = Node::new(boot());
    let wake_after = Duration::from_secs(500_000);
    let actions = node.handle(Event::Power(PowerState::PrepareSleep { wake_after }));
    let class = PersistClass::Critical;
    assert!(matches!(actions[..], [Action::Persist { class: found, .. }] if found == class));
    let RecordRef::ClockMark(mark) = node.core.record(RecordKey::ClockMark) else {
        panic!();
    };
    assert_eq!(mark.time, EpochSecs(BUILD_TIME.0 + 500_000 + 1200));
}

#[test]
fn snapshot_brings_back_airtime_and_timestamps() {
    let mut node = Node::new(boot());
    let (last, _) = node.with(|ctx| ctx.time.unique(ctx.now).unwrap());
    let mut sleep = empty_snapshot();
    let mut airtime = AirtimeSnapshot {
        bins: [0; AirtimeSnapshot::BINS],
        position: 0,
        minute_age: 0,
    };
    node.now += Duration::from_secs(30);
    node.core.snapshot(node.now, &mut sleep, &mut airtime);
    assert_eq!(sleep.last_timestamp, last);
    assert_eq!(sleep.budget, Duration::from_secs(1800));
    assert_eq!(airtime.minute_age, 30_000);

    let mut state = boot();
    state.start = StartKind::Wake;
    sleep.budget = Duration::from_secs(60);
    sleep.budget_age = Duration::ZERO;
    airtime.bins[0] = 100;
    (state.sleep, state.airtime) = (Some(sleep.clone()), Some(airtime));
    let mut node = Node::new(state);
    let slept = Duration::from_secs(100);
    for _ in 0..2 {
        // The second one is not true, and would forget too early what was sent.
        let slept = Some(slept);
        node.handle(Event::Power(PowerState::Woke { slept }));
    }
    node.core.snapshot(node.now, &mut sleep, &mut airtime);
    assert_eq!(sleep.budget, Duration::from_secs(60 + 50));
    assert_eq!((airtime.position, airtime.minute_age), (2, 10_000));
    assert!(sleep.last_timestamp >= last);
}

fn empty_snapshot() -> SleepSnapshot {
    SleepSnapshot {
        budget: Duration::ZERO,
        budget_age: Duration::ZERO,
        seen: [None; SleepSnapshot::SEEN],
        adverts: [AdvertTimers::default(); 2],
        trials: [None; 3],
        last_timestamp: EpochSecs(0),
    }
}

// ---- Slots ----

fn outgoing(bytes: &[u8]) -> TxRow {
    TxRow {
        state: TxState::Waiting {
            not_before: Instant::from_micros(0),
            blocked_since: None,
        },
        owner: TxOwner::Relay,
        link: Link::LORA,
        priority: 0,
        order: 0,
        peer: None,
        region: crate::types::RegionChoice::None,
        attempt: 0,
        attempts_left: 0,
        auto_route: false,
        expects: TxExpects::Nothing,
        deadline: None,
        acks: [amigo_proto::AckCode([0; 4]); 4],
        bytes: ShortBytes::new(bytes).unwrap(),
    }
}

#[test]
fn outdated_slot_gives_no_frame() {
    let mut node = Node::new(boot());
    let (old, _) = node.with(|ctx| ctx.tx.rows.put(0, outgoing(b"old")).unwrap());
    assert_eq!(node.core.frame(old), b"old");
    assert_eq!(node.core.status().queue, 1);
    let (new, _) = node.with(|ctx| ctx.tx.rows.put(0, outgoing(b"new")).unwrap());
    assert_eq!(node.core.frame(old), b"");
    assert_eq!(node.core.frame(new), b"new");
}

#[test]
fn reply_can_be_read_until_the_next_call() {
    let mut node = Node::new(boot());
    let mut text = Reply::new("");
    text.push("done");
    let style = Style {
        framed: true,
        more: false,
    };
    let (_, actions) =
        node.with(|ctx| ctx.command_done(CommandId(1), Origin::Application, &text, style));
    let [Action::CommandReply(slot)] = actions[..] else {
        panic!("{actions:?}");
    };
    let reply = node.core.reply(slot);
    assert_eq!(
        (reply.to, reply.text, reply.framed, reply.more),
        (Origin::Application, "done", true, false)
    );
    node.handle(Event::Tick);
    assert_eq!(node.core.reply(slot), CommandReply::EMPTY);
}

#[test]
fn late_replies_go_where_the_command_came_from() {
    let mut node = Node::new(boot());
    let mut text = Reply::new("");
    text.push("done");
    let identity = IdentitySlot::Relay;
    let admin = Origin::StockAdmin {
        client: Slot::new(0, 0),
        identity,
    };
    let signer = crate::types::SignerId(0);
    let signed = Origin::Signed { signer, identity };
    for (origin, to) in [
        (admin, "server::on_command_done"),
        (signed, "signer::on_command_done"),
    ] {
        let (_, actions) =
            node.with(|ctx| ctx.command_done(CommandId(1), origin, &text, Style::default()));
        assert_eq!(actions, []);
        assert_eq!(take_calls(), [to]);
    }
    let empty = Reply::new("");
    let (_, actions) =
        node.with(|ctx| ctx.command_done(CommandId(1), Origin::Usb, &empty, Style::default()));
    assert_eq!(actions, []);
}

#[test]
fn delivered_message_is_gone_after_the_next_call() {
    let mut node = Node::new(boot());
    let message = |state| InboxRow {
        state,
        identity: IdentitySlot::Endpoint,
        link: Some(Link::LORA),
        trust: Trust::Unproven,
        from: InboxSender::Unknown,
        channel: None,
        kind: InboxKind::Raw,
        sent_at: None,
        tag: 7,
        snr: Db(0),
        rssi: Dbm(0),
        hops: 0,
        flooded: false,
        admin_session: false,
        reply: None,
        name_len: 0,
        data: ShortBytes::new(b"a").unwrap(),
    };
    let token = PersistToken {
        owner: PersistOwner::Signer,
        number: 1,
    };
    let ((delivered, saving), _) = node.with(|ctx| {
        let delivered = ctx.inbox.put(0, message(InboxState::Delivered)).unwrap();
        let saving = ctx.inbox.put(1, message(InboxState::Saving(token)));
        (delivered, saving.unwrap())
    });
    assert!(node.core.inbox.get(delivered).is_some());
    assert_eq!(node.core.delivery_tag(delivered), 7);
    node.handle(Event::Tick);
    assert_eq!(node.core.delivery_tag(delivered), 0);
    assert!(node.core.inbox.get(delivered).is_none());
    assert!(node.core.inbox.get(saving).is_some());
    assert_eq!(node.core.delivery(delivered), Delivery::EMPTY);
}

#[test]
fn records_without_contents_are_empty() {
    let mut node = Node::new(boot());
    let fresh = FreshContact {
        row: ContactRow(2),
        key: PublicKey([1; 32]),
        node_type: NodeType::CHAT,
        name: ShortBytes::new(b"bob").unwrap(),
        position: None,
    };
    node.with(|ctx| *ctx.fresh_contact = Some(fresh));
    let name = |node: &Node, row| match node.core.record(RecordKey::ContactMeta(ContactRow(row))) {
        RecordRef::ContactMeta(meta) => meta.map(|meta| meta.name.to_vec()),
        other => panic!("{other:?}"),
    };
    assert_eq!(name(&node, 2), Some(b"bob".to_vec()));
    assert_eq!(name(&node, 1), None);
    node.handle(Event::Tick);
    assert_eq!(name(&node, 2), None);

    let contact = node.core.record(RecordKey::Contact(ContactRow(0)));
    assert!(matches!(contact, RecordRef::Contact(None)));
    let client = node.core.record(RecordKey::Client(crate::ClientRow(200)));
    assert!(matches!(client, RecordRef::Client(None)));
    let identity = node
        .core
        .record(RecordKey::Identity(IdentitySlot::Endpoint));
    assert!(matches!(identity, RecordRef::Identity(None)));
}

#[test]
fn peer_is_everything_that_its_key_stands_for() {
    let (contact, client) = (Slot::new(1, 2), Slot::new(3, 4));
    let peer = Peer {
        key: PublicKey([1; 32]),
        contact: Some(contact),
        client: Some(client),
        own: None,
    };
    assert!(peer.is(PeerId::Contact(contact)) && peer.is(PeerId::Client(client)));
    assert!(!peer.is(PeerId::Contact(Slot::new(1, 3))));
    assert!(!peer.is(PeerId::Own(IdentitySlot::Relay)));
    assert_eq!(peer.ids().next(), Some(PeerId::Contact(contact)));
}

#[test]
fn packet_goes_out_from_the_identity_of_its_receiver() {
    let mut node = Node::new(boot());
    let (relay, endpoint) = (IdentitySlot::Relay, IdentitySlot::Endpoint);
    node.with(|ctx| {
        let key = PublicKey([8; 32]);
        let new = ContactEntry::new(key, NodeType::CHAT, EpochSecs(0));
        let contact = ctx.contacts.insert(new).unwrap().slot();
        assert_eq!(sender(ctx, PeerId::Contact(contact)), Some(endpoint));
        for slot in IdentitySlot::ALL {
            let client = ctx.clients.pin(slot, &key).unwrap().slot();
            assert_eq!(sender(ctx, PeerId::Client(client)), Some(slot));
        }
        assert_eq!(sender(ctx, PeerId::Own(endpoint)), Some(relay));
        assert_eq!(sender(ctx, PeerId::Own(relay)), Some(endpoint));
        ctx.contacts.remove(contact);
        assert_eq!(sender(ctx, PeerId::Contact(contact)), None);
    });
}

// ---- The clock at the start ----

fn without_clock() -> BootState {
    let mut state = boot();
    state.time = None;
    state
}

#[test]
fn without_a_clock_no_timestamp_is_used_before_the_mark_is_saved() {
    let mut node = Node::just_started(without_clock());
    let old_mark = node.core.time.mark().time;
    let unique = |node: &mut Node| node.with(|ctx| ctx.time.unique(ctx.now)).0;
    let none = Err(FailReason::TimeUnknown);
    assert_eq!(unique(&mut node), none);
    let save = |actions: &[Action]| {
        let found = actions.iter().find_map(|action| match *action {
            Action::Persist { token, class, .. } => Some((token, class)),
            _ => None,
        });
        let (token, class) = found.unwrap();
        assert_eq!(class, PersistClass::Critical);
        token
    };
    let token = save(&node.handle(Event::Tick));
    assert_eq!(unique(&mut node), none);

    // A clock that is set does not help: the next start could still begin at the old mark.
    let time = EpochSecs(old_mark.0 + 5000);
    let source = TimeSource::Gps;
    node.handle(Event::TimeSet { time, source });
    assert_eq!(unique(&mut node), none);

    let result = Ok(());
    node.handle(Event::Persisted { token, result });
    let first = unique(&mut node).unwrap();
    assert!(first > old_mark);
}

/// Otherwise nobody could reach a node whose flash is broken.
#[test]
fn without_a_clock_a_failed_save_does_not_silence_the_node() {
    for error in [
        PersistError::Flash,
        PersistError::Refused,
        PersistError::Full,
    ] {
        let mut node = Node::just_started(without_clock());
        let old_mark = node.core.time.mark().time;
        let save = |node: &mut Node, result| {
            let actions = node.handle(Event::Tick);
            let token = actions.iter().find_map(|action| match *action {
                Action::Persist { token, .. } => Some(token),
                _ => None,
            });
            let token = token.unwrap();
            node.handle(Event::Persisted { token, result })
        };
        let actions = save(&mut node, Err(error));
        let failed = Note::SaveFailed(RecordKey::ClockMark);
        assert!(actions.contains(&Action::Note(failed)));
        let first = node.with(|ctx| ctx.time.unique(ctx.now)).0.unwrap();
        assert!(first > old_mark);

        // It is tried again, and then timestamps are safe.
        node.now += Duration::from_secs(600);
        save(&mut node, Ok(()));
        let next = node.with(|ctx| ctx.time.unique(ctx.now)).0.unwrap();
        assert!(next > first && next < node.core.time.mark().time);
    }
}

#[test]
fn with_a_clock_timestamps_are_there_at_once() {
    let mut node = Node::just_started(boot());
    assert!(node.with(|ctx| ctx.time.unique(ctx.now)).0.is_ok());
}

#[test]
fn time_asleep_counts_for_adverts() {
    let mut state = relaying();
    state.settings.identities[1].advert_interval = 2;
    let mut node = Node::new(state);
    let due = |node: &mut Node| {
        node.with(|ctx| crate::advert::next_deadline(&ctx.m.advert))
            .0
    };
    // The first one after the start does not move, but the one by the timer comes before it.
    let first = due(&mut node).unwrap();
    assert_eq!(first, node.now + Duration::from_secs(16));
    node.handle(Event::Power(PowerState::Woke { slept: None }));
    assert_eq!(due(&mut node), Some(first));
    let slept = Duration::from_secs(110);
    node.handle(Event::Power(PowerState::Woke { slept: Some(slept) }));
    assert_eq!(
        due(&mut node),
        Some(node.now + Duration::from_secs(120) - slept)
    );
}

// ---- What the application has in its code ----

fn signer(key: u8, source: SignerSource) -> Option<SignerRow> {
    Some(SignerRow {
        key: PublicKey([key; 32]),
        source,
        removed: false,
        last_number: 50,
        last_signature: [1; 4],
    })
}

#[test]
fn contacts_channels_and_signers_of_the_code_are_added_to_the_stored_ones() {
    use crate::config::{CodeChannel, CodeContact};
    use crate::types::ContactFlags;

    let code = |byte| {
        let (key, flags) = (PublicKey([byte; 32]), ContactFlags::TELEMETRY_BASE);
        CodeContact::new("a", key, NodeType::CHAT, flags)
    };
    let channel = |name, byte| CodeChannel {
        name,
        secret: SharedSecret([byte; 32]),
        key_len: ChannelKeyLen::Bytes16,
    };
    let mut state = boot();
    state.config.contacts = Box::leak(Box::new([1, 2, 3, 4, 5].map(code)));
    state.config.channels = Box::leak(Box::new([
        channel("a", 1),
        channel("new name", 9),
        channel("", 3),
    ]));
    state.config.signers = Box::leak(Box::new([10, 11, 12].map(|key| PublicKey([key; 32]))));

    let mut resources = CoreResources::<4, 4, 8, 4, 4, 2, 4, 4, 4, 8>::new();
    {
        let tables = resources.tables();
        let mut contacts = Contacts::new(tables.contacts);
        let mut known = ContactEntry::new(PublicKey([4; 32]), NodeType::CHAT, EpochSecs(7));
        known.last_advert = EpochSecs(6);
        contacts.insert(known).unwrap();
        let other = ContactEntry::new(PublicKey([99; 32]), NodeType::CHAT, EpochSecs(8));
        contacts.insert(other).unwrap();
        let name = ShortStr::new("old name").unwrap();
        let secret = SharedSecret([9; 32]);
        let row = change::channel_row(name, &secret, ChannelKeyLen::Bytes16);
        Channels::new(tables.channels).set(ChannelId(2), Some(row));
        tables.signers.floor = 30;
        tables.signers.rows[0] = signer(20, SignerSource::Code);
        tables.signers.rows[3] = signer(11, SignerSource::Operator);
        tables.signers.rows[4] = signer(21, SignerSource::Operator);
    }
    let rng = ChaCha20Rng::from_seed([7; 32]);
    let now = Instant::from_micros(0);
    let mut core = Core::new(Box::leak(Box::new(resources)), state, rng, now);

    let left_out = LeftOut {
        contacts: 1,
        channels: 1,
        signers: 0,
    };
    assert_eq!(core.left_out(), left_out);
    let keys: Vec<u8> = (0..4)
        .filter_map(|row| Some(core.contact(ContactRow(row))?.1.key.0[0]))
        .collect();
    // The one that is not in the code had to go, and not the known one, which is older.
    assert_eq!(keys, [4, 3, 1, 2]);
    let known = core.contact(ContactRow(0)).unwrap().1;
    assert_eq!(known.last_advert, EpochSecs(6));
    assert!(known.is_protected());
    assert!(known.flags.contains(ContactFlags::TELEMETRY_BASE));

    let name = |core: &Core<'_>, row| {
        core.channel(ChannelId(row))
            .map(|row| row.name.as_str().len())
    };
    assert_eq!(name(&core, 0), Some(1));
    assert_eq!(name(&core, 1), None);
    assert_eq!(name(&core, 2), Some("old name".len()));

    let mut out = Actions::new();
    let ctx = core.begin(now, &mut out);
    let rows = ctx.signers.rows;
    let code = |byte, last_number| SignerRow {
        last_number,
        last_signature: [0; 4],
        ..signer(byte, SignerSource::Code).unwrap()
    };
    assert_eq!(rows[1], Some(code(10, BUILD_TIME.0)));
    assert_eq!(rows[2], Some(code(12, BUILD_TIME.0)));
    assert_eq!(rows[3], signer(11, SignerSource::Code));
    assert_eq!(rows[4], signer(21, SignerSource::Operator));
    let gone = rows[0].unwrap();
    assert!(gone.removed && gone.last_number == 50);
}

#[test]
fn new_signer_of_the_code_starts_at_the_time() {
    let (build, gps) = (BUILD_TIME.0, TimeSource::Gps);
    let known = |time| Some((EpochSecs(time), gps));
    // The clock, the saved mark, the floor, and where the signer starts.
    for (clock, mark, floor, start) in [
        (known(build + 5000), build + 6000, 0, build + 5000),
        (
            known(build + 5000),
            build + 6000,
            build + 7000,
            build + 7000,
        ),
        // No clock, so nothing but the mark tells what has been.
        (None, build + 6000, 0, build + 6000),
        (None, build + 6000, build + 7000, build + 7000),
        // The clock was set back.
        (known(build + 10), build + 6000, 0, build + 6000),
        // The first start of all.
        (None, 0, 0, build),
    ] {
        let mut state = boot();
        state.config.signers = &[PublicKey([10; 32])];
        state.time = clock;
        state.clock_mark = ClockMark {
            time: EpochSecs(mark),
            source: gps,
        };
        let mut resources = CoreResources::<4, 4, 8, 4, 4, 2, 4, 4, 4, 8>::new();
        resources.tables().signers.floor = floor;
        let rng = ChaCha20Rng::from_seed([7; 32]);
        let now = Instant::from_micros(0);
        let mut core = Core::new(&mut resources, state, rng, now);
        let mut out = Actions::new();
        let list = *core.begin(now, &mut out).signers;
        let case = (clock, mark, floor);
        assert_eq!(list.rows[0].unwrap().last_number, start, "{case:?}");
        assert_eq!(list.floor, floor, "{case:?}");
    }
}

// ---- Ends of sends ----

/// A trace, search or advert ends like every other send, so `send` must hear of all that ends one.
#[test]
fn all_that_ends_a_send_reaches_its_module() {
    let mut node = Node::new(boot());
    let wake_after = Duration::ZERO;
    for (event, expected) in [
        (Event::Cancel(SendToken(1)), "send::on_cancel"),
        (
            Event::Power(PowerState::PrepareSleep { wake_after }),
            "send::on_power",
        ),
        (
            Event::RadioState(RadioState::Failed),
            "send::on_radio_state",
        ),
        (Event::TxDone(TxToken(1)), "sched::on_result"),
    ] {
        take_calls();
        node.handle(event);
        assert!(take_calls().contains(&expected), "{event:?}");
    }
    ALL_DUE.set(true);
    node.handle(Event::Tick);
    ALL_DUE.set(false);
    assert!(take_calls().contains(&"sched::on_timer"));
}

#[test]
fn mailbox_hears_of_an_outcome_before_the_application() {
    let mut node = Node::new(boot());
    let (token, outcome) = (SendToken(1), Outcome::Failed(FailReason::NoAck));
    let (_, actions) = node.with(|ctx| ctx.outcome(token, outcome));
    assert_eq!(take_calls(), ["mailbox::on_outcome"]);
    assert_eq!(actions, [Action::Outcome { token, outcome }]);
}

// ---- Limits ----

/// What these do by their descriptions, with every function that they call using up its limit.
#[test]
fn functions_that_call_others_keep_to_their_limit() {
    use self::caller as server;

    let mut node = Node::new(boot());
    GREEDY.set(true);
    let (_, actions) = node.with(|ctx| hook!(ctx, MANY_ACTIONS, server::on_text()));
    GREEDY.set(false);
    assert!(actions.len() >= HOOK_ACTIONS + FEW_ACTIONS);
}

mod caller {
    use super::*;

    pub fn on_text(ctx: &mut Ctx<'_, '_>) {
        let origin = Origin::StockAdmin {
            client: Slot::new(0, 0),
            identity: IdentitySlot::Relay,
        };
        let mut reply = Reply::new("");
        let _ = hook!(
            ctx,
            HOOK_ACTIONS,
            command::on_line(origin, None, "ver", &mut reply)
        );
        let what = trial::Confirm::Command { number: None };
        hook!(ctx, FEW_ACTIONS, trial::on_confirm(what, origin));
    }
}

fn all_events() -> Vec<Event<'static>> {
    let power = |dbm| SettingOf::TxPower(Dbm::from_whole(dbm));
    let low: &'static [_] = Box::leak(Box::new([power(3)]));
    let high: &'static [_] = Box::leak(Box::new([power(9)]));
    let edits = [low, high].map(|change| Event::Edit {
        token: EditToken(1),
        edit: Edit::Settings(SettingsChange(change)),
    });
    let events = events().into_iter().map(|(event, _)| event);
    events.chain(edits).collect()
}

proptest! {
    /// `Actions::push` stops the test if there is no room. Here every function uses up its
    /// limit, and all timers are due all the time.
    #[test]
    fn no_call_asks_for_too_much(
        steps in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..60),
    ) {
        let events = all_events();
        let mut node = Node::just_started(boot());
        GREEDY.set(true);
        ALL_DUE.set(true);
        let mut open = Vec::new();
        for (event, choice) in steps {
            let event = match open.pop() {
                Some(token) if choice % 2 == 0 => Event::Persisted {
                    token,
                    result: if choice % 4 == 0 { Ok(()) } else { Err(PersistError::Flash) },
                },
                other => {
                    open.extend(other);
                    *event.get(&events)
                }
            };
            node.now += Duration::from_secs(u64::from(choice) * 100);
            if choice % 8 == 1 {
                let (result, _) = node.with(|ctx| {
                    change::save_regions(ctx, None, Origin::Usb)
                });
                if let Ok(id) = result {
                    open.push(PersistToken { owner: PersistOwner::Change, number: id.0 });
                }
            }
            for action in node.handle(event) {
                if let Action::Persist { token, .. } = action {
                    open.push(token);
                }
            }
            node.core.work(node.now, &mut node.out);
            node.out.clear();
        }
        GREEDY.set(false);
        ALL_DUE.set(false);
        prop_assert_eq!(node.out.lost(), 0);
    }
}

/// What can happen to a node that relays and sends.
#[derive(Clone, Debug)]
enum Step {
    Hear {
        direct: bool,
        kind: u8,
        own: bool,
        payload: Vec<u8>,
    },
    Queue {
        own: bool,
        priority: u8,
    },
    /// The answer of the radio: sent, failed or busy. Or none, and then it comes too late.
    Result(u8),
    Wait(u32),
    Work,
    Power(u8),
}

fn step() -> impl Strategy<Value = Step> {
    let payload = prop::collection::vec(any::<u8>(), 0..60);
    prop_oneof![
        4 => (any::<bool>(), 0..16_u8, any::<bool>(), payload)
            .prop_map(|(direct, kind, own, payload)| Step::Hear { direct, kind, own, payload }),
        2 => (any::<bool>(), 0..6_u8).prop_map(|(own, priority)| Step::Queue { own, priority }),
        6 => (0..8_u8).prop_map(Step::Result),
        3 => (0..30_000_u32).prop_map(Step::Wait),
        1 => Just(Step::Work),
        1 => (0..8_u8).prop_map(Step::Power),
    ]
}

proptest! {
    /// Whatever happens, the radio has one frame at a time, each has one result that counts, and
    /// the node never waits for something that does not come.
    #[test]
    fn any_events_give_one_result_for_each_transmission(
        steps in prop::collection::vec(step(), 1..120),
        limit in prop::option::of(0..3_u16),
    ) {
        let mut state = relaying();
        if let Some(limit) = limit {
            state.settings.legal_limit = crate::settings::LegalLimit::PerMille(limit);
        }
        let mut node = Node::new(state);
        let us = node.core.public_key(IdentitySlot::Relay).unwrap().0[0];
        let mut on_air: Option<TxToken> = None;
        let (mut asked, mut ended, mut busy, mut late) = (0_u32, 0_u32, 0_u32, 0_u32);
        for step in steps {
            let mut old = None;
            let lost = node.core.status().counters.lost_results;
            let actions = match step {
                Step::Hear { direct, kind, own, payload } => {
                    let header = kind << 2 | if direct { 2 } else { 1 };
                    let hop = if own { us } else { !us };
                    let frame = [&[header, 1, hop][..], &payload].concat();
                    node.hear(&frame)
                }
                Step::Queue { own, priority } => {
                    let row = TxRow {
                        owner: if own { TxOwner::Reply } else { TxOwner::Relay },
                        priority,
                        ..outgoing(&[0x0E, 0, 1, 2, 3, 4])
                    };
                    let _ = node.with(|ctx| sched::queue(ctx, row));
                    node.handle(Event::Tick)
                }
                Step::Result(answer) => {
                    let (token, event): (_, fn(TxToken) -> Event<'static>) = match answer {
                        0..4 => (on_air.take(), Event::TxDone),
                        4 => (on_air.take(), Event::TxFailed),
                        5 => {
                            busy += u32::from(on_air.is_some());
                            (on_air.take(), Event::ChannelBusy)
                        }
                        _ => {
                            late += 1;
                            (Some(TxToken(u32::MAX)), Event::TxDone)
                        }
                    };
                    let Some(token) = token else { continue };
                    if answer < 5 {
                        ended += 1;
                    }
                    old = (answer < 6).then_some(token);
                    node.handle(event(token))
                }
                Step::Wait(millis) => {
                    node.pass(Duration::from_millis(millis.into()));
                    node.handle(Event::Tick)
                }
                Step::Work => {
                    let before = node.core.key_operations();
                    node.core.work(node.now, &mut node.out);
                    prop_assert!(node.core.key_operations() - before <= 1);
                    node.take_actions()
                }
                Step::Power(0) => node.handle(Event::Power(PowerState::NoTransmit)),
                Step::Power(_) => node.handle(Event::Power(PowerState::Normal)),
            };
            // A frame whose result was lost does not count as on air any more.
            if node.core.status().counters.lost_results > lost {
                prop_assert!(on_air.take().is_some());
                ended += 1;
            }
            if let Some((token, frame)) = node.transmitted(&actions) {
                prop_assert_eq!(on_air, None);
                prop_assert!(!frame.is_empty());
                on_air = Some(token);
                asked += 1;
            }
            // The same result again changes nothing.
            if let Some(token) = old {
                late += 1;
                let actions = node.handle(Event::TxDone(token));
                if let Some((token, _)) = node.transmitted(&actions) {
                    prop_assert_eq!(on_air, None);
                    on_air = Some(token);
                    asked += 1;
                }
            }
            let counters = node.core.status().counters;
            prop_assert_eq!(asked, ended + busy + u32::from(on_air.is_some()));
            prop_assert_eq!(counters.late_tokens, late);
            for (table, used, all) in node.core.tables() {
                prop_assert!(used <= all, "{}", table);
            }
        }

        // Left alone, it sends or ends everything.
        node.handle(Event::Power(PowerState::Normal));
        let end = node.now + Duration::from_secs(2 * 3600);
        for _ in 0..2000 {
            if let Some(token) = on_air.take() {
                let actions = node.handle(Event::TxDone(token));
                on_air = node.transmitted(&actions).map(|(token, _)| token);
                continue;
            }
            if node.core.work(node.now, &mut node.out) {
                let actions = node.take_actions();
                on_air = node.transmitted(&actions).map(|(token, _)| token);
                continue;
            }
            match node.core.next_deadline() {
                Some(due) if due <= end => node.now = node.now.max(due),
                _ => break,
            }
            let actions = node.handle(Event::Tick);
            on_air = node.transmitted(&actions).map(|(token, _)| token);
        }
        prop_assert_eq!(node.core.status().queue, 0);
        let held = node.core.tables()[1];
        prop_assert_eq!(held.1, 0);
    }
}

/// The chip has 10 KB for all that is not in the tables. Here, where an address has 8 bytes,
/// it is a little more than there.
#[test]
fn core_is_small() {
    use core::mem::size_of;
    std::println!("Core: {} bytes", size_of::<Core<'_>>());
    std::println!("ModuleStates: {} bytes", size_of::<ModuleStates>());
    std::println!("Config: {} bytes", size_of::<Config<'_>>());
    std::println!("Ctx: {} bytes", size_of::<Ctx<'_, '_>>());
    assert!(size_of::<Core<'_>>() <= 10_240);
}
