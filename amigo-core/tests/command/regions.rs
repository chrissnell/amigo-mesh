use amigo_core::command::region::{
    InProgress, LoadRegion, LoadStep, RegionLoad, definitions, kept, loaded,
};
use amigo_core::command::{Command, Refusal, RegionCommand, Reply, parse};
use amigo_core::settings::{Trial, TrialPhase};
use amigo_core::{Origin, RegionId, RegionMeta};
use amigo_radio::{Duration, Instant};

use super::node::{ADMIN, RELAY, SIGNED, admin};

const USB: Origin = Origin::Usb;
const START: Instant = Instant::from_micros(5_000_000);

fn after(seconds: u64) -> Instant {
    START + Duration::from_secs(seconds)
}

/// Gives the regions numbers from 1 on. What it returns for each is its number, that of its
/// parent, its name, and whether floods are allowed.
fn load(text: &str) -> (Vec<(u16, u16, String, bool)>, u32) {
    let mut load = RegionLoad::new();
    load.begin(USB, START).unwrap();
    let mut regions = Vec::new();
    for line in text.split('\n') {
        match load.line(line, USB, START).unwrap() {
            LoadStep::Region(region) => {
                let id = regions.len() as u16 + 1;
                load.added(&region, RegionId(id));
                regions.push((
                    id,
                    region.parent.0,
                    region.name.to_owned(),
                    region.allow_floods,
                ));
            }
            LoadStep::Ignored => {}
            LoadStep::End { ignored } => return (regions, ignored),
        }
    }
    panic!("no blank line");
}

fn names(text: &str) -> Vec<String> {
    load(text).0.into_iter().map(|region| region.2).collect()
}

#[test]
fn region_commands() {
    use RegionCommand as R;
    for (line, command) in [
        ("region", R::Tree),
        ("region ", R::Tree),
        ("regions", R::Tree),
        ("region def", R::Tree),
        ("region def a b", R::Define("a b")),
        ("region def   a b  ", R::Define("a b")),
        ("region load", R::Load),
        ("region load now", R::Load),
        ("region save", R::Save),
        ("region allowf *", R::AllowFloods("*", true)),
        ("region denyf a b", R::AllowFloods("a", false)),
        ("region get a", R::Get("a")),
        ("region home", R::Home),
        ("region home ", R::Home),
        ("region home a", R::SetHome("a")),
        ("region default", R::Default),
        ("region default a", R::SetDefault(Some("a"))),
        ("region default <null>", R::SetDefault(None)),
        (
            "region put a",
            R::Put {
                name: "a",
                parent: None,
            },
        ),
        (
            "region put a b c",
            R::Put {
                name: "a",
                parent: Some("b"),
            },
        ),
        (
            "region put  a",
            R::Put {
                name: "",
                parent: Some("a"),
            },
        ),
        ("region remove a", R::Remove("a")),
        ("region list allowed", R::List { allowed: true }),
        ("region list denied", R::List { allowed: false }),
    ] {
        let found = parse(line, ADMIN, RELAY);
        if line == "region def" {
            assert_eq!(found, Err(Refusal::Text("Err - empty def")));
        } else {
            assert_eq!(found, Ok(Command::Region(command)), "{line}");
        }
    }
}

#[test]
fn definitions_are_read() {
    let read: Vec<_> = definitions("a b|a  c,b|x")
        .map(|found| found.map(|region| (region.name, region.jump)).unwrap())
        .collect();
    assert_eq!(read, [("a", None), ("b", Some("a")), ("c", Some("b|x"))]);
}

#[test]
fn a_tree_is_read() {
    let (regions, ignored) = load("* F\n a F\n  b\n   c F\n  d F\n e^ F\n");
    let expected = [
        (1, 0, "a", true),
        (2, 1, "b", false),
        (3, 2, "c", true),
        (4, 1, "d", true),
        (5, 0, "e", true),
    ];
    assert_eq!(
        regions,
        expected.map(|(id, parent, name, f)| (id, parent, name.to_owned(), f))
    );
    assert_eq!(ignored, 1, "the wildcard");
}

#[test]
fn lines_of_a_load() {
    for (line, name, allow_floods) in [
        (" a", "a", false),
        (" a F", "a", true),
        (" aF", "aF", false),
        (" a  xF", "a", true),
        (" a f", "a", false),
        (" a*F", "a", true),
        (" a.F", "a", true),
        (" a^", "a", false),
        (" a^ F", "a", true),
        (" a^^", "a^", false),
        (" #a-1 F", "#a-1", true),
        (" \u{e9}t\u{e9} F", "\u{e9}t\u{e9}", true),
        (" a\0 F", "a", false),
    ] {
        let (regions, ignored) = load(&format!("{line}\n"));
        assert_eq!(regions, [(1, 0, name.to_owned(), allow_floods)], "{line:?}");
        assert_eq!(ignored, 0);
    }
    for line in [
        "a F",
        "* F",
        " *",
        " ^",
        "\ta",
        "        a",
        "  a",
        "0f| a",
        "reboot",
    ] {
        assert_eq!(load(&format!("{line}\n")), (vec![], 1), "{line:?}");
    }
    assert_eq!(
        names(" 1\n  2\n   3\n    4\n     5\n      6\n       7\n        8\n").len(),
        7
    );
    assert_eq!(names(" a\n     "), ["a"], "only spaces end it");
}

/// MeshCore keeps the last region of each depth, also after a shallower one.
#[test]
fn a_skipped_depth_uses_the_last_region_there() {
    let (regions, _) = load(" a\n  b\n c\n   d\n");
    assert_eq!(regions[3], (4, 2, "d".to_owned(), false));
}

#[test]
fn a_region_that_was_refused_counts_as_ignored() {
    let mut load = RegionLoad::new();
    load.begin(USB, START).unwrap();
    assert!(matches!(
        load.line(" $a", USB, START),
        Some(LoadStep::Region(_))
    ));
    load.ignored();
    assert_eq!(
        load.line("  b", USB, START),
        Some(LoadStep::Ignored),
        "it has no parent"
    );
    assert_eq!(
        load.line("", USB, START),
        Some(LoadStep::End { ignored: 2 })
    );
    for (ignored, answer) in [
        (0, "OK - loaded 3 regions"),
        (2, "OK - loaded 3 regions, 2 ignored"),
    ] {
        let mut reply = Reply::new("");
        loaded(3, ignored, &mut reply);
        assert_eq!(reply.as_str(), answer);
    }
}

#[test]
fn load_mode_takes_only_its_origin() {
    let owners = [USB, Origin::Application, ADMIN, admin(1), SIGNED];
    for owner in owners {
        let mut load = RegionLoad::new();
        assert_eq!(load.line(" a", owner, START), None);
        load.begin(owner, START).unwrap();
        for other in owners.into_iter().filter(|other| *other != owner) {
            assert_eq!(load.line(" a", other, START), None);
            assert_eq!(load.line("", other, START), None);
        }
        let region = LoadRegion {
            depth: 1,
            parent: RegionId::WILDCARD,
            name: "a",
            allow_floods: false,
        };
        assert_eq!(
            load.line(" a", owner, START),
            Some(LoadStep::Region(region))
        );
        assert_eq!(
            load.line("", owner, START),
            Some(LoadStep::End { ignored: 0 })
        );
        assert_eq!(load.line(" a", owner, START), None, "it has ended");
    }
}

#[test]
fn second_load_is_refused() {
    let mut load = RegionLoad::new();
    load.begin(ADMIN, START).unwrap();
    assert_eq!(load.begin(USB, START), Err(InProgress));
    assert_eq!(InProgress.to_string(), "Err - region load in progress");
    // Of whoever began it, it is one more line.
    assert_eq!(
        load.line("region load", ADMIN, START),
        Some(LoadStep::Ignored)
    );
    load.line("", ADMIN, START);
    load.begin(USB, START).unwrap();
}

#[test]
fn load_mode_times_out() {
    let mut load = RegionLoad::new();
    load.begin(ADMIN, START).unwrap();
    assert!(load.line(" a", ADMIN, after(59)).is_some());
    assert!(
        load.is_active(after(118)),
        "each line starts the time again"
    );
    assert_eq!(load.line(" x", USB, after(118)), None);
    assert!(!load.is_active(after(119)), "lines of others do not");
    assert_eq!(load.line(" b", ADMIN, after(119)), None);
    assert_eq!(load.line("", ADMIN, after(119)), None, "nothing is loaded");

    load.begin(ADMIN, after(200)).unwrap();
    load.begin(USB, after(260)).unwrap();
    assert_eq!(
        load.line("  a", USB, after(260)),
        Some(LoadStep::Ignored),
        "it starts empty"
    );
}

#[test]
fn a_remote_command_cannot_drop_these_regions() {
    let [old, new] = [RegionId(3), RegionId(7)];
    let trial = |old, new| Trial {
        old,
        new,
        phase: TrialPhase::Running,
    };
    let calm = RegionMeta {
        default: Some(new),
        ..RegionMeta::EMPTY
    };
    let on_trial = RegionMeta {
        trial: Some(trial(Some(old), Some(new))),
        ..calm
    };
    let to_none = RegionMeta {
        trial: Some(trial(Some(old), None)),
        ..RegionMeta::EMPTY
    };
    for origin in [ADMIN, SIGNED] {
        let all = |meta| kept(&meta, origin).collect::<Vec<_>>();
        assert_eq!(all(RegionMeta::EMPTY), []);
        assert_eq!(all(calm), [new]);
        assert!(all(on_trial).contains(&old) && all(on_trial).contains(&new));
        assert_eq!(all(to_none), [old]);
    }
    for origin in [USB, Origin::Application] {
        assert_eq!(kept(&on_trial, origin).count(), 0);
    }
}
