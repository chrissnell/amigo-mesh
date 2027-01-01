//! Regions, compared with the region table of MeshCore.

use amigo_core::event::{RegionEdit, RegionError, StoredRegion};
use amigo_core::region::{OldDefault, Regions, RegionsMut, code, key, reply_region};
use amigo_core::settings::{Trial, TrialPhase};
use amigo_core::{RegionChoice, RegionId, RegionMeta, RegionRow};
use amigo_proto::{PayloadType, RegionKey, Route, TransportCode};
use amigo_stock::{Functions, ReplyScope, Version};
use hmac::{Hmac, KeyInit, Mac};
use proptest::prelude::*;
use sha2::Sha256;

const SIZE: usize = 32;
const TOP: RegionId = RegionId::WILDCARD;
const DENY: u8 = 1;

struct Table<const N: usize = SIZE> {
    rows: [Option<RegionRow>; N],
    meta: RegionMeta,
}

impl<const N: usize> Table<N> {
    fn new() -> Self {
        Self {
            rows: [const { None }; N],
            meta: RegionMeta::EMPTY,
        }
    }

    fn edit(&mut self) -> RegionsMut<'_> {
        RegionsMut::new(&mut self.rows, &mut self.meta)
    }

    fn read(&self) -> Regions<'_> {
        Regions::new(&self.rows, &self.meta)
    }

    /// Allowed, as by command.
    fn add(&mut self, name: &str, parent: RegionId) -> RegionId {
        self.edit().apply(RegionEdit::Put { name, parent }).unwrap();
        self.read().find(name).unwrap()
    }

    fn names(&self) -> Vec<&str> {
        self.read().iter().map(|row| row.name.as_str()).collect()
    }

    fn stored(&self) -> Vec<StoredRegion<'_>> {
        let rows = self.read().iter();
        rows.map(|row| StoredRegion {
            id: row.id,
            parent: row.parent,
            name: row.name.as_str(),
            allow_floods: row.allow_floods,
        })
        .collect()
    }

    /// The edit must fail, and change nothing.
    fn refuses(
        &mut self,
        error: RegionError,
        edit: impl FnOnce(&mut RegionsMut<'_>) -> Result<(), RegionError>,
    ) {
        let before = (self.rows.clone(), self.meta);
        assert_eq!(edit(&mut self.edit()), Err(error));
        assert_eq!((self.rows.clone(), self.meta), before);
    }
}

fn stock() -> Functions {
    Functions::open(Version::Current).unwrap()
}

fn number(code: TransportCode) -> u16 {
    u16::from_le_bytes(code.0)
}

fn flood(code: u16) -> Route {
    Route::TransportFlood([TransportCode(code.to_le_bytes()), TransportCode([0, 0])])
}

/// `RegionMap.cpp:173-188`, `TransportKeyStore.cpp:44-47`
#[test]
fn region_key_vectors() {
    let europe = key("#europe");
    assert_eq!(
        europe.0[..8],
        [0xe8, 0x15, 0x67, 0xc8, 0x24, 0xfa, 0x51, 0xc4]
    );
    assert_eq!(key("europe"), europe);
    assert_ne!(key("##europe"), europe, "only one of them is left out");

    let stock = stock();
    for name in [
        "europe",
        "#europe",
        "##europe",
        "A",
        "[]{}|_\\^~`",
        "Zürich",
    ] {
        assert_eq!(key(name).0, stock.region_key(name), "{name}");
    }
    let longest = "x".repeat(RegionRow::NAME);
    assert_eq!(key(&longest).0, stock.region_key(&longest));
}

/// The payload is the number as four bytes, low byte first. Found by trying them all.
fn reserved_code(wanted: u16, payload: u32) -> TransportCode {
    let key = key("europe");
    let payload = payload.to_le_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(&key.0).unwrap();
    mac.update(&[PayloadType::GrpTxt.bits()]);
    mac.update(&payload);
    assert_eq!(
        mac.finalize().into_bytes()[..2],
        wanted.to_le_bytes(),
        "the payload does not test what it should"
    );
    let ours = code(&key, PayloadType::GrpTxt, &payload);
    let stock = stock().transport_code(&key.0, PayloadType::GrpTxt.bits(), &payload);
    assert_eq!(number(ours), stock);
    ours
}

/// `TransportKeyStore.cpp:12-16`
#[test]
fn code_zero_becomes_01_00() {
    assert_eq!(reserved_code(0, 114_816).0, [0x01, 0x00]);
}

#[test]
fn code_ffff_becomes_fe_ff() {
    assert_eq!(reserved_code(0xFFFF, 77_931).0, [0xFE, 0xFF]);
}

/// `simple_repeater/MyMesh.cpp:684-697`, `RegionMap.cpp:190-206`
#[test]
fn transport_flood_zero_code_is_wildcard() {
    let mut table = Table::<2>::new();
    table.add("europe", TOP);
    let of = |table: &Table<2>, route| table.read().of_packet(route, PayloadType::TxtMsg, &[1]);

    for route in [Route::Flood, flood(0)] {
        assert_eq!(of(&table, route), Some(TOP));
    }
    table.edit().allow_floods(TOP, false).unwrap();
    for route in [Route::Flood, flood(0)] {
        assert_eq!(of(&table, route), None);
    }

    // Direct packets have no region, even with the code of one.
    let codes = flood(number(code(&key("europe"), PayloadType::TxtMsg, &[1])));
    assert_eq!(of(&table, codes), table.read().find("europe"));
    let direct = Route::TransportDirect(codes.codes().unwrap());
    assert_eq!(of(&table, direct), None);
    assert_eq!(of(&table, Route::Direct), None);
}

/// `RegionMap.cpp:190-206`
#[test]
fn denied_region_not_matched() {
    let mut table = Table::<2>::new();
    let europe = table.add("europe", TOP);
    let route = flood(number(code(&key("europe"), PayloadType::TxtMsg, &[1, 2])));
    let of = |table: &Table<2>| table.read().of_packet(route, PayloadType::TxtMsg, &[1, 2]);
    assert_eq!(of(&table), Some(europe));
    table.edit().allow_floods(europe, false).unwrap();
    assert_eq!(of(&table), None, "and not the wildcard either");
}

/// `RegionMap.cpp:219-232`
#[test]
fn prefix_last_match_wins() {
    let mut table = Table::<4>::new();
    let uk = table.add("uk", TOP);
    let first = table.add("london", uk);
    let last = table.add("#lonsdale", uk);
    let find = |prefix| table.read().find_prefix(prefix);
    assert_eq!(find("lon"), Some(last));
    assert_eq!(find("#lon"), Some(last));
    assert_eq!(find("lond"), Some(first));
    assert_eq!(find("LON"), None);
    assert_eq!(find("*"), Some(TOP));
    assert_eq!(table.read().find("lon"), None, "only whole names");

    let whole = table.add("lon", uk);
    table.edit().remove(last).unwrap();
    table.add("longest", uk);
    assert_eq!(table.read().find_prefix("lon"), Some(whole));
}

/// `RegionMap.cpp:156-161`
#[test]
fn put_moves() {
    let mut table = Table::<3>::new();
    let eu = table.add("eu", TOP);
    let uk = table.add("uk", TOP);
    let london = table.add("london", uk);
    table.edit().allow_floods(london, false).unwrap();

    assert_eq!(table.edit().put("#london", eu), Ok(london));
    let row = table.read().get(london).unwrap();
    assert_eq!((row.parent, row.name.as_str()), (eu, "london"));
    assert!(!row.allow_floods, "nothing else changes");
    assert_eq!(table.meta.next_id, 4);

    // The command allows floods afterwards (`CommonCLI.cpp:1003`).
    table.add("london", uk);
    assert!(table.read().get(london).unwrap().allow_floods);
}

/// `RegionMap.cpp:165`
#[test]
fn new_region_denies_until_a_command_allows() {
    let mut table = Table::<2>::new();
    let id = table.edit().put("a", TOP).unwrap();
    assert_eq!(table.read().allows_floods(id), Some(false));
    let id = table.add("b", TOP);
    assert_eq!(table.read().allows_floods(id), Some(true));
}

/// `RegionMap.cpp:260-281`
#[test]
fn remove_with_children_refused() {
    let mut table = Table::<4>::new();
    let uk = table.add("uk", TOP);
    let london = table.add("london", uk);
    let eu = table.add("eu", TOP);
    table.refuses(RegionError::NotEmpty, |t| t.remove(uk));
    table.refuses(RegionError::Wildcard, |t| t.remove(TOP));
    table.refuses(RegionError::NotFound, |t| t.remove(RegionId(9)));

    table.edit().remove(london).unwrap();
    table.edit().remove(uk).unwrap();
    assert_eq!(table.names(), ["eu"]);
    assert!(table.rows[0].is_some(), "no gap");
    assert_eq!(table.add("uk", eu), RegionId(4), "numbers are not reused");
}

#[test]
fn full_with_id_refused() {
    let mut table = Table::<2>::new();
    let a = table.add("a", TOP);
    table.add("b", TOP);
    table.refuses(RegionError::Full, |t| t.put("c", TOP).map(drop));
    table.refuses(RegionError::Full, |t| {
        t.put_with_id("c", TOP, RegionId(9)).map(drop)
    });
    assert_eq!(
        table.edit().put("b", a),
        Ok(RegionId(2)),
        "moving needs no row"
    );
}

#[test]
fn given_numbers_are_kept_and_counted() {
    let mut table = Table::<3>::new();
    let id = RegionId(7);
    assert_eq!(table.edit().put_with_id("a", TOP, id), Ok(id));
    assert_eq!(table.add("b", id), RegionId(8));
    assert_eq!(
        table.edit().put_with_id("a", TOP, RegionId(20)),
        Ok(id),
        "a known region keeps its own"
    );
    table.refuses(RegionError::BadName, |t| {
        t.put_with_id("c", TOP, id).map(drop)
    });
    table.refuses(RegionError::Wildcard, |t| {
        t.put_with_id("c", TOP, TOP).map(drop)
    });
    table.refuses(RegionError::Full, |t| {
        t.put_with_id("c", TOP, RegionId(u16::MAX)).map(drop)
    });
}

#[test]
fn parent_cycle_refused() {
    let mut table = Table::<4>::new();
    let a = table.add("a", TOP);
    let b = table.add("b", a);
    let c = table.add("c", b);
    let d = table.add("d", c);
    for below in [a, b, c, d] {
        table.refuses(RegionError::Loop, |t| t.put("a", below).map(drop));
    }
    table.refuses(RegionError::UnknownParent, |t| {
        t.put("a", RegionId(9)).map(drop)
    });
    table.edit().put("b", d).unwrap_err();
    table.edit().put("d", a).unwrap();
}

/// `RegionMap.cpp:52-55`, `RegionMap.h:18`
#[test]
fn names_that_are_refused() {
    let mut stock = stock();
    for c in (1..=127).map(char::from) {
        let name = format!("a{c}");
        stock.region_reset();
        let ours = Table::<1>::new().edit().put(&name, TOP);
        assert_eq!(ours.is_ok(), stock.region_put(&name, 0).is_some(), "{c:?}");
    }

    let longest = "#".to_owned() + &"x".repeat(RegionRow::NAME - 1);
    let mut table = Table::<2>::new();
    table.add(&longest, TOP);
    table.add("Zürich", TOP);
    let too_long = longest + "x";
    for name in ["", "#", "*", "a b", &too_long] {
        table.refuses(RegionError::BadName, |t| t.put(name, TOP).map(drop));
    }
    table.refuses(RegionError::Private, |t| t.put("$club", TOP).map(drop));
}

/// `RoutingPolicy.h:61-67`, `simple_repeater/MyMesh.cpp:541-560`
#[test]
fn reply_region_matches_stock() {
    let stock = stock();
    for (arrived_in, known, unscoped) in [
        (Some(RegionId(3)), true, false),
        (Some(TOP), false, true),
        (None, false, false),
    ] {
        for default in [None, Some(RegionId(1))] {
            let mut table = Table::<3>::new();
            for name in ["a", "b", "c"] {
                table.add(name, TOP);
            }
            table.edit().set_default(default).unwrap();
            let choice = reply_region(arrived_in);
            let route = table
                .read()
                .flood_route(choice, PayloadType::Path, &[5])
                .unwrap();
            let expected = match stock.reply_scope(known, unscoped, default.is_some()) {
                ReplyScope::Request => flood(stock.transport_code(&key("c").0, 8, &[5])),
                ReplyScope::Default => flood(stock.transport_code(&key("a").0, 8, &[5])),
                ReplyScope::None => Route::Flood,
            };
            assert_eq!(route, expected, "{arrived_in:?} {default:?}");
        }
    }
}

#[test]
fn flood_needs_a_known_region() {
    let mut table = Table::<1>::new();
    let id = table.add("a", TOP);
    let route =
        |table: &Table<1>, choice| table.read().flood_route(choice, PayloadType::Advert, &[1]);
    assert_eq!(route(&table, RegionChoice::Default), Some(Route::Flood));
    assert_eq!(route(&table, RegionChoice::Named(TOP)), Some(Route::Flood));
    table.edit().set_default(Some(id)).unwrap();
    assert!(matches!(
        route(&table, RegionChoice::Default),
        Some(Route::TransportFlood([_, TransportCode([0, 0])]))
    ));
    assert_eq!(route(&table, RegionChoice::None), Some(Route::Flood));

    // Without the region, its key is gone at once.
    table.edit().remove(id).unwrap();
    assert_eq!(route(&table, RegionChoice::Default), Some(Route::Flood));
    assert_eq!(route(&table, RegionChoice::Named(id)), None);
}

fn trial(old: Option<RegionId>, new: Option<RegionId>) -> Option<Trial<Option<RegionId>>> {
    Some(Trial {
        old,
        new,
        phase: TrialPhase::Running,
    })
}

#[test]
fn removed_region_is_named_nowhere() {
    let mut table = Table::<3>::new();
    let a = table.add("a", TOP);
    let b = table.add("b", TOP);
    let c = table.add("c", TOP);
    table.edit().set_home(a).unwrap();
    table.edit().set_default(Some(b)).unwrap();
    table.meta.trial = trial(Some(a), Some(b));

    table.edit().remove(c).unwrap();
    assert_eq!((table.meta.home, table.meta.default), (a, Some(b)));
    assert_eq!(table.meta.trial, trial(Some(a), Some(b)));
    table.edit().remove(a).unwrap();
    assert_eq!((table.meta.home, table.meta.default), (TOP, Some(b)));
    assert_eq!(table.meta.trial, None, "there is nothing to go back to");
    table.edit().remove(b).unwrap();
    assert_eq!(table.meta.default, None);

    table.refuses(RegionError::NotFound, |t| t.set_home(a));
    table.refuses(RegionError::NotFound, |t| t.set_default(Some(a)));
    table.refuses(RegionError::NotFound, |t| t.allow_floods(a, true));
}

/// `simple_repeater/MyMesh.cpp:1283-1287,1337`
#[test]
fn replace_resets_or_keeps_the_default() {
    let mut old = Table::<4>::new();
    let eu = old.add("eu", TOP);
    let uk = old.add("uk", TOP);
    old.edit().set_home(uk).unwrap();
    old.edit().set_default(Some(eu)).unwrap();
    old.edit().allow_floods(TOP, false).unwrap();
    old.meta.trial = trial(Some(uk), Some(eu));
    let fresh = |old: &Table<4>| Table {
        rows: old.rows.clone(),
        meta: old.meta,
    };

    // With other numbers, in another order, and with gaps.
    let mut new = Table::<4>::new();
    new.add("us", TOP);
    let new_uk = new.edit().put_with_id("#uk", TOP, RegionId(8)).unwrap();
    let new_eu = new.edit().put_with_id("eu", new_uk, RegionId(9)).unwrap();
    new.rows.swap(0, 3);

    assert_eq!(old.read().find_in(eu, &new.rows), Some(new_eu));
    let mut kept = fresh(&old);
    let keep = RegionEdit::Replace(&new.rows, OldDefault::Keep);
    kept.edit().apply(keep).unwrap();
    assert_eq!(kept.names(), ["#uk", "eu", "us"]);
    let expected = RegionMeta {
        default: Some(new_eu),
        trial: trial(Some(new_uk), Some(new_eu)),
        next_id: 10,
        ..RegionMeta::EMPTY
    };
    assert_eq!(kept.meta, expected);

    let mut reset = fresh(&old);
    let edit = RegionEdit::Replace(&new.rows, OldDefault::Reset);
    reset.edit().apply(edit).unwrap();
    assert_eq!(reset.rows, kept.rows);
    let expected = RegionMeta {
        next_id: 10,
        ..RegionMeta::EMPTY
    };
    assert_eq!(reset.meta, expected);

    // Without the old region of the trial, and then without the default.
    for missing in ["#uk", "eu"] {
        let mut without = new.rows.clone();
        for row in without.iter_mut() {
            if let Some(found) = row {
                if found.name.as_str() == missing {
                    *row = None;
                } else {
                    found.parent = TOP;
                }
            }
        }
        let id = old.read().find(missing).unwrap();
        assert_eq!(old.read().find_in(id, &without), None);
        old.refuses(RegionError::NotFound, |t| {
            t.replace(&without, OldDefault::Keep)
        });
        fresh(&old)
            .edit()
            .replace(&without, OldDefault::Reset)
            .unwrap();
    }

    // No default is kept as no default.
    old.edit().set_default(None).unwrap();
    old.meta.trial = None;
    old.edit()
        .replace(&[const { None }; 4], OldDefault::Keep)
        .unwrap();
    assert_eq!(old.names(), [""; 0]);
}

#[test]
fn restore_gives_the_same_table() {
    let mut saved = Table::<4>::new();
    let uk = saved.add("uk", TOP);
    let london = saved.add("#london", uk);
    saved.add("eu", TOP);
    saved.edit().put("uk", RegionId(3)).unwrap(); // a parent that comes later
    saved.edit().allow_floods(london, false).unwrap();
    saved.edit().allow_floods(TOP, false).unwrap();
    saved.edit().set_default(Some(london)).unwrap();
    saved.edit().set_home(uk).unwrap();
    saved.meta.trial = trial(None, Some(london));
    saved.meta.next_id = 12;

    let mut loaded = Table::<4>::new();
    loaded.add("other", TOP);
    loaded.edit().restore(&saved.meta, &saved.stored()).unwrap();
    assert_eq!(loaded.rows, saved.rows, "with the keys");
    assert_eq!(loaded.meta, saved.meta);

    // `RegionMap.cpp:96-98`
    let low = RegionMeta {
        next_id: 0,
        ..saved.meta
    };
    loaded.edit().restore(&low, &saved.stored()).unwrap();
    assert_eq!(loaded.meta.next_id, 4);
}

#[test]
fn restore_refuses_what_cannot_be() {
    fn row(id: u16, parent: u16, name: &str) -> StoredRegion<'_> {
        StoredRegion {
            id: RegionId(id),
            parent: RegionId(parent),
            name,
            allow_floods: true,
        }
    }
    let too_long = "x".repeat(RegionRow::NAME + 1);
    let mut table = Table::<3>::new();
    table.add("before", TOP);
    for (rows, error) in [
        (
            &[row(1, 2, "a"), row(2, 3, "b"), row(3, 1, "c")][..],
            RegionError::Loop,
        ),
        (&[row(1, 1, "a")], RegionError::Loop),
        (&[row(1, 5, "a")], RegionError::UnknownParent),
        (&[row(1, 0, "a"), row(1, 0, "b")], RegionError::BadName),
        (&[row(1, 0, "a"), row(2, 0, "#a")], RegionError::BadName),
        (&[row(1, 0, "a b")], RegionError::BadName),
        (
            &[row(1, 0, "a"), row(2, 0, &too_long)],
            RegionError::BadName,
        ),
        (&[row(1, 0, "$a")], RegionError::Private),
        (&[row(0, 0, "a")], RegionError::Wildcard),
        (
            &[
                row(1, 0, "a"),
                row(2, 0, "b"),
                row(3, 0, "c"),
                row(4, 0, "d"),
            ],
            RegionError::Full,
        ),
    ] {
        table.refuses(error, |t| t.restore(&RegionMeta::EMPTY, rows));
    }
    let gone = RegionId(9);
    for meta in [
        RegionMeta {
            home: gone,
            ..RegionMeta::EMPTY
        },
        RegionMeta {
            default: Some(gone),
            ..RegionMeta::EMPTY
        },
        RegionMeta {
            trial: trial(Some(gone), None),
            ..RegionMeta::EMPTY
        },
        RegionMeta {
            trial: trial(None, Some(gone)),
            ..RegionMeta::EMPTY
        },
    ] {
        table.refuses(RegionError::NotFound, |t| {
            t.restore(&meta, &[row(1, 0, "a")])
        });
    }
    // The longest way up that is possible.
    let chain = [row(1, 2, "a"), row(2, 3, "b"), row(3, 0, "c")];
    table.edit().restore(&RegionMeta::EMPTY, &chain).unwrap();
}

#[derive(Clone, Debug)]
enum Op {
    Put(usize, usize),
    Remove(usize),
    Allow(usize, bool),
    Match(usize, u8, Vec<u8>),
}

/// Few names, so that they meet often. Some begin like others.
fn name(n: usize) -> String {
    let hash = if n % 3 == 0 { "#" } else { "" };
    format!("{hash}r{}", "x".repeat(n % 5) + &(n / 5 % 9).to_string())
}

fn op() -> impl Strategy<Value = Op> {
    let n = 0..45_usize;
    prop_oneof![
        5 => (n.clone(), n.clone()).prop_map(|(name, parent)| Op::Put(name, parent)),
        1 => n.clone().prop_map(Op::Remove),
        2 => (n.clone(), any::<bool>()).prop_map(|(name, allow)| Op::Allow(name, allow)),
        2 => (n, 0..16_u8, proptest::collection::vec(any::<u8>(), 0..=184))
            .prop_map(|(name, kind, payload)| Op::Match(name, kind, payload)),
    ]
}

/// Any edits, done here and by MeshCore: the same tables, the same answers.
#[test]
fn random_edits_match_stock() {
    let stock = std::cell::RefCell::new(stock());
    let most = std::cell::Cell::new(0);
    proptest!(|(ops in proptest::collection::vec(op(), 0..300))| {
        let stock = &mut *stock.borrow_mut();
        stock.region_reset();
        let mut table = Table::<SIZE>::new();
        for op in ops {
            match op {
                Op::Put(new, parent) => {
                    let parent = table.read().find(&name(parent)).unwrap_or(TOP);
                    let ours = table.edit().put(&name(new), parent);
                    // MeshCore makes a loop if it is longer than one region.
                    if ours != Err(RegionError::Loop) {
                        let theirs = stock.region_put(&name(new), parent.0);
                        prop_assert_eq!(ours.ok().map(|id| id.0), theirs);
                    }
                }
                Op::Remove(n) => {
                    if let Some(id) = table.read().find(&name(n)) {
                        prop_assert_eq!(table.edit().remove(id).is_ok(), stock.region_remove(id.0));
                    }
                }
                Op::Allow(n, allow) => {
                    let id = table.read().find(&name(n)).unwrap_or(TOP);
                    table.edit().allow_floods(id, allow).unwrap();
                    let flags = if allow { 0 } else { DENY };
                    prop_assert!(stock.region_set_flags(id.0, flags));
                }
                Op::Match(n, kind, payload) => {
                    let key = key(&name(n));
                    let kind = PayloadType::from_bits(kind);
                    let code = number(code(&key, kind, &payload));
                    prop_assert_eq!(code, stock.transport_code(&key.0, kind.bits(), &payload));
                    for code in [code, 0] {
                        let ours = table.read().of_packet(flood(code), kind, &payload);
                        let theirs = stock.region_match(code, kind.bits(), &payload, DENY);
                        prop_assert_eq!(ours.map(|id| id.0), theirs);
                    }
                }
            }
            for prefix in ["", "#", "r", "rx", "rxx", "#rxxx", "r1", "q"] {
                let ours = table.read().find_prefix(prefix).map(|id| id.0);
                prop_assert_eq!(ours, stock.region_find_prefix(prefix), "{}", prefix);
            }
            let names: Vec<_> = table.names().iter().map(|n| n.trim_start_matches('#').to_owned()).collect();
            prop_assert_eq!(["*".to_owned()].into_iter().chain(names).collect::<Vec<_>>().join(","),
                stock.region_names(2048, 0, false));
            most.set(most.get().max(table.names().len()));
        }
    });
    assert_eq!(most.get(), SIZE, "no run filled the table");
}

/// Two regions can have the same code for a packet. Then the first in the table counts, as long
/// as it allows floods.
#[test]
fn same_code_goes_to_the_first_allowed() {
    let twin = |payload: u32| {
        let code_of = |name| code(&key(name), PayloadType::Advert, &payload.to_le_bytes());
        code_of("a") == code_of("b")
    };
    let payload = (0..).find(|n| twin(*n)).unwrap();
    let mut table = Table::<2>::new();
    let b = table.add("b", TOP);
    let a = table.add("a", TOP);
    let RegionKey(bytes) = key("a");
    let payload = payload.to_le_bytes();
    let route = flood(stock().transport_code(&bytes, PayloadType::Advert.bits(), &payload));
    let of = |table: &Table<2>| table.read().of_packet(route, PayloadType::Advert, &payload);
    assert_eq!(of(&table), Some(b));
    table.edit().allow_floods(b, false).unwrap();
    assert_eq!(of(&table), Some(a));
}
