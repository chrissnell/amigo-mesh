//! Region commands: how they are read, and the lines of a `region load`.

use core::fmt;

use amigo_radio::{Duration, Instant};

use super::parse::{Parts, Refusal, until_zero};
use super::reply::Reply;
use crate::types::{Origin, RegionId, RegionMeta};

/// Names are as they were typed, and not checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionCommand<'a> {
    /// All regions, as a tree.
    Tree,
    /// Add several regions. Read them with [`definitions`].
    Define(&'a str),
    /// Begin a [`RegionLoad`]. No reply.
    Load,
    Save,
    AllowFloods(&'a str, bool),
    Get(&'a str),
    Home,
    SetHome(&'a str),
    Default,
    /// `None` is no region.
    SetDefault(Option<&'a str>),
    Put {
        name: &'a str,
        /// `None` is the wildcard.
        parent: Option<&'a str>,
    },
    Remove(&'a str),
    /// The names of those that allow floods, or of those that deny them.
    List {
        allowed: bool,
    },
}

impl<'a> RegionCommand<'a> {
    /// Reads a line that starts with `region` (`CommonCLI.cpp:902-1040`).
    pub(super) fn read(command: &'a str) -> Result<Self, Refusal<'a>> {
        if let Some(regions) = command.strip_prefix("region def")
            && (regions.is_empty() || regions.starts_with(' '))
        {
            let regions = regions.trim_matches(' ');
            return if regions.is_empty() {
                Err(Refusal::Text("Err - empty def"))
            } else {
                Ok(Self::Define(regions))
            };
        }

        let mut parts = Parts::new(command, ' ').skip(1);
        let Some(action) = parts.next() else {
            return Ok(Self::Tree);
        };
        let (name, parent) = (parts.next(), parts.next());
        Ok(match (action, name) {
            ("load", _) => Self::Load,
            ("save", _) => Self::Save,
            ("allowf", Some(name)) => Self::AllowFloods(name, true),
            ("denyf", Some(name)) => Self::AllowFloods(name, false),
            ("get", Some(name)) => Self::Get(name),
            ("home", Some(name)) => Self::SetHome(name),
            ("home", None) => Self::Home,
            ("default", Some("<null>")) => Self::SetDefault(None),
            ("default", Some(name)) => Self::SetDefault(Some(name)),
            ("default", None) => Self::Default,
            ("put", Some(name)) => Self::Put { name, parent },
            ("remove", Some(name)) => Self::Remove(name),
            ("list", Some("allowed")) => Self::List { allowed: true },
            ("list", Some("denied")) => Self::List { allowed: false },
            ("list", Some(_)) => return Err(Refusal::Text("Err - use 'allowed' or 'denied'")),
            _ => return Err(Refusal::Text("Err - ??")),
        })
    }
}

/// One region of a `region def`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Definition<'a> {
    pub name: &'a str,
    /// Put the next region below the one that starts like this. Otherwise it goes below this one.
    pub jump: Option<&'a str>,
}

/// The regions of a [`RegionCommand::Define`]. The first goes below the wildcard. MeshCore keeps
/// those before an error, so carry them out one by one.
pub fn definitions(
    regions: &str,
) -> impl Iterator<Item = Result<Definition<'_>, Refusal<'static>>> {
    regions
        .split(' ')
        .filter(|region| !region.is_empty())
        .map(|region| match region.split_once(['|', ',']) {
            Some(("", _)) => Err(Refusal::Text("Err - empty name")),
            Some((_, "")) => Err(Refusal::Text("Err - empty jump")),
            Some((name, jump)) => Ok(Definition {
                name,
                jump: Some(jump),
            }),
            None => Ok(Definition {
                name: region,
                jump: None,
            }),
        })
}

/// The regions that somebody far away needs to reach this node: the default, and during a trial
/// also the old one, to which the node may return.
///
/// Over the mesh, `region remove` is refused for them, and `region load` if one is not in the
/// list. Empty for all others, who can repair it on the spot.
pub fn kept(meta: &RegionMeta, origin: Origin) -> impl Iterator<Item = RegionId> + use<> {
    let trial = meta.trial.map(|trial| [trial.old, trial.new]);
    let all = [meta.default]
        .into_iter()
        .chain(trial.into_iter().flatten());
    all.flatten().filter(move |_| origin.is_remote())
}

/// Answer to a `region remove` of one that must stay.
pub const REMOVE_REFUSED: &str = "Err - default region, use USB";
/// Answer to a `region load` without one that must stay.
pub const LOAD_REFUSED: &str = "Err - default region missing";

/// Another `region load` has not ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InProgress;

impl fmt::Display for InProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Err - region load in progress")
    }
}

impl core::error::Error for InProgress {}

/// The deepest region in a `region load`.
const DEPTH: usize = 7;

/// A `region load`, from the command to the blank line that ends it.
///
/// A node has one of these. It takes the lines of whoever began it, and nobody else's. MeshCore
/// takes the lines of everybody. After a minute of silence it ends without effect.
#[derive(Debug, Default)]
pub struct RegionLoad {
    active: Option<Active>,
}

#[derive(Debug)]
struct Active {
    origin: Origin,
    last_line: Instant,
    ignored: u32,
    /// The last region at each depth, from the wildcard down.
    above: [Option<RegionId>; DEPTH + 1],
}

/// What a line means while a [`RegionLoad`] is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadStep<'a> {
    /// Add this region, and report it with [`RegionLoad::added`] or [`RegionLoad::ignored`]. No
    /// reply.
    Region(LoadRegion<'a>),
    /// Nothing to do, and no reply.
    Ignored,
    /// The list is complete. Answer with [`loaded`].
    End {
        /// Lines without effect.
        ignored: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadRegion<'a> {
    pub depth: usize,
    pub parent: RegionId,
    pub name: &'a str,
    /// For a new region. One that exists already keeps what it has.
    pub allow_floods: bool,
}

impl RegionLoad {
    /// Ends without effect after this long without a line.
    pub const SILENCE: Duration = Duration::from_secs(60);

    pub const fn new() -> Self {
        Self { active: None }
    }

    /// Whether one is active, and its list is still needed.
    pub fn is_active(&self, now: Instant) -> bool {
        let active = self.active.as_ref();
        active.is_some_and(|active| now.since(active.last_line) < Self::SILENCE)
    }

    /// Starts with an empty list.
    pub fn begin(&mut self, origin: Origin, now: Instant) -> Result<(), InProgress> {
        if self.is_active(now) {
            return Err(InProgress);
        }
        let mut above = [None; DEPTH + 1];
        if let Some(top) = above.first_mut() {
            *top = Some(RegionId::WILDCARD);
        }
        self.active = Some(Active {
            origin,
            last_line: now,
            ignored: 0,
            above,
        });
        Ok(())
    }

    /// Offer every line here first, with its spaces and its prefix. `None` if it does not belong
    /// to a load, and is a command.
    pub fn line<'a>(
        &mut self,
        line: &'a str,
        origin: Origin,
        now: Instant,
    ) -> Option<LoadStep<'a>> {
        if !self.is_active(now) {
            self.active = None;
        }
        let active = self.active.as_mut().filter(|load| load.origin == origin)?;
        active.last_line = now;
        let line = until_zero(line);
        if line.trim_start_matches(' ').is_empty() {
            let ignored = active.ignored;
            self.active = None;
            return Some(LoadStep::End { ignored });
        }
        let region = active.region(line);
        if region.is_none() {
            active.ignored += 1;
        }
        Some(region.map_or(LoadStep::Ignored, LoadStep::Region))
    }

    /// The region of the last step is in the list, with this number.
    pub fn added(&mut self, region: &LoadRegion<'_>, id: RegionId) {
        let above = self.active.as_mut().map(|active| &mut active.above);
        if let Some(at) = above.and_then(|above| above.get_mut(region.depth)) {
            *at = Some(id);
        }
    }

    /// The region of the last step could not be added. Those below it go below the one before
    /// it, as in MeshCore.
    pub const fn ignored(&mut self) {
        if let Some(active) = &mut self.active {
            active.ignored += 1;
        }
    }
}

impl Active {
    /// `simple_repeater/MyMesh.cpp:1342-1364`. A line without a space in front is not a region.
    fn region<'a>(&self, line: &'a str) -> Option<LoadRegion<'a>> {
        let text = line.trim_start_matches(' ');
        let depth = line.len() - text.len();
        if depth > DEPTH {
            return None;
        }
        let parent = *self.above.get(depth.checked_sub(1)?)?;
        let end = text.find(|c| !is_name_char(c)).unwrap_or(text.len());
        let (name, flags) = text.split_at_checked(end)?;
        // The list that `region` prints marks the home region like this. MeshCore makes it part
        // of the name.
        let name = name.strip_suffix('^').unwrap_or(name);
        let mut flags = flags.chars();
        flags.next();
        (!name.is_empty()).then_some(LoadRegion {
            depth,
            parent: parent?,
            name,
            allow_floods: flags.as_str().contains('F'),
        })
    }
}

/// `RegionMap.cpp:52`. All of `[ \ ] ^ _ { | } ~` are among them, and everything but ASCII.
fn is_name_char(c: char) -> bool {
    matches!(c, '-' | '$' | '#' | '0'..='9' | 'A'..)
}

/// Writes the answer after the last line of a `region load`.
pub fn loaded(regions: usize, ignored: u32, reply: &mut Reply) {
    reply.push_args(format_args!("OK - loaded {regions} regions"));
    if ignored > 0 {
        reply.push_args(format_args!(", {ignored} ignored"));
    }
}
