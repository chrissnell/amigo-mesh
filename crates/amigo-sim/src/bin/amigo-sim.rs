//! Gives a recorded node the same events again, without the rest of the mesh.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::{env, fs};

use amigo_core::config::{EndpointKind, Profile};
use amigo_sim::core_node::CoreNode;
use amigo_sim::replay::Recording;

const USAGE: &str = "\
amigo-sim replay [--as KIND] --node NAME LOG
amigo-sim replay [--as KIND] RECORDING

Gives the events that a node of ours was given in a run to a new node, and compares what it does.
Exits with 1 if it does something else.

  LOG        The log of a run with AMIGO_RECORD=NAME. The recording is next to it.
  RECORDING  The recording itself, LOG with .NAME.jsonl in place of .log
  --as KIND  repeater (if not given), companion, sensor, or combined

The new node has the settings of a new node. Replay one with others in a test, with
Recording::replay.";

struct Command {
    profile: Profile,
    file: PathBuf,
}

fn main() -> ExitCode {
    let command = match parse(env::args().skip(1)) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("{error}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let recording = match read(&command.file) {
        Ok(recording) => recording,
        Err(error) => {
            eprintln!("{}: {error}", command.file.display());
            return ExitCode::from(2);
        }
    };
    let again = recording.replay(&mut CoreNode::new(command.profile));
    match recording.first_difference(&again) {
        None => {
            println!("the same in all {} steps", recording.steps.len());
            ExitCode::SUCCESS
        }
        Some(difference) => {
            println!("{difference}");
            ExitCode::FAILURE
        }
    }
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Command, String> {
    match args.next().as_deref() {
        Some("replay") => {}
        Some(other) => return Err(format!("no such command: {other}")),
        None => return Err("no command".to_owned()),
    }
    let (mut profile, mut node, mut file) = (Profile::Repeater, None, None);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--as" => profile = parse_profile(&value()?)?,
            "--node" => node = Some(value()?),
            _ if arg.starts_with('-') => return Err(format!("no such option: {arg}")),
            _ if file.is_some() => return Err("more than one file".to_owned()),
            _ => file = Some(PathBuf::from(arg)),
        }
    }
    let file = file.ok_or("no file")?;
    Ok(Command {
        profile,
        file: match node {
            Some(node) => file.with_extension(format!("{node}.jsonl")),
            None => file,
        },
    })
}

fn parse_profile(kind: &str) -> Result<Profile, String> {
    Ok(match kind {
        "repeater" => Profile::Repeater,
        "companion" => Profile::Companion,
        "sensor" => Profile::Sensor,
        "combined" => Profile::Combined(EndpointKind::Chat),
        _ => return Err(format!("no such kind of node: {kind}")),
    })
}

fn read(file: &Path) -> Result<Recording, String> {
    fs::metadata(file).map_err(|error| error.to_string())?;
    let recording = Recording::read(file).map_err(|error| error.to_string())?;
    match recording.steps.is_empty() {
        true => Err("there is nothing in it".to_owned()),
        false => Ok(recording),
    }
}
