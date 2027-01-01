use std::collections::{BTreeMap, BTreeSet};

use amigo_stock::{CliNumber, Functions, Version, golden};
use serde_json::Value;
use sha2::{Digest, Sha256};

fn kept(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .with_file_name("testdata/golden")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn rows(name: &str) -> Vec<Value> {
    kept(name)
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is JSON"))
        .collect()
}

fn functions(version: Version) -> Functions {
    Functions::open(version).unwrap()
}

#[test]
fn kept_files_are_what_stock_gives() {
    for (name, text) in golden::files(Version::Current).unwrap() {
        for (n, (kept, new)) in kept(&name).lines().zip(text.lines()).enumerate() {
            assert_eq!(kept, new, "{name}, line {}", n + 1);
        }
        assert!(kept(&name) == text, "{name} has another length");
    }
}

#[test]
fn both_versions_make_the_same_packets() {
    let files = golden::files(Version::Previous).unwrap();
    let (_, packets) = files
        .iter()
        .find(|(name, _)| name == "packets.jsonl")
        .unwrap();
    assert_eq!(*packets, kept("packets.jsonl"));
}

/// A flood with region code 0 is one without a region. v1.19.0 treats it so in two places: the wildcard's
/// deny flag counts for it, and so does the limit on floods without a region.
#[test]
fn versions_differ_only_for_region_code_0() {
    let files = golden::files(Version::Previous).unwrap();
    let (_, previous) = files
        .iter()
        .find(|(name, _)| name == "functions.jsonl")
        .unwrap();
    let current = kept("functions.jsonl");
    assert_eq!(previous.lines().count(), current.lines().count());
    let mut differ = BTreeMap::new();
    let differing = previous
        .lines()
        .zip(current.lines())
        .filter(|(old, new)| old != new);
    for (_, new) in differing {
        assert!(new.contains(r#""code":0,"#), "{new}");
        let row: Value = serde_json::from_str(new).unwrap();
        *differ
            .entry(row["fn"].as_str().unwrap().to_owned())
            .or_insert(0) += 1;
    }
    assert_eq!(
        differ,
        BTreeMap::from([("hop_limit_exceeded".into(), 3), ("region_match".into(), 6)])
    );
}

#[test]
fn packets_cover_every_type_route_and_limit() {
    let made: Vec<_> = rows("packets.jsonl")
        .into_iter()
        .filter(|row| row["wire"].is_string())
        .collect();
    let set = |field: &str| {
        made.iter()
            .filter_map(|row| row[field].as_u64())
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(set("type"), (0..=11).chain([15]).collect());
    assert_eq!(set("route"), (0..=3).collect());
    assert_eq!(set("hash_size"), (1..=3).collect());
    let largest = rows("packets.jsonl")
        .iter()
        .filter(|row| row["wire"].is_null())
        .count();
    assert!(largest >= 10);
}

#[test]
fn enough_cases_for_each_cryptographic_function() {
    let mut counts = BTreeMap::new();
    for row in rows("functions.jsonl") {
        *counts
            .entry(row["fn"].as_str().unwrap().to_owned())
            .or_insert(0) += 1;
    }
    for name in [
        "sha256",
        "packet_hash",
        "key_pair",
        "key_valid",
        "shared_secret",
        "seal",
        "open",
        "sign",
        "verify",
        "channel_hash",
        "expected_ack",
        "text_ack",
        "region_key",
        "transport_code",
    ] {
        assert!(counts[name] >= 200, "{name}: {}", counts[name]);
    }
}

fn unhex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

/// Values that do not come from stock, to show that the library calls what it says.
#[test]
fn functions_agree_with_other_sources() {
    for version in Version::ALL {
        let mut stock = functions(version);
        let hash: [u8; 32] = stock.sha256(b"ab", b"c");
        assert_eq!(hash[..], Sha256::digest(b"abc")[..]);
        assert_eq!(
            stock.region_key("#test")[..],
            Sha256::digest(b"#test")[..16]
        );

        // RFC 8032, section 7.1, test 2.
        let seed = unhex("4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb");
        let public = unhex("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c");
        let signature = unhex(concat!(
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da",
            "085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00"
        ));
        let pair = stock.key_pair(&seed.try_into().unwrap());
        assert_eq!(pair.public[..], public);
        assert_eq!(stock.public_key(&pair.private), pair.public);
        assert_eq!(stock.sign(&pair.private, &[0x72])[..], signature);
        assert!(stock.verify(&pair.public, &[0x72], &signature.try_into().unwrap()));

        // From Semtech's formula in floating point.
        for (bw, sf, cr, preamble, len, us) in [
            (62.5, 7, 5, 32, 20, 162_304),
            (62.5, 7, 5, 32, 100, 397_824),
            (62.5, 7, 5, 32, 255, 848_384),
            (62.5, 8, 5, 32, 20, 304_128),
            (62.5, 8, 5, 32, 100, 713_728),
            (62.5, 8, 5, 32, 255, 1_512_448),
            (250.0, 10, 5, 16, 20, 218_112),
            (250.0, 10, 5, 16, 100, 545_792),
            (250.0, 10, 5, 16, 255, 1_180_672),
            (125.0, 12, 8, 16, 20, 1_974_272),
            (125.0, 12, 8, 16, 100, 6_168_576),
            (125.0, 12, 8, 16, 255, 14_295_040),
        ] {
            assert_eq!(
                stock.time_on_air_us(bw, sf, cr, preamble, len),
                us,
                "SF{sf} {bw} kHz, {len} bytes"
            );
        }

        // CayenneLPP: humidity is one byte in steps of 0.5 %.
        assert_eq!(
            stock.telemetry(1, 104, [55.5, 0.0, 0.0]).unwrap(),
            [1, 104, 111]
        );
        assert_eq!(stock.telemetry(1, 99, [0.0; 3]), None);
        assert_eq!(stock.parse_number(CliNumber::Hex, "1F"), 31.0);
        assert_eq!(stock.format_number(62.5), "62.5");
        assert!(!stock.chip_start_commands().is_empty());

        stock.region_reset();
        assert_eq!(stock.region_put("eu", 0), Some(1));
        assert_eq!(stock.region_find("eu"), Some(1));
        assert_eq!(stock.region_put_with_id("uk", 1, 9), Some(9));
    }
}
