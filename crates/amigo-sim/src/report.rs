//! Seeds and versions to run with, and what a failing run tells.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};

use amigo_radio::Instant;
use amigo_stock::Version;

use crate::checks::{Check, Violation};
use crate::log::first_difference;
use crate::world::World;

fn number(name: &str) -> Option<u64> {
    let value = env::var(name).ok()?;
    match value.parse() {
        Ok(number) => Some(number),
        Err(_) => panic!("{name}={value:?} is not a number"),
    }
}

/// The seeds that a test runs with: `AMIGO_SEED` alone, or as many as `AMIGO_SEEDS` says, or one.
pub fn seeds() -> Vec<u64> {
    match number("AMIGO_SEED") {
        Some(seed) => vec![seed],
        None => (1..=number("AMIGO_SEEDS").unwrap_or(1)).collect(),
    }
}

/// The MeshCore versions to run with, from `AMIGO_STOCK`. The current one if it is not set.
pub fn stock_versions() -> Vec<Version> {
    let names = env::var("AMIGO_STOCK").unwrap_or_else(|_| "current".to_owned());
    let version = |name: &str| {
        Version::ALL
            .into_iter()
            .find(|version| version.name() == name)
            .unwrap_or_else(|| panic!("AMIGO_STOCK: there is no version {name:?}"))
    };
    names.split(',').map(version).collect()
}

/// Runs a scenario twice with the same seed, with all its checks, and compares the logs (K12).
pub fn repeats(seed: u64, scenario: impl Fn(&mut World)) -> Result<(), Violation> {
    let run = || {
        let mut world = World::new(seed);
        scenario(&mut world);
        world.finish();
        world
    };
    let (first, second) = (run(), run());
    if first.log().hash() == second.log().hash() {
        return Ok(());
    }
    let difference = first_difference(&first.log().text(), &second.log().text());
    Err(Violation {
        check: Check::K12,
        at: Instant::from_micros(0),
        node: String::new(),
        what: format!("seed {seed}, {}", difference.unwrap_or_default()),
    })
}

/// The same, and panics if the logs differ.
pub fn check_repeatable(seed: u64, scenario: impl Fn(&mut World)) {
    if let Err(violation) = repeats(seed, scenario) {
        panic!(
            "{violation}\nTo repeat it, from the repository root:\n  {}",
            command(seed)
        );
    }
}

/// The name of the running test, as its test program knows it.
fn test_name() -> Option<String> {
    // cargo-nextest runs each test in a process of its own, and says which.
    env::var("NEXTEST_TEST_NAME").ok().or_else(|| {
        let thread = std::thread::current();
        thread.name().filter(|n| *n != "main").map(str::to_owned)
    })
}

/// The test program, without the hash that Cargo adds to its name.
fn program() -> String {
    let file = env::current_exe().unwrap_or_default();
    let stem = file.file_stem().unwrap_or_default().to_string_lossy();
    match stem.rsplit_once('-') {
        Some((name, hash)) if hash.len() == 16 => name.to_owned(),
        _ => stem.into_owned(),
    }
}

/// The command that runs this test again with this seed.
pub(crate) fn command(seed: u64) -> String {
    let mut command = String::new();
    if let Ok(toolchain) = env::var("RUSTUP_TOOLCHAIN") {
        // Another cargo may be first on PATH.
        command += &format!(
            "PATH=\"$(dirname \"$(rustup which --toolchain {toolchain} cargo)\"):$PATH\" "
        );
    }
    command += &format!("AMIGO_SEED={seed} ");
    if let Ok(versions) = env::var("AMIGO_STOCK") {
        command += &format!("AMIGO_STOCK={versions} ");
    }
    let package = env::var("CARGO_PKG_NAME").unwrap_or_else(|_| "amigo-sim".to_owned());
    let program = program();
    command += &format!("cargo nextest run --locked -p {package} --all-features");
    if !cfg!(debug_assertions) {
        command += " --release";
    }
    if program == package.replace('-', "_") {
        command += " --lib";
    } else {
        command += &format!(" --test {program}");
    }
    if let Some(test) = test_name() {
        command += &format!(" -E 'test(={test})'");
    }
    command
}

pub(crate) fn log_directory() -> PathBuf {
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repository = package.ancestors().nth(2).unwrap_or(package);
    repository.join("target/sim-logs")
}

/// A file for the log of a run. The second run of a test with the same seed gets another name.
pub(crate) fn log_path(seed: u64) -> PathBuf {
    thread_local! {
        static USED: RefCell<BTreeMap<String, u32>> = const { RefCell::new(BTreeMap::new()) };
    }
    let test = test_name().unwrap_or_else(|| "run".to_owned());
    let name = format!("{}-{}-{seed}", program(), test.replace("::", "-"));
    let count = USED.with_borrow_mut(|used| {
        let count = used.entry(name.clone()).or_default();
        *count += 1;
        *count
    });
    let file = if count == 1 {
        format!("{name}.log")
    } else {
        format!("{name}-{count}.log")
    };
    log_directory().join(file)
}
