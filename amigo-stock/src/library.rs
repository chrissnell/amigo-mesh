//! Finding a built library, and handing out private copies of it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use crate::{Error, build};

/// Which release of MeshCore. `stock.toml` holds the commits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Version {
    Current,
    Previous,
}

impl Version {
    pub const ALL: [Version; 2] = [Version::Current, Version::Previous];

    pub fn name(self) -> &'static str {
        match self {
            Version::Current => "current",
            Version::Previous => "previous",
        }
    }
}

/// One of stock's programs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Program {
    Repeater,
    Sensor,
    Room,
    Companion,
}

impl Program {
    pub const ALL: [Program; 4] = [
        Program::Repeater,
        Program::Sensor,
        Program::Room,
        Program::Companion,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Program::Repeater => "repeater",
            Program::Sensor => "sensor",
            Program::Room => "room",
            Program::Companion => "companion",
        }
    }
}

/// One program of one version, built and up to date.
#[derive(Clone, Debug)]
pub struct StockLib {
    file: PathBuf,
    version: Version,
    program: Program,
}

impl StockLib {
    /// Fails, naming the build command, if the library is missing or was built from other inputs.
    pub fn open(version: Version, program: Program) -> Result<StockLib, Error> {
        Self::open_in(&build::libraries_dir(version), version, program)
    }

    #[doc(hidden)]
    pub fn open_in(dir: &Path, version: Version, program: Program) -> Result<StockLib, Error> {
        Ok(StockLib {
            file: find(dir, program.name())?,
            version,
            program,
        })
    }

    pub fn version(&self) -> Version {
        self.version
    }

    pub fn program(&self) -> Program {
        self.program
    }

    /// The built file. Load nodes with [`crate::StockNode::boot`], not from here.
    pub fn path(&self) -> &Path {
        &self.file
    }
}

pub(crate) fn find(dir: &Path, name: &str) -> Result<PathBuf, Error> {
    let file = dir.join(format!("lib{name}.so"));
    if !file.exists() {
        return Err(Error::Missing(file));
    }
    static INPUTS: OnceLock<String> = OnceLock::new();
    let inputs = match INPUTS.get() {
        Some(inputs) => inputs,
        None => {
            let inputs = build::inputs_hash()?;
            INPUTS.get_or_init(|| inputs)
        }
    };
    if build::stamped_inputs(dir).as_deref() != Some(inputs) {
        return Err(Error::OutOfDate(file));
    }
    Ok(file)
}

/// The right to load one file of the pool. Opening one file twice in a process gives one shared node, so
/// no two leases in a process name the same file. Files are kept and used again, because the first use of
/// a new file is slow on macOS.
#[derive(Debug)]
pub(crate) struct Lease {
    library: PathBuf,
    slot: usize,
    pub file: PathBuf,
}

type InUse = BTreeMap<PathBuf, BTreeSet<usize>>;

fn in_use() -> MutexGuard<'static, InUse> {
    static IN_USE: Mutex<InUse> = Mutex::new(BTreeMap::new());
    IN_USE.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Lease {
    pub fn take(library: &Path) -> Result<Lease, Error> {
        let mut in_use = in_use();
        let slots = in_use.entry(library.to_owned()).or_default();
        let slot = (0..).find(|n| !slots.contains(n)).unwrap_or(slots.len());
        let file = pool_file(library, slot)?;
        slots.insert(slot);
        Ok(Lease {
            library: library.to_owned(),
            slot,
            file,
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if build::sanitized() {
            return; // its file is still loaded
        }
        if let Some(slots) = in_use().get_mut(&self.library) {
            slots.remove(&self.slot);
        }
    }
}

fn pool_file(library: &Path, slot: usize) -> Result<PathBuf, Error> {
    let pool = library.with_file_name(build::POOL_DIR);
    let stem = library.file_stem().unwrap_or_default().to_string_lossy();
    let file = pool.join(format!("{stem}-{slot}.so"));
    if !file.exists() {
        // Another process may be doing the same. Renaming makes the finished file appear at once.
        let part = pool.join(format!("{stem}-{slot}.{}.part", std::process::id()));
        fs::create_dir_all(&pool).map_err(|e| Error::Io(pool.clone(), e))?;
        fs::copy(library, &part).map_err(|e| Error::Io(part.clone(), e))?;
        fs::rename(&part, &file).map_err(|e| Error::Io(file.clone(), e))?;
    }
    Ok(file)
}
