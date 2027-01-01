//! Builds the stock libraries into `target/stock/`, if their inputs changed.

use std::process::ExitCode;

use amigo_stock::build::{self, Options, SANITIZE_VARIABLE};
use amigo_stock::{Error, Version};

const USAGE: &str = "usage: build-stock [--sanitize] [--force] [current] [previous]

Builds both versions if none is named.
  --sanitize  build with the address and undefined behaviour sanitizers, beside the normal libraries
  --force     build even if nothing changed";

fn main() -> ExitCode {
    let mut options = Options::default();
    let mut versions = Vec::new();
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--sanitize" => options.sanitize = true,
            "--force" => options.force = true,
            name => match Version::ALL.into_iter().find(|v| v.name() == name) {
                Some(version) => versions.push(version),
                None => {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                }
            },
        }
    }
    if versions.is_empty() {
        versions.extend(Version::ALL);
    }
    match run(&versions, options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(versions: &[Version], options: Options) -> Result<(), Error> {
    for &version in versions {
        let (dir, built) = build::build(version, options)?;
        println!(
            "{} {}",
            if built { "built" } else { "up to date:" },
            dir.display()
        );
    }
    if options.sanitize {
        let load = if cfg!(target_os = "macos") {
            "DYLD_INSERT_LIBRARIES"
        } else {
            "LD_PRELOAD"
        };
        // Several copies of one library are intended, so the check for them is off.
        println!(
            "Run a test program from target/ (not through cargo) with these libraries by setting:\n  \
             {SANITIZE_VARIABLE}=1 ASAN_OPTIONS=detect_odr_violation=0:detect_leaks=0 {load}={}",
            build::sanitizer_runtime()?
        );
    }
    Ok(())
}
