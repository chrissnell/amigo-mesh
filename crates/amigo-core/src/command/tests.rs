extern crate std;

mod others;

use std::cell::RefCell;
use std::format;
use std::string::{String, ToString};
use std::vec::Vec;

use amigo_radio::{Db, Dbm, Hertz, LoraParams, RadioState};
use proptest::prelude::*;

use super::*;
use crate::config::Profile;
use crate::core::tests::{BUILD_TIME, Node, RADIO, boot, keys};
use crate::event::{BoardState, Event, PersistClass, RecordKey};
use crate::limits::MAX_COMMAND_REPLY;
use crate::types::{ClientId, SignerId, SignerRow, SignerSource, TimeSource};

const RELAY: IdentitySlot = IdentitySlot::Relay;
const ENDPOINT: IdentitySlot = IdentitySlot::Endpoint;
const USB: Origin = Origin::Usb;
const ADMIN: Origin = admin(0);
const SIGNED: Origin = Origin::Signed {
    signer: SignerId(0),
    identity: RELAY,
};
const SAVE_FAILED: Result<(), PersistError> = Err(PersistError::Flash);

const fn admin(row: u8) -> Origin {
    Origin::StockAdmin {
        client: ClientId::new(row, 0),
        identity: RELAY,
    }
}

std::thread_local! {
    static DONE: RefCell<Vec<(Origin, String)>> = const { RefCell::new(Vec::new()) };
}

/// Each late reply comes here too, because those to the mesh go on in packets.
pub(super) fn done(to: Origin, reply: &Reply) {
    DONE.with_borrow_mut(|done| done.push((to, reply.as_str().into())));
}

/// The late replies since the last time.
fn take_done() -> Vec<(Origin, String)> {
    DONE.take()
}

fn seconds(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// Somebody who gives commands to a node.
struct Talk {
    node: Node,
    actions: Vec<Action>,
}

impl Talk {
    fn new() -> Self {
        Self::to(boot())
    }

    fn to(mut boot: BootState) -> Self {
        boot.config.version = "v1.2.3";
        boot.config.build_date = "1 Jan 2027";
        boot.config.board_name = "Test board";
        boot.keys = [Some(keys(1)), Some(keys(2))];
        take_done();
        Self {
            node: Node::new(boot),
            actions: Vec::new(),
        }
    }

    /// The reply, or `None` if it comes later.
    fn line_at(&mut self, origin: Origin, at: Option<EpochSecs>, line: &str) -> Option<String> {
        let ((reply, answered), actions) = self.node.with(|ctx| {
            let mut reply = Reply::new("");
            let answered = on_line(ctx, origin, at, line, &mut reply);
            (reply, answered)
        });
        self.actions = actions;
        assert!(reply.text().len() <= MAX_COMMAND_REPLY);
        match answered {
            Answered::Now(style) => {
                let is_list = ["get acl", "signer"].contains(&line);
                assert!(style == FRAMED || is_list, "{style:?}");
                Some(reply.as_str().into())
            }
            Answered::Later(_) => None,
        }
    }

    fn line(&mut self, origin: Origin, line: &str) -> Option<String> {
        self.line_at(origin, None, line)
    }

    /// The line must be answered at once with exactly this.
    #[track_caller]
    fn expect(&mut self, origin: Origin, line: &str, reply: &str) {
        assert_eq!(self.line(origin, line).as_deref(), Some(reply), "{line:?}");
    }

    /// What the last line wants to have saved.
    #[track_caller]
    fn saving(&self) -> PersistToken {
        match self.actions[..] {
            [
                Action::Persist {
                    token,
                    class: PersistClass::Critical,
                    ..
                },
            ] => token,
            _ => panic!("{:?}", self.actions),
        }
    }

    #[track_caller]
    fn question(&self) -> (QuestionId, Question) {
        match self.actions[..] {
            [Action::Ask { question, about }] => (question, about),
            _ => panic!("{:?}", self.actions),
        }
    }

    fn saved(&mut self, token: PersistToken, result: Result<(), PersistError>) {
        self.actions = self.node.handle(Event::Persisted { token, result });
    }

    /// All jobs, such as to calculate a key.
    fn work(&mut self) {
        self.actions.clear();
        while {
            let more = self.node.core.work(self.node.now, &mut self.node.out);
            self.actions.extend(self.node.out.iter());
            self.node.out.clear();
            more
        } {}
    }

    fn answer(&mut self, question: QuestionId, text: Result<&str, ()>) {
        self.actions = self.node.handle(Event::Answer { question, text });
    }

    fn pass(&mut self, time: Duration) {
        self.node.pass(time);
        self.actions = self.node.handle(Event::Tick);
    }

    /// The line must be answered with this, once it is saved.
    #[track_caller]
    fn expect_saved(&mut self, origin: Origin, line: &str, reply: &str) {
        assert_eq!(self.line(origin, line), None, "{line:?}");
        let token = self.saving();
        assert_eq!(take_done(), []);
        self.saved(token, Ok(()));
        assert_eq!(take_done(), [(origin, reply.into())], "{line:?}");
    }

    fn is_waiting(&mut self) -> bool {
        let waits = |ctx: &mut Ctx<'_, '_>| ctx.m.command.waiting.iter().any(Option::is_some);
        self.node.with(waits).0
    }

    fn add_signer(&mut self) {
        self.node.with(|ctx| {
            ctx.signers.rows[0] = Some(SignerRow {
                key: PublicKey([9; 32]),
                source: SignerSource::Operator,
                removed: false,
                last_number: 0,
                last_signature: [0; 4],
            });
        });
    }
}

// ---- Replies that wait for a save ----

#[test]
fn reply_waits_for_the_save() {
    let mut talk = Talk::new();
    assert_eq!(talk.line(USB, "set name Hill"), None);
    let token = talk.saving();
    assert_eq!(
        talk.node.core.settings().identity(ENDPOINT).name.as_str(),
        ""
    );
    talk.saved(token, Ok(()));
    let replies = talk.actions.iter().filter_map(|action| match action {
        Action::CommandReply(slot) => Some(talk.node.core.reply(*slot)),
        _ => None,
    });
    let replies: Vec<_> = replies.collect();
    assert_eq!(replies.len(), 1);
    assert_eq!((replies[0].to, replies[0].text), (USB, "OK"));
    assert!(replies[0].framed && !replies[0].more);
    assert!(!talk.is_waiting());
    assert_eq!(take_done(), [(USB, "OK".into())]);
    talk.expect(USB, "get name", "> Hill");

    for (line, reply) in [
        ("password boss", "password now: boss"),
        ("set radio 910.525,62.5,7,5", "OK - reboot to apply"),
        ("set dutycycle 50", "OK - 50.0%"),
        ("set repeat off", "OK - repeat is now OFF"),
        ("region default west", " default scope is now west"),
        ("region default <null>", " default scope is now <null>"),
        ("region save", "OK"),
    ] {
        for origin in [ADMIN, SIGNED, USB] {
            talk.expect_saved(origin, line, reply);
        }
    }
}

#[test]
fn a_failed_save_keeps_the_old_value() {
    let mut talk = Talk::new();
    talk.expect_saved(ADMIN, "set name Hill", "OK");
    talk.expect_saved(ADMIN, "region default west", " default scope is now west");
    for (line, get, old) in [
        ("set name Lake", "get name", "> Hill"),
        ("password boss", "get guest.password", "> "),
        (
            "region default east",
            "region default",
            " default scope is west",
        ),
        ("region save", "region default", " default scope is west"),
    ] {
        assert_eq!(talk.line(ADMIN, line), None);
        let token = talk.saving();
        talk.saved(token, SAVE_FAILED);
        assert_eq!(take_done(), [(ADMIN, "Err - save failed".into())], "{line}");
        talk.expect(ADMIN, get, old);
    }
    let settings = talk.node.core.settings();
    assert!(settings.passwords(RELAY).admin.is_none());
}

#[test]
fn each_origin_has_one_waiting_command() {
    let mut talk = Talk::new();
    assert_eq!(talk.line(ADMIN, "1a|set name Hill"), None);
    let token = talk.saving();
    for line in ["ver", "set name Lake", "reboot"] {
        talk.expect(ADMIN, line, "Err - busy");
        assert_eq!(talk.actions, []);
    }
    talk.expect(ADMIN, "2b|ver", "2b|Err - busy");
    // Others can read, but not change what is saved.
    for origin in [admin(1), USB, SIGNED] {
        talk.expect(origin, "board", "Test board");
        talk.expect(origin, "set cad on", "Err - busy");
        talk.expect(origin, "region save", "Err - busy");
        talk.expect(origin, "region default new", "Err - busy");
    }
    talk.expect(admin(1), "get name", "> ");
    assert_eq!(talk.node.core.region("new"), None);

    talk.saved(token, Ok(()));
    assert_eq!(take_done(), [(ADMIN, "1a|OK".into())]);
    talk.expect(admin(1), "get name", "> Hill");
    talk.expect_saved(admin(1), "set cad on", "OK");
}

#[test]
fn changes_of_others_end_no_command() {
    let mut talk = Talk::new();
    let change = [SettingOf::Cad(true)];
    let (_, actions) = talk
        .node
        .with(|ctx| change::settings(ctx, SettingsChange(&change), Origin::Application).unwrap());
    let Action::Persist { token, .. } = actions[0] else {
        panic!("{actions:?}");
    };
    assert_eq!(talk.line(USB, "crash"), None);
    talk.saved(token, Ok(()));
    assert_eq!(take_done(), []);
    assert!(talk.is_waiting());
}

#[test]
fn no_more_commands_wait_than_there_is_room_for() {
    let mut talk = Talk::new();
    for row in 0..4 {
        assert_eq!(talk.line(admin(row), "crash"), None);
    }
    talk.expect(USB, "crash", "Err - busy");
    talk.pass(ANSWER_TIME);
    // One after the other, so that each has room for its actions.
    while talk.node.core.next_deadline() <= Some(talk.node.now) {
        talk.pass(Duration::ZERO);
    }
    let late: Vec<_> = take_done().into_iter().map(|(origin, _)| origin).collect();
    assert_eq!(late, [admin(0), admin(1), admin(2), admin(3)]);
    assert_eq!(talk.line(USB, "crash"), None);
}

#[test]
fn app_prefix() {
    let mut talk = Talk::new();
    talk.expect(ADMIN, "1f|board", "1f|Test board");
    talk.expect(ADMIN, "1f|nonsense", "1f|Unknown command");
    talk.expect_saved(ADMIN, "1f|set name Hill", "1f|OK");
    assert_eq!(talk.line(ADMIN, "20|crash"), None);
    talk.pass(ANSWER_TIME);
    assert_eq!(take_done(), [(ADMIN, "20|Error: unsupported".into())]);

    // The longest reply, with the prefix.
    assert_eq!(talk.line(ADMIN, "21|events"), None);
    let (question, _) = talk.question();
    talk.answer(question, Ok(&"x".repeat(400)));
    let all = format!("21|{}", "x".repeat(MAX_COMMAND_REPLY));
    assert_eq!(take_done(), [(ADMIN, all)]);
}

// ---- Questions ----

#[test]
fn questions_go_to_the_shell() {
    let mut talk = Talk::new();
    for (line, about, error) in [
        ("crash", Question::Crash, UNSUPPORTED),
        ("crash clear", Question::ClearCrash, UNSUPPORTED),
        ("events", Question::Events, UNSUPPORTED),
        (
            "erase confirm",
            Question::FactoryReset,
            "File system erase: Err",
        ),
    ] {
        assert_eq!(talk.line(USB, line), None);
        let (question, asked) = talk.question();
        assert_eq!(asked, about);
        talk.expect(USB, "ver", "Err - busy");
        talk.answer(question, Ok("the answer"));
        assert_eq!(take_done(), [(USB, "the answer".into())]);

        assert_eq!(talk.line(USB, line), None);
        let (question, _) = talk.question();
        talk.answer(question, Err(()));
        assert_eq!(take_done(), [(USB, error.into())]);

        // Without an answer.
        assert_eq!(talk.line(USB, line), None);
        let (question, _) = talk.question();
        let limit = if about == Question::FactoryReset {
            ERASE_TIME
        } else {
            ANSWER_TIME
        };
        let moment = Duration::from_micros(1);
        talk.pass(limit - moment);
        assert_eq!(take_done(), []);
        assert_eq!(talk.node.core.next_deadline(), Some(talk.node.now + moment));
        talk.pass(moment);
        assert_eq!(take_done(), [(USB, error.into())]);
        talk.answer(question, Ok("too late"));
        assert_eq!(take_done(), []);
        talk.expect(USB, "board", "Test board");
    }
}

#[test]
fn sensor_is_set_by_the_application() {
    let mut talk = Talk::new();
    for (line, text) in [
        ("sensor set rate 5", "rate 5"),
        ("sensor set rate 5 6", "rate 5"),
        ("sensor set rate", "rate null"),
    ] {
        assert_eq!(talk.line(ADMIN, line), None);
        let (question, Question::SetSensor(slot)) = talk.question() else {
            panic!("{:?}", talk.actions);
        };
        assert_eq!(talk.node.core.reply(slot).text, text);
        talk.answer(question, Ok("ok"));
        assert_eq!(take_done(), [(ADMIN, "ok".into())]);
    }
    assert_eq!(talk.line(ADMIN, "sensor set other 1"), None);
    let (question, _) = talk.question();
    talk.answer(question, Err(()));
    assert_eq!(take_done(), [(ADMIN, "can't find custom var".into())]);

    let long = format!("sensor set a {}", "b".repeat(200));
    talk.expect(Origin::Application, &long, "can't find custom var");
    assert_eq!(talk.actions, []);
}

#[test]
fn a_long_answer_ends_with_a_whole_line() {
    let line = "0123456789012345678\n";
    for (text, expected) in [
        (line.repeat(9), line.repeat(8).trim_end().to_string()),
        (format!("{}\n{line}", "x".repeat(159)), "x".repeat(159)),
        ("x".repeat(159), "x".repeat(159)),
        (
            format!("x{}", "\u{e9}".repeat(100)),
            format!("x{}", "\u{e9}".repeat(79)),
        ),
    ] {
        let mut reply = Reply::new("");
        reply.push(whole_lines(&text));
        assert_eq!(reply.text(), expected);
    }
}

// ---- Restarting ----

#[test]
fn restarting_has_no_reply() {
    let mut talk = Talk::new();
    for (origin, after) in [
        (USB, Duration::ZERO),
        (ADMIN, TIME_TO_REPLY),
        (SIGNED, TIME_TO_REPLY),
    ] {
        talk.expect(origin, "reboot", "");
        let reason = RebootReason::Command;
        let reboot = SystemRequest::Reboot { reason, after };
        assert_eq!(talk.actions, [Action::System(reboot)]);
        for line in ["poweroff", "shutdown"] {
            talk.expect(origin, line, "");
            assert_eq!(talk.actions, [Action::System(SystemRequest::PowerOff)]);
        }
    }
    let actions = talk.node.handle(Event::Command {
        from: LocalOrigin::Usb,
        line: "reboot",
    });
    assert!(matches!(actions[..], [Action::System(_)]), "{actions:?}");
}

#[test]
fn restarting_and_erasing_are_typed_exactly() {
    let mut talk = Talk::new();
    for start in [
        "reboot",
        "poweroff",
        "shutdown",
        "clkreboot",
        "erase confirm",
        "erase",
    ] {
        for end in ["X", " ", " now", "."] {
            for origin in [USB, ADMIN] {
                talk.expect(origin, &format!("{start}{end}"), "Unknown command");
                assert_eq!(talk.actions, []);
            }
        }
    }
    for line in ["erase", "erase confirm"] {
        talk.expect(ADMIN, line, "Unknown command");
        talk.expect(SIGNED, line, "Unknown command");
    }
    talk.expect(
        USB,
        "erase",
        "Err - erases all settings and keys, use erase confirm",
    );
    assert_eq!(talk.actions, []);
}

// ---- The clock ----

/// 15 January 2027, 08:00.
const NOW: u32 = BUILD_TIME.0;

fn clock_of(source: TimeSource) -> Talk {
    let mut state = boot();
    state.time = Some((BUILD_TIME, source));
    Talk::to(state)
}

#[test]
fn dates() {
    for (time, text) in [
        (0, "00:00 - 1/1/1970 UTC"),
        (951_782_399, "23:59 - 28/2/2000 UTC"),
        (951_782_400, "00:00 - 29/2/2000 UTC"),
        (951_868_800, "00:00 - 1/3/2000 UTC"),
        (1_715_770_351, "10:52 - 15/5/2024 UTC"),
        (NOW, "08:00 - 15/1/2027 UTC"),
        (1_830_297_599, "23:59 - 31/12/2027 UTC"),
        (1_830_297_600, "00:00 - 1/1/2028 UTC"),
        (u32::MAX, "06:28 - 7/2/2106 UTC"),
    ] {
        assert_eq!(clock::Utc(EpochSecs(time)).to_string(), text);
    }
}

#[test]
fn time_goes_forward() {
    let mut talk = clock_of(TimeSource::Mesh);
    talk.expect(USB, "clock", "08:00 - 15/1/2027 UTC");
    let set = format!("time {}", NOW + 3600);
    talk.expect(ADMIN, &set, "OK - clock set: 09:00 - 15/1/2027 UTC");
    assert_eq!(talk.actions, [Action::Changed(Area::Time)]);
    assert_eq!(talk.node.core.status().time.1, TimeSource::Operator);
    for origin in [USB, ADMIN, SIGNED] {
        talk.expect(origin, &set, "(ERR: clock cannot go backwards)");
        talk.expect(origin, "time junk", "(ERR: clock cannot go backwards)");
    }

    // A second is added to the time of the sender.
    let at = |time| Some(EpochSecs(time));
    let reply = talk.line_at(ADMIN, at(NOW + 7199), "clock sync");
    assert_eq!(reply.unwrap(), "OK - clock set: 10:00 - 15/1/2027 UTC");
    let reply = talk.line_at(ADMIN, at(NOW + 7200), "clock sync");
    assert_eq!(reply.unwrap(), "ERR: clock cannot go backwards");
    talk.expect(USB, "clock sync", "ERR: no time from USB, use time");
    talk.expect(USB, "clock", "10:00 - 15/1/2027 UTC");
}

#[test]
fn large_change_of_the_clock_needs_usb() {
    let day = 24 * 60 * 60;
    let too_large = "ERR: clock change too large, use USB";
    for origin in [ADMIN, SIGNED] {
        let mut talk = clock_of(TimeSource::Mesh);
        talk.expect(origin, &format!("time {}", NOW + day + 1), too_large);
        let reply = talk.line_at(origin, Some(EpochSecs(NOW + day)), "clock sync");
        assert_eq!(reply.unwrap(), too_large);
        talk.expect(USB, "clock", "08:00 - 15/1/2027 UTC");
        let reply = "OK - clock set: 08:00 - 16/1/2027 UTC";
        talk.expect(origin, &format!("time {}", NOW + day), reply);
        let reply = "OK - clock set: 08:00 - 15/1/2028 UTC";
        talk.expect(USB, &format!("time {}", NOW + 365 * day), reply);

        // A clock that is not known can be set to any time.
        let mut talk = clock_of(TimeSource::Unknown);
        talk.expect(origin, &format!("time {}", NOW + 365 * day), reply);
    }
}

#[test]
fn impossible_times_are_refused() {
    let mut talk = clock_of(TimeSource::Unknown);
    talk.expect(USB, "time 4294967295", "ERR: time out of range");
    let mut talk = clock_of(TimeSource::Gps);
    talk.expect(
        USB,
        &format!("time {}", NOW + 9),
        "ERR: the clock is set by GPS",
    );
}

/// Somebody has set a time that is too late, and sets the right one.
#[test]
fn clock_reset_allows_an_earlier_time() {
    let mut talk = clock_of(TimeSource::Mesh);
    talk.expect(
        USB,
        &format!("time {}", NOW + 10_000_000),
        "OK - clock set: 01:46 - 11/5/2027 UTC",
    );
    talk.node.with(|ctx| ctx.time.unique(ctx.now).unwrap());
    let right = format!("time {}", NOW + 60);
    for origin in [ADMIN, SIGNED] {
        talk.expect(origin, "clock reset", "Error, USB only");
    }
    talk.expect(USB, &right, "(ERR: clock cannot go backwards)");
    talk.expect(
        USB,
        "clock reset",
        "OK - clock mark lowered: 01:46 - 11/5/2027 UTC",
    );
    let reset = Action::System(SystemRequest::ClockReset);
    assert_eq!(talk.actions, [reset, Action::Changed(Area::Time)]);
    talk.expect(ADMIN, &right, "(ERR: clock cannot go backwards)");
    talk.expect(USB, &right, "OK - clock set: 08:01 - 15/1/2027 UTC");
    talk.expect(USB, &right, "(ERR: clock cannot go backwards)");
    let (next, _) = talk.node.with(|ctx| ctx.time.unique(ctx.now).unwrap());
    assert_eq!(next, EpochSecs(NOW + 61));
    // The mark follows at once.
    talk.pass(Duration::ZERO);
    assert!(talk.actions.iter().any(|action| matches!(
        action,
        Action::Persist {
            key: RecordKey::ClockMark,
            ..
        }
    )));
}

// ---- The radio for a while ----

const OTHER: RadioValues = RadioValues {
    frequency: Some(Hertz(910_525_000)),
    lora: LoraParams {
        bandwidth: Hertz(125_000),
        sf: 7,
        cr: 5,
    },
};

#[test]
fn tempradio_begins_after_the_reply_and_ends() {
    let mut talk = Talk::new();
    let radio = |talk: &Talk| talk.node.cfg().radio();
    let configured = |talk: &Talk| {
        let configure = |action: &&Action| matches!(action, Action::Configure { .. });
        talk.actions.iter().filter(configure).count()
    };
    talk.expect(
        ADMIN,
        "tempradio 910.525,125,7,5,2",
        "OK - temp params for 2 mins",
    );
    assert_eq!(talk.actions, []);
    talk.pass(Duration::from_millis(1999));
    assert_eq!((radio(&talk), configured(&talk)), (RADIO, 0));
    talk.pass(Duration::from_millis(1));
    assert_eq!((radio(&talk), configured(&talk)), (OTHER, 1));
    assert!(talk.node.cfg().is_radio_temporary());

    // New settings for the next start do not begin when it ends.
    talk.expect_saved(USB, "set radio 915.000,250,9,5", "OK - reboot to apply");
    talk.pass(Duration::from_millis(119_999));
    assert_eq!(radio(&talk), OTHER);
    talk.pass(Duration::from_millis(1));
    assert_eq!((radio(&talk), configured(&talk)), (RADIO, 1));
    assert!(!talk.node.cfg().is_radio_temporary());
    let deadline = |ctx: &mut Ctx<'_, '_>| next_deadline(&ctx.m.command);
    assert_eq!(talk.node.with(deadline).0, None);
    talk.pass(seconds(600));
    assert_eq!(radio(&talk), RADIO);
}

#[test]
fn the_first_deadline_counts() {
    let mut talk = Talk::new();
    let deadline = |ctx: &mut Ctx<'_, '_>| next_deadline(&ctx.m.command);
    assert_eq!(talk.node.with(deadline).0, None);
    talk.line(USB, "crash");
    let answer = talk.node.now + ANSWER_TIME;
    assert_eq!(talk.node.with(deadline).0, Some(answer));
    talk.line(ADMIN, "tempradio 910.525,125,7,5,2");
    let radio = talk.node.now + TIME_TO_REPLY;
    assert_eq!(talk.node.with(deadline).0, Some(radio));
    talk.pass(TIME_TO_REPLY);
    assert_eq!(talk.node.with(deadline).0, Some(answer));
}

#[test]
fn a_second_tempradio_replaces_the_first() {
    let mut talk = Talk::new();
    talk.line(USB, "tempradio 910.525,125,7,5,1");
    talk.pass(TIME_TO_REPLY);
    talk.pass(seconds(50));
    talk.line(USB, "tempradio 910.525,125,7,8,1");
    talk.pass(seconds(2));
    talk.pass(seconds(59));
    assert_eq!(talk.node.cfg().radio().lora.cr, 8);
    talk.pass(seconds(1));
    assert_eq!(talk.node.cfg().radio(), RADIO);
}

#[test]
fn tempradio_stays_in_the_range_of_the_board() {
    let mut state = boot();
    state.config.board.min_frequency = Hertz(863_000_000);
    state.settings.rules.board.min_frequency = Hertz(863_000_000);
    let mut talk = Talk::to(state);
    for line in ["tempradio 433,125,7,5,2", "tempradio 2501,125,7,5,2"] {
        talk.expect(USB, line, "Error, invalid params");
    }
    talk.pass(seconds(5));
    assert_eq!(talk.node.cfg().radio(), RADIO);
}

// ---- What the node says about itself ----

#[test]
fn information() {
    let mut talk = Talk::new();
    talk.expect(ADMIN, "ver", "v1.2.3 (Build: 1 Jan 2027)");
    talk.expect(
        ADMIN,
        "power",
        "batt:0 mV usb:n/a solar_chg:n/a ext:no charger:no",
    );
    talk.expect(
        USB,
        "radio status",
        "starting, faults 0, resets 0, forced sends 0",
    );
    talk.node.handle(Event::Board(BoardState {
        battery_millivolts: Some(3987),
        usb: Some(true),
        solar_charging: Some(false),
        external_power: true,
        charging: true,
        radio_faults: 3,
        radio_resets: 2,
        storage_fault: true,
        ..BoardState::default()
    }));
    talk.node.handle(Event::RadioState(RadioState::Ready {
        power: Dbm::from_whole(22),
        chip_power: Dbm::from_whole(10),
        noise_floor: Some(Dbm::from_whole(-117)),
        calibrated: true,
    }));
    talk.node.with(|ctx| {
        ctx.health.last_signal = Some((Db(-13), Dbm(-365)));
        ctx.health.counters = Counters {
            received_flood: 10,
            received_direct: 5,
            damaged: 7,
            sent_flood: 3,
            sent_direct: 1,
            forced: 4,
            tx_airtime: Duration::from_millis(12_999),
            rx_airtime: seconds(345),
            errors: 2,
            ..Counters::default()
        };
    });
    talk.pass(seconds(59));
    talk.expect(
        ADMIN,
        "power",
        "batt:3987 mV usb:yes solar_chg:no ext:yes charger:yes",
    );
    talk.expect(
        SIGNED,
        "radio status",
        "ready, faults 3, resets 2, forced sends 4, storage fault",
    );
    let stats = [
        (
            "stats-core",
            r#"{"battery_mv":3987,"uptime_secs":60,"errors":2,"queue_len":0}"#,
        ),
        (
            "stats-radio",
            r#"{"noise_floor":-117,"last_rssi":-91,"last_snr":-3.25,"tx_air_secs":12,"rx_air_secs":345}"#,
        ),
        (
            "stats-packets",
            r#"{"recv":15,"sent":4,"flood_tx":3,"direct_tx":1,"flood_rx":10,"direct_rx":5,"recv_errors":7}"#,
        ),
    ];
    for (line, reply) in stats {
        talk.expect(USB, line, reply);
        talk.expect(ADMIN, line, "Unknown command");
    }
    talk.expect(ADMIN, "clear stats", "(OK - stats reset)");
    assert_eq!(talk.node.core.status().counters, Counters::default());
}

#[test]
fn the_airtime_limit_in_force_is_that_of_the_radio() {
    let mut talk = Talk::new();
    talk.expect(USB, "get airtime.limit", "> on, 10.0%");
    talk.expect_saved(USB, "set airtime.limit off", "OK");
    talk.expect(USB, "get airtime.limit", "> off");
}

#[test]
fn a_command_is_for_the_identity_that_it_was_sent_to() {
    let mut talk = Talk::new();
    talk.expect_saved(ADMIN, "set name Relay", "OK");
    talk.expect_saved(USB, "set name Chat", "OK");
    for (origin, name, role) in [
        (ADMIN, "> Relay", "> repeater"),
        (SIGNED, "> Relay", "> repeater"),
        (USB, "> Chat", "> companion"),
        (Origin::Application, "> Chat", "> companion"),
    ] {
        talk.expect(origin, "get name", name);
        talk.expect(origin, "get role", role);
    }
    let mut state = boot();
    state.config.profile = Profile::Repeater;
    Talk::to(state).expect(USB, "get role", "> repeater");
}

#[test]
fn admin_login_is_turned_off_only_with_a_signer() {
    let mut talk = Talk::new();
    talk.expect_saved(USB, "set admin.login on", "OK");
    talk.expect(USB, "set admin.login off", "Error, add a signer first");
    talk.add_signer();
    talk.node
        .with(|ctx| ctx.signers.rows[0].as_mut().unwrap().removed = true);
    talk.expect(USB, "set admin.login off", "Error, add a signer first");
    talk.add_signer();
    talk.expect_saved(SIGNED, "set admin.login off", "OK");
    assert!(!talk.node.core.settings().access.stock_admin);
}

#[test]
fn what_is_not_built_says_so() {
    let mut talk = Talk::new();
    let key = "11".repeat(32);
    for line in [
        "advert",
        "advert.zerohop",
        "neighbors",
        "neighbor.remove 11",
        "discover.neighbors",
        "setperm 11 3",
        "get acl",
        "signer",
        &format!("signer add {key}"),
        &format!("signer remove {key}"),
        &format!("signer clear {key}"),
        "relay",
        "relay enable",
        "relay disable",
        "use relay",
        "trial",
        "trial confirm",
        "trial revert",
        "sensor get a",
        "sensor list",
    ] {
        talk.expect(USB, line, "Error: unsupported");
        assert_eq!(talk.actions, []);
    }
}

// ---- Commands that other modules carry out ----

#[test]
fn a_new_key_is_answered_when_it_is_in_use() {
    let public: String = keys(1)
        .public()
        .0
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
    for (result, reply) in [
        (Ok(()), format!("OK, reboot to apply! New pubkey: {public}")),
        (
            Err(CommandError::Key(KeyError::Reserved)),
            "Error, bad key".into(),
        ),
        (Err(CommandError::Busy), "Err - busy".into()),
        (
            Err(CommandError::Save(PersistError::Flash)),
            "Err - save failed".into(),
        ),
        (
            Err(CommandError::Change(ChangeError::KeyClash(RELAY))),
            "Error, starts like the key of the other identity".into(),
        ),
    ] {
        let mut talk = Talk::new();
        talk.node.with(|ctx| {
            ctx.m.command.waiting[0] = Some(Waiting {
                id: 77,
                origin: USB,
                prefix: ShortStr::default(),
                what: Awaited::Key(ENDPOINT),
                until: None,
            });
            on_done(ctx, CommandId(76), Ok(()));
        });
        assert_eq!(take_done(), []);
        talk.node.with(|ctx| on_done(ctx, CommandId(77), result));
        assert_eq!(take_done(), [(USB, reply)]);
        assert!(!talk.is_waiting());
    }
}

#[test]
fn a_typed_key_is_saved_before_the_answer() {
    let typed = |n: u8| {
        let mut private = [0x40; 64];
        private[2] = n;
        let hex: String = private.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("set prv.key {hex}")
    };
    let mut talk = Talk::new();
    let key_of =
        |talk: &Talk| [ENDPOINT, RELAY].map(|slot| *talk.node.core.public_key(slot).unwrap());
    let old = [1, 2].map(|n| *keys(n).public());
    assert_eq!(key_of(&talk), old);

    // Over USB, this is about the endpoint.
    let changed = [*keys(3).public(), old[1]];
    let hex: String = changed[0].0.iter().map(|b| format!("{b:02X}")).collect();
    for (result, reply, after) in [
        (SAVE_FAILED, "Err - save failed".to_string(), old),
        (
            Ok(()),
            format!("OK, reboot to apply! New pubkey: {hex}"),
            changed,
        ),
    ] {
        assert_eq!(talk.line(USB, &typed(3)), None);
        assert_eq!(talk.actions, []);
        assert_eq!(talk.line(USB, &typed(4)).as_deref(), Some("Err - busy"));
        talk.work();
        let token = talk.saving();
        assert_eq!(take_done(), []);
        assert_eq!(key_of(&talk), old);
        talk.saved(token, result);
        assert_eq!(take_done(), [(USB, reply)]);
        assert_eq!(key_of(&talk), after);
        assert!(!talk.is_waiting());
        // Once only.
        talk.saved(token, Ok(()));
        talk.pass(seconds(120));
        assert_eq!(take_done(), []);
    }

    // The relay has the first one, and the second is no key at all.
    for (line, reply) in [
        (typed(2), "Error, starts like the key of the other identity"),
        (format!("set prv.key {}", "ff".repeat(64)), "Error, bad key"),
    ] {
        assert_eq!(talk.line(USB, &line), None);
        talk.work();
        let only_reply = matches!(talk.actions[..], [Action::CommandReply(_)]);
        assert!(only_reply, "{:?}", talk.actions);
        assert_eq!(take_done(), [(USB, reply.into())]);
        assert_eq!(key_of(&talk), changed);
    }
}

// ---- Loading regions ----

impl Talk {
    fn load(&mut self, origin: Origin, lines: &[&str]) -> String {
        for line in ["region load"].iter().chain(lines) {
            self.expect(origin, line, "");
            assert_eq!(self.actions, []);
        }
        self.line(origin, "").unwrap()
    }
}

#[test]
fn load_mode_takes_only_its_origin() {
    let mut talk = Talk::new();
    talk.expect(ADMIN, "region load", "");
    for other in [USB, admin(1), SIGNED] {
        talk.expect(other, "board", "Test board");
        talk.expect(other, " west F", "Unknown command");
        talk.expect(other, "region load", "Err - region load in progress");
    }
    talk.expect(ADMIN, " west F", "");
    talk.expect(ADMIN, "1a|board", "");
    talk.expect(ADMIN, "", "OK - loaded 1 regions, 1 ignored");
    talk.expect(ADMIN, "board", "Test board");
    talk.expect(USB, "region list allowed", "*,west");
}

#[test]
fn load_mode_times_out() {
    let mut talk = Talk::new();
    talk.expect(ADMIN, "region load", "");
    talk.expect(ADMIN, " west F", "");
    talk.pass(seconds(60));
    talk.expect(USB, "region load", "");
    talk.expect(ADMIN, "board", "Test board");
    talk.expect(USB, " east F", "");
    talk.expect(USB, "", "OK - loaded 1 regions");
    talk.expect(USB, "region list allowed", "*,east");
}

#[test]
fn remote_load_keeps_the_default_or_changes_nothing() {
    let mut talk = Talk::new();
    talk.expect_saved(USB, "region default west", " default scope is now west");
    for origin in [ADMIN, SIGNED] {
        let reply = talk.load(origin, &[" east F", "  lake F"]);
        assert_eq!(reply, "Err - default region missing");
        talk.expect(USB, "region list allowed", "*,west");
        talk.expect(USB, "region default", " default scope is west");

        let reply = talk.load(origin, &[" east F", "  west"]);
        assert_eq!(reply, "OK - loaded 2 regions");
        talk.expect(USB, "region default", " default scope is west");
        talk.expect(
            origin,
            "region remove west",
            "Err - default region, use USB",
        );
        talk.load(USB, &[" west F"]);
        talk.expect_saved(USB, "region default west", " default scope is now west");
    }
    assert_eq!(talk.load(USB, &[" east F"]), "OK - loaded 1 regions");
    talk.expect(USB, "region default", " default scope is <null>");
}

/// The default that is being saved is kept too, or the load is refused.
#[test]
fn remote_load_during_the_save_of_a_default() {
    let mut talk = Talk::new();
    talk.expect_saved(USB, "region default west", " default scope is now west");
    assert_eq!(talk.line(USB, "region default east"), None);
    let token = talk.saving();
    assert_eq!(
        talk.load(ADMIN, &[" west F"]),
        "Err - default region missing"
    );
    assert_eq!(
        talk.load(ADMIN, &[" west F", " east F"]),
        "OK - loaded 2 regions"
    );
    talk.saved(token, Ok(()));
    assert_eq!(take_done(), [(USB, " default scope is now east".into())]);
}

#[test]
fn a_new_default_over_the_mesh_is_on_trial() {
    let mut talk = Talk::new();
    talk.expect_saved(USB, "region default west", " default scope is now west");
    assert!(talk.node.core.regions().meta().trial.is_none());
    talk.expect_saved(ADMIN, "region default east", " default scope is now east");
    assert!(talk.node.core.regions().meta().trial.is_some());
    for name in ["west", "east"] {
        let line = format!("region remove {name}");
        talk.expect(ADMIN, &line, "Err - default region, use USB");
    }
}

// ---- Any lines from anybody ----

const LINES: &[&str] = &[
    "",
    " ",
    "ver",
    "reboot",
    "crash",
    "events",
    "erase confirm",
    "sensor set a 1",
    "clock",
    "clock sync",
    "clock reset",
    "time 1800009999",
    "time 4294967295",
    "tempradio 910.525,62.5,7,5,1",
    "password boss",
    "set name Hill",
    "set tx 2",
    "set tx 20",
    "set radio 910.525,62.5,7,5",
    "set admin.login off",
    "set key.export on",
    "get prv.key",
    "get public.key",
    "get acl",
    "region",
    "region load",
    " west F",
    "  east",
    "region put west",
    "region default west",
    "region default <null>",
    "region remove west",
    "region save",
    "stats-core",
    "stats-packets",
    "clear stats",
    "radio status",
    "advert",
    "advert.zerohop",
    "neighbors",
    "discover.neighbors",
    "sensor list",
    "signer",
    "signer add 0303030303030303030303030303030303030303030303030303030303030303",
    "signer remove 03",
    "signer clear 03",
    "setperm 0404040404040404040404040404040404040404040404040404040404040404 3",
    "setperm 04 0",
    "relay",
    "relay enable",
    "relay disable",
    "set repeat on",
    "use relay",
    "use endpoint",
];

proptest! {
    /// Each command has exactly one reply, nobody has two commands waiting, and no key goes out.
    #[test]
    fn every_command_ends_once(
        steps in prop::collection::vec(
            (0..5_usize, 0..LINES.len() + 12, 0..1000_usize, any::<bool>()),
            1..80,
        ),
    ) {
        let mut talk = Talk::new();
        let origins = [USB, Origin::Application, ADMIN, admin(1), SIGNED];
        let secrets = [1, 2].map(|n| {
            let keys = keys(n);
            keys.reveal_private().iter().map(|b| format!("{b:02X}")).collect::<String>()
        });
        let key = secrets[0].clone();
        let (mut saves, mut questions) = (Vec::new(), Vec::new());
        let mut waiting = Vec::new();
        let mut steps = steps.into_iter();
        let mut left = 1000;
        loop {
            left -= 1;
            prop_assert!(left > 0, "no reply for {waiting:?}");
            let (who, what, which, good) = match steps.next() {
                Some(step) => step,
                None if waiting.is_empty() => break,
                // Let all end.
                None => (0, LINES.len() + 11, 0, true),
            };
            let origin = origins[who];
            match what.checked_sub(LINES.len()) {
                None | Some(0) => {
                    let typed = format!("1a|set prvkey {key}");
                    let line = LINES.get(what).copied().unwrap_or(&typed);
                    let was_waiting = waiting.contains(&origin);
                    match talk.line_at(origin, Some(EpochSecs(NOW + 500)), line) {
                        Some(reply) => {
                            let hidden = secrets.iter().all(|key| !reply.contains(key));
                            prop_assert!(hidden || !origin.is_remote(), "{line}");
                        }
                        None => {
                            prop_assert!(!was_waiting);
                            waiting.push(origin);
                        }
                    }
                }
                Some(1..=4) if !saves.is_empty() => {
                    let token = saves.remove(which % saves.len());
                    talk.saved(token, if good { Ok(()) } else { SAVE_FAILED });
                }
                Some(5..=7) if !questions.is_empty() => {
                    let question = questions.remove(which % questions.len());
                    talk.answer(question, if good { Ok("fine") } else { Err(()) });
                }
                Some(11) => {
                    talk.pass(seconds(61));
                    if let Some(token) = saves.pop() {
                        for action in core::mem::take(&mut talk.actions) {
                            if let Action::Persist { token, .. } = action {
                                saves.push(token);
                            }
                        }
                        talk.saved(token, Ok(()));
                    }
                }
                Some(_) => talk.pass(seconds(1)),
            }
            talk.work_off();
            for action in &talk.actions {
                match action {
                    Action::Persist { token, .. } => saves.push(*token),
                    Action::Ask { question, .. } => questions.push(*question),
                    _ => {}
                }
            }
            for (origin, reply) in take_done() {
                let at = waiting.iter().position(|waits| *waits == origin);
                prop_assert!(at.is_some(), "a second reply: {reply}");
                waiting.remove(at.unwrap());
                let hidden = secrets.iter().all(|key| !reply.contains(key));
                prop_assert!(hidden || !origin.is_remote());
            }
        }
        prop_assert!(!talk.is_waiting());
    }
}
