//! The command that replays a recording.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use amigo_sim::core_node::CoreNode;
use amigo_sim::{Flooder, World, secs};

/// A relay of ours between two other nodes, recorded.
fn record(name: &str) -> PathBuf {
    let w = &mut World::new(1);
    w.record("Relay");
    let flooder = || Flooder::new().every(secs(20)).stop_at(secs(200));
    let a = w.add("A", (0, 0), flooder());
    let relay = w.add("Relay", (0, 0), CoreNode::repeater());
    let b = w.add("B", (0, 0), flooder());
    w.only_links(&[(a, relay), (relay, b)]);
    w.run_for(secs(300));
    w.finish();
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.Relay.jsonl"));
    w.recording(relay).unwrap().write(&file).unwrap();
    file
}

fn run(args: &[&str]) -> Output {
    let program = env!("CARGO_BIN_EXE_amigo-sim");
    Command::new(program).args(args).output().unwrap()
}

#[test]
fn same_node_does_the_same() {
    let file = record("same");
    let output = run(&["replay", file.to_str().unwrap()]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{text}");
    assert!(text.starts_with("the same in all "), "{text}");

    let log = file.with_file_name("same.log");
    let by_name = ["replay", "--node", "Relay", log.to_str().unwrap()];
    assert!(run(&by_name).status.success());
}

#[test]
fn other_node_does_something_else() {
    let file = record("other");
    let output = run(&["replay", "--as", "companion", file.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.starts_with(b"at 0 us, Boot"));

    // A frame that is not what it was at first gives the first difference there.
    let text = std::fs::read_to_string(&file).unwrap();
    let lines = text
        .lines()
        .map(|line| match line.contains("\"Received\"") {
            true => line.replacen("\"did\":[", "\"did\":[\"Nothing\",", 1),
            false => line.to_owned(),
        });
    std::fs::write(&file, lines.collect::<Vec<_>>().join("\n")).unwrap();
    let output = run(&["replay", file.to_str().unwrap()]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text.contains("Received") && text.contains("Nothing"),
        "{text}"
    );
}

#[test]
fn wrong_use_is_explained() {
    for args in [
        &[][..],
        &["record"],
        &["replay"],
        &["replay", "--as", "room", "a.jsonl"],
        &["replay", "--node"],
        &["replay", "--fast", "a.jsonl"],
        &["replay", "a.jsonl", "b.jsonl"],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let text = String::from_utf8(output.stderr).unwrap();
        assert!(text.contains("amigo-sim replay"), "{args:?}: {text}");
    }
    let output = run(&["replay", "no-such-file.jsonl"]);
    assert_eq!(output.status.code(), Some(2));
}
