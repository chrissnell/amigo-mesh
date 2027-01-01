//! As much of a node as `get` and `set` need, and a running MeshCore repeater beside it.

use amigo_core::command::region::{LoadStep, RegionStep, default_changed, saved};
use amigo_core::command::{
    Command, Line, RegionCommand, RegionLoad, Reply, Shown, parse, settings::key_replaced,
};
use amigo_core::config::{BoardLimits, Profile};
use amigo_core::event::ChangeError;
use amigo_core::region::{Regions, RegionsMut};
use amigo_core::settings::Rules;
use amigo_core::{
    IdentityKeys, IdentitySlot, Origin, RegionMeta, RegionRow, Settings, SettingsChange, SignerId,
    Slot,
};
use amigo_radio::{Dbm, Hertz, Instant};
use amigo_stock::{Files, Program, Run, StockLib, StockNode, Version};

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
        }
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
        self.line(line, Origin::Usb)
    }

    /// The line must be answered with exactly this.
    #[track_caller]
    pub fn expect(&mut self, line: &str, origin: Origin, answer: &str) {
        assert_eq!(self.line(line, origin), answer, "{line:?}");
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
        let Some(answer) = out.strip_prefix("  -> ") else {
            return String::new();
        };
        answer.strip_suffix("\r\n").unwrap().to_owned()
    }

    pub fn restarts_on(&mut self, line: &str) -> bool {
        self.node.serial_in(format!("{line}\r").as_bytes());
        self.run() == Run::Reboot
    }
}
