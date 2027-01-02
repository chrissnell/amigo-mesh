//! Our own node: the core, with the simulator in place of the radio, the storage and the
//! applications.

use amigo_core::config::{BoardLimits, EndpointKind, Profile, StartKind};
use amigo_core::core::Core;
use amigo_core::event::owned::OwnedEvent;
use amigo_core::event::{
    Delivery, Outcome, PersistClass, Question, RecordKey, RecordRef, RecordValue, Sender,
    StoredRegion, SystemRequest,
};
use amigo_core::limits::MAX_ACTIONS;
use amigo_core::settings::{AccessSettings, RadioValues, Rules as CoreRules};
use amigo_core::types::{
    ChannelId, ChannelRow, ClientEntry, ClientRow, ClockMark, ContactEntry, ContactRow, EditToken,
    EpochSecs, IdentityKeys, IdentitySlot, Link as CoreLink, PersistToken, QuestionId, RegionId,
    RegionMeta, RegionRow, ReplyHandle, SendToken, SignerList, SignerRow, SignerSource, TimeSource,
    Trust, TxToken,
};
use amigo_core::{Action, Actions, BootState, CoreResources, Event, NodeConfig, Settings};
use amigo_proto::PublicKey;
use amigo_radio::airtime::time_on_air;
use amigo_radio::{Dbm, Duration, Hertz, Instant, LoraParams, RadioState};
use serde::{Deserialize, Serialize};

use crate::checks::{AirtimeRule, Identity, Region, Regions, Role, Rules};
use crate::fault::{Fault, Player};
use crate::millis;
use crate::node::{
    AirEvent, Boot, Link, NodeOut, SaveTag, SendTag, SimNode, TxResult as Sent, TxTag,
};
use crate::world::{NodeId, World};

/// A node with our core. It reports all that the checks ask for.
///
/// Events for it come through [`CoreNode::give`], and what it tells its applications through
/// [`CoreNode::said`].
pub struct CoreNode {
    options: Options,
    /// What it has saved, ever. The disk holds the numbers of the newest ones.
    saved: Vec<Record>,
    running: Option<Running>,
}

#[derive(Clone)]
struct Options {
    profile: Profile,
    settings: Settings,
    keys: [Option<IdentityKeys>; 2],
    regions: Regions,
    channels: Vec<ChannelRow>,
    contacts: Vec<ContactEntry>,
    clients: Vec<ClientEntry>,
    signers: SignerList,
    has_clock: bool,
    takes_texts: bool,
    only_signers_change: bool,
}

struct Running {
    core: Core<'static>,
    actions: Actions,
    /// One for each link.
    sending: [Option<Sending>; 2],
    /// What the core asked to be saved, to answer it.
    saving: Vec<(SaveTag, PersistToken, PersistClass)>,
    commands: SignedCommands,
    last_save: u64,
    /// It is not known that there is no slow work.
    may_work: bool,
    /// The processor calculates until then.
    busy_until: Instant,
    reboot_at: Option<Instant>,
    rules: Option<Rules>,
}

#[derive(Clone, Copy)]
struct Sending {
    token: TxToken,
    /// The radio is stuck if there is no result until then.
    until: Instant,
}

/// What a node tells its applications.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Said {
    Delivered {
        to: IdentitySlot,
        /// The key of the sender, if it is known.
        from: Option<PublicKey>,
        sent_at: Option<u32>,
        /// Or the other contents, without their fixed fields.
        text: Vec<u8>,
        hops: u8,
        flooded: bool,
        trust: Trust,
        /// To answer it, if it is a request.
        reply: Option<ReplyHandle>,
    },
    Ended {
        token: SendToken,
        outcome: String,
    },
    Reply(String),
    /// Something that only the applications or the board can do. Answer it with
    /// [`Event::Answer`].
    Asked {
        question: QuestionId,
        /// For [`Question::SetSensor`], the name and the value.
        about: String,
    },
    /// How a change ended.
    Edited {
        token: EditToken,
        result: Result<String, String>,
    },
}

/// A copy of a [`RecordRef`].
enum Record {
    Identity(IdentitySlot, Option<(IdentityKeys, EpochSecs)>),
    Settings(Box<Settings>),
    Access(AccessSettings),
    Regions(RegionMeta, Vec<RegionRow>),
    Channels(Vec<Option<ChannelRow>>),
    Signers(Box<SignerList>),
    ClockMark(ClockMark),
    Client(ClientRow, Option<ClientEntry>),
    Replay(Vec<(ClientRow, EpochSecs, EpochSecs)>),
    Contact(ContactRow, Option<ContactEntry>),
    /// Names, which the core does not read again.
    Name,
}

/// The saves that signed commands wait for. A command may come only after its number is saved, or a
/// restart would let it come again.
struct SignedCommands {
    /// With the numbers that were asked to be saved.
    list: SignerList,
    /// The save of the newest number of a signer, until its command comes, and the number before.
    waiting: Vec<(PublicKey, SaveTag, u32)>,
}

impl SignedCommands {
    fn new(list: SignerList) -> SignedCommands {
        SignedCommands {
            list,
            waiting: Vec::new(),
        }
    }

    fn saving(&mut self, tag: SaveTag, list: &SignerList) {
        for row in list.rows.iter().flatten() {
            let mut known = self.list.rows.iter().flatten();
            let Some(before) = known.find(|known| known.key == row.key) else {
                continue;
            };
            if before.last_number < row.last_number {
                self.waiting.retain(|(key, ..)| *key != row.key);
                self.waiting.push((row.key, tag, before.last_number));
            }
        }
        self.list = *list;
    }

    /// The numbers stay as they were, so a later save of the same ones counts again.
    fn save_failed(&mut self, tag: SaveTag) {
        for (key, _, before) in self.waiting.iter().filter(|(_, saving, _)| *saving == tag) {
            let mut rows = self.list.rows.iter_mut().flatten();
            if let Some(row) = rows.find(|row| row.key == *key) {
                row.last_number = *before;
            }
        }
    }

    fn delivered(&mut self, delivery: &Delivery<'_>, out: &mut NodeOut) {
        if delivery.trust == Trust::Signed {
            self.took_effect(sender_key(delivery.from), out);
        }
    }

    /// By the command that waits for longest. Who has sent it does not show.
    fn changed(&mut self, out: &mut NodeOut) {
        let from = self.waiting.first().map(|(key, ..)| *key);
        self.took_effect(from, out);
    }

    fn took_effect(&mut self, from: Option<PublicKey>, out: &mut NodeOut) {
        /// Saves are counted from 1.
        const NONE: SaveTag = SaveTag(0);
        let place = self.waiting.iter().position(|(key, ..)| Some(*key) == from);
        let tag = place.map_or(NONE, |place| self.waiting.remove(place).1);
        out.effect(tag, "a signed command");
    }
}

/// The time of one operation with a public key on the chip.
const OPERATION: Duration = millis(40);
const BUILD_TIME: EpochSecs = EpochSecs(1_790_000_000);
const SLOTS: [IdentitySlot; 2] = [IdentitySlot::Endpoint, IdentitySlot::Relay];

impl CoreNode {
    /// It has the settings of a new node, at the frequency that the simulated nodes use.
    pub fn new(profile: Profile) -> CoreNode {
        let config = node_config(profile);
        let mut settings = Settings::new(CoreRules::new(&config, true));
        settings.radio = RadioValues {
            frequency: Some(Hertz(869_618_000)),
            lora: LoraParams {
                bandwidth: Hertz(62_500),
                sf: 8,
                cr: 5,
            },
        };
        CoreNode {
            options: Options {
                profile,
                settings,
                keys: [None, None],
                regions: Regions::default(),
                channels: Vec::new(),
                contacts: Vec::new(),
                clients: Vec::new(),
                signers: SignerList::EMPTY,
                has_clock: true,
                takes_texts: true,
                only_signers_change: false,
            },
            saved: Vec::new(),
            running: None,
        }
    }

    pub fn repeater() -> CoreNode {
        CoreNode::new(Profile::Repeater)
    }

    pub fn companion() -> CoreNode {
        CoreNode::new(Profile::Companion)
    }

    /// A companion that can also relay. It does so once its settings say it.
    pub fn combined() -> CoreNode {
        CoreNode::new(Profile::Combined(EndpointKind::Chat))
    }

    /// Changes what it starts with the first time.
    #[must_use]
    pub fn settings(mut self, change: impl FnOnce(&mut Settings)) -> CoreNode {
        change(&mut self.options.settings);
        self
    }

    /// Without this, each identity gets a key of its own from the seed.
    #[must_use]
    pub fn key(mut self, slot: IdentitySlot, keys: IdentityKeys) -> CoreNode {
        let [endpoint, relay] = &mut self.options.keys;
        *match slot {
            IdentitySlot::Endpoint => endpoint,
            IdentitySlot::Relay => relay,
        } = Some(keys);
        self
    }

    #[must_use]
    pub fn regions(mut self, regions: Regions) -> CoreNode {
        self.options.regions = regions;
        self
    }

    #[must_use]
    pub fn channel(mut self, channel: ChannelRow) -> CoreNode {
        self.options.channels.push(channel);
        self
    }

    #[must_use]
    pub fn contact(mut self, contact: ContactEntry) -> CoreNode {
        self.options.contacts.push(contact);
        self
    }

    #[must_use]
    pub fn client(mut self, client: ClientEntry) -> CoreNode {
        self.options.clients.push(client);
        self
    }

    /// The holder of this key may give it signed commands.
    #[must_use]
    pub fn signer(mut self, key: PublicKey) -> CoreNode {
        let mut rows = self.options.signers.rows.iter_mut();
        let free = rows.find(|row| row.is_none());
        *free.expect("the list of signers is full") = Some(SignerRow {
            key,
            source: SignerSource::Operator,
            removed: false,
            last_number: 0,
            last_signature: [0; 4],
        });
        self
    }

    /// No application takes its texts. Without this, there is one from each start on, as with
    /// MeshCore's companion.
    #[must_use]
    pub fn no_text_listener(mut self) -> CoreNode {
        self.options.takes_texts = false;
        self
    }

    /// Nobody but its signers changes its settings or restarts it by a command, and each command does
    /// so once at most. Then every change and such a restart counts as a signed command that took
    /// effect. The applications do not get text commands, so this is the only sign of them.
    #[must_use]
    pub fn only_signers_change(mut self) -> CoreNode {
        self.options.only_signers_change = true;
        self
    }

    /// It does not know the time when it starts.
    #[must_use]
    pub fn no_clock(mut self) -> CoreNode {
        self.options.has_clock = false;
        self
    }

    /// The core, to look at. Panics before the node has started.
    pub fn core(&self) -> &Core<'static> {
        &self.running.as_ref().expect("it has not started yet").core
    }

    /// Panics without this identity.
    pub fn public_key(&self, slot: IdentitySlot) -> PublicKey {
        *self.core().public_key(slot).expect("it has no such key")
    }

    /// Gives a node an event, such as a message to send.
    pub fn give(world: &mut World, node: NodeId, event: Event<'_>) {
        let event = serde_json::to_vec(&OwnedEvent::from(event)).expect("it can be written");
        world.input(node, &event);
    }

    /// What a node has told its applications since the last time.
    pub fn said(world: &mut World, node: NodeId) -> Vec<(Instant, Said)> {
        let said = world.take_app(node).into_iter();
        said.map(|frame| {
            let said = serde_json::from_slice(&frame.bytes).expect("the node has written it");
            (frame.at, said)
        })
        .collect()
    }

    fn start(&mut self, now: Instant, boot: &Boot<'_>) -> Running {
        let config = node_config(self.options.profile);
        // No `unsafe` here, so the tables of a core can only be freed with the whole run.
        let resources: &'static mut CoreResources = Box::leak(Box::new(CoreResources::new()));

        let options = &self.options;
        let mut state = BootState {
            config,
            settings: options.settings.clone(),
            keys: options.keys.clone(),
            keys_created: [BUILD_TIME; 2],
            clock_mark: ClockMark::default(),
            time: options
                .has_clock
                .then_some((EpochSecs(boot.unix_time), TimeSource::Network)),
            airtime: None,
            radio: RadioState::Starting,
            start: StartKind::PowerOn,
            sleep: None,
            signers_lost: false,
            random: true,
        };
        let mut created = boot.first_seed.chacha("identities");
        for slot in SLOTS {
            let (place, wanted) = match slot {
                IdentitySlot::Endpoint => (0, options.profile.endpoint().is_some()),
                IdentitySlot::Relay => (1, options.profile.has_relay()),
            };
            let other = state.keys[1 - place].as_ref();
            let avoid = other.map(|keys| keys.public().node_hash());
            while wanted && state.keys[place].is_none() {
                state.keys[place] = IdentityKeys::try_create(&mut created, avoid);
            }
        }

        let records: Vec<&Record> = boot
            .disk
            .values()
            .map(|number| {
                let number = <[u8; 8]>::try_from(&number[..]).expect("a number was saved");
                &self.saved[u64::from_le_bytes(number) as usize]
            })
            .collect();
        self.fill(resources, &records);
        // The newest times of clients go into rows that are there.
        let replay = |record: &&&Record| matches!(record, Record::Replay(_));
        let (last, first): (Vec<&Record>, Vec<&Record>) =
            records.iter().partition(|record| replay(record));
        for record in first.into_iter().chain(last) {
            restore(record, resources, &mut state);
        }
        let signers = records.iter().find_map(|record| match record {
            Record::Signers(list) => Some(**list),
            _ => None,
        });
        Running {
            commands: SignedCommands::new(signers.unwrap_or(self.options.signers)),
            core: Core::new(resources, state, boot.seed.chacha("core"), now),
            actions: Actions::new(),
            sending: [None; 2],
            saving: Vec::new(),
            last_save: 0,
            may_work: true,
            busy_until: now,
            reboot_at: None,
            rules: None,
        }
    }

    /// What a new node starts with, as far as no record is newer.
    fn fill(&self, resources: &mut CoreResources, records: &[&Record]) {
        let options = &self.options;
        let is_saved = |is_it: &dyn Fn(&Record) -> bool| records.iter().any(|record| is_it(record));
        let Regions {
            table,
            wildcard,
            default,
        } = &options.regions;
        let rows: Vec<StoredRegion<'_>> = (1..)
            .zip(table)
            .map(|(id, region)| StoredRegion {
                id: RegionId(id),
                parent: RegionId::WILDCARD,
                name: &region.name,
                allow_floods: region.floods,
            })
            .collect();
        let default = default.as_ref().map(|name| {
            let row = rows.iter().find(|row| row.name == name);
            row.expect("the default region is in the table").id
        });
        let meta = RegionMeta {
            wildcard_floods: *wildcard,
            default,
            next_id: rows.len() as u16 + 1,
            ..RegionMeta::EMPTY
        };
        let mut put = |record| resources.restore(record).expect("there is room");
        if !is_saved(&|record| matches!(record, Record::Regions(..))) {
            put(RecordValue::Regions { meta, rows: &rows });
        }
        if !is_saved(&|record| matches!(record, Record::Channels(_))) {
            for (id, channel) in (0..).map(ChannelId).zip(&options.channels) {
                put(RecordValue::Channel(id, channel));
            }
        }
        for (row, contact) in (0..).map(ContactRow).zip(&options.contacts) {
            if !is_saved(&|record| matches!(record, Record::Contact(saved, _) if *saved == row)) {
                put(RecordValue::Contact(row, contact));
            }
        }
        if !is_saved(&|record| matches!(record, Record::Signers(_))) {
            put(RecordValue::Signers(&options.signers));
        }
        for (row, client) in (0..).map(ClientRow).zip(&options.clients) {
            if !is_saved(&|record| matches!(record, Record::Client(saved, _) if *saved == row)) {
                put(RecordValue::Client(row, client));
            }
        }
    }

    /// One event for the core, and what it asks for.
    fn handle(&mut self, now: Instant, event: Event<'_>, out: &mut NodeOut) {
        let running = self.running.as_mut().expect("it has started");
        let before = running.core.key_operations();
        running.core.handle(now, event, &mut running.actions);
        running.may_work = true;
        let operations = running.core.key_operations().wrapping_sub(before);
        out.handled(running.actions.iter().count(), MAX_ACTIONS, operations);
        assert_eq!(running.actions.lost(), 0, "the core lost actions");
        self.carry_out(now, out);
    }

    fn work(&mut self, now: Instant, out: &mut NodeOut) {
        let running = self.running.as_mut().expect("it has started");
        let before = running.core.key_operations();
        running.may_work = running.core.work(now, &mut running.actions);
        let operations = running.core.key_operations().wrapping_sub(before);
        if operations > 0 {
            running.busy_until = now + OPERATION;
        }
        out.worked(running.actions.iter().count(), MAX_ACTIONS, operations);
        assert_eq!(running.actions.lost(), 0, "the core lost actions");
        self.carry_out(now, out);
    }

    fn carry_out(&mut self, now: Instant, out: &mut NodeOut) {
        let running = self.running.as_mut().expect("it has started");
        let Running {
            core,
            actions,
            sending,
            saving,
            commands,
            last_save,
            reboot_at,
            ..
        } = running;
        let only_signers_change = self.options.only_signers_change;
        // Before the actions, because a change can be the reason for one.
        let rules = rules(core);
        if running.rules.as_ref() != Some(&rules) {
            out.rules(rules.clone());
            running.rules = Some(rules);
        }
        for action in actions.iter() {
            match action {
                Action::Transmit {
                    link,
                    token,
                    slot,
                    access,
                } => {
                    let frame = core.frame(slot).to_vec();
                    let (on, place) = match link {
                        CoreLink::LORA => (Link::Radio, 0),
                        _ => (Link::Wire, 1),
                    };
                    let airtime = match on {
                        Link::Radio => time_on_air(&core.settings().radio.lora, frame.len()),
                        Link::Wire => Duration::ZERO,
                    };
                    out.transmit(on, TxTag(token.0.into()), frame, access);
                    if on == Link::Radio {
                        out.with_airtime(airtime);
                    }
                    let half = Duration::from_micros(airtime.as_micros() / 2);
                    sending[place] = Some(Sending {
                        token,
                        until: now + airtime + half + millis(500),
                    });
                }
                Action::Configure { config, .. } => out.configure(config),
                Action::Deliver(slot) => {
                    let delivery = core.delivery(slot);
                    commands.delivered(&delivery, out);
                    let said = delivered(&delivery, core.delivery_tag(slot), out);
                    say(&said, out);
                }
                Action::Persist { token, key, class } => {
                    *last_save += 1;
                    let (tag, number) = (SaveTag(*last_save), self.saved.len() as u64);
                    let record = copy(key, core.record(key));
                    match &record {
                        Record::Signers(list) => commands.saving(tag, list),
                        Record::Settings(_) | Record::Access(_) | Record::Regions(..)
                            if only_signers_change =>
                        {
                            commands.changed(out);
                        }
                        _ => {}
                    }
                    self.saved.push(record);
                    out.save(tag, &format!("{key:?}"), number.to_le_bytes().to_vec());
                    saving.push((tag, token, class));
                }
                Action::Outcome { token, outcome } => {
                    if let Outcome::Replied(slot) = outcome {
                        let said = delivered(&core.delivery(slot), core.delivery_tag(slot), out);
                        say(&said, out);
                    }
                    let outcome = match outcome {
                        Outcome::Replied(_) => "Replied".to_owned(),
                        outcome => format!("{outcome:?}"),
                    };
                    out.send_ended(SendTag(token.0.into()), outcome.clone());
                    say(&Said::Ended { token, outcome }, out);
                }
                Action::CommandReply(slot) => {
                    say(&Said::Reply(core.reply(slot).text.to_owned()), out);
                }
                Action::Edited { token, result } => {
                    let result = result.map(|done| format!("{done:?}"));
                    let result = result.map_err(|error| format!("{error:?}"));
                    say(&Said::Edited { token, result }, out);
                }
                Action::Changed(_) | Action::Note(_) => out.say(format!("{action:?}")),
                Action::System(SystemRequest::Reboot { after, .. }) => {
                    if only_signers_change {
                        commands.changed(out);
                    }
                    *reboot_at = Some(now + after);
                }
                Action::Ask { question, about } => {
                    let about = match about {
                        Question::SetSensor(slot) => core.reply(slot).text.to_owned(),
                        about => format!("{about:?}"),
                    };
                    say(&Said::Asked { question, about }, out);
                }
                Action::System(_) => {
                    panic!("the simulated node cannot do this yet: {action:?}")
                }
            }
        }
        actions.clear();
        for (name, used, bound) in core.tables() {
            out.table(name, used, bound);
        }
    }

    /// The end of a transmission, if it was not given up already.
    fn sent(
        &mut self,
        now: Instant,
        link: Link,
        result: Sent,
        tag: Option<TxTag>,
        out: &mut NodeOut,
    ) {
        let running = self.running.as_mut().expect("it has started");
        let place = &mut running.sending[usize::from(link == Link::Wire)];
        let is_it =
            |sending: &mut Sending| tag.is_none_or(|tag| tag.0 == u64::from(sending.token.0));
        let Some(Sending { token, .. }) = place.take_if(is_it) else {
            return;
        };
        out.tx_result(TxTag(token.0.into()), result);
        let event = match result {
            Sent::Sent => Event::TxDone(token),
            Sent::Failed => Event::TxFailed(token),
            Sent::Busy => Event::ChannelBusy(token),
        };
        self.handle(now, event, out);
    }
}

/// The rules that the checks go by.
fn rules(core: &Core<'_>) -> Rules {
    let settings = core.settings();
    let profile = settings.rules.profile;
    let identities = SLOTS.into_iter().filter_map(|slot| {
        let chat = slot == IdentitySlot::Endpoint && profile.endpoint() == Some(EndpointKind::Chat);
        Some(Identity {
            key: *core.public_key(slot)?,
            role: if chat { Role::Chat } else { Role::Server },
        })
    });
    let regions = core.regions();
    let default = regions.meta().default;
    Rules {
        identities: identities.collect(),
        regions: Regions {
            table: regions
                .iter()
                .map(|row| Region {
                    name: row.name.as_str().to_owned(),
                    floods: row.allow_floods,
                })
                .collect(),
            wildcard: regions.meta().wildcard_floods,
            default: default.and_then(|id| regions.name(id).map(str::to_owned)),
        },
        multi_acks: settings.multi_acks,
        airtime: AirtimeRule {
            factor: Some((settings.airtime_factor * 1000.0) as u32),
            hourly: core
                .status()
                .legal_limit
                .map(|per_mille| millis(3600 * u64::from(per_mille))),
        },
        // The size of `CoreResources`.
        remembers: Some(512),
        ..Rules::default()
    }
}

fn say(said: &Said, out: &mut NodeOut) {
    out.app(serde_json::to_vec(said).expect("it can be written"));
}

fn sender_key(sender: Sender<'_>) -> Option<PublicKey> {
    match sender {
        Sender::Contact(_, key) | Sender::Client(_, key) | Sender::Own(_, key) => Some(key),
        Sender::Claimed(_) | Sender::Unknown => None,
    }
}

/// What tells this message from others of the same sender. Answers to a search have no sender and no
/// time, and often no name. Two questions can have the same answer.
fn delivery_id(delivery: &Delivery<'_>, tag: u32, contents: &[u8]) -> Vec<u8> {
    use amigo_core::event::DeliveryBody as Body;
    let time = delivery.sent_at.map_or(0, |time| time.0).to_le_bytes();
    let tag = tag.to_le_bytes();
    match &delivery.body {
        Body::Discovered { key, .. } => [&time, &tag, &key.0[..]].concat(),
        Body::Trace { .. } | Body::Response { .. } => [&time, &tag, contents].concat(),
        _ => [&time, contents].concat(),
    }
}

fn delivered(delivery: &Delivery<'_>, tag: u32, out: &mut NodeOut) -> Said {
    use amigo_core::event::DeliveryBody as Body;
    let from = sender_key(delivery.from);
    let text = match delivery.body {
        Body::Text(text) | Body::CommandReply(text) | Body::Raw(text) => text,
        Body::RoomText { text, .. } => text,
        Body::Port { bytes, .. }
        | Body::ChannelData { bytes, .. }
        | Body::Response { bytes, .. } => bytes,
        Body::Trace { snrs, .. } => snrs,
        Body::Discovered { name, .. } => name,
    };
    let sent_at = delivery.sent_at.map(|time| time.0);
    let name = match delivery.from {
        Sender::Claimed(name) => name.to_vec(),
        _ => from.map_or(Vec::new(), |key| key.0.to_vec()),
    };
    let id = delivery_id(delivery, tag, text);
    out.delivered(&format!("{:?}", delivery.identity), &name, &id);
    Said::Delivered {
        to: delivery.identity,
        from,
        sent_at,
        text: text.to_vec(),
        hops: delivery.hops,
        flooded: delivery.flooded,
        trust: delivery.trust,
        reply: delivery.reply,
    }
}

fn node_config(profile: Profile) -> NodeConfig {
    NodeConfig {
        profile,
        relay_allowed: profile.has_relay(),
        sleeps: false,
        board: BoardLimits {
            min_frequency: Hertz(863_000_000),
            max_frequency: Hertz(928_000_000),
            min_power: Dbm::from_whole(-9),
            max_power: Dbm::from_whole(22),
            // That of MeshCore's programs in the simulation.
            default_power: Dbm::from_whole(10),
            fem_rx_gain: false,
            fem_tx_gain: false,
            adc_multiplier: false,
        },
        settings: &[],
        channels: &[],
        signers: &[],
        contacts: &[],
        version: "sim",
        board_name: "Simulator",
        build_date: "2026",
        build_time: BUILD_TIME,
    }
}

fn copy(key: RecordKey, record: RecordRef<'_>) -> Record {
    match (key, record) {
        (RecordKey::Identity(slot), RecordRef::Identity(record)) => {
            let record = record.map(|record| (record.keys.clone(), record.created));
            Record::Identity(slot, record)
        }
        (_, RecordRef::Settings(settings)) => Record::Settings(Box::new(settings.clone())),
        (_, RecordRef::Access(access)) => Record::Access(access.clone()),
        (_, RecordRef::Regions { meta, rows }) => {
            Record::Regions(*meta, rows.iter().flatten().cloned().collect())
        }
        (_, RecordRef::Channels { rows, changed }) => {
            let mut rows = rows.to_vec();
            if let Some((id, row)) = changed {
                rows[usize::from(id.0)] = row.cloned();
            }
            Record::Channels(rows)
        }
        (_, RecordRef::Signers(list)) => Record::Signers(Box::new(*list)),
        (_, RecordRef::ClockMark(mark)) => Record::ClockMark(mark),
        (RecordKey::Client(row), RecordRef::Client(client)) => Record::Client(row, client.cloned()),
        (_, RecordRef::Replay(rows)) => {
            let rows = (0..).map(ClientRow).zip(rows);
            let times = rows.filter_map(|(row, client)| {
                let client = client.as_ref()?;
                Some((row, client.last_command, client.last_request))
            });
            Record::Replay(times.collect())
        }
        (RecordKey::Contact(row), RecordRef::Contact(contact)) => {
            Record::Contact(row, contact.cloned())
        }
        (_, RecordRef::ContactMeta(_)) => Record::Name,
        (key, record) => panic!("{key:?} names another record: {record:?}"),
    }
}

/// Rows that are not there any more give errors, as they would with real storage.
fn restore(record: &Record, resources: &mut CoreResources, state: &mut BootState) {
    match record {
        Record::Identity(slot, record) => {
            let place = usize::from(*slot == IdentitySlot::Relay);
            let (keys, created) = match record {
                Some((keys, created)) => (Some(keys.clone()), *created),
                None => (None, BUILD_TIME),
            };
            state.keys[place] = keys;
            state.keys_created[place] = created;
        }
        Record::Settings(settings) => {
            state.settings = Settings {
                access: state.settings.access.clone(),
                rules: state.settings.rules,
                ..(**settings).clone()
            };
        }
        Record::Access(access) => state.settings.access = access.clone(),
        Record::Regions(meta, rows) => {
            let rows: Vec<StoredRegion<'_>> = rows
                .iter()
                .map(|row| StoredRegion {
                    id: row.id,
                    parent: row.parent,
                    name: row.name.as_str(),
                    allow_floods: row.allow_floods,
                })
                .collect();
            let regions = RecordValue::Regions {
                meta: *meta,
                rows: &rows,
            };
            resources.restore(regions).expect("the core has checked it");
        }
        Record::Channels(rows) => {
            for (id, row) in (0..).map(ChannelId).zip(rows) {
                if let Some(row) = row {
                    let restored = resources.restore(RecordValue::Channel(id, row));
                    restored.expect("it was in this row");
                }
            }
        }
        Record::Signers(list) => {
            let restored = resources.restore(RecordValue::Signers(list));
            restored.expect("there is always room");
        }
        Record::ClockMark(mark) => state.clock_mark = *mark,
        Record::Client(row, Some(client)) => {
            let _ = resources.restore(RecordValue::Client(*row, client));
        }
        Record::Replay(times) => {
            for (row, last_command, last_request) in times {
                let _ = resources.restore(RecordValue::Replay {
                    row: *row,
                    last_command: *last_command,
                    last_request: *last_request,
                });
            }
        }
        Record::Contact(row, Some(contact)) => {
            let _ = resources.restore(RecordValue::Contact(*row, contact));
        }
        Record::Client(_, None) | Record::Contact(_, None) | Record::Name => {}
    }
}

impl SimNode for CoreNode {
    fn boot(&mut self, now: Instant, boot: &Boot<'_>, out: &mut NodeOut) {
        self.running = Some(self.start(now, boot));
        self.handle(now, Event::Tick, out);
        if self.options.takes_texts {
            self.handle(now, Event::TextListeners(true), out);
        }
    }

    fn on_radio(&mut self, now: Instant, link: Link, event: AirEvent<'_>, out: &mut NodeOut) {
        let core_link = match link {
            Link::Radio => CoreLink::LORA,
            Link::Wire => CoreLink(1),
        };
        match event {
            AirEvent::Received {
                frame,
                snr,
                rssi,
                airtime,
            } => {
                let received = Event::Received {
                    link: core_link,
                    bytes: frame,
                    snr,
                    rssi,
                    airtime,
                };
                self.handle(now, received, out);
            }
            AirEvent::Damaged { airtime } => {
                let link = core_link;
                self.handle(now, Event::Damaged { link, airtime }, out);
            }
            AirEvent::TxDone(tag) => self.sent(now, link, Sent::Sent, Some(tag), out),
            AirEvent::TxFailed(tag) => self.sent(now, link, Sent::Failed, Some(tag), out),
            AirEvent::ChannelBusy(tag) => self.sent(now, link, Sent::Busy, Some(tag), out),
            // The radio task would answer for it.
            AirEvent::Reset => self.sent(now, Link::Radio, Sent::Failed, None, out),
        }
    }

    fn run(&mut self, now: Instant, out: &mut NodeOut) {
        let running = self.running.as_mut().expect("it has started");
        let [radio, _] = running.sending;
        if radio.is_some_and(|sending| sending.until <= now) {
            out.reset_radio();
            self.sent(now, Link::Radio, Sent::Failed, None, out);
        }
        let running = self.running.as_mut().expect("it has started");
        if running.reboot_at.take_if(|at| *at <= now).is_some() {
            out.reboot();
        }
        if running.busy_until <= now {
            if running.core.next_deadline().is_some_and(|due| due <= now) {
                self.handle(now, Event::Tick, out);
            } else if running.may_work {
                self.work(now, out);
            }
        }
        if self.next_wake().is_some_and(|next| next <= now) {
            out.more_work();
        }
    }

    fn next_wake(&self) -> Option<Instant> {
        let running = self.running.as_ref()?;
        let results = running.sending.iter().take(1).flatten();
        let results = results.map(|sending| sending.until);
        let start = Instant::from_micros(0);
        let core = running
            .core
            .next_deadline()
            .into_iter()
            .chain(running.may_work.then_some(start))
            .map(|due| due.max(running.busy_until));
        results.chain(core).chain(running.reboot_at).min()
    }

    fn on_app(&mut self, now: Instant, bytes: &[u8], out: &mut NodeOut) {
        let event: OwnedEvent = serde_json::from_slice(bytes).expect("an event for the core");
        if let OwnedEvent::Send { token, .. } = event {
            out.send_accepted(SendTag(token.0.into()));
        }
        event.with(|event| self.handle(now, event, out));
    }

    fn on_saved(&mut self, now: Instant, tag: SaveTag, ok: bool, out: &mut NodeOut) {
        let running = self.running.as_mut().expect("it has started");
        let at = running
            .saving
            .iter()
            .position(|(saving, ..)| *saving == tag);
        let Some(at) = at else {
            return;
        };
        let (_, token, class) = running.saving.remove(at);
        if !ok {
            running.commands.save_failed(tag);
        }
        let result = match ok {
            true => Ok(()),
            false => Err(amigo_core::event::PersistError::Flash),
        };
        self.handle(now, Event::Persisted { token, result }, out);
        if ok && class == PersistClass::Critical {
            out.effect(tag, format!("{:?}", token.owner));
        }
    }

    fn on_fault(&mut self, now: Instant, fault: &Fault, out: &mut NodeOut) -> Player {
        let Fault::ClockStep(seconds) = *fault else {
            return fault.usual_player();
        };
        let (time, _) = self.core().status().time;
        let set = Event::TimeSet {
            time: EpochSecs(time.0.saturating_add_signed(seconds)),
            source: TimeSource::Gps,
        };
        self.handle(now, set, out);
        Player::Node
    }
}

#[cfg(test)]
mod tests {
    use amigo_core::event::{ChannelEdit, Edit};
    use amigo_core::types::ChannelKeyLen;
    use amigo_core::{Setting, SettingsChange};
    use amigo_proto::{NodeType, SharedSecret};

    use super::*;
    use crate::checks::Check;
    use crate::clock::Seed;
    use crate::replay::Input;
    use crate::{check_repeatable, secs};

    const NODE: &str = "Node";

    fn add(w: &mut World, node: CoreNode) -> NodeId {
        let node = w.add(NODE, (0, 0), node);
        w.run_for(secs(5));
        node
    }

    fn set_channel(w: &mut World, node: NodeId, token: u32, name: &str) {
        let edit = Edit::Channel(ChannelEdit::Set {
            row: None,
            name,
            secret: &SharedSecret([9; 32]),
            key_len: ChannelKeyLen::Bytes32,
        });
        let token = EditToken(token);
        CoreNode::give(w, node, Event::Edit { token, edit });
    }

    fn set_flood_max(w: &mut World, node: NodeId, token: u32, hops: i32) {
        let change = [Setting::FloodMax(hops)];
        let edit = Edit::Settings(SettingsChange(&change));
        let token = EditToken(token);
        CoreNode::give(w, node, Event::Edit { token, edit });
    }

    fn channels(w: &mut World, node: NodeId) -> Vec<String> {
        let core = w.node::<CoreNode>(node).core();
        let rows = (0..16).filter_map(|id| core.channel(ChannelId(id)));
        rows.map(|row| row.name.as_str().to_owned()).collect()
    }

    fn flood_max(w: &mut World, node: NodeId) -> u8 {
        w.node::<CoreNode>(node).core().settings().flood_max
    }

    fn edited(w: &mut World, node: NodeId) -> Vec<(u32, bool)> {
        let said = CoreNode::said(w, node).into_iter();
        said.filter_map(|(_, said)| match said {
            Said::Edited { token, result } => Some((token.0, result.is_ok())),
            _ => None,
        })
        .collect()
    }

    /// A node that starts with something in each table.
    fn full() -> CoreNode {
        let key = IdentityKeys::from_private(&[0x40; 64]).unwrap();
        let contact = ContactEntry::new(*key.public(), NodeType::CHAT, EpochSecs(7));
        let north = Region {
            name: "north".to_owned(),
            floods: true,
        };
        CoreNode::combined().contact(contact).regions(Regions {
            table: vec![north],
            wildcard: false,
            default: None,
        })
    }

    /// Only the saved parts change. What the node was made with stays too.
    #[test]
    fn changes_and_everything_else_survive_a_reboot() {
        let w = &mut World::new(1);
        let node = add(w, full());
        set_channel(w, node, 1, "one");
        w.run_for(secs(1));
        set_flood_max(w, node, 2, 5);
        w.run_for(secs(1));
        assert_eq!(edited(w, node), [(1, true), (2, true)]);
        for fault in [Fault::Reboot, Fault::PowerCut, Fault::Reboot] {
            let key = w.node::<CoreNode>(node).public_key(IdentitySlot::Relay);
            w.fault(node, fault);
            w.run_for(secs(5));
            assert_eq!(channels(w, node), ["one"]);
            assert_eq!(flood_max(w, node), 5);
            let core = w.node::<CoreNode>(node);
            assert_eq!(core.public_key(IdentitySlot::Relay), key);
            let core = core.core();
            assert!(core.region("north").is_some());
            assert!(!core.regions().meta().wildcard_floods);
            assert!(core.contact(ContactRow(0)).is_some());
        }
        w.finish();
    }

    #[test]
    fn failed_save_changes_nothing() {
        let w = &mut World::new(2);
        let node = add(w, full());
        w.fault(node, Fault::SavesFail(true));
        set_flood_max(w, node, 1, 5);
        w.run_for(secs(1));
        set_channel(w, node, 2, "one");
        w.run_for(secs(1));
        assert_eq!(edited(w, node), [(1, false), (2, false)]);
        assert_eq!(flood_max(w, node), 64);
        assert_eq!(channels(w, node), [""; 0]);

        w.fault(node, Fault::SavesFail(false));
        set_flood_max(w, node, 3, 6);
        w.run_for(secs(1));
        assert_eq!(edited(w, node), [(3, true)]);
        assert_eq!(flood_max(w, node), 6);
        w.finish();
    }

    /// The change is there afterwards or it is not, and the node goes on.
    #[test]
    fn restart_during_a_save_leaves_the_old_or_the_new() {
        let mut seen = [0, 0];
        for seed in 0..20 {
            let w = &mut World::new(seed);
            w.save_time(millis(50));
            let node = add(w, full());
            set_flood_max(w, node, 1, 5);
            w.run_for(millis(10));
            assert_eq!(flood_max(w, node), 64, "it is not saved yet");
            w.fault(node, Fault::PowerCut);
            w.run_for(secs(5));
            assert_eq!(edited(w, node), []);
            let found = flood_max(w, node);
            assert!([5, 64].contains(&found));
            seen[usize::from(found == 5)] += 1;

            set_flood_max(w, node, 2, 7);
            w.run_for(secs(1));
            assert_eq!(edited(w, node), [(2, true)]);
            assert_eq!(flood_max(w, node), 7);
            w.finish();
        }
        assert!(seen.iter().all(|times| *times > 3), "{seen:?}");
    }

    /// Without a clock, its time never goes back.
    #[test]
    fn time_goes_on_from_the_saved_mark() {
        let w = &mut World::new(3);
        let node = add(w, CoreNode::companion().no_clock());
        let mut last = EpochSecs(0);
        for fault in [Fault::Reboot, Fault::PowerCut, Fault::Reboot] {
            w.run_for(secs(1500));
            let (time, _) = w.node::<CoreNode>(node).core().status().time;
            assert!(time > last);
            last = time;
            w.fault(node, fault);
            w.run_for(secs(1));
            let (time, source) = w.node::<CoreNode>(node).core().status().time;
            assert!(time > last, "{time:?} {last:?}");
            assert_eq!(source, TimeSource::Unknown);
        }
        let (before, _) = w.node::<CoreNode>(node).core().status().time;
        w.fault(node, Fault::ClockStep(-500));
        w.run_for(secs(1));
        let (time, source) = w.node::<CoreNode>(node).core().status().time;
        assert!(time < before && source == TimeSource::Gps);
        w.finish();
    }

    /// With all of this, the same seed gives the same run, and a recording of it can be replayed.
    #[test]
    fn recording_with_saves_and_reboots_gives_the_same_again() {
        let run = |w: &mut World| {
            w.record(NODE);
            let node = add(w, CoreNode::combined());
            set_channel(w, node, 1, "one");
            w.run_for(secs(1));
            w.fault(node, Fault::PowerCut);
            w.run_for(secs(1000));
            w.fault(node, Fault::SavesFail(true));
            set_flood_max(w, node, 2, 5);
            w.run_for(secs(1));
            w.fault(node, Fault::ClockStep(100));
            w.fault(node, Fault::Reboot);
            w.run_for(secs(700));
        };
        check_repeatable(4, run);
        let w = &mut World::new(4);
        run(w);
        w.finish();
        let recording = w.recording(NodeId(0)).unwrap();
        assert!(recording.steps.len() > 20);
        let again = recording.replay(&mut CoreNode::combined());
        assert_eq!(recording.first_difference(&again), None);
        let other = recording.replay(&mut CoreNode::repeater());
        assert!(recording.first_difference(&other).is_some());
    }

    /// Gives the same messages to an application and returns whether K3 takes one for a repeat.
    fn repeats(messages: &[(Delivery<'_>, u32)]) -> bool {
        struct Tells(Vec<Vec<u8>>);
        impl SimNode for Tells {
            fn boot(&mut self, _: Instant, _: &Boot<'_>, out: &mut NodeOut) {
                for id in &self.0 {
                    out.delivered("Endpoint", &[], id);
                }
            }
            fn on_radio(&mut self, _: Instant, _: Link, _: AirEvent<'_>, _: &mut NodeOut) {}
            fn run(&mut self, _: Instant, _: &mut NodeOut) {}
            fn next_wake(&self) -> Option<Instant> {
                None
            }
            fn cannot_report(&self) -> &'static [Check] {
                &[Check::K1, Check::K4, Check::K5, Check::K8, Check::K10]
            }
        }
        let ids = messages
            .iter()
            .map(|(one, tag)| delivery_id(one, *tag, b""));
        let w = &mut World::new(8);
        w.add(NODE, (0, 0), Tells(ids.collect()));
        w.run_for(secs(1));
        let found = w.end();
        assert!(found.iter().all(|one| one.check == Check::K3), "{found:?}");
        !found.is_empty()
    }

    #[test]
    fn answers_of_two_nodes_to_a_search_are_no_repeat() {
        let answer = |key| Delivery {
            body: amigo_core::event::DeliveryBody::Discovered {
                node_type: NodeType::REPEATER,
                key: PublicKey([key; 32]),
                name: b"",
                position: None,
                their_snr: None,
            },
            ..Delivery::EMPTY
        };
        assert!(!repeats(&[(answer(1), 7), (answer(2), 7)]));
        assert!(!repeats(&[(answer(1), 7), (answer(1), 8)]), "two searches");
        assert!(repeats(&[(answer(1), 7), (answer(1), 7)]));
    }

    fn signers(node: &CoreNode) -> Vec<PublicKey> {
        let RecordRef::Signers(list) = node.core().record(RecordKey::Signers) else {
            panic!("another record");
        };
        list.rows.iter().flatten().map(|row| row.key).collect()
    }

    #[test]
    fn signers_are_there_until_others_are_saved() {
        let [one, two] = [PublicKey([1; 32]), PublicKey([2; 32])];
        let w = &mut World::new(5);
        let node = add(w, full().signer(one).signer(two));
        for _ in 0..2 {
            assert_eq!(signers(w.node(node)), [one, two]);
            w.fault(node, Fault::Reboot);
            w.run_for(secs(5));
        }
        w.finish();

        let mut node = full().signer(one);
        let saved = full().signer(two).options.signers;
        node.saved.push(Record::Signers(Box::new(saved)));
        let disk = [("Signers".to_owned(), 0_u64.to_le_bytes().to_vec())].into();
        let boot = Boot {
            name: NODE,
            seed: Seed(1),
            first_seed: Seed(1),
            disk: &disk,
            unix_time: BUILD_TIME.0 + 1,
        };
        node.running = Some(node.start(Instant::from_micros(0), &boot));
        assert_eq!(signers(&node), [two]);
    }

    /// The second event of each start says so.
    #[test]
    fn text_listener_is_told_at_each_start() {
        for (node, events) in [(full(), 2), (full().no_text_listener(), 1)] {
            let w = &mut World::new(7);
            w.record(NODE);
            let node = add(w, node);
            w.fault(node, Fault::Reboot);
            w.run_for(secs(5));
            w.finish();
            let recording = w.recording(node).unwrap();
            let starts = recording.steps.iter();
            let starts = starts.filter(|step| matches!(step.input, Input::Boot { .. }));
            let given = starts.map(|step| {
                let handled = step.did.iter().filter(|did| did.contains("Handled"));
                handled.count()
            });
            assert_eq!(given.collect::<Vec<_>>(), [events; 2]);
        }
    }

    /// When a node passes on its signed command.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Order {
        AfterTheSave,
        BeforeTheSaveEnds,
        WithoutASave,
        AfterAFailedSave,
        TwiceForOneSave,
        FromAnotherSigner,
    }

    /// Saves the number of a command and passes the command on, in this order.
    struct Commanded {
        order: Order,
        commands: SignedCommands,
    }

    impl Commanded {
        fn deliver(&mut self, trust: Trust, out: &mut NodeOut) {
            let from = match self.order {
                Order::FromAnotherSigner => PublicKey([2; 32]),
                _ => PublicKey([1; 32]),
            };
            let delivery = Delivery {
                from: Sender::Own(IdentitySlot::Relay, from),
                trust,
                ..Delivery::EMPTY
            };
            self.commands.delivered(&delivery, out);
        }
    }

    impl SimNode for Commanded {
        fn boot(&mut self, _: Instant, _: &Boot<'_>, _: &mut NodeOut) {}

        fn on_app(&mut self, _: Instant, _: &[u8], out: &mut NodeOut) {
            if self.order != Order::WithoutASave {
                let mut list = self.commands.list;
                list.rows[0].as_mut().unwrap().last_number = 1;
                out.save(SaveTag(1), "Signers", vec![1]);
                self.commands.saving(SaveTag(1), &list);
            }
            if matches!(self.order, Order::WithoutASave | Order::BeforeTheSaveEnds) {
                self.deliver(Trust::Signed, out);
            }
            // This one needs no save.
            self.deliver(Trust::Contact, out);
        }

        fn on_radio(&mut self, _: Instant, _: Link, _: AirEvent<'_>, _: &mut NodeOut) {}

        fn run(&mut self, _: Instant, _: &mut NodeOut) {}

        fn next_wake(&self) -> Option<Instant> {
            None
        }

        fn on_saved(&mut self, _: Instant, tag: SaveTag, ok: bool, out: &mut NodeOut) {
            if !ok {
                self.commands.save_failed(tag);
            }
            let times = match self.order {
                Order::BeforeTheSaveEnds | Order::WithoutASave => 0,
                Order::TwiceForOneSave => 2,
                _ => 1,
            };
            for _ in 0..times {
                self.deliver(Trust::Signed, out);
            }
        }

        fn cannot_report(&self) -> &'static [Check] {
            use Check::{K1, K3, K4, K8, K10};
            &[K1, K3, K4, K8, K10]
        }
    }

    #[test]
    fn k5_finds_a_signed_command_that_does_not_wait_for_its_save() {
        for order in [
            Order::AfterTheSave,
            Order::BeforeTheSaveEnds,
            Order::WithoutASave,
            Order::AfterAFailedSave,
            Order::TwiceForOneSave,
            Order::FromAnotherSigner,
        ] {
            let list = full().signer(PublicKey([1; 32])).options.signers;
            let commands = SignedCommands::new(list);
            let w = &mut World::new(6);
            let commanded = Commanded { order, commands };
            let node = w.add(NODE, (0, 0), commanded);
            w.run_for(secs(1));
            if order == Order::AfterAFailedSave {
                w.fault(node, Fault::SavesFail(true));
            }
            w.input(node, &[]);
            w.run_for(secs(5));
            let found: Vec<Check> = w.end().iter().map(|one| one.check).collect();
            let expected: &[Check] = match order {
                Order::AfterTheSave => &[],
                _ => &[Check::K5],
            };
            assert_eq!(found, expected, "{order:?}");
        }
    }

    /// After a failed save, the same number is saved for the next try.
    #[test]
    fn same_number_counts_again_after_a_failed_save() {
        let list = full().signer(PublicKey([1; 32])).options.signers;
        let mut commands = SignedCommands::new(list);
        let mut newer = list;
        newer.rows[0].as_mut().unwrap().last_number = 1;
        commands.saving(SaveTag(1), &newer);
        commands.save_failed(SaveTag(1));
        commands.saving(SaveTag(2), &newer);
        assert_eq!(commands.waiting, [(PublicKey([1; 32]), SaveTag(2), 0)]);
    }
}
