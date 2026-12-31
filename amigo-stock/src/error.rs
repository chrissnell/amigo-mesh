use std::fmt;
use std::path::PathBuf;

/// The command that every message about a missing library names.
pub const BUILD_COMMAND: &str = "cargo run -p amigo-stock --bin build-stock";

pub enum Error {
    /// The library has not been built.
    Missing(PathBuf),
    /// The library was built from other inputs than the ones here now.
    OutOfDate(PathBuf),
    /// The library could not be loaded, or has the wrong interface.
    Load(PathBuf, String),
    /// A fetched source differs from its pinned commit.
    ModifiedTree(PathBuf, String),
    /// A command failed.
    Command(String, String),
    /// `stock.toml` could not be read.
    Config(String),
    Io(PathBuf, std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Missing(path) => {
                write!(
                    f,
                    "{} is missing. Build it with: {BUILD_COMMAND}",
                    path.display()
                )
            }
            Error::OutOfDate(path) => {
                write!(
                    f,
                    "{} is out of date. Build it again with: {BUILD_COMMAND}",
                    path.display()
                )
            }
            Error::Load(path, why) => write!(f, "cannot load {}: {why}", path.display()),
            Error::ModifiedTree(path, what) => write!(
                f,
                "{} is not the pinned source. Delete that directory and build again. Differences:\n{what}",
                path.display()
            ),
            Error::Command(command, output) => write!(f, "failed: {command}\n{output}"),
            Error::Config(why) => write!(f, "stock.toml: {why}"),
            Error::Io(path, why) => write!(f, "{}: {why}", path.display()),
        }
    }
}

/// The same text, so that a test that calls `unwrap` also shows the command to run.
impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for Error {}
