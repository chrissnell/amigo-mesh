//! The same questions of clients for MeshCore's repeater or sensor and for our core, with the same
//! key and settings. The answers must have the same bytes, except where it says otherwise.

use amigo_core::config::{BoardLimits, Profile, StartKind};
use amigo_core::core::Core;
use amigo_core::event::{
    BoardState, Category, Edit, Reading, RecordValue, StoredRegion, TelemetryUpdate,
};
use amigo_core::settings::{RelayMode, Rules, SettingOf, SettingsChange};
use amigo_core::types::{
    ClockMark, EditToken, EpochSecs, IdentityKeys, IdentitySlot, Link, RegionId, RegionMeta,
    ShortStr, StoredPassword, TimeSource, TxToken,
};
use amigo_core::{Action, Actions, BootState, CoreResources, Event, NodeConfig, Settings};
use amigo_proto::{
    Addressed, AdvertData, MAX_FRAME, NodeType, Packet, PathRef, PathReturn, PayloadType, Route,
    build::{self, PathExtra},
};
use amigo_radio::{Db, Dbm, Hertz, Instant, LoraParams, RadioState};
use amigo_stock::{Files, Functions, Program, StockLib, StockNode, Version};
use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::SeedableRng;

const ADMIN: &str = "top secret";
const GUEST: &str = "visitor";
const READER: &str = "readonly";
/// Later than the build of either program.
const TIME: u32 = 1_900_000_000;

// ---- The two nodes ----

struct Stock {
    node: StockNode,
    now: u64,
    sending_until: Option<u64>,
    /// With the millisecond in which the transmission began.
    sent: Vec<(u64, Vec<u8>)>,
}

impl Stock {
    fn boot(program: Program) -> Self {
        let lib = StockLib::open(Version::Current, program).unwrap();
        Self {
            node: StockNode::boot(&lib, 5, Files::new()).unwrap(),
            now: 0,
            sending_until: None,
            sent: Vec::new(),
        }
    }

    fn step(&mut self) {
        self.now += 1;
        if self.sending_until.take_if(|end| *end <= self.now).is_some() {
            self.node.send_done();
        }
        let _ = self.node.run(self.now);
        if let Some(frame) = self.node.take_frame() {
            self.sending_until = Some(self.now + 50);
            self.sent.push((self.now, frame));
        }
    }

    fn command(&mut self, line: &str) -> String {
        self.node.serial_out();
        self.node.serial_in(format!("{line}\r").as_bytes());
        for _ in 0..5 {
            self.step();
        }
        String::from_utf8(self.node.serial_out()).unwrap()
    }
}

struct Ours {
    core: Core<'static>,
    actions: Actions,
    now: u64,
    sending: Option<(TxToken, u64)>,
    sent: Vec<(u64, Vec<u8>)>,
}

impl Ours {
    fn boot(
        program: Program,
        keys: IdentityKeys,
        version: &'static str,
        regions: &[(&str, bool)],
    ) -> Self {
        let (profile, slot) = match program {
            Program::Repeater => (Profile::Repeater, IdentitySlot::Relay),
            Program::Sensor => (Profile::Sensor, IdentitySlot::Endpoint),
            _ => panic!("no clients"),
        };
        let config = NodeConfig {
            profile,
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
            version,
            board_name: "",
            build_date: "",
            build_time: EpochSecs(1_800_000_000),
        };
        let mut settings = Settings::new(Rules::new(&config, true));
        settings.radio.frequency = Some(Hertz(869_525_000));
        settings.radio.lora = LoraParams {
            bandwidth: Hertz(62_500),
            sf: 8,
            cr: 5,
        };
        if program == Program::Repeater {
            settings.relay = RelayMode::On;
        }
        for identity in &mut settings.identities {
            (identity.advert_interval, identity.flood_advert_interval) = (0, 0);
            identity.name = ShortStr::new("Peak").unwrap();
            identity.owner_info = ShortStr::new("Somebody\ncall me").unwrap();
        }
        let passwords = &mut settings.access.passwords[slot as usize];
        passwords.admin = StoredPassword::new(ADMIN);
        passwords.guest = StoredPassword::new(GUEST);
        passwords.read_only = StoredPassword::new(READER);
        let mut all_keys = [None, None];
        all_keys[slot as usize] = Some(keys);
        let state = BootState {
            config,
            settings,
            keys: all_keys,
            keys_created: [EpochSecs(0); 2],
            clock_mark: ClockMark::default(),
            time: None,
            airtime: None,
            radio: RadioState::Starting,
            start: StartKind::PowerOn,
            sleep: None,
            signers_lost: false,
            random: true,
        };
        let resources: &'static mut CoreResources = Box::leak(Box::new(CoreResources::new()));
        let rows: Vec<StoredRegion<'_>> = (1..)
            .zip(regions)
            .map(|(id, (name, allow_floods))| StoredRegion {
                id: RegionId(id),
                parent: RegionId::WILDCARD,
                name,
                allow_floods: *allow_floods,
            })
            .collect();
        let regions = RecordValue::Regions {
            meta: RegionMeta::EMPTY,
            rows: &rows,
        };
        resources.restore(regions).unwrap();
        let rng = ChaCha20Rng::from_seed([5; 32]);
        let mut node = Self {
            core: Core::new(resources, state, rng, Instant::from_micros(0)),
            actions: Actions::new(),
            now: 0,
            sending: None,
            sent: Vec::new(),
        };
        node.handle(Event::Tick);
        node
    }

    fn handle(&mut self, event: Event<'_>) {
        let now = Instant::from_micros(self.now * 1000);
        self.core.handle(now, event, &mut self.actions);
        self.carry_out();
    }

    fn carry_out(&mut self) {
        let mut results = Vec::new();
        assert_eq!(self.actions.lost(), 0);
        for action in self.actions.iter() {
            match action {
                Action::Transmit { token, slot, .. } => {
                    let frame = self.core.frame(slot).to_vec();
                    self.sent.push((self.now, frame));
                    assert_eq!(self.sending.replace((token, self.now + 50)), None);
                }
                Action::Persist { token, .. } => results.push(Event::Persisted {
                    token,
                    result: Ok(()),
                }),
                _ => {}
            }
        }
        self.actions.clear();
        for event in results {
            self.handle(event);
        }
    }

    fn step(&mut self) {
        self.now += 1;
        let now = Instant::from_micros(self.now * 1000);
        if let Some((token, _)) = self.sending.take_if(|(_, end)| *end <= self.now) {
            self.handle(Event::TxDone(token));
        }
        if self.core.next_deadline().is_some_and(|due| due <= now) {
            self.handle(Event::Tick);
        }
        while self.core.work(now, &mut self.actions) {
            self.carry_out();
        }
        self.carry_out();
    }

    fn hear(&mut self, frame: &[u8]) {
        let lora = self.core.settings().radio.lora;
        self.handle(Event::Received {
            link: Link::LORA,
            bytes: frame,
            snr: Db::from_whole(8),
            rssi: Dbm::from_whole(-80),
            airtime: amigo_radio::airtime::time_on_air(&lora, frame.len()),
        });
    }
}

// ---- A client, and both nodes ----

/// An answer, once decrypted.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Answer {
    /// Route type and path.
    route: (u8, Vec<u8>),
    kind: PayloadType,
    /// What it says about the way of the question.
    returned: Option<(PayloadType, Vec<u8>)>,
    plain: Vec<u8>,
}

impl Answer {
    /// Without the clock and the random bytes of an answer to a login.
    fn login(mut self) -> Self {
        for range in [0..4, 8..12] {
            self.plain[range].fill(0);
        }
        self
    }
}

#[derive(Clone)]
struct Client {
    keys: IdentityKeys,
    time: u32,
}

impl Client {
    fn new(n: u8) -> Self {
        let mut private = [0x40; 64];
        private[2] = n;
        Self {
            keys: IdentityKeys::from_private(&private).unwrap(),
            time: TIME,
        }
    }

    fn time(&mut self) -> u32 {
        self.time += 1;
        self.time
    }
}

/// How a question comes.
#[derive(Clone, Copy, Debug)]
enum Way<'a> {
    Flood(&'a [u8]),
    Direct,
}

struct Pair {
    stock: Stock,
    ours: Ours,
    key: amigo_proto::PublicKey,
    functions: Functions,
}

impl Pair {
    fn new(program: Program) -> Self {
        Self::with_regions(program, &[])
    }

    /// Each with its name, and whether it allows floods.
    fn with_regions(program: Program, regions: &[(&str, bool)]) -> Self {
        let mut stock = Stock::boot(program);
        stock.node.set_battery(3987);
        for line in [
            "set advert.interval 0",
            "set flood.advert.interval 0",
            "set name Peak",
            "set owner.info Somebody|call me",
            &format!("password {ADMIN}"),
            &format!("set guest.password {GUEST}"),
            &format!("set ro.password {READER}"),
        ] {
            let reply = stock.command(line);
            // Only the repeater has an owner.
            let fine = reply.contains("OK") || reply.contains("password now");
            assert!(fine || line.contains("owner"), "{line}: {reply}");
        }
        for (name, open) in regions {
            let allow = if *open { "allowf" } else { "denyf" };
            for line in [
                format!("region put {name}"),
                format!("region {allow} {name}"),
            ] {
                let reply = stock.command(&line);
                assert!(reply.contains("OK"), "{line}: {reply}");
            }
        }
        // Past its first advert.
        for _ in 0..30_000 {
            stock.step();
        }
        let reply = stock.command("get prv.key");
        let digits = reply.trim().rsplit(' ').next().unwrap().as_bytes();
        let byte = |two: &[u8]| u8::from_str_radix(str::from_utf8(two).unwrap(), 16).unwrap();
        let private: Vec<u8> = digits.chunks(2).map(byte).collect();
        let keys = IdentityKeys::from_private(&private.try_into().unwrap()).unwrap();
        let version = stock.command("ver");
        let version = version.rsplit("-> ").next().unwrap();
        let version = version.split(" (").next().unwrap().trim().to_string();

        let key = *keys.public();
        let mut ours = Ours::boot(program, keys, version.leak(), regions);
        for _ in 0..30_000 {
            ours.step();
        }
        ours.handle(Event::Board(BoardState {
            battery_millivolts: Some(3987),
            ..BoardState::default()
        }));
        stock.node.set_time(TIME);
        ours.handle(Event::TimeSet {
            time: EpochSecs(TIME),
            source: TimeSource::Gps,
        });
        (stock.sent, ours.sent) = (Vec::new(), Vec::new());
        Self {
            stock,
            ours,
            key,
            functions: Functions::open(Version::Current).unwrap(),
        }
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms {
            self.stock.step();
            self.ours.step();
        }
    }

    fn secret(&self, client: &Client) -> [u8; 32] {
        client.keys.exchange(&self.key).unwrap().0
    }

    fn frame(&self, client: &Client, kind: PayloadType, way: Way<'_>, plain: &[u8]) -> Vec<u8> {
        let sealed = self.functions.seal(&self.secret(client), plain);
        let sender = client.keys.public().0;
        let mut payload = vec![self.key.0[0]];
        match kind {
            PayloadType::AnonReq => payload.extend(sender),
            _ => payload.push(sender[0]),
        }
        payload.extend(sealed);
        let (route, hops) = match way {
            Way::Flood(hops) => (Route::Flood, hops),
            Way::Direct => (Route::Direct, &[][..]),
        };
        let path = PathRef::parse(hops.len() as u8, hops).unwrap();
        write(route, kind, path, &payload)
    }

    /// Both hear it. Returns what each has sent to this client.
    fn both(&mut self, client: &Client, frame: &[u8]) -> [Vec<Answer>; 2] {
        let begin = [self.stock.now, self.ours.now];
        assert!(self.stock.node.receive(frame, 8.0, -80.0, true));
        self.ours.hear(frame);
        self.run(1500);
        let sent = [&mut self.stock.sent, &mut self.ours.sent].map(std::mem::take);
        for (stock, ours) in sent[0].iter().zip(&sent[1]) {
            let apart = (stock.0 - begin[0]).abs_diff(ours.0 - begin[1]);
            assert!(apart <= 20, "{apart} ms apart");
        }
        let secret = self.secret(client);
        sent.map(|frames| {
            let read = |(_, frame): &(u64, Vec<u8>)| self.read(client, &secret, frame);
            frames.iter().filter_map(read).collect()
        })
    }

    fn read(&self, client: &Client, secret: &[u8; 32], frame: &[u8]) -> Option<Answer> {
        let packet = Packet::parse(frame).unwrap();
        let route = (
            packet.route.route_type() as u8,
            packet.path.as_bytes().to_vec(),
        );
        let (kind, returned) = (packet.payload_type, None);
        if kind == PayloadType::Ack {
            let plain = packet.payload.to_vec();
            return Some(Answer {
                route,
                kind,
                returned,
                plain,
            });
        }
        let payload = Addressed::parse(packet.payload).ok()?;
        if payload.to != client.keys.public().node_hash() {
            return None;
        }
        let plain = self.functions.open_sealed(secret, &packet.payload[2..])?;
        if kind != PayloadType::Path {
            return Some(Answer {
                route,
                kind,
                returned,
                plain,
            });
        }
        let back = PathReturn::parse(&plain).unwrap();
        Some(Answer {
            route,
            kind,
            returned: Some((back.extra_type, back.path.as_bytes().to_vec())),
            plain: back.extra.to_vec(),
        })
    }

    /// The one answer, which must be the same after `mask`.
    #[track_caller]
    fn same(
        &mut self,
        client: &Client,
        frame: &[u8],
        mask: impl Fn(Answer) -> Answer,
    ) -> Option<Answer> {
        let [stock, ours] = self.both(client, frame);
        let masked = [stock, ours].map(|all| all.into_iter().map(&mask).collect::<Vec<_>>());
        let [stock, mut ours] = masked;
        assert_eq!(ours, stock);
        assert!(ours.len() <= 1);
        ours.pop()
    }

    #[track_caller]
    fn login(&mut self, client: &mut Client, way: Way<'_>, password: &str) -> Option<Answer> {
        let plain = build::login(client.time(), password.as_bytes()).unwrap();
        let frame = self.frame(client, PayloadType::AnonReq, way, plain.as_slice());
        self.same(client, &frame, Answer::login)
    }

    #[track_caller]
    fn ask(&mut self, client: &mut Client, way: Way<'_>, kind: u8, body: &[u8]) -> Option<Answer> {
        let plain = build::request(client.time(), kind, body).unwrap();
        let frame = self.frame(client, PayloadType::Req, way, plain.as_slice());
        self.same(client, &frame, |answer| answer)
    }

    /// Like [`ask`](Self::ask), where MeshCore sends nothing because its answer is too long.
    #[track_caller]
    fn ask_ours(&mut self, client: &mut Client, kind: u8, body: &[u8]) -> Answer {
        let plain = build::request(client.time(), kind, body).unwrap();
        let frame = self.frame(client, PayloadType::Req, Way::Direct, plain.as_slice());
        let [stock, mut ours] = self.both(client, &frame);
        assert_eq!(stock, []);
        assert_eq!(ours.len(), 1);
        ours.remove(0)
    }

    #[track_caller]
    fn query(&mut self, client: &mut Client, way: Way<'_>, query: u8) -> Option<Answer> {
        let frame = self.query_frame(client, way, query);
        self.same(client, &frame, |answer| answer)
    }

    fn query_frame(&self, client: &mut Client, way: Way<'_>, query: u8) -> Vec<u8> {
        // The way back is one hop.
        let mut plain = client.time().to_le_bytes().to_vec();
        plain.extend([query, 1, 0x77]);
        self.frame(client, PayloadType::AnonReq, way, &plain)
    }

    /// Tells both the way to a client, as the client does after a flooded answer.
    fn tell_path(&mut self, client: &mut Client, hops: &[u8]) {
        let path = PathRef::parse(hops.len() as u8, hops).unwrap();
        let time = client.time().to_le_bytes();
        let plain = build::path_return(path, PathExtra::Nothing(time)).unwrap();
        let frame = self.frame(client, PayloadType::Path, Way::Direct, plain.as_slice());
        self.both(client, &frame);
    }
}

fn write(route: Route, kind: PayloadType, path: PathRef<'_>, payload: &[u8]) -> Vec<u8> {
    let packet = Packet::new(route, kind, path, payload).unwrap();
    let mut frame = [0; MAX_FRAME];
    let len = packet.write(&mut frame).unwrap();
    frame[..len].to_vec()
}

// ---- Logins ----

/// Every password, flooded: a way back, and a new client.
#[test]
fn logins_equal_stock() {
    for program in [Program::Repeater, Program::Sensor] {
        let mut pair = Pair::new(program);
        let level = if program == Program::Repeater { 2 } else { 1 };
        let admin = if program == Program::Repeater {
            3
        } else {
            0xC3
        };
        for (n, password, is_admin, permissions) in
            [(1, ADMIN, 1, admin), (2, READER, 0, 1), (3, GUEST, 0, 0)]
        {
            let mut client = Client::new(n);
            let answer = pair
                .login(&mut client, Way::Flood(&[0xAB]), password)
                .unwrap();
            assert_eq!(answer.returned, Some((PayloadType::Response, vec![0xAB])));
            assert_eq!(answer.plain[4..8], [0, 0, is_admin, permissions]);
            assert_eq!(answer.plain[12], level);
        }
        let mut stranger = Client::new(4);
        assert_eq!(pair.login(&mut stranger, Way::Flood(&[]), "wrong"), None);
    }
}

/// A client with rights of its own keeps them with the password of guests.
#[test]
fn later_logins_equal_stock() {
    for program in [Program::Repeater, Program::Sensor] {
        let mut pair = Pair::new(program);
        let flood = Way::Flood(&[]);
        let mut client = Client::new(1);
        for (password, role) in [
            (GUEST, 0),
            (READER, 1),
            (GUEST, 0),
            (ADMIN, 3),
            (GUEST, 3),
            (READER, 3),
            ("", 3),
            (ADMIN, 3),
        ] {
            let answer = pair.login(&mut client, flood, password).unwrap();
            assert_eq!(answer.plain[7] & 3, role, "{program:?} {password}");
        }
    }
}

/// The blank password of a reader, who has rights that are not its own.
#[test]
fn blank_login_of_a_guest_equals_stock() {
    for program in [Program::Repeater, Program::Sensor] {
        let mut pair = Pair::new(program);
        let mut client = Client::new(1);
        pair.login(&mut client, Way::Flood(&[]), READER).unwrap();
        assert!(pair.login(&mut client, Way::Flood(&[]), "").is_some());
    }
}

/// On a known path, MeshCore's repeater answers directly. Its sensor floods, and ours does not.
#[test]
fn direct_login_uses_the_known_path() {
    let mut pair = Pair::new(Program::Repeater);
    let mut client = Client::new(1);
    pair.login(&mut client, Way::Flood(&[]), ADMIN).unwrap();
    pair.tell_path(&mut client, &[0x11, 0x22]);
    let answer = pair.login(&mut client, Way::Direct, ADMIN).unwrap();
    assert_eq!(answer.route, (2, vec![0x11, 0x22]));
    // After a flood, both have forgotten the path.
    pair.login(&mut client, Way::Flood(&[]), "").unwrap();
    let answer = pair.login(&mut client, Way::Direct, "").unwrap();
    assert_eq!(answer.route.0, 1);

    let mut pair = Pair::new(Program::Sensor);
    let mut client = Client::new(1);
    pair.login(&mut client, Way::Flood(&[]), ADMIN).unwrap();
    pair.tell_path(&mut client, &[0x11, 0x22]);
    let plain = build::login(client.time(), ADMIN.as_bytes()).unwrap();
    let frame = pair.frame(&client, PayloadType::AnonReq, Way::Direct, plain.as_slice());
    let [stock, ours] = pair.both(&client, &frame);
    let [stock, ours] = [stock, ours].map(|all| all[0].clone().login());
    assert_eq!(stock.plain, ours.plain);
    assert_eq!((stock.route.0, ours.route), (1, (2, vec![0x11, 0x22])));
}

/// The same login again, or an older one.
#[test]
fn old_logins_get_no_answer() {
    for program in [Program::Repeater, Program::Sensor] {
        let mut pair = Pair::new(program);
        let mut client = Client::new(1);
        pair.login(&mut client, Way::Flood(&[]), ADMIN).unwrap();
        client.time -= 1;
        // With another path, or both would leave it out as the same packet.
        assert_eq!(pair.login(&mut client, Way::Flood(&[1]), GUEST), None);
        assert!(pair.login(&mut client, Way::Flood(&[1]), GUEST).is_some());
    }
}

// ---- Requests ----

fn admin(pair: &mut Pair) -> Client {
    let mut client = Client::new(1);
    pair.login(&mut client, Way::Flood(&[]), ADMIN).unwrap();
    client
}

/// The counters differ, because the two do not hear and send at the same millisecond.
#[test]
fn status_equals_stock() {
    let mut pair = Pair::new(Program::Repeater);
    for (n, password) in [(1, ADMIN), (2, READER), (3, GUEST)] {
        let mut client = Client::new(n);
        pair.login(&mut client, Way::Flood(&[]), password).unwrap();
        let plain = build::request(client.time(), 1, &[0; 4]).unwrap();
        let frame = pair.frame(&client, PayloadType::Req, Way::Direct, plain.as_slice());
        let [stock, ours] = pair.both(&client, &frame);
        let [mut stock, mut ours] = [stock, ours].map(|mut all| all.remove(0));
        for answer in [&mut stock, &mut ours] {
            // Noise, which nobody has measured here; what was sent before this test; and airtime,
            // which is that of the radio here and not that of LoRa.
            for field in [4..6, 12..20, 24..32, 48..52] {
                answer.plain[4 + field.start..4 + field.end].fill(0);
            }
        }
        assert_eq!(ours, stock);
        assert_eq!(ours.plain[4..6], 3987_u16.to_le_bytes());
    }
}

/// Values of each kind, with and without some of them, for each role.
#[test]
fn telemetry_equals_stock() {
    for program in [Program::Repeater, Program::Sensor] {
        let mut pair = Pair::new(program);
        for (channel, reading, value) in [
            (2, Reading::Temperature(-12.5), -12.5),
            (3, Reading::Humidity(56.5), 56.5),
            (4, Reading::Pressure(1013.2), 1013.2),
        ] {
            let kind = reading.kind().code();
            assert!(pair.stock.node.set_sensor(channel, kind, [value, 0.0, 0.0]));
            pair.ours.handle(Event::Telemetry(TelemetryUpdate::Set {
                channel,
                reading,
                category: Category::Environment,
                max_age: None,
            }));
        }
        for (n, password) in [(1, ADMIN), (2, READER), (3, GUEST)] {
            let mut client = Client::new(n);
            pair.login(&mut client, Way::Flood(&[]), password).unwrap();
            for unwanted in [0_u8, 4, 6, 0xFF] {
                let body = [unwanted, 0, 0, 0, 1, 2, 3, 4];
                let answer = pair.ask(&mut client, Way::Direct, 3, &body).unwrap();
                assert_eq!(answer.plain[4..8], [1, 116, 1, 142]);
            }
        }
    }
}

#[test]
fn access_list_equals_stock() {
    for program in [Program::Repeater, Program::Sensor] {
        let mut pair = Pair::new(program);
        let mut admin = admin(&mut pair);
        for (n, password) in [(2, READER), (3, GUEST), (4, ADMIN)] {
            pair.login(&mut Client::new(n), Way::Flood(&[]), password)
                .unwrap();
        }
        let answer = pair.ask(&mut admin, Way::Direct, 5, &[0, 0]).unwrap();
        // The guest is not in it. The rest is padding.
        assert_eq!(answer.plain[4 + 3 * 7..], [0; 7]);
        assert_eq!(pair.ask(&mut admin, Way::Direct, 5, &[1, 0]), None);
        let mut reader = Client::new(2);
        reader.time += 10;
        assert_eq!(pair.ask(&mut reader, Way::Direct, 5, &[0, 0]), None);
    }
}

/// MeshCore sends no answer if there are more than fit. We send those that do.
#[test]
fn access_list_32_rows_cut() {
    let mut pair = Pair::new(Program::Repeater);
    let mut admin = admin(&mut pair);
    // Some numbers give no usable key.
    let usable = |n: &u8| {
        let mut private = [0x40; 64];
        private[2] = *n;
        IdentityKeys::from_private(&private).is_ok()
    };
    let numbers: Vec<u8> = (1..).filter(usable).take(32).collect();
    for n in numbers[1..].iter().copied() {
        // We calculate only so many secrets for unknown senders.
        pair.run(10_000);
        pair.login(&mut Client::new(n), Way::Flood(&[]), ADMIN)
            .unwrap();
    }
    let answer = pair.ask_ours(&mut admin, 5, &[0, 0]);
    let entries = &answer.plain[4..].as_chunks::<7>().0[..23];
    for (n, entry) in numbers.into_iter().zip(entries) {
        let key = Client::new(n).keys.public().0;
        assert_eq!((&entry[..6], entry[6]), (&key[..6], 3));
    }
    assert!(answer.plain.len() >= 4 + 23 * 7);
}

/// Another repeater's advert, which both hear without hops.
fn neighbour_advert(n: u8) -> Vec<u8> {
    let keys = Client::new(n).keys;
    let name = [b'a' + n % 26];
    let data = AdvertData {
        node_type: NodeType::REPEATER,
        position: None,
        feature_1: None,
        feature_2: None,
        name: &name,
    };
    let data = data.encode().unwrap();
    let time = (TIME + 5).to_le_bytes();
    let signature = keys.sign(&[&keys.public().0, &time, data.as_slice()]);
    let mut payload = keys.public().0.to_vec();
    payload.extend(time);
    payload.extend(signature.0);
    payload.extend(data.as_slice());
    let path = PathRef::parse(0, &[]).unwrap();
    write(Route::Direct, PayloadType::Advert, path, &payload)
}

fn add_neighbours(pair: &mut Pair, count: u8) {
    // The seconds of the two begin at different moments. No question comes near either.
    pair.run(250);
    for n in 0..count {
        let frame = neighbour_advert(100 + n);
        // Every strength is there once, in no order.
        let quarters = i16::from(n * 7 % count) * 2 - 20;
        let snr = f32::from(quarters) / 4.0;
        assert!(pair.stock.node.receive(&frame, snr, -80.0, true));
        pair.ours.handle(Event::Received {
            link: Link::LORA,
            bytes: &frame,
            snr: Db(quarters),
            rssi: Dbm::from_whole(-80),
            airtime: amigo_radio::Duration::from_millis(100),
        });
        pair.run(1000);
    }
    (pair.stock.sent, pair.ours.sent) = (Vec::new(), Vec::new());
}

#[test]
fn neighbours_equal_stock() {
    let mut pair = Pair::new(Program::Repeater);
    let mut admin = admin(&mut pair);
    add_neighbours(&mut pair, 9);
    for order in 0..4 {
        for (count, offset, key_len) in [
            (20, 0, 4),
            (3, 0, 6),
            (3, 2, 1),
            (5, 7, 32),
            (255, 0, 32),
            (4, 9, 4),
            (4, 300, 4),
            (0, 0, 4),
            (2, 0, 200),
        ] {
            let [low, high] = u16::to_le_bytes(offset);
            let body = [0, count, low, high, order, key_len, 1, 2, 3, 4];
            let answer = pair.ask(&mut admin, Way::Direct, 6, &body).unwrap();
            assert_eq!(answer.plain[4..6], [9, 0], "{body:?}");
        }
    }
    // Another version of the question.
    assert_eq!(pair.ask(&mut admin, Way::Direct, 6, &[1; 10]), None);
}

/// With a long way back, there is less room in an answer to a flood.
#[test]
fn neighbours_long_path_cut() {
    let mut pair = Pair::new(Program::Repeater);
    let mut admin = admin(&mut pair);
    add_neighbours(&mut pair, 12);
    let body = [0, 12, 0, 0, 0, 6, 1, 2, 3, 4];
    let plain = build::request(admin.time(), 6, &body).unwrap();
    let hops: Vec<u8> = (1..=60).collect();
    let way = Way::Flood(&hops);
    let frame = pair.frame(&admin, PayloadType::Req, way, plain.as_slice());
    let [stock, ours] = pair.both(&admin, &frame);
    assert_eq!((stock, ours.len()), (vec![], 1));
    let answer = &ours[0];
    assert_eq!(answer.returned, Some((PayloadType::Response, hops)));
    let returned = usize::from(answer.plain[6]);
    assert_eq!(answer.plain[4], 12);
    assert!((1..11).contains(&returned), "{returned}");
    assert!(answer.plain.len() >= 8 + returned * 11);

    let all = pair.ask(&mut admin, Way::Direct, 6, &body).unwrap();
    let cut = &answer.plain[8..8 + returned * 11];
    let keys = |bytes: &[u8]| -> Vec<Vec<u8>> {
        bytes
            .as_chunks::<11>()
            .0
            .iter()
            .map(|entry| entry[..6].to_vec())
            .collect()
    };
    assert_eq!(keys(cut), keys(&all.plain[8..])[..returned]);
}

#[test]
fn owner_equals_stock() {
    let mut pair = Pair::new(Program::Repeater);
    for (n, password) in [(1, ADMIN), (3, GUEST)] {
        let mut client = Client::new(n);
        pair.login(&mut client, Way::Flood(&[]), password).unwrap();
        let answer = pair.ask(&mut client, Way::Flood(&[9]), 7, &[]).unwrap();
        let text = String::from_utf8_lossy(&answer.plain[4..]).into_owned();
        assert!(text.contains("\nPeak\nSomebody\ncall me"), "{text}");
    }
}

/// A flooded question gets a way back, and then a direct one takes it.
#[test]
fn requests_take_the_same_way_as_stock() {
    for program in [Program::Repeater, Program::Sensor] {
        let mut pair = Pair::new(program);
        let mut client = admin(&mut pair);
        let answer = pair.ask(&mut client, Way::Direct, 3, &[0]).unwrap();
        assert_eq!(answer.route.0, 1);
        pair.tell_path(&mut client, &[0x31]);
        let answer = pair.ask(&mut client, Way::Direct, 3, &[0]).unwrap();
        assert_eq!(answer.route, (2, vec![0x31]));
        let answer = pair.ask(&mut client, Way::Flood(&[5, 6]), 3, &[0]).unwrap();
        assert_eq!(answer.returned, Some((PayloadType::Response, vec![5, 6])));
    }
}

/// Kinds that nobody knows, and those that only the other program has.
#[test]
fn unknown_request_moves_no_timestamp() {
    for (program, same, ours_only) in [
        (Program::Repeater, &[0, 2, 4, 0x40, 0xFF][..], &[8, 9][..]),
        (Program::Sensor, &[0, 1, 2, 6, 7, 0xFF], &[4, 8, 9]),
    ] {
        let mut pair = Pair::new(program);
        let mut client = admin(&mut pair);
        let body = [0, 9, 0, 0, 0, 4, 0, 0];
        for kind in same {
            assert_eq!(pair.ask(&mut client, Way::Direct, *kind, &body), None);
        }
        client.time = TIME + 1;
        assert!(pair.ask(&mut client, Way::Direct, 3, &[0]).is_some());

        // MeshCore's averages and subscriptions, which we do not have.
        for kind in ours_only {
            let plain = build::request(client.time(), *kind, &body).unwrap();
            let frame = pair.frame(&client, PayloadType::Req, Way::Direct, plain.as_slice());
            assert_eq!(pair.both(&client, &frame)[1], []);
        }
        client.time = TIME + 2;
        let plain = build::request(client.time(), 3, &[0]).unwrap();
        let frame = pair.frame(&client, PayloadType::Req, Way::Direct, plain.as_slice());
        assert_eq!(pair.both(&client, &frame)[1].len(), 1);
    }
}

// ---- Questions without a login ----

#[test]
fn queries_equal_stock() {
    let regions = [("#alps", true), ("closed", false), ("coast", true)];
    let mut pair = Pair::with_regions(Program::Repeater, &regions);
    let mut client = Client::new(7);
    let regions = pair.query(&mut client, Way::Direct, 1).unwrap();
    assert_eq!(regions.route, (2, vec![0x77]));
    assert!(regions.plain[8..].starts_with(b"*,alps,coast\0"));
    let owner = pair.query(&mut client, Way::Direct, 2).unwrap();
    assert!(owner.plain[8..].starts_with(b"Peak\nSomebody\ncall me"));
    let clock = pair.query(&mut client, Way::Direct, 3).unwrap();
    assert_eq!(clock.plain[8..], [0; 8]);
    // Never to a flood.
    assert_eq!(pair.query(&mut client, Way::Flood(&[]), 3), None);
    assert_eq!(pair.query(&mut client, Way::Direct, 4), None);

    // Four in three minutes, whoever asks.
    assert!(pair.query(&mut client, Way::Direct, 3).is_some());
    assert_eq!(pair.query(&mut client, Way::Direct, 3), None);
    assert_eq!(pair.query(&mut Client::new(8), Way::Direct, 1), None);
    pair.run(181_000);
    assert!(pair.query(&mut client, Way::Direct, 3).is_some());
}

#[test]
fn clock_says_that_relaying_is_off() {
    let mut pair = Pair::new(Program::Repeater);
    assert!(pair.stock.command("set repeat off").contains("OK"));
    pair.ours.handle(Event::Edit {
        token: EditToken(1),
        edit: Edit::Settings(SettingsChange(&[SettingOf::Relay(RelayMode::Paused)])),
    });
    let clock = pair.query(&mut Client::new(7), Way::Direct, 3).unwrap();
    assert_eq!(clock.plain[8], 0x80);
}

#[test]
fn sensor_answers_no_queries() {
    let mut pair = Pair::new(Program::Sensor);
    for query in 1..=3 {
        assert_eq!(pair.query(&mut Client::new(7), Way::Direct, query), None);
    }
}

/// MeshCore sends no answer if the names have no room in it. We send those that do.
#[test]
fn regions_cut() {
    let long = [0, 1, 2, 3, 4, 5, 6, 7].map(|n| format!("region-with-a-long-name-{n}"));
    let regions = long.iter().map(|name| (name.as_str(), true));
    let regions: Vec<_> = regions.chain([("xyz12", true), ("x", true)]).collect();
    let mut pair = Pair::with_regions(Program::Repeater, &regions);
    let mut client = Client::new(7);
    let frame = pair.query_frame(&mut client, Way::Direct, 1);
    let [stock, ours] = pair.both(&client, &frame);
    assert_eq!((stock, ours.len()), (vec![], 1));
    let answer = &ours[0];
    let text = String::from_utf8_lossy(&answer.plain[8..]).into_owned();
    let names: Vec<&str> = text.trim_end_matches('\0').split(',').collect();
    // A later name that is short enough still comes.
    assert_eq!((names[0], *names.last().unwrap()), ("*", "x"));
    assert!(names.len() < 10, "{names:?}");
    assert!(
        names[1..names.len() - 1]
            .iter()
            .eq(&long[..names.len() - 2])
    );
}

// ---- Commands ----

/// Commands of old apps get an acknowledgement, first flooded and then along the path. The replies
/// are left out here.
#[test]
fn acknowledgements_equal_stock() {
    let mut pair = Pair::new(Program::Repeater);
    let mut client = admin(&mut pair);
    for hops in [None, Some([0x21, 0x22])] {
        if let Some(hops) = hops {
            pair.tell_path(&mut client, &hops);
        }
        for way in [Way::Flood(&[7]), Way::Direct] {
            let plain = build::text(client.time(), 1, b"ver").unwrap();
            let frame = pair.frame(&client, PayloadType::TxtMsg, way, plain.as_slice());
            let sent = pair.both(&client, &frame);
            let [stock, ours] = sent.map(|mut all| {
                all.retain(|answer| answer.kind == PayloadType::Ack);
                all
            });
            assert_eq!(ours, stock);
            assert_eq!(ours.len(), 1);
        }
    }
}
