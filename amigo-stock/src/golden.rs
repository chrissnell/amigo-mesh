//! Makes the files of `testdata/golden/`. Everything in them comes from stock's own code.
//!
//! All keys are test keys: their seeds count up from a small number, or are the SHA-256 of a row's name and
//! number.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};

use crate::functions::{CliNumber, Functions, HopLimits, KeyPair, PacketLimits, PacketSpec};
use crate::mini::World;
use crate::scenario::{self, Versions};
use crate::{Error, StockNode, Version};

/// The files' names and contents.
pub fn files(version: Version) -> Result<Vec<(String, String)>, Error> {
    let mut stock = Functions::open(version)?;
    let mut files = vec![
        ("packets.jsonl".to_owned(), packets(&stock)),
        ("functions.jsonl".to_owned(), functions(&mut stock)),
    ];
    for name in scenario::NAMES {
        let mut world = scenario::run(name, Versions::all(version), 1)?;
        files.push((format!("capture-{name}.jsonl"), capture(name, &mut world)));
    }
    Ok(files)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        write!(s, "{b:02x}").expect("writing to a string works");
        s
    })
}

/// A JSON object on one line, with its fields in the order they were added.
struct Row(String);

impl Row {
    fn new(field: &str, value: &str) -> Row {
        Row("{".into()).text(field, value)
    }

    fn raw(mut self, field: &str, json: &str) -> Row {
        let comma = if self.0.len() > 1 { "," } else { "" };
        write!(self.0, "{comma}\"{field}\":{json}").expect("writing to a string works");
        self
    }

    fn text(self, field: &str, value: &str) -> Row {
        let json = serde_json::to_string(value).expect("a string is always valid JSON");
        self.raw(field, &json)
    }

    fn hex(self, field: &str, bytes: &[u8]) -> Row {
        self.raw(field, &format!("\"{}\"", hex(bytes)))
    }

    fn hexes(self, field: &str, list: &[Vec<u8>]) -> Row {
        let list: Vec<_> = list
            .iter()
            .map(|bytes| format!("\"{}\"", hex(bytes)))
            .collect();
        self.raw(field, &format!("[{}]", list.join(",")))
    }

    fn int(self, field: &str, value: impl Into<i64>) -> Row {
        self.raw(field, &value.into().to_string())
    }

    fn opt(self, field: &str, value: Option<impl Into<i64>>) -> Row {
        match value {
            Some(value) => self.int(field, value),
            None => self.raw(field, "null"),
        }
    }

    fn flag(self, field: &str, value: bool) -> Row {
        self.raw(field, if value { "true" } else { "false" })
    }

    /// The shortest text that gives the same `f32` again.
    fn real(self, field: &str, value: f32) -> Row {
        self.raw(field, &value.to_string())
    }

    fn end(self, out: &mut String) {
        out.push_str(&self.0);
        out.push_str("}\n");
    }
}

fn counting(from: u8) -> [u8; 32] {
    std::array::from_fn(|i| from.wrapping_add(i as u8))
}

struct Keys {
    sender: KeyPair,
    peer: KeyPair,
    secret: [u8; 32],
    region: [u8; 16],
    /// A 16-byte key and 16 zeros.
    channel: [u8; 32],
    long_channel: [u8; 32],
}

fn packets(stock: &Functions) -> String {
    let (sender, peer) = (stock.key_pair(&counting(0)), stock.key_pair(&counting(32)));
    let region = stock.region_key("#test");
    let mut channel = [0; 32];
    channel[..16].copy_from_slice(&region);
    let secret = stock.shared_secret(&sender.private, &peer.public);
    let keys = Keys {
        sender,
        peer,
        secret,
        region,
        channel,
        long_channel: counting(96),
    };

    let mut out = String::new();
    let mut add = |name: &str, spec: PacketSpec<'_>| packet_row(stock, &keys, name, spec, &mut out);

    let path = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let longest = std::array::from_fn::<u8, 64, _>(|i| i as u8 + 1);
    let time = [0, 0xd2, 0x49, 0x6b, 0];
    let text = |end: &[u8]| [&time[..], end].concat();
    let (hi, zeros) = (text(b"hi"), [0; 185]);
    let advert = [
        &[0x91],
        &52_100_000i32.to_le_bytes()[..],
        &(-1_500_000i32).to_le_bytes(),
        b"Golden",
    ]
    .concat();
    let control = [0x80, 4, 1, 2, 3, 4];
    let ack = [0xef, 0xbe, 0xad, 0xde];
    const FLOOD: PacketSpec<'static> = PacketSpec {
        kind: 0,
        route: 1,
        hash_size: 1,
        path_len: 0,
        path: &[],
        sender: None,
        peer: None,
        channel: None,
        region_key: None,
        plain: &[],
        returned_path_len: 0,
        returned_path: &[],
        extra_type: 0,
        remaining: 0,
        time: 1_800_000_000,
        tag: 0,
        auth: 0,
        flags: 0,
        random: 64,
    };
    let direct = PacketSpec {
        route: 2,
        path_len: 2,
        path: &path,
        ..FLOOD
    };

    // Each type once in its usual form.
    for (kind, name) in [(0, "request"), (1, "response"), (2, "text")] {
        add(
            name,
            PacketSpec {
                kind,
                plain: &hi,
                ..FLOOD
            },
        );
        add(
            &format!("{name}, direct"),
            PacketSpec {
                kind,
                plain: &hi,
                ..direct
            },
        );
    }
    add(
        "ack",
        PacketSpec {
            kind: 3,
            plain: &ack,
            ..direct
        },
    );
    add(
        "ack, with attempt and random byte",
        PacketSpec {
            kind: 3,
            plain: &[1, 2, 3, 4, 1, 0x5a],
            ..direct
        },
    );
    add(
        "ack, flood",
        PacketSpec {
            kind: 3,
            plain: &ack,
            ..FLOOD
        },
    );
    add(
        "advert",
        PacketSpec {
            kind: 4,
            plain: &advert,
            ..FLOOD
        },
    );
    add(
        "advert, zero hops",
        PacketSpec {
            kind: 4,
            plain: &advert,
            path_len: 0,
            ..direct
        },
    );
    add("advert, no app data", PacketSpec { kind: 4, ..FLOOD });
    add(
        "channel text",
        PacketSpec {
            kind: 5,
            plain: &hi,
            ..FLOOD
        },
    );
    add(
        "channel text, 32-byte key",
        PacketSpec {
            kind: 5,
            channel: Some(&keys.long_channel),
            plain: &hi,
            ..FLOOD
        },
    );
    add(
        "channel data",
        PacketSpec {
            kind: 6,
            plain: &hi,
            ..FLOOD
        },
    );
    add(
        "anonymous request",
        PacketSpec {
            kind: 7,
            plain: &hi,
            ..FLOOD
        },
    );
    let returned = PacketSpec {
        kind: 8,
        returned_path_len: 2,
        returned_path: &path,
        ..FLOOD
    };
    add(
        "path with ack",
        PacketSpec {
            extra_type: 3,
            plain: &ack,
            ..returned
        },
    );
    add(
        "path with response",
        PacketSpec {
            extra_type: 1,
            plain: &hi,
            ..returned
        },
    );
    add("path alone", returned);
    add(
        "path alone, direct",
        PacketSpec {
            route: 2,
            path_len: 2,
            path: &path,
            ..returned
        },
    );
    add(
        "path alone, two-byte hops",
        PacketSpec {
            returned_path_len: 0x42,
            ..returned
        },
    );
    add(
        "path alone, three-byte hops",
        PacketSpec {
            returned_path_len: 0x82,
            ..returned
        },
    );
    add(
        "path of no hops",
        PacketSpec {
            returned_path_len: 0,
            ..returned
        },
    );
    let trace = PacketSpec {
        kind: 9,
        tag: 1,
        auth: 2,
        ..direct
    };
    add("trace", trace);
    add(
        "trace, two-byte hops",
        PacketSpec {
            flags: 1,
            path_len: 4,
            ..trace
        },
    );
    add(
        "trace, four-byte hops",
        PacketSpec {
            flags: 2,
            path_len: 8,
            ..trace
        },
    );
    add(
        "multipart ack",
        PacketSpec {
            kind: 10,
            plain: &ack,
            remaining: 1,
            ..direct
        },
    );
    add(
        "control",
        PacketSpec {
            kind: 11,
            plain: &control,
            path_len: 0,
            ..direct
        },
    );
    add(
        "raw",
        PacketSpec {
            kind: 15,
            plain: &path[..4],
            ..direct
        },
    );

    // Routes and path hashes.
    for hash_size in 1..=3 {
        add(
            &format!("flood, {hash_size} bytes for each hop"),
            PacketSpec {
                kind: 2,
                hash_size,
                plain: &hi,
                ..FLOOD
            },
        );
        add(
            &format!("direct, {hash_size} bytes for each hop"),
            PacketSpec {
                kind: 2,
                path_len: (hash_size - 1) << 6 | 2,
                plain: &hi,
                ..direct
            },
        );
        add(
            &format!("flood in a region, {hash_size} bytes for each hop"),
            PacketSpec {
                kind: 2,
                route: 0,
                hash_size,
                region_key: Some(&keys.region),
                plain: &hi,
                ..FLOOD
            },
        );
    }
    for (kind, name, plain) in [
        (4, "advert", &advert[..]),
        (5, "channel text", &hi),
        (11, "control", &control),
    ] {
        let name = format!("{name}, zero hops in a region");
        add(
            &name,
            PacketSpec {
                kind,
                route: 3,
                region_key: Some(&keys.region),
                plain,
                ..FLOOD
            },
        );
    }
    for (path_len, name) in [
        (63, "63 one-byte hops"),
        (0x60, "32 two-byte hops"),
        (0x95, "21 three-byte hops"),
    ] {
        add(
            &format!("longest path, {name}"),
            PacketSpec {
                kind: 2,
                path_len,
                path: &longest,
                plain: &hi,
                ..direct
            },
        );
    }

    add(
        "largest frame, raw",
        PacketSpec {
            kind: 15,
            path_len: 0x60,
            path: &longest,
            plain: &zeros[..184],
            ..direct
        },
    );

    // The largest size that stock accepts, and the first that it refuses.
    for (kind, name, max) in [
        (0, "request", 167),
        (1, "response", 167),
        (2, "text", 167),
        (4, "advert", 32),
        (5, "channel text", 168),
        (6, "channel data", 168),
        (7, "anonymous request", 136),
        (8, "path", 159),
        (11, "control", 184),
        (15, "raw", 184),
    ] {
        let base = if kind == 8 {
            PacketSpec {
                extra_type: 1,
                ..returned
            }
        } else {
            PacketSpec { kind, ..FLOOD }
        };
        add(
            &format!("{name}, largest"),
            PacketSpec {
                plain: &zeros[..max],
                ..base
            },
        );
        add(
            &format!("{name}, too long"),
            PacketSpec {
                plain: &zeros[..max + 1],
                ..base
            },
        );
    }
    add("trace as a flood", PacketSpec { route: 1, ..trace });
    out
}

fn packet_row<'a>(
    stock: &Functions,
    keys: &'a Keys,
    name: &str,
    mut spec: PacketSpec<'a>,
    out: &mut String,
) {
    let kind = spec.kind;
    let mut row = Row::new("name", name)
        .int("type", kind)
        .int("route", spec.route);
    row = if spec.route < 2 {
        row.int("hash_size", spec.hash_size)
    } else {
        let (count, size) = if kind == 9 {
            (spec.path_len, 1)
        } else {
            (spec.path_len & 63, (spec.path_len >> 6) + 1)
        };
        row.int("path_len", spec.path_len)
            .hex("path", &spec.path[..usize::from(count) * usize::from(size)])
    };
    if let Some(key) = spec.region_key {
        row = row.hex("region_key", key);
    }
    if matches!(kind, 0..=2 | 4 | 7 | 8) {
        spec.sender = Some(&keys.sender.private);
        row = row
            .hex("sender_private", &keys.sender.private)
            .hex("sender_public", &keys.sender.public);
    }
    if matches!(kind, 0..=2 | 7 | 8) {
        spec.peer = Some(&keys.peer.public);
        row = row
            .hex("receiver_private", &keys.peer.private)
            .hex("receiver_public", &keys.peer.public);
        row = row.hex("shared_secret", &keys.secret);
    }
    if matches!(kind, 5 | 6) {
        let key = *spec.channel.get_or_insert(&keys.channel);
        row = row
            .hex("channel_key", key)
            .int("channel_hash", stock.channel_hash(key));
    }
    if kind == 4 {
        row = row.int("time", spec.time);
    }
    if kind == 8 {
        let bytes = usize::from(spec.returned_path_len & 63)
            * usize::from((spec.returned_path_len >> 6) + 1);
        row = row
            .int("returned_path_len", spec.returned_path_len)
            .hex("returned_path", &spec.returned_path[..bytes]);
        row = if spec.plain.is_empty() {
            row.hex(
                "random",
                &std::array::from_fn::<u8, 4, _>(|i| spec.random + i as u8),
            )
        } else {
            row.int("extra_type", spec.extra_type)
        };
    }
    if kind == 9 {
        row = row
            .int("tag", spec.tag)
            .int("auth", spec.auth)
            .int("flags", spec.flags);
    }
    if kind == 10 {
        row = row.int("remaining", spec.remaining);
    }
    row = row.hex("plain", spec.plain);
    match stock.packet(&spec) {
        Some(wire) => row.hex("wire", &wire).end(out),
        None => row.raw("wire", "null").end(out),
    }
}

/// Bytes that look random and never change.
fn noise(name: &str, n: u32, len: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    for block in 0u32.. {
        if bytes.len() >= len {
            break;
        }
        let mut hash = Sha256::new();
        hash.update(name);
        hash.update(n.to_le_bytes());
        hash.update(block.to_le_bytes());
        bytes.extend_from_slice(&hash.finalize());
    }
    bytes.truncate(len);
    bytes
}

fn noise_array<const N: usize>(name: &str, n: u32) -> [u8; N] {
    noise(name, n, N).try_into().expect("the length asked for")
}

/// Cases for each cryptographic function.
const CASES: u32 = 200;

fn functions(stock: &mut Functions) -> String {
    let mut out = String::new();
    crypto(stock, &mut out);
    regions(stock, &mut out);
    policy(stock, &mut out);
    radio(stock, &mut out);
    numbers(stock, &mut out);
    out
}

fn crypto(stock: &Functions, out: &mut String) {
    for n in 0..CASES {
        let key = |role: &str| stock.key_pair(&noise_array(role, n));
        let (a, b) = (key("a"), key("b"));
        let secret = stock.shared_secret(&a.private, &b.public);

        let data = noise("sha256", n, n as usize);
        let (first, second) = data.split_at(n as usize / 3);
        let hash: [u8; 32] = stock.sha256(first, second);
        Row::new("fn", "sha256")
            .hex("first", first)
            .hex("second", second)
            .hex("hash", &hash)
            .end(out);

        let payload = noise("payload", n, (n as usize * 37) % 185);
        let (header, path_len) = (((n % 16) as u8) << 2 | 1, (n % 64) as u8);
        Row::new("fn", "packet_hash")
            .int("header", header)
            .int("path_len", path_len)
            .hex("payload", &payload)
            .hex("hash", &stock.packet_hash(header, path_len, &payload))
            .end(out);

        Row::new("fn", "key_pair")
            .hex("seed", &noise("a", n, 32))
            .hex("private", &a.private)
            .hex("public", &a.public)
            .end(out);

        // Every other key is broken in the bits that a key must have set or clear.
        let mut private = a.private;
        match n % 6 {
            1 => private[0] |= 1,
            3 => private[31] |= 0x80,
            5 => private[31] &= !0x40,
            _ => {}
        }
        Row::new("fn", "key_valid")
            .hex("private", &private)
            .flag("valid", stock.key_valid(&private))
            .end(out);

        Row::new("fn", "shared_secret")
            .hex("private", &a.private)
            .hex("other_public", &b.public)
            .hex("secret", &secret)
            .end(out);

        let plain = noise("plain", n, n as usize % 169);
        let sealed = stock.seal(&secret, &plain);
        Row::new("fn", "seal")
            .hex("secret", &secret)
            .hex("plain", &plain)
            .hex("sealed", &sealed)
            .end(out);

        let mut received = sealed;
        if n % 2 == 1 {
            let at = n as usize * 7 % received.len();
            received[at] ^= 1 << (n % 8);
        }
        let row = Row::new("fn", "open")
            .hex("secret", &secret)
            .hex("sealed", &received);
        match stock.open_sealed(&secret, &received) {
            Some(plain) => row.hex("plain", &plain).end(out),
            None => row.raw("plain", "null").end(out),
        }

        let message = noise("message", n, n as usize);
        let mut signature = stock.sign(&a.private, &message);
        Row::new("fn", "sign")
            .hex("private", &a.private)
            .hex("message", &message)
            .hex("signature", &signature)
            .end(out);
        if n % 2 == 1 {
            signature[n as usize * 5 % 64] ^= 1 << (n % 8);
        }
        Row::new("fn", "verify")
            .hex("public", &a.public)
            .hex("message", &message)
            .hex("signature", &signature)
            .flag("valid", stock.verify(&a.public, &message, &signature))
            .end(out);

        let mut channel: [u8; 32] = noise_array("channel", n);
        if n % 2 == 0 {
            channel[16..].fill(0);
        }
        Row::new("fn", "channel_hash")
            .hex("key", &channel)
            .int("hash", stock.channel_hash(&channel))
            .end(out);

        let time = 1_800_000_000 + n * 1000;
        let attempt = (n % 6) as u8;
        let text: String = noise("text", n, 1 + n as usize * 3 % 150)
            .iter()
            .map(|b| char::from(b % 95 + 32))
            .collect();
        let expected = stock.expected_ack(&a.private, &b.public, time, attempt, &text);
        let row = Row::new("fn", "expected_ack")
            .hex("sender_private", &a.private)
            .hex("receiver_public", &b.public)
            .int("time", time)
            .int("attempt", attempt)
            .text("text", &text);
        match expected {
            Some(ack) => row.hex("ack", &ack).end(out),
            None => row.raw("ack", "null").end(out),
        }

        let mut data = [&time.to_le_bytes(), &[attempt & 3][..], text.as_bytes()].concat();
        if attempt > 3 {
            data.extend([0, attempt]);
        }
        Row::new("fn", "text_ack")
            .hex("receiver_private", &b.private)
            .hex("sender_public", &a.public)
            .hex("data", &data)
            .hex("ack", &stock.text_ack(&b.private, &a.public, &data))
            .end(out);

        let name = format!("#{}", hex(&noise("region", n, 1 + n as usize % 15)));
        let key = stock.region_key(&name);
        Row::new("fn", "region_key")
            .text("name", &name)
            .hex("key", &key)
            .end(out);
        let kind = (n % 16) as u8;
        Row::new("fn", "transport_code")
            .hex("key", &key)
            .int("type", kind)
            .hex("payload", &payload)
            .int("code", stock.transport_code(&key, kind, &payload))
            .end(out);
    }
}

fn regions(stock: &mut Functions, out: &mut String) {
    fn table(stock: &Functions, out: &mut String) {
        Row::new("fn", "region_table")
            .text("text", &stock.region_export(1024))
            .end(out);
    }

    // The rows are steps on one table, in this order.
    Row::new("fn", "region_reset").end(out);
    stock.region_reset();
    for (name, parent) in [
        ("eu", 0),
        ("uk", 1),
        ("#de", 1),
        ("london", 2),
        ("us", 0),
        ("uk", 0),
        ("no parent", 99),
        ("nowhere", 99),
        ("bad name", 0),
        ("", 0),
        ("a.b", 0),
        ("under_score-1", 0),
    ] {
        let id = stock.region_put(name, parent);
        Row::new("fn", "region_put")
            .text("name", name)
            .int("parent", parent)
            .opt("id", id)
            .end(out);
    }
    table(stock, out);
    for name in [
        "eu", "#eu", "EU", "uk", "de", "#de", "*", "lon", "london", "x",
    ] {
        Row::new("fn", "region_find")
            .text("name", name)
            .opt("id", stock.region_find(name))
            .end(out);
        let id = stock.region_find_prefix(name);
        Row::new("fn", "region_find_prefix")
            .text("prefix", name)
            .opt("id", id)
            .end(out);
    }
    for (id, flags) in [(1, 0), (2, 0), (3, 1), (4, 0), (0, 1), (99, 0)] {
        let ok = stock.region_set_flags(id, flags);
        Row::new("fn", "region_set_flags")
            .int("id", id)
            .int("flags", flags)
            .flag("ok", ok)
            .end(out);
    }
    Row::new("fn", "region_set_home")
        .int("id", 4)
        .flag("ok", stock.region_set_home(4))
        .end(out);
    Row::new("fn", "region_home")
        .opt("id", stock.region_home())
        .end(out);
    Row::new("fn", "region_set_default")
        .int("id", 1)
        .flag("ok", stock.region_set_default(1))
        .end(out);
    Row::new("fn", "region_default")
        .opt("id", stock.region_default())
        .end(out);
    table(stock, out);
    for (deny_mask, invert) in [(1, false), (1, true), (0, false)] {
        for max in [160, 12] {
            Row::new("fn", "region_names")
                .int("max", max)
                .int("deny_mask", deny_mask)
                .flag("invert", invert)
                .text(
                    "names",
                    &stock.region_names(max as usize, deny_mask, invert),
                )
                .end(out);
        }
    }
    for (n, name) in ["#eu", "#uk", "#de", "#london", "#us", "#other"]
        .into_iter()
        .enumerate()
    {
        let payload = noise("match", n as u32, 20 + n);
        let code = stock.transport_code(&stock.region_key(name), 2, &payload);
        for (code, kind) in [(code, 2), (code, 5), (0, 2)] {
            Row::new("fn", "region_match")
                .int("code", code)
                .int("type", kind)
                .hex("payload", &payload)
                .int("deny_mask", 1)
                .opt("id", stock.region_match(code, kind, &payload, 1))
                .end(out);
        }
    }
    // A region with regions under it stays.
    for id in [1, 4, 2, 99] {
        Row::new("fn", "region_remove")
            .int("id", id)
            .flag("ok", stock.region_remove(id))
            .end(out);
    }
    table(stock, out);
}

fn policy(stock: &Functions, out: &mut String) {
    let limits = HopLimits {
        all: 8,
        unscoped: 4,
        adverts: 2,
    };
    for kind in [2, 4] {
        for (route, code) in [(0, 0x1234), (0, 0), (1, 0)] {
            for path_len in [0, 1, 2, 3, 4, 7, 8, 63, 0x41, 0x42, 0x44, 0x48, 0x82, 0x88] {
                let header = kind << 2 | route;
                Row::new("fn", "hop_limit_exceeded")
                    .int("header", header)
                    .int("path_len", path_len)
                    .int("code", code)
                    .int("max", limits.all)
                    .int("max_unscoped", limits.unscoped)
                    .int("max_advert", limits.adverts)
                    .flag(
                        "exceeded",
                        stock.hop_limit_exceeded(header, path_len, code, limits),
                    )
                    .end(out);
            }
        }
    }
    for n in 0..8 {
        let [a, b, c] = [n & 1 != 0, n & 2 != 0, n & 4 != 0];
        Row::new("fn", "reply_route")
            .flag("by_flood", a)
            .flag("supplied_path", b)
            .flag("out_path", c)
            .text("route", &format!("{:?}", stock.reply_route(a, b, c)))
            .end(out);
        Row::new("fn", "reply_scope")
            .flag("request_known", a)
            .flag("request_unscoped_flood", b)
            .flag("default_known", c)
            .text("scope", &format!("{:?}", stock.reply_scope(a, b, c)))
            .end(out);
    }
}

fn radio(stock: &mut Functions, out: &mut String) {
    for (bw, sf, cr) in [
        (62.5, 7, 5),
        (62.5, 8, 8),
        (62.5, 12, 8),
        (125.0, 9, 6),
        (250.0, 10, 5),
        (250.0, 11, 5),
    ] {
        let preamble = if sf <= 8 { 32 } else { 16 };
        let settings = |name: &str| {
            Row::new("fn", name)
                .real("bw_khz", bw)
                .int("sf", sf)
                .int("cr", cr)
        };
        for len in [0, 1, 2, 20, 23, 50, 100, 184, 254, 255] {
            settings("time_on_air")
                .int("preamble", preamble)
                .int("len", len)
                .int(
                    "us",
                    stock.time_on_air_us(bw, sf, cr, preamble, len as usize),
                )
                .end(out);
        }
        let limits = stock.packet_limits(bw, sf, cr);
        settings("packet_limits")
            .int("preamble_ms", limits.preamble_ms)
            .int("payload_ms", limits.payload_ms)
            .end(out);

        stock.set_radio(bw, sf, cr);
        for snr in [-20.0, -12.5, -7.25, -2.0, 0.0, 6.0, 10.0, 12.0] {
            for len in [10, 60, 255] {
                settings("packet_score")
                    .real("snr_db", snr)
                    .int("len", len)
                    .real("score", stock.packet_score(snr, len as usize))
                    .end(out);
            }
        }
        for (direct, factor) in [
            (false, 0.5),
            (false, 0.0),
            (false, 1.3),
            (true, 0.3),
            (true, 0.2),
        ] {
            for (path_len, payload_len) in [(0, 20), (3, 100), (0x43, 100), (0x85, 184)] {
                settings("relay_delay_max")
                    .flag("direct", direct)
                    .real("factor", factor)
                    .int("path_len", path_len)
                    .int("payload_len", payload_len)
                    .int(
                        "ms",
                        stock.relay_delay_max(direct, factor, path_len, payload_len as usize),
                    )
                    .end(out);
            }
        }
    }
    for base in [0.0, 1.0, 2.0, 10.0, 20.0] {
        for score in [0.0, 0.1, 0.35, 0.5, 0.85, 1.0] {
            for airtime in [100, 750, 4000] {
                Row::new("fn", "rx_delay")
                    .real("base", base)
                    .real("score", score)
                    .int("airtime_ms", airtime)
                    .int("ms", stock.rx_delay(base, score, airtime))
                    .end(out);
            }
        }
    }

    Row::new("fn", "noise_reset").end(out);
    stock.noise_reset();
    for n in 0..300u32 {
        // Quiet, with a burst of strong signals now and then, and a louder place from the 150th on.
        let quiet = if n < 150 { -118.0 } else { -104.0 };
        let level = quiet + f32::from(noise("level", n, 1)[0] % 16) * 0.5;
        let (rssi, restart) = (if n % 17 == 0 { -60.0 } else { level }, n % 70 == 0);
        let floor = stock.noise_sample(rssi, restart);
        Row::new("fn", "noise_sample")
            .real("rssi_dbm", rssi)
            .flag("restart", restart)
            .int("floor", floor)
            .end(out);
    }

    // Interrupt flags: 4 preamble, 0x10 header, 0x20 header error, 2 receive done, 0x40 checksum error.
    let limits = PacketLimits {
        preamble_ms: 100,
        payload_ms: 1000,
    };
    let runs: [&[(u32, u16)]; 6] = [
        &[
            (0, 0),
            (10, 4),
            (50, 4),
            (109, 4),
            (110, 4),
            (111, 4),
            (112, 0),
            (120, 4),
        ],
        &[
            (10, 4),
            (30, 0x14),
            (500, 0x14),
            (1029, 0x14),
            (1030, 0x14),
            (1031, 0x14),
            (1040, 0),
        ],
        &[(10, 0x10), (1009, 0x10), (1011, 0x10), (1012, 0)],
        &[(10, 4), (60, 4), (70, 0), (80, 4), (170, 4), (181, 4)],
        &[(10, 0x34), (20, 0x24), (30, 0x20), (200, 0x24)],
        &[(u32::MAX - 20, 4), (u32::MAX, 4), (78, 4), (80, 4), (90, 4)],
    ];
    for run in runs {
        stock.activity_start(limits);
        Row::new("fn", "activity_start")
            .int("preamble_ms", limits.preamble_ms)
            .int("payload_ms", limits.payload_ms)
            .end(out);
        for &(now, flags) in run {
            let (receiving, cleared) = stock.activity(now, flags);
            Row::new("fn", "activity")
                .int("now_ms", now)
                .int("irq_flags", flags)
                .flag("receiving", receiving)
                .int("cleared", cleared)
                .end(out);
        }
    }

    Row::new("fn", "chip_start")
        .hexes("commands", &stock.chip_start_commands())
        .end(out);
    for (freq, bw, sf, cr) in [
        (869.618, 62.5, 8, 8),
        (910.525, 62.5, 7, 5),
        (915.0, 250.0, 10, 5),
        (433.65, 125.0, 12, 8),
    ] {
        Row::new("fn", "chip_params")
            .real("freq_mhz", freq)
            .real("bw_khz", bw)
            .int("sf", sf)
            .int("cr", cr)
            .hexes("commands", &stock.chip_params_commands(freq, bw, sf, cr))
            .end(out);
    }
}

fn numbers(stock: &Functions, out: &mut String) {
    let one: &[(u8, &[f64])] = &[
        (0, &[0.0, 1.0]),
        (1, &[0.0, 1.0]),
        (2, &[0.0, 1.23, -1.23, 327.67]),
        (3, &[0.0, 1.23, -1.23]),
        (100, &[0.0, 7.0, 4_000_000.0]),
        (101, &[0.0, 500.0, 65535.0]),
        (102, &[0.0, 1.0]),
        (103, &[0.0, 21.5, -21.5, 0.05, 85.0]),
        (104, &[0.0, 0.4, 0.5, 55.5, 100.0]),
        (115, &[0.0, 1013.25, 850.04]),
        (116, &[0.0, 3.3, 4.0, 4.1, 4.2, 4.217, 12.6]),
        (117, &[0.0, 0.5, -0.5, 1.234, 32.767]),
        (118, &[0.0, 50.0, 868_000_000.0]),
        (120, &[0.0, 50.0, 100.0]),
        (121, &[0.0, 123.4, -12.6]),
        (125, &[0.0, 415.0]),
        (128, &[0.0, 12.7, 2500.0]),
        (130, &[0.0, 1.234]),
        (131, &[0.0, 1.234]),
        (132, &[0.0, 359.0]),
        (133, &[1_800_000_000.0]),
        (142, &[0.0, 1.0]),
    ];
    let three: &[(u8, [f64; 3])] = &[
        (113, [1.0, -1.0, 0.123]),
        (134, [1.5, -1.5, 100.25]),
        (135, [1.0, 128.0, 255.0]),
        (136, [51.5074, -0.1278, 35.0]),
        (136, [-33.8688, 151.2093, -5.5]),
        (136, [0.0, 0.0, 0.0]),
    ];
    let one = one
        .iter()
        .flat_map(|&(kind, values)| values.iter().map(move |&v| (kind, [v, 0.0, 0.0])));
    for (kind, value) in one.chain(three.iter().copied()) {
        let bytes = stock
            .telemetry(1, kind, value)
            .expect("a type that CayenneLPP knows");
        let shown: Vec<_> = value.iter().map(f64::to_string).collect();
        Row::new("fn", "telemetry")
            .int("channel", 1)
            .int("type", kind)
            .raw("value", &format!("[{}]", shown.join(",")))
            .hex("bytes", &bytes)
            .end(out);
    }

    for (name, how) in [
        ("strtof", CliNumber::Strtof),
        ("atof", CliNumber::Atof),
        ("atoi", CliNumber::Atoi),
        ("digits", CliNumber::Digits),
        ("hex", CliNumber::Hex),
    ] {
        for text in [
            "", "0", "7", "42", "-42", "+5", " 12", "12 ", "12abc", "abc", "0x1F", "1F", "ff",
            "869.618", "62.5", "-7.25", ".5", "5.", "1e3", "1e", "1,5", "00012", "65535", "0.1",
            "--1",
        ] {
            Row::new("fn", "parse_number")
                .text("how", name)
                .text("text", text)
                .raw("value", &stock.parse_number(how, text).to_string())
                .end(out);
        }
    }
    for v in [
        0.0f32, 1.0, -1.0, 0.5, 62.5, 869.618, 910.525, 0.1, 0.05, -0.05, 1.999_9, 12.345_678,
        -273.15, 100.0, 1234.5, 0.000_01, 99999.99,
    ] {
        Row::new("fn", "format_number")
            .real("value", v)
            .text("text", &stock.format_number(v))
            .end(out);
        let text = stock.format_number_3(v).expect("all of these fit");
        Row::new("fn", "format_number_3")
            .real("value", v)
            .text("text", &text)
            .end(out);
    }
}

/// The private key in a node's flash.
fn private_key(node: &StockNode) -> Vec<u8> {
    let public = node.public_key();
    let files = node.files();
    let id = files
        .values()
        .find(|bytes| bytes.len() >= 96 && bytes[..32] == public);
    id.map(|bytes| bytes[32..96].to_vec())
        .expect("a node saves its identity")
}

fn capture(name: &str, world: &mut World) -> String {
    let mut out = String::new();
    for i in 0..world.len() {
        let node_name = world.name(i).to_owned();
        let node = world.stock(i);
        Row::new("scenario", name)
            .int("node", i as u32)
            .text("name", &node_name)
            .text("program", node.lib().program().name())
            .hex("public", &node.public_key())
            .hex("private", &private_key(node))
            .end(&mut out);
    }
    for sent in &world.sent {
        let radio = sent.radio;
        Row("{".into())
            .raw("ms", &sent.at_ms.to_string())
            .int("node", sent.node as u32)
            .real("freq_mhz", radio.freq_mhz)
            .real("bw_khz", radio.bw_khz)
            .int("sf", radio.sf)
            .int("cr", radio.cr)
            .int("preamble", radio.preamble)
            .int("power_dbm", radio.power_dbm)
            .hex("frame", &sent.frame)
            .end(&mut out);
    }
    out
}
