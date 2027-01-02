//! Any lines from anybody: nothing panics, no reply is too long, and no private key leaves over
//! the mesh. Numbers are read and written as in MeshCore. A whole node gets the same lines from USB
//! and from its application, while saves and questions end in any order.
//!
//! Needs the libraries that `make stock` builds.
#![no_main]

use amigo_core::command::region::{LoadStep, RegionStep, default_changed, saved};
use amigo_core::command::{
    Command, Line, RegionLoad, Reply, SettingName, Shown, number, parse, settings::key_replaced,
};
use amigo_core::config::{BoardLimits, EndpointKind, Profile, StartKind};
use amigo_core::core::Core;
use amigo_core::event::{ChangeError, PersistError};
use amigo_core::limits::MAX_COMMAND_REPLY;
use amigo_core::region::{Regions, RegionsMut};
use amigo_core::settings::Rules;
use amigo_core::types::{ClockMark, EpochSecs, LocalOrigin, TimeSource};
use amigo_core::{
    Action, Actions, BootState, CoreResources, Event, IdentityKeys, IdentitySlot, NodeConfig,
    Origin, RegionMeta, RegionRow, Settings, SettingsChange, SignerId, Slot,
};
use amigo_mesh::storage::saver::{ChaCha20Rng, SeedableRng};
use amigo_radio::{Dbm, Duration, Hertz, Instant, RadioState};
use amigo_stock::{CliNumber, Functions, Version};
use libfuzzer_sys::fuzz_target;

const RULES: Rules = Rules {
    profile: Profile::Combined(EndpointKind::Chat),
    relay_allowed: true,
    sleeps: true,
    board: BoardLimits {
        min_frequency: Hertz(863_000_000),
        max_frequency: Hertz(928_000_000),
        min_power: Dbm::from_whole(-9),
        max_power: Dbm::from_whole(27),
        default_power: Dbm::from_whole(22),
        fem_rx_gain: true,
        fem_tx_gain: true,
        adc_multiplier: true,
    },
    image_confirmed: true,
};

const PRIVATE: [u8; 64] = [0x58; 64];

thread_local! {
    static STOCK: Functions = Functions::open(Version::Current).unwrap();
}

struct Node {
    settings: Settings,
    keys: IdentityKeys,
    rows: [Option<RegionRow>; 32],
    meta: RegionMeta,
    load: RegionLoad,
}

fn origin(byte: u8, identity: IdentitySlot) -> Origin {
    match byte % 5 {
        0 => Origin::Usb,
        1 => Origin::Application,
        2 => Origin::Signed {
            signer: SignerId(0),
            identity,
        },
        row => Origin::StockAdmin {
            client: Slot::new(row, 0),
            identity,
        },
    }
}

impl Node {
    fn line(&mut self, line: &str, origin: Origin, slot: IdentitySlot, now: Instant) -> Reply {
        let old = Regions::new(&self.rows, &self.meta);
        if let Some(step) = self.load.line(line, origin, now, &old) {
            let mut reply = Reply::new("");
            if let LoadStep::Replace(old_default) = step {
                let mut table = RegionsMut::new(&mut self.rows, &mut self.meta);
                let result = table.replace(self.load.rows(), old_default);
                self.load.finish(result, &mut reply);
            }
            return reply;
        }
        let mut table = RegionsMut::new(&mut self.rows, &mut self.meta);
        let Line { prefix, command } = Line::new(line);
        let mut reply = Reply::new(prefix);
        match parse(command, origin, slot) {
            Err(refusal) => refusal.write(origin, &mut reply),
            Ok(Command::Get(name)) => {
                let shown = Shown {
                    settings: &self.settings,
                    slot,
                    keys: Some(&self.keys),
                    legal_limit: None,
                };
                name.show(&shown, origin, &mut reply);
                if origin.is_remote()
                    && !matches!(name, SettingName::PublicKey | SettingName::OwnerInfo)
                {
                    assert!(!has_key(reply.text()), "{line:?}");
                }
                return reply;
            }
            Ok(Command::Set(set)) => {
                let mut new = self.settings.clone();
                match new.apply(SettingsChange(&[set.change(&self.settings)]), origin) {
                    Ok(_) => {
                        self.settings = new;
                        set.name.accepted(&self.settings, slot, &mut reply);
                    }
                    Err(error) => {
                        let error = ChangeError::Settings(error);
                        set.name.refused(&error, &self.settings, &mut reply);
                    }
                }
                // Whoever set a name or password knows it.
                return reply;
            }
            Ok(Command::SetPrivateKey(key)) => {
                assert!(!origin.is_remote());
                let new = IdentityKeys::from_private(&key.0).ok();
                key_replaced(new.as_ref().map(IdentityKeys::public), &mut reply);
            }
            Ok(Command::Region(command)) => match command.run(&mut table, origin, &mut reply) {
                RegionStep::Done => {}
                RegionStep::Load => self.load.begin(origin, now, &mut reply),
                RegionStep::Save => saved(true, &mut reply),
                RegionStep::SaveDefault(new) => {
                    table.set_default(new).unwrap();
                    default_changed(&table.as_ref(), new, &mut reply);
                }
            },
            Ok(_) => {}
        }
        if origin.is_remote() {
            assert!(!has_key(reply.text()), "{line:?}");
        }
        reply
    }
}

/// A core with the store and the shell that answer it.
struct Whole<'t> {
    core: Core<'t>,
    /// What is still to be answered.
    saves: Vec<Action>,
    replies: usize,
}

impl<'t> Whole<'t> {
    fn new(resources: &'t mut CoreResources, now: Instant) -> Self {
        let config = NodeConfig {
            profile: RULES.profile,
            relay_allowed: RULES.relay_allowed,
            sleeps: RULES.sleeps,
            board: RULES.board,
            settings: &[],
            channels: &[],
            signers: &[],
            contacts: &[],
            version: "v1",
            board_name: "Board",
            build_date: "1 Jan 2027",
            build_time: EpochSecs(1_800_000_000),
        };
        let [endpoint, relay] =
            [0x50, 0x58].map(|byte| IdentityKeys::from_private(&[byte; 64]).unwrap());
        let boot = BootState {
            config,
            settings: Settings::new(RULES),
            keys: [Some(endpoint), Some(relay)],
            keys_created: [EpochSecs(0); 2],
            clock_mark: ClockMark::default(),
            time: Some((EpochSecs(1_800_000_000), TimeSource::Mesh)),
            airtime: None,
            radio: RadioState::Starting,
            start: StartKind::PowerOn,
            sleep: None,
            signers_lost: false,
            random: true,
        };
        let core = Core::new(resources, boot, ChaCha20Rng::from_seed([1; 32]), now);
        Self {
            core,
            saves: Vec::new(),
            replies: 0,
        }
    }

    /// An event, the work that it makes, and the rest of a list that it began.
    fn handle(&mut self, now: Instant, event: Event<'_>) {
        let mut actions = Actions::new();
        self.core.handle(now, event, &mut actions);
        loop {
            let more = self.take(&actions);
            actions.clear();
            if let Some(from) = more {
                let event = Event::CommandMore(from);
                self.core.handle(now, event, &mut actions);
            } else if !self.core.work(now, &mut actions) && actions.iter().next().is_none() {
                return;
            }
        }
    }

    /// Who was shown a part of a list that goes on.
    fn take(&mut self, actions: &Actions) -> Option<LocalOrigin> {
        let mut more = None;
        for action in actions.iter() {
            match action {
                Action::Persist { .. } | Action::Ask { .. } => self.saves.push(action),
                Action::CommandReply(slot) => {
                    let reply = self.core.reply(slot);
                    // With a prefix of 3.
                    assert!(reply.text.len() <= MAX_COMMAND_REPLY + 3);
                    if reply.more {
                        more = Some(match reply.to {
                            Origin::Application => LocalOrigin::Application,
                            _ => LocalOrigin::Usb,
                        });
                    }
                    self.replies += 1;
                }
                _ => {}
            }
        }
        more
    }

    fn line(&mut self, now: Instant, from: LocalOrigin, line: &str) {
        self.handle(now, Event::Command { from, line });
    }

    /// Ends one save or question. `byte` says which, and how.
    fn end_one(&mut self, now: Instant, byte: u8) {
        if self.saves.is_empty() {
            return;
        }
        let action = self.saves.remove(usize::from(byte >> 1) % self.saves.len());
        let good = byte & 1 == 0;
        match action {
            Action::Persist { token, .. } => {
                let result = if good {
                    Ok(())
                } else {
                    Err(PersistError::Flash)
                };
                self.handle(now, Event::Persisted { token, result });
            }
            Action::Ask { question, .. } => {
                let text = if good { Ok("answer") } else { Err(()) };
                self.handle(now, Event::Answer { question, text });
            }
            _ => {}
        }
    }

    /// Whatever was typed before, both can give commands again in the end.
    fn finish(mut self, mut now: Instant) {
        for _ in 0..20 {
            // Longer than a `region load` or a question may take.
            now += Duration::from_secs(61);
            self.handle(now, Event::Tick);
            for _ in 0..self.saves.len() {
                self.end_one(now, 0);
            }
        }
        for from in [LocalOrigin::Usb, LocalOrigin::Application] {
            let before = self.replies;
            self.line(now, from, "board");
            assert_eq!(self.replies, before + 1, "{from:?} gets no answer");
        }
    }
}

/// 64 hex digits in a row are at least half a private key.
fn has_key(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_hexdigit())
        .any(|digits| digits.len() >= 64)
}

fn numbers(text: &str) {
    if text.len() > 60 || text.contains('\0') {
        return;
    }
    STOCK.with(|stock| {
        let same = |ours: f32, theirs: f64| {
            let ours = f64::from(ours);
            assert!(
                ours == theirs || ours.is_nan() && theirs.is_nan(),
                "{text:?}: {ours} {theirs}"
            );
        };
        let number = number::strtof(text).unwrap_or(0.0);
        same(number, stock.parse_number(CliNumber::Strtof, text));
        same(
            number::atof(text) as f32,
            stock.parse_number(CliNumber::Atof, text),
        );
        assert_eq!(
            number::Cut7(number).to_string(),
            stock.format_number(number)
        );
        if let Some(theirs) = stock.format_number_3(number) {
            assert_eq!(number::Rounded3(number).to_string(), theirs);
        }
    });
}

fuzz_target!(|bytes: &[u8]| {
    let mut node = Node {
        settings: Settings::new(RULES),
        keys: IdentityKeys::from_private(&PRIVATE).unwrap(),
        rows: [const { None }; 32],
        meta: RegionMeta::EMPTY,
        load: RegionLoad::new(),
    };
    let mut now = Instant::from_micros(0);
    let mut resources = Box::new(CoreResources::new());
    let mut whole = Whole::new(&mut resources, now);
    for line in bytes.split(|byte| *byte == b'\n') {
        let Some((&who, line)) = line.split_first() else {
            continue;
        };
        let slot = if who & 0x80 == 0 {
            IdentitySlot::Relay
        } else {
            IdentitySlot::Endpoint
        };
        now += Duration::from_secs(u64::from(who >> 3 & 0xF) * 5);
        let line = String::from_utf8_lossy(line);
        whole.handle(now, Event::Tick);
        if who & 2 != 0 {
            whole.end_one(now, who >> 2);
        }
        let from = if who & 1 == 0 {
            LocalOrigin::Usb
        } else {
            LocalOrigin::Application
        };
        whole.line(now, from, &line);

        let origin = origin(who & 7, slot);
        let reply = node.line(&line, origin, slot, now);
        assert!(reply.text().len() <= MAX_COMMAND_REPLY);
        assert!(
            line.trim_start_matches(' ')
                .starts_with(reply.as_str().strip_suffix(reply.text()).unwrap())
        );

        // No command may leave a setting that is out of its range.
        let kept = node.settings.clone();
        assert!(
            node.settings
                .apply(SettingsChange(&[]), Origin::Usb)
                .is_ok()
        );
        assert_eq!(node.settings, kept);
        for id in node.rows.iter().flatten().map(|row| row.parent) {
            assert!(Regions::new(&node.rows, &node.meta).name(id).is_some());
        }
        numbers(line.rsplit([' ', ',']).next().unwrap_or_default());
    }
    whole.finish(now);
});
