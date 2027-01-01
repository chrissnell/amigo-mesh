use amigo_core::command::{Command, Refusal, RegionCommand, parse};
use amigo_core::settings::{Trial, TrialPhase};
use amigo_core::{Origin, RegionId, Settings};
use amigo_radio::Duration;

use super::node::{ADMIN, Node, RELAY, RULES, SIGNED, admin};

const USB: Origin = Origin::Usb;

fn seconds(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// A node with the regions of this list, loaded over USB.
fn with(list: &[&str]) -> Node {
    let mut node = Node::new(RULES);
    load(&mut node, list, USB);
    node
}

/// The answer after the blank line.
fn load(node: &mut Node, list: &[&str], origin: Origin) -> String {
    assert_eq!(node.line("region load", origin), "");
    for line in list {
        assert_eq!(node.line(line, origin), "", "{line:?}");
    }
    node.line("", origin)
}

fn tree(node: &mut Node) -> String {
    node.usb("region")
}

fn start_trial(node: &mut Node, old: &str, new: &str) {
    node.usb(&format!("region default {old}"));
    let old = node.meta.default;
    node.usb(&format!("region default {new}"));
    node.meta.trial = Some(Trial {
        old,
        new: node.meta.default,
        phase: TrialPhase::Running,
    });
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
fn a_tree_is_loaded() {
    let mut node = Node::new(RULES);
    let list = ["* F", " a F", "  b", "   c F", "  d F", " e^ F"];
    assert_eq!(
        load(&mut node, &list, USB),
        "OK - loaded 5 regions, 1 ignored"
    );
    assert_eq!(tree(&mut node), "*^ F\n a F\n  b\n   c F\n  d F\n e F\n");
}

#[test]
fn load_export_round_trip() {
    let mut node = with(&[" west F", "  hills", "   peak F", " east", "  coast F"]);
    node.usb("region home hills");
    let list = tree(&mut node);
    let mut other = Node::new(RULES);
    let lines: Vec<_> = list.lines().collect();
    assert_eq!(
        load(&mut other, &lines, USB),
        "OK - loaded 5 regions, 1 ignored"
    );
    other.usb("region home hills");
    assert_eq!(tree(&mut other), list);
}

#[test]
fn lines_of_a_load() {
    for (line, tree_line) in [
        (" a", " a"),
        (" a F", " a F"),
        (" aF", " aF"),
        (" a  xF", " a F"),
        (" a f", " a"),
        (" a*F", " a F"),
        (" a.F", " a F"),
        (" a^", " a"),
        (" a^ F", " a F"),
        (" a^^", " a^"),
        (" #a-1 F", " a-1 F"),
        (" \u{e9}t\u{e9} F", " \u{e9}t\u{e9} F"),
        (" a\0 F", " a"),
    ] {
        let mut node = Node::new(RULES);
        assert_eq!(
            load(&mut node, &[line], USB),
            "OK - loaded 1 regions",
            "{line:?}"
        );
        assert_eq!(tree(&mut node), format!("*^ F\n{tree_line}\n"), "{line:?}");
    }
    let long = format!(" {}", "x".repeat(31));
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
        " $a",
        &long,
    ] {
        let mut node = Node::new(RULES);
        assert_eq!(
            load(&mut node, &[line], USB),
            "OK - loaded 0 regions, 1 ignored",
            "{line:?}"
        );
    }
    let deep = [
        " 1",
        "  2",
        "   3",
        "    4",
        "     5",
        "      6",
        "       7",
        "        8",
    ];
    assert_eq!(
        load(&mut Node::new(RULES), &deep, USB),
        "OK - loaded 7 regions, 1 ignored"
    );

    let mut node = Node::new(RULES);
    node.usb("region load");
    node.usb(" a");
    node.expect("     ", USB, "OK - loaded 1 regions");
}

/// MeshCore keeps the last region of each depth, also after a shallower one.
#[test]
fn a_skipped_depth_uses_the_last_region_there() {
    let mut node = with(&[" a", "  b", " c", "   d"]);
    assert_eq!(tree(&mut node), "*^ F\n a\n  b\n   d\n c\n");
}

#[test]
fn a_known_region_keeps_its_number_and_flag() {
    let mut node = with(&[" a F", " b"]);
    let number = |node: &Node, name: &str| {
        let row = node
            .rows
            .iter()
            .flatten()
            .find(|row| row.name.as_str() == name);
        row.unwrap().id
    };
    let (a, b) = (number(&node, "a"), number(&node, "b"));
    node.usb("region denyf *");
    load(&mut node, &[" new F", "  b F", " a"], USB);
    assert_eq!((number(&node, "a"), number(&node, "b")), (a, b));
    assert!(number(&node, "new") > b);
    assert_eq!(
        tree(&mut node),
        "*^ F\n new F\n  b\n a F\n",
        "and `*` allows floods again"
    );
}

/// Somebody else adds a region while a list arrives.
#[test]
fn a_table_that_grows_during_a_load() {
    let mut node = with(&[" a"]);
    node.line("region load", ADMIN);
    node.line(" b", ADMIN);
    node.usb("region put c");
    node.line(" c", ADMIN);
    node.line(" d", ADMIN);
    node.expect("", ADMIN, "OK - loaded 3 regions");
    assert_eq!(tree(&mut node), "*^ F\n b\n c F\n d\n");
}

#[test]
fn too_many_regions_are_ignored() {
    let mut node = Node::new(RULES);
    let lines: Vec<_> = (0..34).map(|n| format!(" r{n}")).collect();
    let lines: Vec<_> = lines.iter().map(String::as_str).collect();
    assert_eq!(
        load(&mut node, &lines, USB),
        "OK - loaded 32 regions, 2 ignored"
    );
    node.expect("region put x", USB, "Err - unable to put");
    node.expect("region default x", USB, "Err - region table full");
    node.expect("region def x", USB, "Err - put failed: x");
}

#[test]
fn load_mode_takes_only_its_origin() {
    let owners = [USB, Origin::Application, ADMIN, admin(1), SIGNED];
    for owner in owners {
        let mut node = Node::new(RULES);
        node.line("region load", owner);
        for other in owners.into_iter().filter(|other| *other != owner) {
            node.expect(" a", other, "Unknown command");
            node.expect("", other, "Unknown command");
            node.expect("get cad", other, "> off");
        }
        node.expect(" a", owner, "");
        node.expect("get cad", owner, "");
        node.expect("", owner, "OK - loaded 1 regions, 1 ignored");
        node.expect("get cad", owner, "> off");
    }
}

#[test]
fn second_load_is_refused() {
    let mut node = Node::new(RULES);
    node.line("region load", ADMIN);
    node.line(" a", ADMIN);
    for other in [USB, admin(1), SIGNED] {
        node.expect("region load", other, "Err - region load in progress");
    }
    // Of whoever began it, it is one more line.
    node.expect("region load", ADMIN, "");
    node.expect("", ADMIN, "OK - loaded 1 regions, 1 ignored");
    node.expect("region load", USB, "");
}

#[test]
fn load_mode_times_out() {
    let mut node = with(&[" old"]);
    node.line("region load", ADMIN);
    node.now += seconds(59);
    node.expect(" a", ADMIN, "");
    node.now += seconds(59);
    node.expect("region load", USB, "Err - region load in progress");
    node.now += seconds(1);
    node.expect(" b", ADMIN, "Unknown command");
    node.expect("", ADMIN, "Unknown command");
    assert_eq!(tree(&mut node), "*^ F\n old\n");

    node.line("region load", ADMIN);
    node.line(" a", ADMIN);
    node.now += seconds(60);
    node.expect("region load", USB, "");
    node.expect("  b", USB, "");
    node.expect("", USB, "OK - loaded 0 regions, 1 ignored");
}

#[test]
fn remote_load_keeps_default() {
    for origin in [ADMIN, SIGNED] {
        let mut node = with(&[" a F", " b F"]);
        node.usb("region default b");
        assert_eq!(
            load(&mut node, &[" c F", "  #b"], origin),
            "OK - loaded 2 regions"
        );
        node.expect("region default", USB, " default scope is #b");
        assert_eq!(tree(&mut node), "*^ F\n c F\n  b F\n");
    }
}

#[test]
fn remote_load_cannot_drop_default() {
    for origin in [ADMIN, SIGNED] {
        let mut node = with(&[" a F", " b F"]);
        node.usb("region default b");
        let before = tree(&mut node);
        for list in [&[][..], &[" a F"], &[" a F", "b"], &[" bb"]] {
            assert_eq!(
                load(&mut node, list, origin),
                "Err - default region missing"
            );
            assert_eq!(tree(&mut node), before);
            node.expect("region default", USB, " default scope is b");
        }
        node.expect("get cad", origin, "> off");
    }
}

#[test]
fn remote_remove_cannot_drop_default() {
    let mut node = with(&[" a F", " b F", "  c F"]);
    node.usb("region default #c");
    for origin in [ADMIN, SIGNED] {
        for name in ["c", "#c"] {
            let line = format!("region remove {name}");
            node.expect(&line, origin, "Err - default region, use USB");
        }
        node.expect("region remove b", origin, "Err - not empty");
    }
    node.expect("region remove a", ADMIN, "OK");
    assert_eq!(tree(&mut node), "*^ F\n b F\n  c F\n");
}

#[test]
fn trial_keeps_old_region() {
    for origin in [ADMIN, SIGNED] {
        let mut node = with(&[" old F", " new F", " other F"]);
        start_trial(&mut node, "old", "new");
        for name in ["old", "new"] {
            let line = format!("region remove {name}");
            node.expect(&line, origin, "Err - default region, use USB");
        }
        for list in [&[" new F"][..], &[" old F"]] {
            assert_eq!(
                load(&mut node, list, origin),
                "Err - default region missing"
            );
        }
        node.expect("region remove other", origin, "OK");
        assert_eq!(
            load(&mut node, &[" old", " new"], origin),
            "OK - loaded 2 regions"
        );
        assert!(node.meta.trial.is_some());
        node.expect("region default", origin, " default scope is new");

        // Another default was set over USB since.
        node.usb("region put third");
        node.meta.default = Some(node.rows.iter().flatten().last().unwrap().id);
        for name in ["old", "new", "third"] {
            let line = format!("region remove {name}");
            node.expect(&line, origin, "Err - default region, use USB");
        }

        // A trial of having none.
        node.meta.default = None;
        node.meta.trial = node.meta.trial.map(|trial| Trial { new: None, ..trial });
        node.expect("region remove old", origin, "Err - default region, use USB");
    }
}

#[test]
fn usb_may_drop_default() {
    for origin in [USB, Origin::Application] {
        let mut node = with(&[" a F", " b F"]);
        start_trial(&mut node, "a", "b");
        node.expect("region remove b", origin, "OK");
        node.expect("region default", origin, " default scope is <null>");
        node.usb("region default a");
        assert_eq!(load(&mut node, &[" a F"], origin), "OK - loaded 1 regions");
        node.expect("region default", origin, " default scope is <null>");
    }
}

#[test]
fn private_regions_are_refused() {
    let mut node = Node::new(RULES);
    for line in ["region put $a", "region def b $a", "region default $a"] {
        node.expect(line, USB, "Err - private regions not supported");
    }
    assert_eq!(
        tree(&mut node),
        "*^ F\n b F\n",
        "those before a mistake stay"
    );
}

#[test]
fn denying_the_wildcard_has_a_warning() {
    let mut node = with(&[" a F"]);
    node.expect(
        "region denyf *",
        ADMIN,
        "OK - nodes further away may be cut off",
    );
    node.expect("region allowf *", ADMIN, "OK");
    node.expect("region denyf a", ADMIN, "OK");
}

#[test]
fn a_long_tree_ends_with_a_whole_line() {
    let mut node = Node::new(RULES);
    for n in 0..8 {
        node.usb(&format!("region put region-with-a-long-name-{n}"));
    }
    let cut = node.line("0f|region", ADMIN);
    let expected: String = (0..5)
        .map(|n| format!(" region-with-a-long-name-{n} F\n"))
        .collect();
    assert_eq!(cut, format!("0f|*^ F\n{expected}"));
}

#[test]
fn region_commands_change_no_settings() {
    let mut node = with(&[" a F"]);
    node.usb("region default a");
    node.usb("region save");
    assert_eq!(node.settings, Settings::new(RULES));
    assert_eq!(node.meta.default, Some(RegionId(1)));
}
