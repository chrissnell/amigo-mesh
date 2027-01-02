//! As much of a node as `get` and `set` need, and a running MeshCore repeater beside it.

use amigo_core::command::region::{LoadStep, RegionStep, default_changed, saved};
use amigo_core::command::{
    Command, Line, RegionCommand, RegionLoad, Reply, Shown, parse, settings::key_replaced,
};
use amigo_core::config::{BoardLimits, Profile, StartKind};
use amigo_core::core::Core;
use amigo_core::event::ChangeError;
use amigo_core::region::{Regions, RegionsMut};
use amigo_core::settings::Rules;
use amigo_core::types::{ClockMark, EpochSecs, Link, LocalOrigin, TimeSource};
use amigo_core::{
    Action, Actions, BootState, CoreResources, Event, IdentityKeys, IdentitySlot, NodeConfig,
    Origin, RegionMeta, RegionRow, Settings, SettingsChange, SignerId, Slot,
};
use amigo_radio::{Db, Dbm, Duration, Hertz, Instant, RadioState};
use amigo_stock::{Files, Program, Run, StockLib, StockNode, Version};
use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::SeedableRng;

pub const RELAY: IdentitySlot = IdentitySlot::Relay;
pub const ENDPOINT: IdentitySlot = IdentitySlot::Endpoint;
pub const ADMIN: Origin = admin(0);
pub const SIGNED: Origin = Origin::Signed {
    signer: SignerId(0),
    identity: RELAY,
};

pub const fn admin(row: u8) -> Origin {
    Origin::StockAdmin {
        client: Slot::new(row, 0),
        identity: RELAY,
    }
}

/// A board as free as MeshCore's own limits are.
pub const RULES: Rules = Rules {
    profile: Profile::Repeater,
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
    image_confirmed: true,
};

/// Settings, keys and regions, with everything saved at once.
pub struct Node {
    pub settings: Settings,
    pub rows: [Option<RegionRow>; 32],
    pub meta: RegionMeta,
    pub load: RegionLoad,
    pub now: Instant,
    pub keys: Option<IdentityKeys>,
    pub slot: IdentitySlot,
    /// A whole node. It gets the same lines over USB, and must give the same answers.
    pub whole: Option<Whole>,
}

impl Node {
    pub fn new(rules: Rules) -> Self {
        Self {
            settings: Settings::new(rules),
            rows: [const { None }; 32],
            meta: RegionMeta::EMPTY,
            load: RegionLoad::new(),
            now: Instant::from_micros(5_000_000),
            keys: None,
            slot: RELAY,
            whole: None,
        }
    }

    /// From now on, a whole node with the same key and settings must agree.
    pub fn compare_with_whole(&mut self) {
        let keys = self.keys.clone();
        self.whole = Some(Whole::new(self.settings.clone(), [None, keys]));
    }

    /// The answer with its prefix. `None` if the line is a command that this node cannot do.
    pub fn try_line(&mut self, line: &str, origin: Origin) -> Option<String> {
        let old = Regions::new(&self.rows, &self.meta);
        if let Some(step) = self.load.line(line, origin, self.now, &old) {
            let mut reply = Reply::new("");
            if let LoadStep::Replace(old_default) = step {
                let mut table = RegionsMut::new(&mut self.rows, &mut self.meta);
                let result = table.replace(self.load.rows(), old_default);
                self.load.finish(result, &mut reply);
            }
            return Some(reply.as_str().to_owned());
        }
        let line = Line::new(line);
        let mut reply = Reply::new(line.prefix);
        match parse(line.command, origin, self.slot) {
            Err(refusal) => refusal.write(origin, &mut reply),
            Ok(Command::Get(name)) => {
                let shown = Shown {
                    settings: &self.settings,
                    slot: self.slot,
                    keys: self.keys.as_ref(),
                    legal_limit: None,
                };
                name.show(&shown, origin, &mut reply);
            }
            Ok(Command::Set(set)) => {
                let mut new = self.settings.clone();
                match new.apply(SettingsChange(&[set.change(&self.settings)]), origin) {
                    Ok(_) => {
                        self.settings = new;
                        set.name.accepted(&self.settings, self.slot, &mut reply);
                    }
                    Err(error) => {
                        let error = ChangeError::Settings(error);
                        set.name.refused(&error, &self.settings, &mut reply);
                    }
                }
            }
            Ok(Command::SetPrivateKey(key)) => {
                let new = IdentityKeys::from_private(&key.0).ok();
                key_replaced(new.as_ref().map(IdentityKeys::public), &mut reply);
            }
            Ok(Command::Region(command)) => self.region(command, origin, &mut reply),
            Ok(_) => return None,
        }
        Some(reply.as_str().to_owned())
    }

    fn region(&mut self, command: RegionCommand<'_>, origin: Origin, reply: &mut Reply) {
        let mut table = RegionsMut::new(&mut self.rows, &mut self.meta);
        match command.run(&mut table, origin, reply) {
            RegionStep::Done => {}
            RegionStep::Load => self.load.begin(origin, self.now, reply),
            RegionStep::Save => saved(true, reply),
            RegionStep::SaveDefault(new) => {
                table.set_default(new).unwrap();
                default_changed(&table.as_ref(), new, reply);
            }
        }
    }

    pub fn line(&mut self, line: &str, origin: Origin) -> String {
        let answer = self.try_line(line, origin);
        answer.unwrap_or_else(|| panic!("{line:?} is not about settings"))
    }

    pub fn usb(&mut self, line: &str) -> String {
        let answer = self.line(line, Origin::Usb);
        if let Some(whole) = &mut self.whole {
            assert_eq!(whole.usb(line), answer, "{line:?}, by a whole node");
        }
        answer
    }

    /// The line must be answered with exactly this.
    #[track_caller]
    pub fn expect(&mut self, line: &str, origin: Origin, answer: &str) {
        assert_eq!(self.line(line, origin), answer, "{line:?}");
    }
}

/// The core of a repeater. Its saves all succeed at once, and it has nobody to ask.
pub struct Whole {
    core: Core<'static>,
    now: Instant,
}

impl Whole {
    pub fn new(settings: Settings, keys: [Option<IdentityKeys>; 2]) -> Self {
        let now = Instant::from_micros(5_000_000);
        let resources: &'static mut CoreResources = Box::leak(Box::new(CoreResources::new()));
        let config = NodeConfig {
            profile: settings.rules.profile,
            relay_allowed: settings.rules.relay_allowed,
            sleeps: settings.rules.sleeps,
            board: settings.rules.board,
            settings: &[],
            channels: &[],
            signers: &[],
            contacts: &[],
            version: "v1.19.0",
            board_name: "Test board",
            build_date: "1 Jan 2027",
            build_time: EpochSecs(1_700_000_000),
        };
        let boot = BootState {
            config,
            settings,
            keys,
            keys_created: [EpochSecs(0); 2],
            clock_mark: ClockMark::default(),
            time: Some((EpochSecs(1_700_000_000), TimeSource::Operator)),
            airtime: None,
            radio: RadioState::Starting,
            start: StartKind::PowerOn,
            sleep: None,
            signers_lost: false,
            random: true,
        };
        let rng = ChaCha20Rng::from_seed([1; 32]);
        let core = Core::new(resources, boot, rng, now);
        Self { core, now }
    }

    /// The answer to an event, after all that follows from it. All parts of it, if it is a list.
    pub fn give(&mut self, event: Event<'_>) -> String {
        let (mut reply, mut next) = (String::new(), Vec::new());
        let mut is_list = false;
        let mut actions = Actions::new();
        self.core.handle(self.now, event, &mut actions);
        loop {
            for action in actions.iter() {
                match action {
                    Action::Persist { token, .. } => {
                        let result = Ok(());
                        next.push(Event::Persisted { token, result });
                    }
                    Action::Ask { question, .. } => {
                        let text = Err(());
                        next.push(Event::Answer { question, text });
                    }
                    Action::CommandReply(slot) => {
                        assert!(reply.is_empty() || is_list, "a second answer");
                        let answer = self.core.reply(slot);
                        reply += answer.text;
                        is_list = answer.more;
                        if is_list {
                            next.push(Event::CommandMore(LocalOrigin::Usb));
                        }
                    }
                    _ => {}
                }
            }
            actions.clear();
            if let Some(event) = next.pop() {
                self.core.handle(self.now, event, &mut actions);
            } else if !self.core.work(self.now, &mut actions) && actions.iter().next().is_none() {
                return reply;
            }
        }
    }

    pub fn usb(&mut self, line: &str) -> String {
        let from = LocalOrigin::Usb;
        self.give(Event::Command { from, line })
    }

    pub fn hear(&mut self, frame: &[u8], snr: Db) {
        self.give(Event::Received {
            link: Link::LORA,
            bytes: frame,
            snr,
            rssi: Dbm::from_whole(-80),
            airtime: Duration::from_millis(100),
        });
    }

    pub fn pass(&mut self, time: Duration) {
        self.now += time;
        self.give(Event::Tick);
    }
}

/// MeshCore's repeater, spoken to over USB.
pub struct Stock {
    node: StockNode,
    ms: u64,
}

impl Stock {
    pub fn boot() -> Self {
        let lib = StockLib::open(Version::Current, Program::Repeater).unwrap();
        let node = StockNode::boot(&lib, 1, Files::new()).unwrap();
        let mut stock = Self { node, ms: 1 };
        assert_eq!(stock.run(), Run::Running);
        stock.node.serial_out();
        stock
    }

    fn run(&mut self) -> Run {
        self.ms += 1;
        self.node.run(self.ms)
    }

    /// The answer, or nothing if there is none. Panics if the node restarts.
    pub fn line(&mut self, line: &str) -> String {
        let out = self.printed(line);
        let Some(answer) = out.strip_prefix("  -> ") else {
            return String::new();
        };
        answer.strip_suffix("\r\n").unwrap().to_owned()
    }

    /// All that it prints for a line.
    pub fn printed(&mut self, line: &str) -> String {
        assert!(
            line.len() < 158 && !line.contains(['\r', '\n', '\0']),
            "{line:?}"
        );
        self.node.serial_in(format!("{line}\r").as_bytes());
        assert_eq!(self.run(), Run::Running, "{line:?}");
        let out = String::from_utf8(self.node.serial_out()).unwrap();
        let echo = format!("{line}\r\n");
        let out = out
            .strip_prefix(&echo)
            .unwrap_or_else(|| panic!("{line:?} gave {out:?}"));
        out.to_owned()
    }

    pub fn hear(&mut self, frame: &[u8], snr: Db) {
        assert!(
            self.node
                .receive(frame, f32::from(snr.0) / 4.0, -80.0, true)
        );
        self.pass(Duration::from_millis(1));
    }

    pub fn pass(&mut self, time: Duration) {
        for _ in 0..time.as_micros() / 1000 {
            assert_eq!(self.run(), Run::Running);
            if self.node.take_frame().is_some() {
                self.node.send_done();
            }
        }
    }

    pub fn set_time(&mut self, unix_seconds: u32) {
        self.node.set_time(unix_seconds);
    }

    pub fn set_battery(&mut self, millivolts: u16) {
        self.node.set_battery(millivolts);
    }

    pub fn restarts_on(&mut self, line: &str) -> bool {
        self.node.serial_in(format!("{line}\r").as_bytes());
        self.run() == Run::Reboot
    }
}
