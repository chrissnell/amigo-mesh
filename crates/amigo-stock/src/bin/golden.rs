//! Writes `testdata/golden/` again from the current stock version, or checks it.

use std::path::Path;
use std::process::ExitCode;

use amigo_stock::{Version, golden};

const USAGE: &str = "usage: golden [--check]

Writes testdata/golden/. With --check, writes nothing and fails if the files differ.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let check = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => false,
        ["--check"] => true,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .with_file_name("testdata")
        .join("golden");
    match run(&dir, check) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(dir: &Path, check: bool) -> Result<(), Box<dyn std::error::Error>> {
    let files = golden::files(Version::Current)?;
    if !check {
        std::fs::create_dir_all(dir)?;
    }
    for (name, text) in files {
        let path = dir.join(&name);
        if !check {
            std::fs::write(&path, &text)?;
            println!("{name}: {} lines", text.lines().count());
            continue;
        }
        let kept =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if kept != text {
            let line = kept
                .lines()
                .zip(text.lines())
                .take_while(|(a, b)| a == b)
                .count()
                + 1;
            return Err(format!(
                "{} differs from what stock gives now, from line {line}",
                path.display()
            )
            .into());
        }
    }
    Ok(())
}
