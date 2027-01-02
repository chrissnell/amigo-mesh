//! What a node does with what its clients send, with the real way in and out.

extern crate std;

use std::vec;
use std::vec::Vec;

use amigo_proto::text::TextKind;
use amigo_proto::{
    Addressed, MAX_FRAME, Packet, PathHashSize, PathRef, PayloadType, PlainBuf, Route, build,
    build::PathExtra,
};
use amigo_radio::Duration;

use super::*;
use crate::config::{BootState, EndpointKind, Profile};
use crate::core::tests::{BUILD_TIME, Node, add_contact, boot, keys, take_calls};
use crate::crypto::{KeyError, Opened, ack_code, open, seal};
use crate::event::{Event, Note, PersistClass, RecordKey};
use crate::settings::{Passwords, RelayMode};
use crate::types::{
    ClientRow, ContactFlags, IdentityKeys, OldPath, Origin, StoredPassword, TxToken,
};

const ADMIN: &str = "top secret";
const GUEST: &str = "visitor";
const READER: &str = "readonly";
const TIME: u32 = BUILD_TIME.0 + 1000;

const RELAY: IdentitySlot = IdentitySlot::Relay;
const ENDPOINT: IdentitySlot = IdentitySlot::Endpoint;

fn passwords() -> Passwords {
    Passwords {
        admin: StoredPassword::new(ADMIN),
        guest: StoredPassword::new(GUEST),
        read_only: StoredPassword::new(READER),
    }
}

/// A node and all that it did, with storage that works and a radio that always sends.
struct Bench {
    node: Node,
    sent: Vec<Vec<u8>>,
    saves: Vec<(RecordKey, PersistClass)>,
    notes: Vec<Note>,
    /// What storage answers.
    storage: Result<(), PersistError>,
    /// Makes packets with the same contents different.
    hop: u8,
}

impl Bench {
    fn new(change: impl FnOnce(&mut BootState)) -> Self {
        Self::with(Profile::Combined(EndpointKind::Chat), change)
    }

    /// Both identities have all passwords, and nothing is sent without a question.
    fn with(profile: Profile, change: impl FnOnce(&mut BootState)) -> Self {
        let mut state = boot();
        state.config.profile = profile;
        state.settings =
            crate::settings::Settings::new(crate::settings::Rules::new(&state.config, true));
        state.settings.radio = crate::core::tests::RADIO;
        for identity in &mut state.settings.identities {
            (identity.advert_interval, identity.flood_advert_interval) = (0, 0);
        }
        state.settings.access.passwords = [passwords(), passwords()];
        if profile.endpoint().is_some() {
            state.keys[0] = Some(keys(1));
        }
        if profile.has_relay() {
            state.keys[1] = Some(keys(2));
            state.settings.relay = RelayMode::On;
        }
        change(&mut state);
        let mut bench = Self {
            node: Node::new(state),
            sent: Vec::new(),
            saves: Vec::new(),
            notes: Vec::new(),
            storage: Ok(()),
            hop: 0,
        };
        // Past the first adverts.
        bench.pass(60_000);
        bench.clear();
        bench
    }

    fn clear(&mut self) {
        (self.sent, self.saves, self.notes) = (Vec::new(), Vec::new(), Vec::new());
        take_calls();
    }

    fn carry_out(&mut self, actions: Vec<Action>) {
        for action in actions {
            let event = match action {
                Action::Transmit { token, slot, .. } => {
                    self.sent.push(self.node.core.frame(slot).to_vec());
                    Event::TxDone(TxToken(token.0))
                }
                Action::Persist { token, key, class } => {
                    if matches!(key, RecordKey::Client(_) | RecordKey::Replay) {
                        self.saves.push((key, class));
                    }
                    let result = self.storage;
                    Event::Persisted { token, result }
                }
                Action::Note(note) => {
                    self.notes.push(note);
                    continue;
                }
                _ => continue,
            };
            let actions = self.node.handle(event);
            self.carry_out(actions);
        }
    }

    fn pass(&mut self, ms: u64) {
        for _ in 0..ms / 10 {
            self.node.pass(Duration::from_millis(10));
            let due = self.node.core.next_deadline();
            if due.is_some_and(|due| due <= self.node.now) {
                let actions = self.node.handle(Event::Tick);
                self.carry_out(actions);
            }
            while self.node.core.work(self.node.now, &mut self.node.out) {
                let actions = self.node.out.iter().collect();
                self.node.out.clear();
                self.carry_out(actions);
            }
        }
    }

    fn key(&self, slot: IdentitySlot) -> PublicKey {
        *self.node.core.public_key(slot).unwrap()
    }

    /// Hears it, and returns the answers to this client, each with its path if it came direct.
    fn hear(&mut self, client: &Client, frame: &[u8]) -> Vec<Answer> {
        self.sent.clear();
        let actions = self.node.hear(frame);
        self.carry_out(actions);
        self.pass(1500);
        self.answers(client)
    }

    fn answers(&self, client: &Client) -> Vec<Answer> {
        let secret = self.secret(client);
        let read = |frame: &Vec<u8>| {
            let packet = Packet::parse(frame).unwrap();
            let path = (!packet.route.is_flood()).then(|| packet.path.as_bytes().to_vec());
            let kind = packet.payload_type;
            if kind == PayloadType::Ack {
                return Some((kind, path, packet.payload.to_vec()));
            }
            let view = Addressed::parse(packet.payload).ok()?;
            let mut plain = PlainBuf::new();
            match open(&secret, &view.sealed, &mut plain) {
                Opened::Plain(plain) => Some((kind, path, plain.to_vec())),
                _ => None,
            }
        };
        // What it relays is no answer.
        let for_client = |frame: &&Vec<u8>| {
            let kind = Packet::parse(frame).unwrap().payload_type;
            kind != PayloadType::AnonReq && kind != PayloadType::Req
        };
        self.sent
            .iter()
            .filter(for_client)
            .filter_map(read)
            .collect()
    }

    fn secret(&self, client: &Client) -> SharedSecret {
        client.keys.exchange(&self.key(client.of)).unwrap()
    }

    fn frame(&mut self, client: &Client, kind: PayloadType, flood: bool, plain: &[u8]) -> Vec<u8> {
        let secret = self.secret(client);
        let mut buf = Default::default();
        let sealed = seal(&secret, plain, &mut buf).unwrap();
        let (to, from) = (self.key(client.of).node_hash(), *client.keys.public());
        let payload = match kind {
            PayloadType::AnonReq => amigo_proto::Anon { to, from, sealed }.to_payload(),
            _ => {
                let from = from.node_hash();
                Addressed { to, from, sealed }.to_payload()
            }
        };
        self.hop = self.hop.wrapping_add(1);
        let hops = [self.hop];
        let (route, path) = match flood {
            true => (Route::Flood, PathRef::parse(1, &hops).unwrap()),
            false => (Route::Direct, PathRef::empty(PathHashSize::One)),
        };
        let payload = payload.unwrap();
        let packet = Packet::new(route, kind, path, payload.as_slice()).unwrap();
        let mut frame = [0; MAX_FRAME];
        let len = packet.write(&mut frame).unwrap();
        frame[..len].to_vec()
    }

    fn login(&mut self, client: &mut Client, password: &str) -> bool {
        client.time += 1;
        let frame = self.login_frame(client, password);
        !self.hear(client, &frame).is_empty()
    }

    fn login_frame(&mut self, client: &Client, password: &str) -> Vec<u8> {
        let plain = build::login(client.time, password.as_bytes()).unwrap();
        self.frame(client, PayloadType::AnonReq, true, plain.as_slice())
    }

    fn ask(&mut self, client: &mut Client, kind: u8, body: &[u8]) -> Vec<Answer> {
        client.time += 1;
        let plain = build::request(client.time, kind, body).unwrap();
        let frame = self.frame(client, PayloadType::Req, false, plain.as_slice());
        self.hear(client, &frame)
    }

    /// With the same time as before, this is a repeat.
    fn text(&mut self, client: &Client, kind: TextKind, text: &str) -> Vec<Answer> {
        let number = match kind {
            TextKind::Plain => 0,
            TextKind::CliData => 1,
            _ => 3,
        };
        self.hop = self.hop.wrapping_add(1);
        let mut plain = client.time.to_le_bytes().to_vec();
        plain.push(number << 2 | self.hop & 3);
        plain.extend(text.as_bytes());
        let frame = self.frame(client, PayloadType::TxtMsg, false, &plain);
        self.hear(client, &frame)
    }

    fn tell_path(&mut self, client: &Client, hops: &[u8]) {
        let path = PathRef::parse(hops.len() as u8, hops).unwrap();
        let extra = PathExtra::Nothing([self.hop; 4]);
        let plain = build::path_return(path, extra).unwrap();
        let frame = self.frame(client, PayloadType::Path, true, plain.as_slice());
        self.hear(client, &frame);
    }

    fn row(&mut self, client: &Client) -> Option<ClientEntry> {
        let (of, key) = (client.of, *client.keys.public());
        let row = |ctx: &mut Ctx<'_, '_>| {
            let id = ctx.clients.find(of, &key)?;
            ctx.clients.get(id).cloned()
        };
        self.node.with(row).0
    }

    fn id(&mut self, client: &Client) -> ClientId {
        let (of, key) = (client.of, *client.keys.public());
        let (id, _) = self.node.with(|ctx| ctx.clients.find(of, &key));
        id.unwrap()
    }

    /// How often a command ran since the last time.
    fn runs() -> usize {
        let calls = take_calls();
        calls
            .iter()
            .filter(|call| **call == "command::on_line")
            .count()
    }
}

/// Kind, path if it came direct, and contents.
type Answer = (PayloadType, Option<Vec<u8>>, Vec<u8>);

struct Client {
    keys: IdentityKeys,
    of: IdentitySlot,
    time: u32,
}

impl Client {
    fn new(n: u8, of: IdentitySlot) -> Self {
        Self {
            keys: keys(n),
            of,
            time: TIME,
        }
    }
}

/// Numbers whose keys can be used.
fn strangers(count: usize) -> impl Iterator<Item = u8> {
    let usable = |n: &u8| {
        let mut private = [0x40; 64];
        private[2] = *n;
        IdentityKeys::from_private(&private).is_ok()
    };
    (20..).filter(usable).take(count)
}

// ---- Passwords ----

/// The same for a repeater, a sensor, and a node that is both.
fn nodes() -> [(Profile, IdentitySlot); 4] {
    [
        (Profile::Repeater, RELAY),
        (Profile::Sensor, ENDPOINT),
        (Profile::Combined(EndpointKind::Sensor), RELAY),
        (Profile::Combined(EndpointKind::Sensor), ENDPOINT),
    ]
}

/// MeshCore's repeater lets everybody in then.
#[test]
fn blank_guest_password_is_off() {
    for (profile, slot) in nodes() {
        let mut bench = Bench::with(profile, |boot| {
            boot.settings.access.passwords[slot as usize].guest = None;
        });
        let mut client = Client::new(10, slot);
        assert!(!bench.login(&mut client, ""));
        assert!(!bench.login(&mut client, GUEST));
        assert_eq!(bench.row(&client), None);
        assert!(bench.login(&mut client, READER));
    }
}

#[test]
fn blank_admin_refused() {
    for (profile, slot) in nodes() {
        let mut bench = Bench::with(profile, |boot| {
            boot.settings.access.passwords[slot as usize].admin = None;
        });
        let mut client = Client::new(10, slot);
        for password in ["", " ", "password", ADMIN] {
            assert!(!bench.login(&mut client, password), "{password}");
        }
        assert_eq!(bench.row(&client), None);
    }
}

#[test]
fn no_password_no_login() {
    for (profile, slot) in nodes() {
        let mut bench = Bench::with(profile, |boot| {
            boot.settings.access.passwords[slot as usize] = Passwords::default();
        });
        let mut client = Client::new(10, slot);
        for password in ["", "password", "hello"] {
            assert!(!bench.login(&mut client, password), "{password}");
        }
        assert_eq!(bench.row(&client), None);
    }
}

#[test]
fn stock_admin_off_is_silent() {
    for (profile, slot) in nodes() {
        let mut bench = Bench::with(profile, |_| {});
        let mut client = Client::new(10, slot);
        assert!(bench.login(&mut client, ADMIN));
        let before = bench.row(&client).unwrap();
        let (result, actions) = bench.node.with(|ctx| {
            let off = crate::settings::SettingOf::StockAdmin(false);
            crate::change::settings(ctx, crate::settings::SettingsChange(&[off]), Origin::Usb)
        });
        result.unwrap();
        bench.carry_out(actions);
        bench.pass(100);
        take_calls();

        assert!(!bench.login(&mut client, ADMIN));
        assert!(!bench.login(&mut client, ""));
        for kind in [1, 3, 5, 6, 7] {
            assert_eq!(bench.ask(&mut client, kind, &[0; 6]), []);
        }
        client.time += 1;
        assert_eq!(bench.text(&client, TextKind::CliCommand, "ver"), []);
        client.time += 1;
        assert_eq!(bench.text(&client, TextKind::Plain, "ver").len(), 0);
        let query = [&client.time.to_le_bytes()[..], &[3, 0]].concat();
        let frame = bench.frame(&client, PayloadType::AnonReq, false, &query);
        assert_eq!(bench.hear(&client, &frame), []);
        assert_eq!(Bench::runs(), 0);
        assert_eq!(bench.row(&client), Some(before));
    }
}

/// The admin of one identity is a stranger to the other.
#[test]
fn combined_admin_of_one_is_nothing_on_other() {
    for (slot, other) in [(RELAY, ENDPOINT), (ENDPOINT, RELAY)] {
        let mut bench = Bench::with(Profile::Combined(EndpointKind::Sensor), |_| {});
        let mut client = Client::new(10, slot);
        assert!(bench.login(&mut client, ADMIN));
        assert_eq!(bench.ask(&mut client, 5, &[0, 0]).len(), 1);

        let mut there = Client::new(10, other);
        there.time = client.time;
        assert!(!bench.login(&mut there, ""));
        assert_eq!(bench.ask(&mut there, 5, &[0, 0]), []);
        take_calls();
        bench.text(&there, TextKind::CliCommand, "reboot");
        assert_eq!(Bench::runs(), 0);

        // As a guest of the other, it stays one there, and is not in the list here.
        assert!(bench.login(&mut there, GUEST));
        assert_eq!(bench.row(&there).unwrap().permissions, Permissions(0));
        assert_eq!(bench.ask(&mut there, 5, &[0, 0]), []);
        bench.text(&there, TextKind::CliCommand, "reboot");
        assert_eq!(Bench::runs(), 0);
        assert_eq!(
            bench.row(&client).unwrap().permissions.role(),
            crate::types::ClientRole::Admin
        );
    }
}

// ---- Limits ----

#[test]
fn known_client_logs_in_during_password_flood() {
    let mut bench = Bench::new(|_| {});
    let mut client = Client::new(10, RELAY);
    assert!(bench.login(&mut client, ADMIN));
    for n in strangers(10) {
        bench.pass(4000);
        assert!(!bench.login(&mut Client::new(n, RELAY), "guess"));
    }
    // Now nobody new gets in for a while.
    bench.pass(4000);
    let mut new = Client::new(11, RELAY);
    assert!(!bench.login(&mut new, ADMIN));
    assert!(bench.login(&mut client, ADMIN));
    assert!(bench.login(&mut client, ""));
    bench.pass(600_000);
    assert!(bench.login(&mut new, ADMIN));
}

/// Its secret is known, so nothing has to be calculated. Also if it is not any more.
#[test]
fn known_client_logs_in_during_key_exchange_flood() {
    let mut bench = Bench::new(|_| {});
    let mut client = Client::new(10, RELAY);
    assert!(bench.login(&mut client, ADMIN));
    for forget in [false, true] {
        let frames: Vec<_> = strangers(40)
            .map(|n| bench.login_frame(&Client::new(n, RELAY), "guess"))
            .collect();
        if forget {
            let id = bench.id(&client);
            bench
                .node
                .with(|ctx| ctx.clients.get_mut(id).unwrap().secret = None);
        }
        // All at once, before anything is calculated.
        for frame in &frames {
            let actions = bench.node.hear(frame);
            bench.carry_out(actions);
        }
        assert!(bench.login(&mut client, ADMIN), "{forget}");
    }
}

/// Somebody sends the client's own old mistakes again and again.
#[test]
fn repeated_mistakes_lock_nobody_out() {
    let mut bench = Bench::new(|_| {});
    let mut client = Client::new(10, RELAY);
    assert!(bench.login(&mut client, ADMIN));
    client.time += 1;
    let mistakes: Vec<_> = (0..12)
        .map(|_| bench.login_frame(&client, "mistake"))
        .collect();
    for frame in &mistakes {
        bench.pass(11_000);
        assert_eq!(bench.hear(&client, frame), []);
    }
    assert_eq!(bench.row(&client).unwrap().failures, 1);
    assert!(bench.login(&mut client, ADMIN));
}

/// The limit is for each of them, and a right password does not end it: a guest could try all.
#[test]
fn known_client_has_its_own_limit() {
    let mut bench = Bench::new(|_| {});
    let (mut one, mut other) = (Client::new(10, RELAY), Client::new(11, RELAY));
    assert!(bench.login(&mut one, GUEST));
    assert!(bench.login(&mut other, GUEST));
    for n in 0..5 {
        assert!(!bench.login(&mut one, "guess"), "{n}");
        assert_eq!(bench.login(&mut one, GUEST), n < 4, "{n}");
    }
    assert!(!bench.login(&mut one, ADMIN));
    // Its session stays.
    assert!(bench.login(&mut one, ""));
    assert_eq!(bench.ask(&mut one, 1, &[]).len(), 1);
    assert!(bench.login(&mut other, ADMIN));
    assert!(bench.login(&mut Client::new(12, RELAY), GUEST));
    bench.pass(600_000);
    assert!(bench.login(&mut one, ADMIN));
}

#[test]
fn wrong_password_moves_no_timestamp() {
    let mut bench = Bench::new(|_| {});
    let mut client = Client::new(10, RELAY);
    assert!(bench.login(&mut client, ADMIN));
    let time = bench.row(&client).unwrap().last_command;
    client.time += 50;
    assert!(!bench.login(&mut client, "wrong"));
    assert_eq!(bench.row(&client).unwrap().last_command, time);
    // So a command from before the mistake still runs.
    client.time -= 20;
    take_calls();
    bench.text(&client, TextKind::CliCommand, "ver");
    assert_eq!(Bench::runs(), 1);
}

// ---- The table ----

#[test]
fn table_full_of_admins_refuses_and_reports() {
    let mut bench = Bench::new(|_| {});
    for n in 10..14 {
        assert!(bench.login(&mut Client::new(n, RELAY), ADMIN));
        bench.pass(4000);
    }
    for password in [ADMIN, GUEST] {
        bench.clear();
        assert!(!bench.login(&mut Client::new(14, RELAY), password));
        assert_eq!(bench.notes, [Note::ClientsFull]);
        bench.pass(4000);
    }
}

#[test]
fn guest_never_evicts_saved() {
    let mut bench = Bench::new(|_| {});
    let key = |n| *keys(n).public();
    bench.node.with(|ctx| {
        for n in 10..14 {
            ctx.clients.grant(RELAY, &key(n), Permissions(1)).unwrap();
        }
    });
    assert!(!bench.login(&mut Client::new(14, RELAY), GUEST));
    assert!(!bench.login(&mut Client::new(14, RELAY), READER));
    assert_eq!(bench.notes, [Note::ClientsFull; 2]);
    bench.pass(4000);
    // An admin does.
    assert!(bench.login(&mut Client::new(15, RELAY), ADMIN));
}

// ---- Saves ----

/// The row after 5 seconds, and with it the time. Nothing of guests.
#[test]
fn logins_are_saved() {
    let mut bench = Bench::new(|_| {});
    assert!(bench.login(&mut Client::new(10, RELAY), GUEST));
    bench.pass(20_000);
    assert_eq!(bench.saves, []);

    let mut admin = Client::new(11, RELAY);
    assert!(bench.login(&mut admin, ADMIN));
    bench.pass(3000);
    assert_eq!(bench.saves, []);
    bench.pass(1000);
    let row = ClientRow(bench.id(&admin).index());
    let saves = [
        (RecordKey::Client(row), PersistClass::Prompt),
        (RecordKey::Replay, PersistClass::Lazy),
    ];
    assert_eq!(bench.saves, saves);
    bench.clear();
    bench.ask(&mut admin, 1, &[]);
    bench.pass(6000);
    assert_eq!(bench.saves, [(RecordKey::Replay, PersistClass::Lazy)]);

    // That of a command is there before anything that the command does.
    bench.clear();
    admin.time += 1;
    let plain = build::cli_command(admin.time, 0, b"reboot").unwrap();
    let frame = bench.frame(&admin, PayloadType::TxtMsg, false, plain.as_slice());
    let actions = bench.node.hear(&frame);
    assert!(matches!(
        actions[0],
        Action::Persist {
            key: RecordKey::Replay,
            class: PersistClass::Prompt,
            ..
        }
    ));
}

#[test]
fn failed_save_is_tried_again() {
    let mut bench = Bench::new(|_| {});
    let mut admin = Client::new(10, RELAY);
    bench.storage = Err(PersistError::Full);
    assert!(bench.login(&mut admin, ADMIN));
    bench.pass(6000);
    let row = RecordKey::Client(ClientRow(bench.id(&admin).index()));
    let notes = [Note::SaveFailed(row), Note::SaveFailed(RecordKey::Replay)];
    assert_eq!(bench.notes, notes);
    bench.clear();
    bench.storage = Ok(());
    bench.pass(590_000);
    assert_eq!(bench.saves, []);
    bench.pass(20_000);
    assert_eq!(bench.saves.len(), 2);
}

/// What was recorded before a restart is refused after it.
#[test]
fn replay_after_reboot_refused() {
    let mut bench = Bench::new(|_| {});
    let mut client = Client::new(10, RELAY);
    client.time += 1;
    let login = bench.login_frame(&client, ADMIN);
    assert_eq!(bench.hear(&client, &login).len(), 1);
    client.time += 1;
    let plain = build::request(client.time, 1, &[]).unwrap();
    let request = bench.frame(&client, PayloadType::Req, true, plain.as_slice());
    assert_eq!(bench.hear(&client, &request).len(), 1);
    client.time += 1;
    let plain = build::cli_command(client.time, 0, b"reboot").unwrap();
    let command = bench.frame(&client, PayloadType::TxtMsg, true, plain.as_slice());
    bench.hear(&client, &command);
    bench.pass(10_000);
    assert!(
        bench
            .saves
            .iter()
            .any(|(key, _)| matches!(key, RecordKey::Client(_)))
    );
    let saved = bench.row(&client).unwrap();
    assert_eq!(saved.last_command, EpochSecs(client.time));
    assert_eq!(saved.last_request, EpochSecs(client.time - 1));

    let mut bench = Bench::new(|_| {});
    bench.node.with(|ctx| {
        let id = ctx
            .clients
            .grant(RELAY, &saved.key, saved.permissions)
            .unwrap()
            .slot();
        *ctx.clients.get_mut(id).unwrap() = saved.clone();
    });
    take_calls();
    for frame in [&login, &request, &command] {
        assert_eq!(bench.hear(&client, frame), []);
    }
    assert_eq!(Bench::runs(), 0);
    assert_eq!(bench.ask(&mut client, 1, &[]).len(), 1);
}

// ---- Rights given by a command ----

fn setperm(bench: &mut Bench, key: &[u8], permissions: u8) -> Result<(), CommandError> {
    take_calls();
    let (result, actions) = bench
        .node
        .with(|ctx| set_permissions(ctx, CommandId(7), RELAY, key, Permissions(permissions)));
    bench.carry_out(actions);
    bench.pass(100);
    result
}

fn done() -> bool {
    take_calls().contains(&"command::on_done")
}

#[test]
fn rights_are_given_and_taken() {
    let mut bench = Bench::new(|_| {});
    let client = Client::new(10, RELAY);
    let key = client.keys.public().0;
    assert_eq!(setperm(&mut bench, &key, 3), Ok(()));
    assert!(done());
    let row = bench.row(&client).unwrap();
    assert_eq!(
        (row.permissions, row.secret.is_some()),
        (Permissions(3), true)
    );
    let record = RecordKey::Client(ClientRow(bench.id(&client).index()));
    assert_eq!(bench.saves, [(record, PersistClass::Critical)]);

    // It can log in with a blank password, and a shared one takes nothing away.
    let mut client = client;
    assert!(bench.login(&mut client, ""));
    assert!(bench.login(&mut client, GUEST));
    assert_eq!(bench.row(&client).unwrap().permissions, Permissions(3));

    bench.clear();
    assert_eq!(setperm(&mut bench, &key[..4], 0), Ok(()));
    assert!(done());
    assert_eq!(bench.row(&client), None);
    assert_eq!(bench.saves, [(record, PersistClass::Critical)]);
}

#[test]
fn rights_need_a_known_or_a_whole_key() {
    let mut bench = Bench::new(|_| {});
    let key = keys(10).public().0;
    assert_eq!(
        setperm(&mut bench, &key[..4], 0),
        Err(CommandError::NotFound)
    );
    assert_eq!(setperm(&mut bench, &[], 0), Err(CommandError::NotFound));
    let short = Err(CommandError::Key(KeyError::BadKey));
    assert_eq!(setperm(&mut bench, &key[..31], 3), short);
    assert!(!done());
    // No point of the curve, which shows only when the secret is calculated.
    let mut bad = [2; 32];
    bad[0] = 2;
    while PublicKey(bad).0[0] < 255 && keys(1).exchange(&PublicKey(bad)).is_ok() {
        bad[0] += 1;
    }
    assert_eq!(setperm(&mut bench, &bad, 3), Ok(()));
    assert!(done());
    let (left, _) = bench.node.with(|ctx| ctx.clients.iter().count());
    assert_eq!(left, 0);
}

/// Rights that could not be saved are not given. Those that were taken stay taken.
#[test]
fn rights_without_storage() {
    let mut bench = Bench::new(|_| {});
    let client = Client::new(10, RELAY);
    let key = client.keys.public().0;
    bench.storage = Err(PersistError::Full);
    assert_eq!(setperm(&mut bench, &key, 3), Ok(()));
    assert!(done());
    assert_eq!(bench.row(&client), None);

    bench.node.with(|ctx| {
        let client = PublicKey(key);
        let id = ctx
            .clients
            .login(RELAY, &client, Permissions(1), true)
            .unwrap()
            .slot();
        ctx.clients.get_mut(id).unwrap().secret = Some(SharedSecret([1; 32]));
    });
    setperm(&mut bench, &key, 3).unwrap();
    let row = bench.row(&client).unwrap();
    assert_eq!((row.permissions, row.shared_login), (Permissions(1), true));
    setperm(&mut bench, &key, 0).unwrap();
    assert_eq!(bench.row(&client), None);
    assert!(
        bench
            .notes
            .iter()
            .all(|note| matches!(note, Note::SaveFailed(_)))
    );
}

#[test]
fn one_change_of_rights_at_a_time() {
    let mut bench = Bench::new(|_| {});
    let give = |ctx: &mut Ctx<'_, '_>, n: u8| {
        let key = keys(n).public().0;
        set_permissions(ctx, CommandId(n.into()), RELAY, &key, Permissions(3))
    };
    let (results, _) = bench.node.with(|ctx| [give(ctx, 10), give(ctx, 11)]);
    assert_eq!(results, [Ok(()), Err(CommandError::Busy)]);
}

// ---- Commands ----

fn admin(bench: &mut Bench, slot: IdentitySlot) -> Client {
    let mut client = Client::new(10, slot);
    assert!(bench.login(&mut client, ADMIN));
    client.time += 1;
    take_calls();
    client
}

#[test]
fn text_retry_not_run_twice() {
    let mut bench = Bench::new(|_| {});
    let client = admin(&mut bench, RELAY);
    for kind in [TextKind::CliCommand, TextKind::CliData, TextKind::Plain] {
        let mut client = Client {
            time: client.time + 1,
            ..Client::new(10, RELAY)
        };
        client.time = bench.row(&client).unwrap().last_command.0 + 1;
        bench.text(&client, kind, "ver");
        bench.text(&client, kind, "ver");
        bench.text(&client, kind, "other");
        assert_eq!(Bench::runs(), 1, "{kind:?}");
        client.time -= 1;
        bench.text(&client, kind, "ver");
        assert_eq!(Bench::runs(), 0, "{kind:?}");
    }
}

/// Old apps get an acknowledgement, each time.
#[test]
fn plain_command_is_acknowledged() {
    let mut bench = Bench::new(|_| {});
    let client = admin(&mut bench, RELAY);
    bench.tell_path(&client, &[0x21, 0x22]);
    for _ in 0..2 {
        let mut answers = bench.text(&client, TextKind::Plain, "ver");
        answers.retain(|(kind, ..)| *kind == PayloadType::Ack);
        // The app's code is over what it sent, without the padding.
        let flags = bench.hop.wrapping_sub(1) & 3;
        let sent = [&client.time.to_le_bytes()[..], &[flags], b"ver"].concat();
        let code = ack_code(&sent, client.keys.public());
        let expected = (PayloadType::Ack, Some(vec![0x21, 0x22]), code.0.to_vec());
        assert_eq!(answers, [expected]);
    }
    let answers = bench.text(&client, TextKind::CliCommand, "ver");
    assert!(answers.iter().all(|(kind, ..)| *kind != PayloadType::Ack));
}

#[test]
fn who_may_give_commands() {
    for (profile, slot) in nodes() {
        let mut bench = Bench::with(profile, |_| {});
        let commands = match slot {
            RELAY => vec![TextKind::Plain, TextKind::CliData, TextKind::CliCommand],
            ENDPOINT => vec![TextKind::CliData, TextKind::CliCommand],
        };
        for (n, password, runs) in [(10, ADMIN, true), (11, READER, false), (12, GUEST, false)] {
            let mut client = Client::new(n, slot);
            assert!(bench.login(&mut client, password));
            take_calls();
            for kind in [TextKind::Plain, TextKind::CliData, TextKind::CliCommand] {
                client.time += 1;
                bench.text(&client, kind, "ver");
                let expected = runs && commands.contains(&kind);
                assert_eq!(
                    Bench::runs(),
                    usize::from(expected),
                    "{profile:?} {password} {kind:?}"
                );
            }
        }
        take_calls();
        bench.text(&Client::new(13, slot), TextKind::CliCommand, "ver");
        assert_eq!(Bench::runs(), 0);
    }
}

/// A chat node sees the replies to its own commands as type 1.
#[test]
fn reply_is_no_command_for_a_chat_node() {
    let mut bench = Bench::new(|_| {});
    let mut client = admin(&mut bench, ENDPOINT);
    bench.text(&client, TextKind::CliData, "reboot");
    assert_eq!(Bench::runs(), 0);
    client.time += 1;
    bench.text(&client, TextKind::CliCommand, "ver");
    assert_eq!(Bench::runs(), 1);
}

fn finished(text: &str) -> Reply {
    Reply::new(text)
}

/// Makes the last command one whose reply comes later.
fn wait_for(bench: &mut Bench, n: u32) {
    bench
        .node
        .with(|ctx| ctx.m.server.commands.make_late(CommandId(n)));
}

fn reply_to(bench: &mut Bench, n: u32, text: &str) {
    bench.sent.clear();
    let (_, actions) = bench
        .node
        .with(|ctx| on_command_done(ctx, CommandId(n), &finished(text)));
    assert_eq!(actions, []);
    bench.pass(1500);
}

/// Along the path that is known when the reply is there, or flooded, but never with a path.
#[test]
fn late_reply_goes_to_the_sender() {
    let mut bench = Bench::new(|_| {});
    let client = admin(&mut bench, RELAY);
    bench.text(&client, TextKind::CliCommand, "slow");
    wait_for(&mut bench, 1);
    reply_to(&mut bench, 1, "done");
    let [(kind, path, plain)] = &bench.answers(&client)[..] else {
        panic!("{:?}", bench.sent);
    };
    assert_eq!((*kind, path), (PayloadType::TxtMsg, &None));
    assert_eq!(plain[4], 1 << 2);
    assert!(plain[5..].starts_with(b"done\0"));
    // Nobody asked.
    reply_to(&mut bench, 1, "done");
    assert!(bench.sent.is_empty());

    bench.tell_path(&client, &[0x21]);
    // A repeat of the command gets the same reply, by the new path.
    let answers = bench.text(&client, TextKind::CliCommand, "slow");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].1, Some(vec![0x21]));
    assert!(answers[0].2[5..].starts_with(b"done\0"));
    assert_eq!(bench.text(&client, TextKind::CliCommand, "other"), []);
}

/// If the new path does not work, the client sends its command again, and gets the reply by the
/// old one.
#[test]
fn old_path_comes_back() {
    let mut bench = Bench::new(|_| {});
    let mut client = admin(&mut bench, RELAY);
    bench.tell_path(&client, &[0x21]);
    bench.text(&client, TextKind::CliCommand, "first");
    client.time += 1;
    // Flooded, because a direct packet proves the path.
    let flooded = |bench: &mut Bench, client: &Client, attempt| {
        let plain = build::cli_command(client.time, attempt, b"slow").unwrap();
        let frame = bench.frame(client, PayloadType::TxtMsg, true, plain.as_slice());
        bench.hear(client, &frame)
    };
    flooded(&mut bench, &client, 0);
    bench.tell_path(&client, &[0x66]);
    bench.tell_path(&client, &[0x67]);
    wait_for(&mut bench, 1);
    reply_to(&mut bench, 1, "done");
    assert_eq!(bench.answers(&client)[0].1, Some(vec![0x67]));
    let answers = flooded(&mut bench, &client, 1);
    assert_eq!(answers[0].1, Some(vec![0x21]));

    // And after a direct packet, there is no old one.
    bench.tell_path(&client, &[0x68]);
    client.time += 1;
    bench.text(&client, TextKind::CliCommand, "next");
    let (old, _) = bench
        .node
        .with(|ctx| ctx.old_paths.iter().flatten().count());
    assert_eq!(old, 0);
}

/// Without room for the oldest, its new path counts as good.
#[test]
fn old_paths_go_by_age() {
    let mut bench = Bench::new(|_| {});
    bench.node.with(|ctx| {
        let places = ctx.old_paths.len();
        let path = |n: u8| PathRef::parse(1, &[n]).unwrap().into();
        let mut ids = Vec::new();
        for n in 10..14 {
            ids.push(
                ctx.clients
                    .grant(RELAY, keys(n).public(), Permissions(3))
                    .unwrap()
                    .slot(),
            );
        }
        const NEW: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
        let back = |n: usize| PathReturn {
            path: PathRef::parse(1, &NEW[n..=n]).unwrap(),
            extra_type: PayloadType::RawCustom,
            extra: &[],
        };
        for (n, id) in ids.iter().enumerate() {
            ctx.clients.get_mut(*id).unwrap().path = Some(path(100 + n as u8));
            access::on_path(ctx, *id, &back(n));
        }
        let kept: Vec<OldPath> = ctx.old_paths.iter().flatten().copied().collect();
        let newest = ids
            .iter()
            .enumerate()
            .skip(ids.len().saturating_sub(places));
        let newest: Vec<_> = newest
            .map(|(n, client)| OldPath {
                client: *client,
                path: path(100 + n as u8),
            })
            .collect();
        assert_eq!(kept, newest);
    });
}

/// It can send the command again.
#[test]
fn too_many_late_replies() {
    let mut bench = Bench::new(|_| {});
    let mut client = admin(&mut bench, RELAY);
    for n in 0..4 {
        bench.text(&client, TextKind::CliCommand, "slow");
        wait_for(&mut bench, n);
        client.time += 1;
    }
    take_calls();
    bench.text(&client, TextKind::CliCommand, "slow");
    assert_eq!(Bench::runs(), 0);
    reply_to(&mut bench, 2, "done");
    take_calls();
    bench.text(&client, TextKind::CliCommand, "slow");
    assert_eq!(Bench::runs(), 1);
}

// ---- Contacts of a chat node ----

/// What the flags of the contact say, also if there is no password and no admin.
#[test]
fn contact_gets_what_its_flags_allow() {
    let mut bench = Bench::new(|boot| {
        boot.settings.access.passwords = Default::default();
        boot.settings.access.stock_admin = false;
    });
    let (contact, theirs) = add_contact(&mut bench.node, 10);
    let mut client = Client::new(10, ENDPOINT);
    assert_eq!(client.keys, theirs);
    let board = crate::event::BoardState {
        battery_millivolts: Some(4000),
        ..Default::default()
    };
    bench.node.handle(Event::Board(board));
    for (flags, channels) in [
        (ContactFlags(0), None),
        (ContactFlags::TELEMETRY_ENVIRONMENT, None),
        (ContactFlags::TELEMETRY_BASE, Some(1)),
        (
            ContactFlags::TELEMETRY_BASE.with(ContactFlags::TELEMETRY_ENVIRONMENT),
            Some(2),
        ),
    ] {
        let update = TelemetryUpdate::Set {
            channel: 2,
            reading: crate::event::Reading::Presence(true),
            category: crate::event::Category::Environment,
            max_age: None,
        };
        bench.node.handle(Event::Telemetry(update));
        bench
            .node
            .with(|ctx| ctx.contacts.get_mut(contact).unwrap().flags = flags);
        let answers = bench.ask(&mut client, 3, &[0]);
        assert_eq!(answers.len(), usize::from(channels.is_some()), "{flags:?}");
        if let Some(channels) = channels {
            let data = &answers[0].2[4..];
            assert_eq!(data[..4], [1, 116, 1, 144]);
            assert_eq!(data[4..].starts_with(&[2, 102, 1]), channels == 2);
        }
        // Nothing that is not wanted.
        assert_eq!(bench.ask(&mut client, 3, &[0xFF]), []);
        // And nothing that clients may ask.
        assert_eq!(bench.ask(&mut client, 5, &[0, 0]), []);
    }
}

/// Our own other identity, which is never on air.
#[test]
fn own_identity_as_a_client() {
    let mut bench = Bench::new(|_| {});
    let data = build::login(TIME, ADMIN.as_bytes()).unwrap();
    let (_, actions) = bench.node.with(|ctx| {
        let own = ctx.cfg.ids().get(ENDPOINT).unwrap();
        let secret = own
            .exchange(ctx.cfg.ids().get(RELAY).unwrap().public())
            .unwrap();
        let from = *own.public();
        let path = PathRef::empty(PathHashSize::One);
        let rx = Rx {
            from: crate::core::RxOrigin::Internal,
            to: Some(RELAY),
            hash: amigo_proto::PacketHash([1; 8]),
            flood: true,
            path,
            region: None,
            share: false,
            snr: amigo_radio::Db(0),
            rssi: amigo_radio::Dbm(0),
            frame: &[],
        };
        on_anonymous(ctx, &rx, &from, &secret, data.as_slice());
    });
    bench.carry_out(actions);
    bench.pass(1500);
    assert!(bench.sent.is_empty());
    let (row, _) = bench.node.with(|ctx| {
        let own = *ctx.cfg.ids().get(ENDPOINT).unwrap().public();
        ctx.clients.find(RELAY, &own).is_some()
    });
    assert!(row);
}

/// What `sensor list` and `sensor get` read.
#[test]
fn commands_read_the_settings_of_sensors() {
    let mut bench = Bench::new(|_| {});
    for (name, value) in [
        ("gps", "1"),
        ("rate", "60"),
        ("gps", "0"),
        ("old", "1"),
        ("old", ""),
    ] {
        let setting = TelemetryUpdate::SensorSetting { name, value };
        bench.node.handle(Event::Telemetry(setting));
    }
    bench.node.with(|ctx| {
        let state = &ctx.m.server;
        let all: Vec<_> = sensor_settings(state).collect();
        assert_eq!(all, [("gps", "0"), ("rate", "60")]);
        assert_eq!(sensor_setting(state, "gps"), Some("0"));
        for unknown in ["old", "GPS", "gp", ""] {
            assert_eq!(sensor_setting(state, unknown), None);
        }
    });
}
