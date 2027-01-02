//! The same lines to MeshCore's console and to ours.
//!
//! All differences are listed in `stock_differences.rs`, and any other fails.

use std::collections::BTreeMap;
use std::fmt::Write;

use amigo_core::command::{Command, Line, SettingName, parse};
use amigo_core::event::BoardState;
use amigo_core::limits::MAX_COMMAND_REPLY;
use amigo_core::{Event, IdentityKeys, Origin, Settings};
use amigo_proto::PublicKey;
use amigo_proto::hash_input::advert_message;
use amigo_radio::{Db, Duration, Hertz};

use super::node::{Node, RELAY, RULES, Stock, Whole};
use super::stock_differences::DIFFERENCES;

/// Valid, extreme and junk values, all of them for every setting.
const VALUES: &[&str] = &[
    "",
    " ",
    "0",
    "1",
    "-1",
    "2",
    "3",
    "7.5",
    "9",
    "9.01",
    "-9",
    "-10",
    "20",
    "20.01",
    "30",
    "31",
    "59",
    "60",
    "61",
    "64",
    "65",
    "90",
    "90.5",
    "100",
    "100.5",
    "168",
    "169",
    "180",
    "180.5",
    "240",
    "241",
    "255",
    "256",
    "1020",
    "1021",
    "4294967296",
    "99999999999999999999",
    "1e1",
    "1e",
    "1e99",
    "0x10",
    "0x",
    "+3",
    " 5",
    "\t5",
    "- 5",
    ".5",
    ".",
    "-",
    "-0",
    "0.0000001",
    "62.5.0",
    "5abc",
    "abc",
    "nan",
    "inf",
    "-inf",
    "on",
    "off",
    "onX",
    "offX",
    "ON",
    "none",
    "share",
    "prefsX",
    "minimal",
    "moderate",
    "strict",
    "Strict",
    "a|b",
    "a,b",
    "a:b",
    "with space",
    "\u{e9}t\u{e9}",
    "\u{1f600}",
    "fifteen-letters",
    LONG,
    "sixteen--letters",
    "a name that has just 31 letters",
    "a name that is as long as 32 byt",
];

/// 120 bytes, one more than any text can have.
const LONG: &str = "012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789";

const RADIO: &[&str] = &[
    "910.525,62.5,7,5",
    "910.525.0,62.5.0,7.0,5.0",
    "869.618,62.50,8,8",
    "910.525,62.5,7",
    "910.525,62.5,7,5,9",
    "910.525,,7,5",
    ",62.5,7,5",
    "150,500,12,8",
    "2500,7.8,5,5",
    "149.9,62.5,7,5",
    "2500.1,62.5,7,5",
    "910.525,62.5,4,5",
    "910.525,62.5,13,5",
    "910.525,62.5,7,4",
    "910.525,62.5,7,9",
    "910.525,62.5,263,5",
    "910.525,31.25,9,6",
    "910.525,41.7,9,6",
    "910.525,100,9,6",
    "nan,62.5,7,5",
    "910.525,nan,7,5",
    "433.123456,250,10,7",
    " 910.525, 62.5, 7, 5",
];

const FREQUENCIES: &[&str] = &["910.525", "869.618.0", "433.123456", "150", "2500", "2501"];

/// Brings both nodes to the same values, which also are not MeshCore's defaults.
const START: &[&str] = &[
    "set radio 869.618,62.5,8,8",
    "set af 2",
    "set int.thresh 14",
    "set cad on",
    "set radio.rxgain on",
    "set tx 14",
    "set rxdelay 3",
    "set agc.reset.interval 40",
    "set path.hash.mode 1",
    "set multi.acks 1",
    "set txdelay 0.7",
    "set direct.txdelay 0.4",
    "set flood.advert.interval 12",
    "set advert.interval 120",
    "set advert.loc share",
    "set guest.password visitor",
    "set ro.password reader",
    "password boss",
    "set name Hill",
    "set repeat on",
    "set lat 47.5",
    "set lon -122.25",
    "set flood.max.advert 9",
    "set flood.max.unscoped 10",
    "set flood.max 11",
    "set owner.info me|there",
    "set loop.detect strict",
];

fn both() -> (Stock, Node) {
    let (mut stock, mut ours) = (Stock::boot(), Node::new(RULES));
    let key = stock.line("get prv.key");
    let mut private = [0; 64];
    for (at, byte) in private.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&key[2 + 2 * at..4 + 2 * at], 16).unwrap();
    }
    ours.keys = Some(IdentityKeys::from_private(&private).unwrap());
    ours.usb("set key.export on");
    ours.compare_with_whole();
    start(&mut stock, &mut ours);
    (stock, ours)
}

fn start(stock: &mut Stock, ours: &mut Node) {
    for line in START {
        assert_eq!(stock.line(line), ours.usb(line), "{line}");
        assert!(stock.line(line).starts_with("OK") || line.starts_with("password"));
    }
}

/// Answers that are not the same, by what was asked and what was answered.
#[derive(Default)]
struct Differences(BTreeMap<[String; 3], Vec<String>>);

impl Differences {
    fn add(&mut self, line: &str, value: &str, stock: &str, ours: &str) {
        let key = [line, stock, ours].map(str::to_owned);
        self.0.entry(key).or_default().push(value.to_owned());
    }

    fn check(mut self, all: usize) {
        assert!(all > 0);
        let found: usize = self.0.values().map(Vec::len).sum();
        println!("{all} answers compared, {found} differ");
        let mut text = String::new();
        for (command, values, stock, ours) in DIFFERENCES {
            let found = self
                .0
                .remove(&[command, stock, ours].map(|&text| text.to_owned()));
            if found.as_ref().is_none_or(|found| found != values) {
                let _ = writeln!(text, "{command:?}: listed {values:?}, found {found:?}");
            }
        }
        for ([command, stock, ours], values) in self.0 {
            let _ = writeln!(text, "({command:?}, &{values:?}, {stock:?}, {ours:?}),");
        }
        assert!(text.is_empty(), "\n{text}");
    }
}

/// Names of ours that MeshCore does not have, and one that only some of its boards have.
fn only_ours(name: SettingName) -> bool {
    matches!(
        name,
        SettingName::AdminLogin
            | SettingName::KeyExport
            | SettingName::AirtimeLimit
            | SettingName::UsbLog
            | SettingName::FloodSecondChance
            | SettingName::TextAttempts
            | SettingName::AutoAdd
            | SettingName::FemRxGain
    )
}

#[test]
fn matches_stock() {
    let (mut stock, mut ours) = both();
    let (mut differences, mut all) = (Differences::default(), 0);
    let mut compare = |start: &str, value: &str, get: Option<&str>| {
        all += 1;
        let line = format!("{start}{value}");
        let (theirs, mine) = (stock.line(&line), ours.usb(&line));
        let mut same = theirs == mine;
        if !same {
            differences.add(start, value, &theirs, &mine);
        } else if let Some(get) = get {
            all += 1;
            let (theirs, mine) = (stock.line(get), ours.usb(get));
            same = theirs == mine;
            if !same {
                differences.add(&format!("{line}, {get}"), "", &theirs, &mine);
            }
        }
        if !same {
            self::start(&mut stock, &mut ours);
        }
    };

    for name in SettingName::ALL.iter().copied() {
        let text = name.text();
        if only_ours(name) {
            continue;
        }
        let get = format!("get {text}");
        for after in ["", " ", "X", " 1"] {
            compare(&get, after, None);
        }
        let values = match name {
            SettingName::Radio => RADIO,
            SettingName::Frequency => FREQUENCIES,
            _ => &[],
        };
        compare("set ", text, Some(&get));
        for value in values.iter().chain(VALUES) {
            compare(&format!("set {text} "), value, Some(&get));
        }
    }
    for password in VALUES {
        compare("password ", password, None);
    }
    // The three passwords must differ.
    for line in [
        "set guest.password boss",
        "set guest.password reader",
        "set ro.password boss",
        "set ro.password visitor",
        "password visitor",
        "password reader",
    ] {
        compare("", line, None);
    }
    for line in OTHER_LINES {
        compare("", line, None);
    }
    differences.check(all);
}

/// Lines that are answered without doing anything, and mistakes.
const OTHER_LINES: &[&str] = &[
    "",
    "   ",
    "x",
    "help",
    "  get cad",
    "get",
    "get ",
    "set",
    "set ",
    "set  cad on",
    "get  cad",
    "Get cad",
    "1a|get cad",
    "1a|nonsense",
    " 1a|get cad",
    "1a|",
    "1a| get cad",
    "1a|get cadX",
    "1234|get cad",
    "|||get cad",
    "1a|set tx junk",
    "\u{e9}|get cad",
    "get allow.read.only",
    "set allow.read.only on",
    "get bridge.enabled",
    "set bridge.enabled on",
    "set extra.sf 7",
    "get pwrmgt",
    "password",
    "io",
    "gps",
    "gps fix",
    "gps on",
    "gps sync",
    "gps period",
    "gpsX",
    "powersaving",
    "powersaving on",
    "powersaving off",
    "log",
    "log start",
    "log stop",
    "log erase",
    "start ota",
    "start",
    "setperm ",
    "setperm 00",
    "setperm 0 1",
    "setperm 0x00 1",
    "neighbor.remove 0",
    "neighbor.remove zz",
    "neighbor.remove",
    "discover.neighbors now",
    "discover.neighborsX",
    "discover",
    "tempradio ",
    "tempradio 910.525,62.5,7,5",
    "tempradio 910.525,62.5,7,5,0",
    "tempradio 910.525,62.5,7,5,-1",
    "tempradio 910.525,62.5,7,9,5",
    "tempradio 910.525,62.5,junk,5,5",
    "sensor",
    "sensor get",
    "set prv.key 00",
    "set prv.key 0000000000000000000000000000000000000000000000000000000000000000",
    "region nonsense",
    "region put",
    "region get",
    "region remove",
    "region allowf",
    "region denyf",
    "region list",
    "region list all",
    "region  save",
    "region def",
    "region def  ",
    "erase nothing",
    "stats",
    "stats-coreX",
    "signer add",
    "relay on",
    "use",
    "trial off",
    "crashed",
    "radio",
];

/// Lines that give a command which others carry out.
#[test]
fn stock_knows_the_same_commands() {
    let (mut stock, _) = both();
    let lines = [
        ("advert", "OK - Advert sent"),
        ("advertise", "OK - Advert sent"),
        ("advert.zerohop", "OK - zerohop advert sent"),
        ("advert.zerohop 1", "OK - zerohop advert sent"),
        ("advert.zerohops", "OK - Advert sent"),
        ("clock", "UTC"),
        ("clocks", "UTC"),
        ("clock sync", "ERR: clock cannot go backwards"),
        ("time 2000000000", "OK - clock set"),
        ("time junk", "(ERR: clock cannot go backwards)"),
        ("ver", "v1.19.0"),
        ("version", "v1.19.0"),
        ("board", "Simulated"),
        ("boards", "Simulated"),
        ("power", "batt:"),
        ("clear stats", "(OK - stats reset)"),
        ("clear statsX", "(OK - stats reset)"),
        ("stats-core", "battery_mv"),
        ("stats-core x", "battery_mv"),
        ("stats-radio", "noise_floor"),
        ("stats-packets", "recv"),
        ("neighbors", "-none-"),
        ("neighborsX", "-none-"),
        ("neighbor.remove 0011", "OK"),
        ("neighbor.remove ", "OK"),
        ("discover.neighbors", "OK - Discover sent"),
        ("discover.neighbors  ", "OK - Discover sent"),
        (
            "tempradio 910.525,62.5,7,5,2",
            "OK - temp params for 2 mins",
        ),
        (
            "tempradio 910.525.0,62.5.0,7.0,5.0,2.0,9",
            "OK - temp params for 2 mins",
        ),
        ("sensor get x", "null"),
        ("sensor get ", "null"),
        ("sensor set a 1", "can't find custom var"),
        ("sensor set ", "can't find custom var"),
        ("sensor list", "no custom var"),
        ("sensor listX3", "no custom var"),
        ("region put a", "OK - (flood allowed)"),
        ("region put b a", "OK - (flood allowed)"),
        ("region put c b more", "OK - (flood allowed)"),
        ("region put", "Err - ??"),
        ("region", "*^ F"),
        ("regional", "*^ F"),
        ("region ", "*^ F"),
        ("regions get b", " b (a) F"),
        ("region get b", " b (a) F"),
        ("region allowf a", "OK"),
        ("region denyf a", "OK"),
        ("region list allowed", "*,b,c"),
        ("region list denied x", "a"),
        ("region home", " home is *"),
        ("region home b", " home is now b"),
        ("region default", " default scope is <null>"),
        ("region default b", " default scope is now b"),
        ("region default ", " default scope is b"),
        ("region default <null>", " default scope is now <null>"),
        ("region save", "OK"),
        ("region remove c", "OK"),
        ("region def x y|x z", "z"),
    ];
    for (line, answer) in lines {
        let theirs = stock.line(line);
        assert!(theirs.contains(answer), "{line:?} gave {theirs:?}");
        let ours = parse(Line::new(line).command, Origin::Usb, RELAY);
        assert_eq!(
            ours.is_ok(),
            !theirs.starts_with("Err - ??"),
            "{line:?}: {ours:?}"
        );
    }
    assert!(stock.line("get acl").is_empty());
    assert_eq!(
        parse("get acl", Origin::Usb, RELAY),
        Ok(Command::AccessList)
    );
}

/// What only a whole node can answer.
#[test]
fn information_and_clock_match_stock() {
    let mut stock = Stock::boot();
    let mut ours = Whole::new(Settings::new(RULES), [None, None]);
    stock.set_battery(3987);
    stock.set_time(1_700_000_000);
    ours.give(Event::Board(BoardState {
        battery_millivolts: Some(3987),
        ..BoardState::default()
    }));
    for line in [
        "clock",
        "clocks",
        "clock sync now",
        "time",
        "time ",
        "time 0",
        "time junk",
        "time 1700000000",
        "power",
        "clear stats",
        "clear statsX",
        "1a|clear stats",
        "tempradio 910.525,62.5,7,5,2",
        "tempradio 910.525.0,62.5.0,7.0,5.0,2.0,9",
        "tempradio 149.9,62.5,7,5,2",
        "tempradio 2501,62.5,7,5,2",
        "sensor set a 1",
        "sensor set ",
        // Ends of days, months and years, and days that are not in each year.
        "time 1700006399",
        "time 1700006400",
        "time 1704067199",
        "time 1704067200",
        "time 1709251199x",
        "1a|time 1709251200",
        "time 1709251100",
        "time 1772323199",
        "time 1772323200",
        "time 1835395199",
        "time 1835395200",
        "time 1835481600",
        "time 2147483647",
        "time 2147483648",
        "time 2240610000",
    ] {
        let theirs = stock.line(line);
        let mine = match line {
            "clock sync now" => {
                assert_eq!(ours.usb(line), "ERR: no time from USB, use time");
                "ERR: clock cannot go backwards".to_owned()
            }
            _ => ours.usb(line),
        };
        assert_eq!(mine, theirs, "{line:?}");
        assert_eq!(ours.usb("clock"), stock.line("clock"), "after {line:?}");
    }

    // The values differ, but programs read the names.
    let names = |text: &str| text.replace(|c: char| c.is_ascii_digit() || c == '-', "");
    for line in ["stats-core", "stats-radio", "stats-packets", "stats-core x"] {
        let (theirs, mine) = (stock.line(line), ours.usb(line));
        assert!(theirs.starts_with('{') && !mine.contains('\n'));
        assert_eq!(names(&mine), names(&theirs), "{line}");
    }
    assert!(stock.line("ver").ends_with(')') && stock.line("ver").contains(" (Build: "));
    assert_eq!(ours.usb("ver"), "v1.19.0 (Build: 1 Jan 2027)");
    assert_eq!(ours.usb("boards"), "Test board");
}

// ---- Rights, neighbours, adverts and sensors ----

fn our_keys(n: u8) -> IdentityKeys {
    let mut private = [0x40; 64];
    private[2] = n;
    IdentityKeys::from_private(&private).unwrap()
}

fn hex(key: &PublicKey) -> String {
    key.0.iter().map(|byte| format!("{byte:02X}")).collect()
}

/// A repeater's advert, heard without a hop between.
fn advert(keys: &IdentityKeys, time: u32) -> Vec<u8> {
    const REPEATER_WITH_NAME: u8 = 0x82;
    const DIRECT_ADVERT: u8 = 4 << 2 | 2;
    let data = [&[REPEATER_WITH_NAME], &b"Near"[..]].concat();
    let message = advert_message(keys.public(), time, &data).unwrap();
    let signature = keys.sign(&[message.as_slice()]);
    let start = [DIRECT_ADVERT, 0];
    let time = time.to_le_bytes();
    [&start[..], &keys.public().0, &time, &signature.0, &data].concat()
}

/// Both with the same key, clock and frequency.
fn whole_pair() -> (Stock, Whole) {
    let mut stock = Stock::boot();
    let private: [u8; 64] = {
        let key = stock.line("get prv.key");
        std::array::from_fn(|at| u8::from_str_radix(&key[2 + 2 * at..4 + 2 * at], 16).unwrap())
    };
    let keys = IdentityKeys::from_private(&private).unwrap();
    let mut settings = Settings::new(RULES);
    settings.radio.frequency = Some(Hertz(869_618_000));
    stock.set_time(1_700_000_000);
    (stock, Whole::new(settings, [None, Some(keys)]))
}

#[test]
fn rights_match_stock() {
    let (mut stock, mut ours) = whole_pair();
    let [a, b, c] = [3, 4, 5].map(|n| hex(our_keys(n).public()));
    for line in [
        format!("setperm {a} 3"),
        format!("setperm {b} 1"),
        format!("1a|setperm {c} 2"),
        format!("setperm {b} 3"),
        format!("setperm {b} 2 and more"),
        format!("setperm {} 1", a.to_lowercase()),
        format!("setperm {} 1", &a[..8]),
        format!("setperm {} 0", &a[..8]),
        format!("setperm {} 0", &a[..8]),
        format!("setperm {a} 0"),
        format!("setperm {a}"),
        format!("setperm {a} "),
        format!("setperm {a} junk"),
        format!("setperm {a} 130"),
        format!("setperm {a} 132"),
        format!("setperm {c} 0"),
        format!("setperm {b} 4"),
        // The list has more than two parts then.
        format!("setperm {} 3", hex(our_keys(6).public())),
        format!("setperm {} 3", hex(our_keys(7).public())),
        format!("setperm {} 2", hex(our_keys(8).public())),
        format!("setperm {} 2", hex(our_keys(9).public())),
        format!("setperm {} 2", hex(our_keys(10).public())),
        "setperm  3".to_owned(),
    ] {
        assert_eq!(ours.usb(&line), stock.line(&line), "{line:?}");
        let theirs = stock.printed("get acl").replace('\r', "");
        assert!(theirs.ends_with('\n'));
        // In another order: with us, a new client takes the first free row.
        let [theirs, mine] = [theirs, ours.usb("get acl")].map(|list| {
            let mut lines: Vec<_> = list.lines().map(str::to_owned).collect();
            lines[1..].sort();
            lines
        });
        assert_eq!(mine, theirs, "after {line:?}");
    }
}

#[test]
fn neighbours_match_stock() {
    let (mut stock, mut ours) = whole_pair();
    let keys: Vec<_> = (3..17).map(our_keys).collect();
    let compare = |stock: &mut Stock, ours: &mut Whole| {
        let (theirs, mine) = (stock.line("neighbors"), ours.usb("neighbors"));
        assert_eq!(mine, theirs);
        mine
    };
    for (n, keys) in (0_u32..).zip(&keys) {
        let frame = advert(keys, 1_690_000_000 + n);
        let snr = Db(i16::try_from(n).unwrap() * 11 - 40);
        stock.hear(&frame, snr);
        ours.hear(&frame, snr);
        compare(&mut stock, &mut ours);
        for _ in 0..3 {
            stock.pass(Duration::from_secs(1));
            ours.pass(Duration::from_secs(1));
        }
    }
    let list = compare(&mut stock, &mut ours);
    assert!(
        list.lines().count() < keys.len() && list.len() > 134,
        "{list}"
    );
    let start = hex(keys[13].public());
    for line in [
        format!("neighbor.remove {start}"),
        format!("neighbor.remove {}", &hex(keys[12].public())[..4]),
        "neighbor.remove 0011223344".to_owned(),
        "neighbor.remove ".to_owned(),
    ] {
        assert_eq!(ours.usb(&line), stock.line(&line), "{line:?}");
        compare(&mut stock, &mut ours);
    }
    assert_eq!(ours.usb("neighbors"), "-none-");
}

#[test]
fn adverts_and_sensors_match_stock() {
    let (mut stock, mut ours) = whole_pair();
    for line in [
        "advert",
        "advertise",
        "advert.zerohop",
        "advert.zerohop 1",
        "advert.zerohops",
        "1a|advert",
        "neighbors",
        "neighborsX",
        "discover.neighbors",
        "discover.neighbors  ",
        "discover.neighbors now",
        "sensor get x",
        "sensor get ",
        "sensor list",
        "sensor listX3",
        "sensor list 1",
    ] {
        assert_eq!(ours.usb(line), stock.line(line), "{line:?}");
    }
}

/// The same region command to both, and then the whole table.
fn compare_regions(stock: &mut Stock, ours: &mut Node, line: &str) {
    compare_reply(stock, ours, line);
    // While a list is loaded, these would be lines of it.
    if !ours.load.is_active(ours.now) {
        for look in [
            "region",
            "region list allowed",
            "region list denied",
            "region home",
            "region default",
        ] {
            compare_reply(stock, ours, look);
        }
    }
}

fn compare_reply(stock: &mut Stock, ours: &mut Node, line: &str) {
    let (theirs, mine) = (stock.line(line), ours.usb(line));
    let warned = mine.strip_suffix(" - nodes further away may be cut off");
    let mine = warned.unwrap_or(&mine);
    // MeshCore does not tell how many lines of a load it ignored.
    let counted = mine
        .strip_suffix(" ignored")
        .and_then(|mine| mine.rsplit_once(", "));
    let mine = counted.map_or(mine, |(loaded, _)| loaded);
    let is_tree = theirs.contains('\n');
    let expected = if is_tree {
        whole_lines(&theirs, mine)
    } else {
        theirs
    };
    assert_eq!(mine, expected, "{line:?}");
}

/// Two intended differences: a long tree ends with a whole line, and after the home region was
/// removed, `*` is marked as home. MeshCore marks none, but `region home` says `*` there too.
fn whole_lines(theirs: &str, ours: &str) -> String {
    let mut lines: Vec<_> = theirs.split_inclusive('\n').map(str::to_owned).collect();
    if !theirs.ends_with('\n') {
        lines.pop();
    }
    if !theirs.contains('^') && ours.starts_with("*^") {
        lines[0].insert(1, '^');
    }
    while lines.concat().len() > MAX_COMMAND_REPLY {
        lines.pop();
    }
    lines.concat()
}

#[test]
fn region_commands_match_stock() {
    let (mut stock, mut ours) = both();
    for line in [
        "region put west",
        "region put hills west",
        "region put #peak hi",
        "region put east nowhere",
        "region put west west",
        "region put a.b",
        "region put *",
        "region put",
        "region get #pe",
        "region get west",
        "region get p",
        "region get *",
        "region get zz",
        "region denyf hills",
        "region get hills",
        "region get peak",
        "region put hills *",
        "region get hills",
        "region allowf hill",
        "region denyf *",
        "region allowf *",
        "region allowf",
        "region denyf zz",
        "region home hills",
        "region home zz",
        "region home *",
        "region home peak",
        "region default hi",
        "region default new",
        "region default a.b",
        "region default *",
        "region default <null>",
        "region default #tag",
        "region remove west",
        "region remove wes",
        "region remove hills",
        "region remove peak",
        "region remove hills",
        "region remove *",
        "region remove tag",
        "region remove",
        "region def a b c|a d,* e",
        "region def x|zz y",
        "region def |x",
        "region def x|",
        "region def ,",
        "region def a  b, c",
        "region def a.b",
        "region def",
        "region list all",
        "region save",
        "region save now",
        "region  put q",
        "region put q  a",
        "region put r a more",
        "regions get r",
        "region \u{e9}t\u{e9}",
        "region put \u{e9}t\u{e9}",
        "region put _[x]~",
        "region load",
        " a F",
        "  q",
        "  new F",
        " a",
        "b F",
        "   deep",
        "     lost",
        " Fjord",
        " \u{e9} F",
        "        eight",
        "region put z",
        "",
        "region load",
        "    ",
        "region load now",
        " again",
        " ",
    ] {
        compare_regions(&mut stock, &mut ours, line);
    }
}

#[test]
fn many_region_edits_match_stock() {
    // xorshift64
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut random = move |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % below
    };
    let names: Vec<_> = (0..40)
        .map(|n| format!("{}{n}", ["a", "ab", "#b", "longer-name-"][n % 4]))
        .collect();
    let (mut stock, mut ours) = both();
    for _ in 0..3000 {
        let mut name = || names[random(40) as usize].clone();
        let (a, b) = (name(), name());
        let line = match random(9) {
            0..=2 => format!("region put {a}"),
            // MeshCore lets a region be below itself, and then loses both.
            3 if ours.usb(&format!("region get {a}")).starts_with("Err") => {
                format!("region put {a} {b}")
            }
            3 | 4 => format!("region remove {a}"),
            5 => format!("region denyf {a}"),
            6 => format!("region allowf {}", &a[..2]),
            7 => format!("region home {a}"),
            _ => format!("region default {a}"),
        };
        compare_regions(&mut stock, &mut ours, &line);
    }
}

#[test]
fn restarting_must_be_typed_exactly() {
    for line in ["reboot", "clkreboot", "rebootX", "reboot now", "clkrebootX"] {
        let mut stock = Stock::boot();
        assert!(stock.restarts_on(line), "{line}");
        let ours = parse(line, Origin::Usb, RELAY);
        assert_eq!(ours == Ok(Command::Reboot), line == "reboot", "{line}");
    }
    let mut node = Node::new(RULES);
    for start in ["reboot", "poweroff", "shutdown", "clkreboot", "erase"] {
        for end in ["X", " ", " now", "."] {
            node.expect(&format!("{start}{end}"), Origin::Usb, "Unknown command");
        }
    }
    node.expect("clkreboot", Origin::Usb, "Error, use clock reset over USB");
    for command in ["poweroff", "shutdown"] {
        assert_eq!(parse(command, Origin::Usb, RELAY), Ok(Command::PowerOff));
    }
}
