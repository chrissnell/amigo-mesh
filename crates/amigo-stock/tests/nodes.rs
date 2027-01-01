use std::process::Command;

use amigo_stock::{
    Decoded, Files, Program, RadioFault, Run, StockLib, StockNode, Version, build,
    scenario::{self, Versions},
};

fn boot(version: Version, program: Program, seed: u64) -> StockNode {
    let lib = StockLib::open(version, program).unwrap();
    StockNode::boot(&lib, seed, Files::new()).unwrap()
}

fn run(node: &mut StockNode, from: u64, to: u64) {
    for ms in from..to {
        assert_eq!(node.run(ms), Run::Running);
    }
}

fn cli(node: &mut StockNode, ms: u64, line: &str) -> String {
    node.serial_out();
    node.serial_in(format!("{line}\r").as_bytes());
    run(node, ms, ms + 3);
    String::from_utf8(node.serial_out()).expect("replies are ASCII")
}

#[test]
fn two_nodes_have_two_keys() {
    for version in Version::ALL {
        for program in Program::ALL {
            let mut a = boot(version, program, 1);
            let b = boot(version, program, 2);
            assert_ne!(a.public_key(), b.public_key());
            let before = b.files();
            run(&mut a, 1, 50);
            a.set_battery(3000);
            assert_eq!(b.files(), before, "running one node changed another");
        }
    }
}

#[test]
fn reload_clears_state() {
    for version in Version::ALL {
        let mut first = boot(version, Program::Repeater, 7);
        let (key, files) = (first.public_key(), first.files());
        run(&mut first, 1, 10);
        assert!(cli(&mut first, 10, "set name Changed").contains("OK"));
        assert_ne!(first.files(), files);
        drop(first);

        let mut again = boot(version, Program::Repeater, 7);
        assert_eq!((again.public_key(), again.files()), (key, files));
        run(&mut again, 1, 10);
        assert!(cli(&mut again, 10, "get name").contains("Repeater"));
    }
}

#[test]
fn reboot_keeps_files() {
    for version in Version::ALL {
        let mut node = boot(version, Program::Repeater, 7);
        let key = node.public_key();
        run(&mut node, 1, 10);
        assert!(cli(&mut node, 10, "set name Kept").contains("OK"));
        let files = node.files();
        node.serial_in(b"reboot\r");
        assert!(
            (20..40).any(|ms| node.run(ms) == Run::Reboot),
            "it did not ask to reboot"
        );

        let mut node = node.reboot().unwrap();
        assert_eq!(
            (node.reboots(), node.public_key(), node.files()),
            (1, key, files)
        );
        run(&mut node, 1, 10);
        assert!(cli(&mut node, 10, "get name").contains("Kept"));

        let mut node = node.reboot_with(Files::new()).unwrap();
        assert_ne!(node.public_key(), key, "no files, so a new identity");
        run(&mut node, 1, 10);
        assert!(cli(&mut node, 10, "get name").contains("Repeater"));
    }
}

#[test]
fn same_seed_same_log() {
    let run = |seed| scenario::run("room", Versions::all(Version::Current), seed).unwrap();
    let (a, b, other) = (run(5), run(5), run(6));
    assert_eq!(a.log, b.log);
    assert_eq!(a.sent, b.sent);
    assert_ne!(a.sent, other.sent);
}

#[test]
fn versions_side_by_side() {
    let mut nodes = Version::ALL.map(|version| boot(version, Program::Repeater, 1));
    for node in &mut nodes {
        run(node, 1, 10);
    }
    let [current, previous] = nodes.each_mut().map(|node| cli(node, 10, "ver"));
    assert!(current.contains("v1.19.0"), "{current}");
    assert!(previous.contains("v1.18.0"), "{previous}");
}

#[test]
fn only_sn_symbols_exported() {
    for version in Version::ALL {
        for name in ["repeater", "sensor", "room", "companion", "stockfn"] {
            let file = build::libraries_dir(version).join(format!("lib{name}.so"));
            let args: &[&str] = if cfg!(target_os = "macos") {
                &["-gU"]
            } else {
                &["-D", "--defined-only"]
            };
            let output = Command::new("nm").args(args).arg(&file).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let text = String::from_utf8(output.stdout).unwrap();
            let symbols: Vec<_> = text
                .lines()
                .filter_map(|line| line.split_whitespace().last())
                .collect();
            assert!(symbols.len() > 15, "{name}: {symbols:?}");
            for symbol in symbols {
                assert!(
                    symbol.trim_start_matches('_').starts_with("sn_"),
                    "{name} exports {symbol}"
                );
            }
        }
    }
}

#[test]
fn radio_faults_reach_stock() {
    /// Asks for an advert, and returns the frames sent in 20 s.
    fn advert(fault: RadioFault) -> (usize, StockNode) {
        let mut node = boot(Version::Current, Program::Repeater, 3);
        run(&mut node, 1, 10);
        node.set_radio_fault(fault);
        assert!(cli(&mut node, 10, "advert").contains("OK"));
        let (mut frames, mut end) = (0, None);
        for ms in 13..20_000 {
            assert_eq!(node.run(ms), Run::Running);
            if end == Some(ms) {
                node.send_done();
            }
            if let Some(frame) = node.take_frame() {
                frames += 1;
                end = Some(ms + u64::from(node.airtime_us(frame.len())) / 1000);
            }
        }
        (frames, node)
    }
    let (normal, node) = advert(RadioFault::None);
    assert!(normal >= 1);
    assert_eq!(node.queue().errors, 0);
    assert_eq!(advert(RadioFault::SendRefused).0, 0);
    assert!(advert(RadioFault::SendStuck).0 >= 1);

    let (_, mut node) = advert(RadioFault::ReceiveDead);
    assert!(!node.receive(&[0x0d, 0, 1, 2, 3, 4], 8.0, -80.0, true));
    assert_ne!(node.queue().errors & 4, 0);
}

#[test]
fn sensors_take_values() {
    let mut node = boot(Version::Current, Program::Sensor, 3);
    assert!(node.set_sensor(1, 103, [21.5, 0.0, 0.0]));
    assert!(node.set_sensor(1, 103, [22.5, 0.0, 0.0]));
    assert!(!node.set_sensor(1, 99, [0.0; 3]));
}

/// The rule for frames from the air, written here a second time.
fn decode(frame: &[u8]) -> Option<Decoded> {
    let (&header, mut rest) = frame.split_first()?;
    if header >> 6 != 0 {
        return None;
    }
    let mut transport_codes = [0; 4];
    if matches!(header & 3, 0 | 3) {
        let codes;
        (codes, rest) = rest.split_first_chunk()?;
        transport_codes = *codes;
    }
    let (&path_len, rest) = rest.split_first()?;
    let (hops, size) = (usize::from(path_len & 63), usize::from(path_len >> 6) + 1);
    if size > 3 || hops * size > 64 || rest.len() < hops * size {
        return None;
    }
    let (path, payload) = rest.split_at(hops * size);
    (payload.len() <= 184).then(|| Decoded {
        header,
        path_len,
        transport_codes,
        path: path.to_vec(),
        payload: payload.to_vec(),
    })
}

#[test]
fn decoder_agrees_with_the_rule() {
    let node = boot(Version::Current, Program::Repeater, 1);
    let mut state = 1u64;
    let mut random = || {
        // xorshift64
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut accepted = 0;
    for _ in 0..200_000 {
        let len = random() % 256;
        let mut frame: Vec<u8> = (0..len).map(|_| random() as u8).collect();
        if let Some(header) = frame.first_mut() {
            *header &= if random() % 8 == 0 { 0xff } else { 0x3f };
        }
        let stock = node.decode(&frame);
        accepted += u32::from(stock.is_some());
        assert_eq!(stock, decode(&frame), "{frame:02x?}");
    }
    assert!(accepted > 10_000);
}
