//! Shows the log of a node in plain sentences, from its USB port or from a saved file.
//!
//! It sends nothing to the node, and needs no network.

mod explain;
mod names;
mod port;
mod view;

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::ExitCode;
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use names::Place;
use view::{Shown, View};

const USAGE: &str = "\
Shows the log of a node in plain sentences.

Usage: log-view [OPTIONS] FILE|PORT|-

  FILE           a saved log
  PORT           the USB port of the node, such as /dev/cu.usbmodem101
  -              read from another program

  --explain      explain each type of packet, route and reason when it comes first
  --map FILE     take names from a saved copy of the public map (JSON)
  --near LAT,LON leave out nodes that are far from here
  --within KM    how far that is (100)

Nothing is sent to the node. It must be set to `set usb.log details` before, in a terminal.
A name with a question mark is the only known node with this prefix. It can be another one.";

/// The lines of one packet come faster than this.
const PAUSE: Duration = Duration::from_millis(400);
const WITHIN_KM: f64 = 100.0;

struct Options {
    source: String,
    map: Option<String>,
    near: Option<Place>,
    within: f64,
    explains: bool,
}

fn options(args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut args = args;
    let mut options = Options {
        source: String::new(),
        map: None,
        near: None,
        within: WITHIN_KM,
        explains: false,
    };
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--explain" => options.explains = true,
            "--map" => options.map = Some(value()?),
            "--near" => {
                let place = Place::parse(&value()?);
                options.near = Some(place.ok_or("--near needs degrees, such as 12.5,-45.25")?);
            }
            "--within" => {
                let km = value()?.parse().ok().filter(|km| *km > 0.0);
                options.within = km.ok_or("--within needs a number of kilometres")?;
            }
            _ if arg.starts_with("--") => return Err(format!("unknown option {arg}")),
            _ if !options.source.is_empty() => return Err("only one log at a time".into()),
            _ => options.source = arg,
        }
    }
    match options.source.is_empty() {
        true => Err("name a file or a port; see --help".into()),
        false => Ok(Some(options)),
    }
}

/// The time of day while it happens, and otherwise how long the node was running.
enum Time {
    Now { offset: i64 },
    Uptime,
}

impl Time {
    fn now() -> Self {
        // The standard library does not know the time zone.
        let zone = std::process::Command::new("date").arg("+%z").output();
        let zone = zone
            .ok()
            .and_then(|zone| String::from_utf8(zone.stdout).ok());
        let zone = zone.and_then(|zone| zone.trim().parse::<i64>().ok());
        let zone = zone.unwrap_or(0);
        Self::Now {
            offset: (zone / 100 * 60 + zone % 100) * 60,
        }
    }

    fn show(&self, uptime: Option<u64>) -> String {
        let of_day = |seconds: i64| {
            let seconds = seconds.rem_euclid(86_400);
            let (hours, minutes) = (seconds / 3600, seconds / 60 % 60);
            format!("{hours:02}:{minutes:02}:{:02}", seconds % 60)
        };
        match (self, uptime) {
            (Self::Now { offset }, _) => {
                let now = SystemTime::now().duration_since(UNIX_EPOCH);
                let now = now.map_or(0, |now| now.as_secs());
                of_day(i64::try_from(now).unwrap_or(0) + offset)
            }
            (Self::Uptime, Some(ms)) => {
                let seconds = i64::try_from(ms / 1000).unwrap_or(0);
                format!("{} d {}", seconds / 86_400, of_day(seconds))
            }
            (Self::Uptime, None) => " ".repeat(12),
        }
    }
}

fn read_lines(from: impl Read, lines: &SyncSender<io::Result<String>>) {
    let mut from = BufReader::new(from);
    loop {
        let mut line = Vec::new();
        let line = match from.read_until(b'\n', &mut line) {
            Ok(0) => return,
            Ok(_) => Ok(String::from_utf8_lossy(&line).into_owned()),
            Err(error) => Err(error),
        };
        let is_last = line.is_err();
        if lines.send(line).is_err() || is_last {
            return;
        }
    }
}

fn run(options: Options) -> Result<(), String> {
    let mut view = View::default();
    view.explains = options.explains;
    view.names.near = options.near.map(|here| (here, options.within));
    if let Some(path) = options.map {
        let json = fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
        let count = view.names.read_map(&json);
        let count = count.map_err(|error| format!("{path}: {error}"))?;
        eprintln!("{count} nodes in the map");
    }

    let source = options.source;
    let (is_port, from): (bool, Box<dyn Read + Send>) = if source == "-" {
        (false, Box::new(io::stdin()))
    } else {
        let (is_port, file) = port::open(&source).map_err(|error| format!("{source}: {error}"))?;
        (is_port, Box::new(file))
    };
    let time = if is_port { Time::now() } else { Time::Uptime };
    let (to, lines) = sync_channel(1000);
    thread::spawn(move || read_lines(from, &to));

    let mut shown: Vec<Shown> = Vec::new();
    loop {
        let is_end = match lines.recv_timeout(PAUSE) {
            Ok(line) => {
                let line = line.map_err(|error| format!("{source}: {error}"))?;
                view.line(&line, &mut shown);
                false
            }
            Err(RecvTimeoutError::Timeout) => {
                view.flush(&mut shown);
                false
            }
            Err(RecvTimeoutError::Disconnected) => {
                view.flush(&mut shown);
                true
            }
        };
        let mut out = io::stdout().lock();
        for (at, text) in shown.drain(..) {
            if writeln!(out, "{}  {text}", time.show(at)).is_err() {
                // Whoever reads this has seen enough.
                return Ok(());
            }
        }
        if is_end {
            return match is_port {
                true => Err(format!("{source}: the node is gone")),
                false => Ok(()),
            };
        }
    }
}

fn main() -> ExitCode {
    let result = match options(std::env::args().skip(1)) {
        Ok(Some(options)) => run(options),
        Ok(None) => {
            println!("{USAGE}");
            Ok(())
        }
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("log-view: {error}");
            ExitCode::FAILURE
        }
    }
}
