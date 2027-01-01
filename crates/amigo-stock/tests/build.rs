use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use amigo_stock::build::{Pins, Source, checkout, libraries_dir, verify};
use amigo_stock::{Error, Program, StockLib, Version};

fn empty_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn modified_tree_refused() {
    let dir = empty_dir("modified_tree");
    let origin = dir.join("origin");
    fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "--quiet"]);
    fs::write(origin.join("a.cpp"), "int a;\n").unwrap();
    fs::write(origin.join(".gitignore"), "*.o\n").unwrap();
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "--quiet", "-m", "one"]);
    let commit = git(&origin, &["rev-parse", "HEAD"]);
    let source = Source {
        release: "1".into(),
        url: origin.to_str().unwrap().into(),
        commit: commit.clone(),
        licence: "MIT".into(),
    };

    let tree = checkout("test", &source, &dir).unwrap();
    checkout("test", &source, &dir).expect("an unchanged tree is accepted again");

    let refused = |what: &str| {
        let error = checkout("test", &source, &dir).expect_err(what);
        assert!(matches!(error, Error::ModifiedTree(..)), "{what}: {error}");
    };
    fs::write(tree.join("a.cpp"), "int b;\n").unwrap();
    refused("a changed file");
    git(&tree, &["add", "."]);
    refused("a staged change");
    git(&tree, &["commit", "--quiet", "-m", "two"]);
    refused("another commit");
    git(&tree, &["reset", "--quiet", "--hard", &commit]);
    checkout("test", &source, &dir).expect("back at the pinned commit");
    fs::write(tree.join("extra.cpp"), "").unwrap();
    refused("a new file");
    fs::rename(tree.join("extra.cpp"), tree.join("extra.o")).unwrap();
    refused("a new file that git ignores");
    fs::remove_file(tree.join("extra.o")).unwrap();
    // The project's own repository is above this directory, and must not answer for it.
    fs::remove_dir_all(tree.join(".git")).unwrap();
    refused("a directory that is not a repository");
}

#[test]
fn missing_library_fails_with_command() {
    let command = "cargo run -p amigo-stock --bin build-stock";
    let dir = empty_dir("missing_library");
    let error = StockLib::open_in(&dir, Version::Current, Program::Repeater).unwrap_err();
    assert!(matches!(error, Error::Missing(_)), "{error}");
    assert!(error.to_string().contains(command), "{error}");
    assert!(
        format!("{error:?}").contains(command),
        "unwrap() must show it too"
    );

    // A library made from other pins, another shim or another recipe is no better than none.
    fs::write(dir.join("librepeater.so"), "").unwrap();
    fs::write(dir.join("inputs.txt"), "0000\n").unwrap();
    let error = StockLib::open_in(&dir, Version::Current, Program::Repeater).unwrap_err();
    assert!(matches!(error, Error::OutOfDate(_)), "{error}");
    assert!(error.to_string().contains(command), "{error}");
}

#[test]
fn fetched_sources_are_the_pinned_ones() {
    let pins = Pins::load().unwrap();
    // libraries_dir is target/stock/<version>.
    let sources = libraries_dir(Version::Current).join("../../stock-src");
    let meshcore = Version::ALL.map(|v| ("meshcore", pins.meshcore(v).unwrap()));
    let libraries = pins
        .library
        .iter()
        .map(|(name, source)| (name.as_str(), source));
    for (name, source) in meshcore.into_iter().chain(libraries) {
        let dir = sources.join(format!("{name}-{}", &source.commit[..12]));
        verify(&dir, &source.commit).unwrap();
    }
}
