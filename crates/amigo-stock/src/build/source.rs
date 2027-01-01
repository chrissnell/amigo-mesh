//! The pinned sources: fetching them, and refusing a copy that was changed.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::{Error, Version};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// For people. The commit decides.
    pub release: String,
    pub url: String,
    pub commit: String,
    pub licence: String,
}

/// The contents of `stock.toml`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pins {
    pub meshcore: BTreeMap<String, Source>,
    pub library: BTreeMap<String, Source>,
}

/// Where each checked source is.
pub struct Sources {
    pub meshcore: PathBuf,
    library: BTreeMap<String, PathBuf>,
}

impl Sources {
    pub fn library(&self, name: &str) -> Result<&Path, Error> {
        self.library
            .get(name)
            .map(PathBuf::as_path)
            .ok_or_else(|| Error::Config(format!("no [library.{name}]")))
    }
}

impl Pins {
    pub fn load() -> Result<Pins, Error> {
        let path = super::crate_dir().join("stock.toml");
        let text = fs::read_to_string(&path).map_err(|e| Error::Io(path, e))?;
        let pins: Pins = toml::from_str(&text).map_err(|e| Error::Config(e.to_string()))?;
        for source in pins.meshcore.values().chain(pins.library.values()) {
            if source.commit.len() != 40 || !source.commit.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(Error::Config(format!(
                    "{} is not a full commit",
                    source.commit
                )));
            }
        }
        Ok(pins)
    }

    pub fn meshcore(&self, version: Version) -> Result<&Source, Error> {
        self.meshcore
            .get(version.name())
            .ok_or_else(|| Error::Config(format!("no [meshcore.{}]", version.name())))
    }

    pub(super) fn checkout_all(&self, version: Version, into: &Path) -> Result<Sources, Error> {
        let library = self
            .library
            .iter()
            .map(|(name, source)| Ok((name.clone(), checkout(name, source, into)?)))
            .collect::<Result<_, Error>>()?;
        Ok(Sources {
            meshcore: checkout("meshcore", self.meshcore(version)?, into)?,
            library,
        })
    }
}

/// Makes sure an unmodified copy of the pinned commit is there, and returns its directory.
pub fn checkout(name: &str, source: &Source, into: &Path) -> Result<PathBuf, Error> {
    let dir = into.join(format!("{name}-{}", &source.commit[..12]));
    if !dir.exists() {
        println!("fetching {name} {} from {}", source.release, source.url);
        let part = into.join(format!("{name}.{}.part", std::process::id()));
        if part.exists() {
            fs::remove_dir_all(&part).map_err(|e| Error::Io(part.clone(), e))?;
        }
        fs::create_dir_all(&part).map_err(|e| Error::Io(part.clone(), e))?;
        git(&part, &["init", "--quiet"])?;
        git(
            &part,
            &[
                "fetch",
                "--quiet",
                "--depth",
                "1",
                &source.url,
                &source.commit,
            ],
        )?;
        git(&part, &["checkout", "--quiet", "--detach", &source.commit])?;
        fs::rename(&part, &dir).map_err(|e| Error::Io(dir.clone(), e))?;
    }
    verify(&dir, &source.commit)?;
    Ok(dir)
}

/// Refuses a source that is not exactly the pinned commit: another commit, a changed file, or an extra one.
pub fn verify(dir: &Path, commit: &str) -> Result<(), Error> {
    // Without this check, git would look for a repository in the directories above.
    if !dir.join(".git").exists() {
        return Err(Error::ModifiedTree(
            dir.to_owned(),
            "it has no .git directory".into(),
        ));
    }
    let head = git(dir, &["rev-parse", "HEAD"])?;
    if head.trim() != commit {
        return Err(Error::ModifiedTree(
            dir.to_owned(),
            format!("it is at {}, not {commit}", head.trim()),
        ));
    }
    let changes = git(
        dir,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored",
        ],
    )?;
    if changes.is_empty() {
        Ok(())
    } else {
        Err(Error::ModifiedTree(dir.to_owned(), changes))
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String, Error> {
    let shown = format!("git -C {} {}", dir.display(), args.join(" "));
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        // The user's own settings must not change what is checked out.
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.excludesFile=",
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .map_err(|e| Error::Command(shown.clone(), e.to_string()))?;
    if !output.status.success() {
        return Err(Error::Command(
            shown,
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
