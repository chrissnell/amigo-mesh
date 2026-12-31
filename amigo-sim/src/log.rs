//! The log of a run: one line for each thing that happened, starting with the time in seconds.

use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use amigo_radio::Instant;
use sha2::{Digest, Sha256};

/// Lines beyond this many bytes go to the file, so that long runs do not fill the memory.
const IN_MEMORY: usize = 64 << 20;

#[derive(Debug)]
pub struct Log {
    path: PathBuf,
    /// Whether the start of the log is in the file already.
    spilled: bool,
    text: String,
    hash: Sha256,
    lines: u64,
}

impl Log {
    pub(crate) fn new(path: PathBuf) -> Log {
        Log {
            path,
            spilled: false,
            text: String::new(),
            hash: Sha256::new(),
            lines: 0,
        }
    }

    pub(crate) fn line(&mut self, now: Instant, what: fmt::Arguments<'_>) {
        use fmt::Write as _;
        let start = self.text.len();
        let us = now.as_micros();
        writeln!(self.text, "{}.{:06} {what}", us / 1_000_000, us % 1_000_000)
            .expect("writing to a string works");
        self.hash.update(&self.text.as_bytes()[start..]);
        self.lines += 1;
        if self.text.len() > IN_MEMORY {
            self.write();
        }
    }

    /// Writes what is not in the file yet. Returns the file.
    pub fn write(&mut self) -> &Path {
        let text = std::mem::take(&mut self.text);
        if let Err(error) = append(&self.path, !self.spilled, &text) {
            panic!("cannot write {}: {error}", self.path.display());
        }
        self.spilled = true;
        &self.path
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Two logs with the same hash are the same.
    pub fn hash(&self) -> [u8; 32] {
        self.hash.clone().finalize().into()
    }

    pub fn len(&self) -> u64 {
        self.lines
    }

    pub fn is_empty(&self) -> bool {
        self.lines == 0
    }

    /// All of it.
    pub fn text(&self) -> String {
        let start = if self.spilled {
            fs::read_to_string(&self.path)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", self.path.display()))
        } else {
            String::new()
        };
        start + &self.text
    }
}

fn append(path: &Path, new: bool, text: &str) -> std::io::Result<()> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(new)
        .append(!new)
        .open(path)?;
    file.write_all(text.as_bytes())
}

/// The first line in which two logs differ.
pub fn first_difference(a: &str, b: &str) -> Option<String> {
    let (mut a, mut b) = (a.lines(), b.lines());
    for n in 1.. {
        let (x, y) = (a.next(), b.next());
        if x != y {
            let show = |line: Option<&str>| line.unwrap_or("(the end)").to_owned();
            return Some(format!("line {n}:\n  {}\n  {}", show(x), show(y)));
        }
        x?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_goes_on_after_it_was_written() {
        let path = crate::report::log_directory().join("log-test.log");
        let mut log = Log::new(path.clone());
        let mut whole = Log::new(path.with_extension("other"));
        for n in 0..4 {
            log.line(
                Instant::from_micros(n * 1_500_000),
                format_args!("line {n}"),
            );
            whole.line(
                Instant::from_micros(n * 1_500_000),
                format_args!("line {n}"),
            );
            if n % 2 == 1 {
                log.write();
            }
        }
        assert_eq!(
            log.text(),
            "0.000000 line 0\n1.500000 line 1\n3.000000 line 2\n4.500000 line 3\n"
        );
        assert_eq!((log.text(), log.hash()), (whole.text(), whole.hash()));
        assert_eq!((log.len(), whole.len()), (4, 4));
        // A new run replaces the file.
        let mut next = Log::new(path);
        next.line(Instant::from_micros(0), format_args!("new"));
        next.write();
        assert_eq!(next.text(), "0.000000 new\n");
    }

    #[test]
    fn difference_is_found() {
        assert_eq!(first_difference("a\nb\n", "a\nb\n"), None);
        assert_eq!(
            first_difference("a\nb\n", "a\nc\n").unwrap(),
            "line 2:\n  b\n  c"
        );
        assert_eq!(
            first_difference("a\n", "a\nc\n").unwrap(),
            "line 2:\n  (the end)\n  c"
        );
    }
}
