//! Builds the libraries: fetch the pinned sources, compile, link, and stamp the result with its inputs.
//!
//! This is a program and not a `build.rs`, so that a plain `cargo check` needs neither a C++ compiler nor
//! the network.

mod recipe;
mod source;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

pub use recipe::sanitizer_runtime;
pub use source::{Pins, Source, checkout, verify};

use crate::{Error, Version};

pub(crate) const POOL_DIR: &str = "pool";
const STAMP: &str = "inputs.txt";

/// Set to any value to use the libraries built with `build-stock --sanitize`.
pub const SANITIZE_VARIABLE: &str = "AMIGO_STOCK_SANITIZE";

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// The `target` directory of the repository, where everything built or fetched goes. It does not follow
/// `CARGO_TARGET_DIR`, so that fuzz targets and other workspaces find the same libraries.
pub fn target_dir() -> PathBuf {
    // This crate is in `crates/`.
    let repository = crate_dir().ancestors().nth(2);
    repository.unwrap_or(crate_dir()).join("target")
}

/// Whether the sanitized libraries are in use. They stay loaded until the process ends, because the
/// sanitizer reads the names of variables in them when it reports something.
pub(crate) fn sanitized() -> bool {
    std::env::var_os(SANITIZE_VARIABLE).is_some()
}

/// Where the built libraries of a version are.
pub fn libraries_dir(version: Version) -> PathBuf {
    variant_dir(version, sanitized())
}

fn variant_dir(version: Version, sanitize: bool) -> PathBuf {
    let suffix = if sanitize { "-sanitized" } else { "" };
    target_dir()
        .join("stock")
        .join(format!("{}{suffix}", version.name()))
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Build with the address and undefined behaviour sanitizers, into a directory of its own.
    pub sanitize: bool,
    /// Build even if nothing changed.
    pub force: bool,
}

/// Builds one version. Returns the directory, and whether anything was built.
pub fn build(version: Version, options: Options) -> Result<(PathBuf, bool), Error> {
    let pins = Pins::load()?;
    let sources = pins.checkout_all(version, &target_dir().join("stock-src"))?;

    let dir = variant_dir(version, options.sanitize);
    let stamp = format!("{}\n{}\n", inputs_hash()?, recipe::compiler_name()?);
    let complete = recipe::LIBRARIES
        .iter()
        .all(|name| dir.join(format!("lib{name}.so")).exists());
    if !options.force && complete && fs::read_to_string(dir.join(STAMP)).is_ok_and(|s| s == stamp) {
        return Ok((dir, false));
    }

    // Built elsewhere and moved into place, so a failed build leaves no half-made directory behind.
    let part = dir.with_extension("part");
    if part.exists() {
        fs::remove_dir_all(&part).map_err(|e| Error::Io(part.clone(), e))?;
    }
    fs::create_dir_all(&part).map_err(|e| Error::Io(part.clone(), e))?;
    recipe::run(&sources, &crate_dir().join("shim"), &part, options.sanitize)?;
    fs::write(part.join(STAMP), stamp).map_err(|e| Error::Io(part.clone(), e))?;
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|e| Error::Io(dir.clone(), e))?;
    }
    fs::rename(&part, &dir).map_err(|e| Error::Io(dir.clone(), e))?;
    Ok((dir, true))
}

/// A hash of everything here that decides what is built: the pins, the shim and the recipe.
pub fn inputs_hash() -> Result<String, Error> {
    static HASH: OnceLock<String> = OnceLock::new();
    if let Some(hash) = HASH.get() {
        return Ok(hash.clone());
    }
    let mut files = vec![crate_dir().join("stock.toml")];
    let shim = crate_dir().join("shim");
    for entry in fs::read_dir(&shim).map_err(|e| Error::Io(shim.clone(), e))? {
        files.push(entry.map_err(|e| Error::Io(shim.clone(), e))?.path());
    }
    files.sort();
    let mut hash = Sha256::new();
    hash.update(include_str!("recipe.rs"));
    for file in files {
        let bytes = fs::read(&file).map_err(|e| Error::Io(file.clone(), e))?;
        hash.update(file.file_name().unwrap_or_default().as_encoded_bytes());
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    let hash: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(HASH.get_or_init(|| hash).clone())
}

/// The inputs a built directory was made from.
pub(crate) fn stamped_inputs(dir: &Path) -> Option<String> {
    let stamp = fs::read_to_string(dir.join(STAMP)).ok()?;
    stamp.lines().next().map(str::to_owned)
}
