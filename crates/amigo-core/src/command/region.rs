//! Region commands, and the lines of a `region load`.
//!
//! [`RegionCommand::run`] changes the table through [`RegionTable`]. What takes longer, it leaves
//! to the caller.

use amigo_radio::{Duration, Instant};

use super::parse::{Parts, Refusal, until_zero};
use super::reply::Reply;
use crate::event::{RegionEdit, RegionError};
use crate::region::{OldDefault, Regions, RegionsMut, WILDCARD_NAME};
use crate::types::{Origin, RegionId, RegionMeta, RegionRow};

/// Names are as they were typed, and not checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionCommand<'a> {
    /// All regions, as a tree.
    Tree,
    /// Add several regions, with spaces between them.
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
struct Definition<'a> {
    name: &'a str,
    /// Put the next region below the one that starts like this. Otherwise it goes below this one.
    jump: Option<&'a str>,
}

/// The regions of a [`RegionCommand::Define`], or what is wrong with one.
fn definitions(regions: &str) -> impl Iterator<Item = Result<Definition<'_>, &'static str>> {
    regions
        .split(' ')
        .filter(|region| !region.is_empty())
        .map(|region| match region.split_once(['|', ',']) {
            Some(("", _)) => Err("Err - empty name"),
            Some((_, "")) => Err("Err - empty jump"),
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

const PRIVATE: &str = "Err - private regions not supported";
const UNKNOWN: &str = "Err - unknown region";

/// The regions of a node, for commands.
pub trait RegionTable {
    fn regions(&self) -> Regions<'_>;
    /// Takes effect at once, and is not saved.
    fn edit(&mut self, edit: RegionEdit<'_>) -> Result<(), RegionError>;
}

impl RegionTable for RegionsMut<'_> {
    fn regions(&self) -> Regions<'_> {
        self.as_ref()
    }

    fn edit(&mut self, edit: RegionEdit<'_>) -> Result<(), RegionError> {
        self.apply(edit)
    }
}

/// What is left to do after [`RegionCommand::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionStep {
    /// Nothing. The reply is written.
    Done,
    /// Begin a [`RegionLoad`].
    Load,
    /// Save the table, then answer with [`saved`].
    Save,
    /// Make this the default region and save the table, then answer with [`default_changed`].
    /// [`RegionId::WILDCARD`] also means none.
    SaveDefault(Option<RegionId>),
}

impl RegionCommand<'_> {
    /// `CommonCLI.cpp:902-1040`.
    pub fn run(
        self,
        table: &mut impl RegionTable,
        origin: Origin,
        reply: &mut Reply,
    ) -> RegionStep {
        match self {
            Self::Load => return RegionStep::Load,
            Self::Save => return RegionStep::Save,
            Self::SetDefault(None) => return RegionStep::SaveDefault(None),
            Self::SetDefault(Some(name)) => match allow_or_add(name, table) {
                Ok(id) => return RegionStep::SaveDefault(Some(id)),
                Err(RegionError::Private) => reply.push(PRIVATE),
                // MeshCore says this for every reason.
                Err(_) => reply.push("Err - region table full"),
            },
            Self::Tree => push_tree(&table.regions(), reply),
            Self::Define(regions) => {
                if define(regions, table, origin, reply) {
                    push_tree(&table.regions(), reply);
                }
            }
            Self::AllowFloods(name, allow) => {
                let found = table.regions().find_prefix(name);
                let done = found.map(|id| table.edit(RegionEdit::AllowFloods(id, allow)));
                match done {
                    Some(Ok(())) => reply.push("OK"),
                    _ => return push(UNKNOWN, reply),
                }
                // This node stays in reach, so nobody would notice.
                if !allow && found == Some(RegionId::WILDCARD) {
                    reply.push(" - nodes further away may be cut off");
                }
            }
            Self::Get(name) => {
                let table = table.regions();
                let Some(id) = table.find_prefix(name) else {
                    return push(UNKNOWN, reply);
                };
                reply.push_args(format_args!(" {}", name_of(&table, id)));
                let parent = table.get(id).map(|row| row.parent);
                if let Some(parent) = parent.filter(|parent| *parent != RegionId::WILDCARD) {
                    reply.push_args(format_args!(" ({})", name_of(&table, parent)));
                }
                reply.push(if table.allows_floods(id) == Some(true) {
                    " F"
                } else {
                    " "
                });
            }
            Self::Home => {
                let table = table.regions();
                reply.push(" home is ");
                reply.push(name_of(&table, table.meta().home));
            }
            Self::SetHome(name) => {
                let found = table.regions().find_prefix(name);
                match found.map(|id| (id, table.edit(RegionEdit::Home(id)))) {
                    Some((id, Ok(()))) => {
                        reply.push(" home is now ");
                        reply.push(name_of(&table.regions(), id));
                    }
                    _ => reply.push(UNKNOWN),
                }
            }
            Self::Default => {
                let table = table.regions();
                reply.push(" default scope is ");
                reply.push(default_name(&table, table.meta().default));
            }
            Self::Put { name, parent } => {
                let parent = parent.map_or(Some(RegionId::WILDCARD), |parent| {
                    table.regions().find_prefix(parent)
                });
                let Some(parent) = parent else {
                    return push("Err - unknown parent", reply);
                };
                reply.push(match table.edit(RegionEdit::Put { name, parent }) {
                    Ok(()) => "OK - (flood allowed)",
                    Err(RegionError::Private) => PRIVATE,
                    Err(_) => "Err - unable to put",
                });
            }
            Self::Remove(name) => {
                let Some(id) = table.regions().find(name) else {
                    return push("Err - not found", reply);
                };
                if origin.is_remote() && is_needed(table.regions().meta(), id) {
                    return push("Err - default region, use USB", reply);
                }
                reply.push(match table.edit(RegionEdit::Remove(id)) {
                    Ok(()) => "OK",
                    Err(_) => "Err - not empty",
                });
            }
            Self::List { allowed } => push_names(&table.regions(), allowed, reply),
        }
        RegionStep::Done
    }
}

fn push(text: &str, reply: &mut Reply) -> RegionStep {
    reply.push(text);
    RegionStep::Done
}

/// Whether somebody far away needs this region to reach the node: the default, and during a
/// trial also the old one, to which the node may return.
fn is_needed(meta: &RegionMeta, id: RegionId) -> bool {
    let trial = meta
        .trial
        .is_some_and(|trial| trial.old == Some(id) || trial.new == Some(id));
    trial || meta.default == Some(id)
}

/// The region that starts like this, or a new one. Afterwards it allows floods.
fn allow_or_add(name: &str, table: &mut impl RegionTable) -> Result<RegionId, RegionError> {
    if let Some(id) = table.regions().find_prefix(name) {
        table.edit(RegionEdit::AllowFloods(id, true))?;
        return Ok(id);
    }
    let parent = RegionId::WILDCARD;
    table.edit(RegionEdit::Put { name, parent })?;
    table.regions().find(name).ok_or(RegionError::NotFound)
}

/// Returns whether all went well. If not, the reply says why, and the regions before the mistake
/// stay, as in MeshCore.
fn define(regions: &str, table: &mut impl RegionTable, origin: Origin, reply: &mut Reply) -> bool {
    let mut parent = RegionId::WILDCARD;
    for region in definitions(regions) {
        let Definition { name, jump } = match region {
            Ok(region) => region,
            Err(mistake) => {
                reply.push(mistake);
                return false;
            }
        };
        match table.edit(RegionEdit::Put { name, parent }) {
            Ok(()) => {}
            Err(RegionError::Private) => {
                reply.push(PRIVATE);
                return false;
            }
            Err(_) => {
                reply.push("Err - put failed: ");
                reply.push_typed(name, origin);
                return false;
            }
        }
        let next = match jump {
            Some(jump) => table.regions().find_prefix(jump),
            None => table.regions().find(name),
        };
        let Some(next) = next else {
            reply.push("Err - unknown jump: ");
            reply.push_typed(jump.unwrap_or(name), origin);
            return false;
        };
        parent = next;
    }
    true
}

fn bare(name: &str) -> &str {
    name.strip_prefix('#').unwrap_or(name)
}

fn name_of<'t>(table: &Regions<'t>, id: RegionId) -> &'t str {
    table.name(id).unwrap_or(WILDCARD_NAME)
}

fn default_name<'t>(table: &Regions<'t>, default: Option<RegionId>) -> &'t str {
    default.and_then(|id| table.name(id)).unwrap_or("<null>")
}

/// One line for each region, below its parent and one space further in. `^` marks the home
/// region, and `F` those that allow floods (`RegionMap.cpp:290-311`).
///
/// A list that is too long ends with a whole line. MeshCore cuts it anywhere.
fn push_tree(table: &Regions<'_>, reply: &mut Reply) {
    let (mut id, mut depth) = (RegionId::WILDCARD, 0);
    loop {
        let name = bare(table.name(id).unwrap_or_default());
        let home = if table.meta().home == id { "^" } else { "" };
        let floods = table.allows_floods(id) == Some(true);
        let floods = if floods { " F" } else { "" };
        let whole = reply.push_whole(format_args!("{:depth$}{name}{home}{floods}\n", ""));
        if !whole {
            return;
        }

        // Down to the first below this one, or else to the next beside it or beside one above.
        let mut below = table.iter().filter(|row| row.parent == id);
        if let Some(first) = below.next() {
            (id, depth) = (first.id, depth + 1);
            continue;
        }
        loop {
            let Some(row) = table.get(id) else {
                return;
            };
            let mut beside = table.iter().filter(|other| other.parent == row.parent);
            if beside.any(|other| other.id == id)
                && let Some(next) = beside.next()
            {
                id = next.id;
                break;
            }
            (id, depth) = (row.parent, depth - 1);
        }
    }
}

/// Names with commas. Those that do not fit are left out (`RegionMap.cpp:325-356`).
fn push_names(table: &Regions<'_>, allowed: bool, reply: &mut Reply) {
    let wildcard = (table.meta().wildcard_floods == allowed).then_some(WILDCARD_NAME);
    let rows = table.iter().filter(|row| row.allow_floods == allowed);
    let mut used = 0;
    for name in wildcard
        .into_iter()
        .chain(rows.map(|row| row.name.as_str()))
    {
        let name = bare(name);
        // MeshCore's buffer has 160 bytes, and it leaves two of them free.
        if used + name.len() + 2 >= 160 {
            continue;
        }
        if used > 0 {
            reply.push(",");
        }
        reply.push(name);
        used += name.len() + 1;
    }
    if used == 0 {
        reply.push("-none-");
    }
}

/// Writes the answer to a [`RegionStep::Save`].
pub fn saved(success: bool, reply: &mut Reply) {
    reply.push(if success { "OK" } else { "Err - save failed" });
}

/// Writes the answer to a [`RegionStep::SaveDefault`] of this region that succeeded.
pub fn default_changed(table: &Regions<'_>, new: Option<RegionId>, reply: &mut Reply) {
    reply.push(" default scope is now ");
    reply.push(default_name(table, new));
}

/// The deepest region in a `region load`.
const DEPTH: usize = 7;

/// A `region load`, from the command to the blank line that ends it, with room for `N` regions.
///
/// A node has one of these. It takes the lines of whoever began it, and nobody else's. MeshCore
/// takes the lines of everybody. After a minute of silence it ends without effect.
#[derive(Debug)]
pub struct RegionLoad<const N: usize = 32> {
    active: Option<Active>,
    rows: [Option<RegionRow>; N],
    meta: RegionMeta,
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
pub enum LoadStep {
    /// It is used, or ignored. No reply.
    Taken,
    /// The list is complete. Replace the table with [`RegionLoad::rows`], and give the result to
    /// [`RegionLoad::finish`].
    ///
    /// Over the mesh the default is kept, so that whoever sent it can still reach the node. If
    /// it is not in the list, nothing may change.
    Replace(OldDefault),
}

impl<const N: usize> Default for RegionLoad<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> RegionLoad<N> {
    /// Ends without effect after this long without a line.
    pub const SILENCE: Duration = Duration::from_secs(60);

    pub const fn new() -> Self {
        Self {
            active: None,
            rows: [const { None }; N],
            meta: RegionMeta::EMPTY,
        }
    }

    /// Whether one waits for lines.
    pub fn is_active(&self, now: Instant) -> bool {
        let active = self.active.as_ref();
        active.is_some_and(|active| now.since(active.last_line) < Self::SILENCE)
    }

    /// Starts with an empty list. There is a reply only if another load has not ended.
    pub fn begin(&mut self, origin: Origin, now: Instant, reply: &mut Reply) {
        if self.is_active(now) {
            return reply.push("Err - region load in progress");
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
        self.rows = [const { None }; N];
        self.meta = RegionMeta::EMPTY;
    }

    /// Offer every line here first, with its spaces and its prefix. `None` if it does not belong
    /// to a load, and is a command. `old` is the table in use.
    pub fn line(
        &mut self,
        line: &str,
        origin: Origin,
        now: Instant,
        old: &Regions<'_>,
    ) -> Option<LoadStep> {
        if !self.is_active(now) {
            self.active = None;
        }
        let active = self.active.as_mut().filter(|load| load.origin == origin)?;
        active.last_line = now;
        let line = until_zero(line);
        if line.trim_start_matches(' ').is_empty() {
            return Some(LoadStep::Replace(if origin.is_remote() {
                OldDefault::Keep
            } else {
                OldDefault::Reset
            }));
        }
        let added = LoadLine::read(line).and_then(|region| {
            let parent = (*active.above.get(region.depth.checked_sub(1)?)?)?;
            let id = add(&mut self.rows, &mut self.meta, &region, parent, old).ok()?;
            *active.above.get_mut(region.depth)? = Some(id);
            Some(())
        });
        if added.is_none() {
            active.ignored += 1;
        }
        Some(LoadStep::Taken)
    }

    /// Ends the load without effect if this is true for who began it.
    pub(crate) fn end_if(&mut self, is_his: impl FnOnce(Origin) -> bool) {
        self.active.take_if(|active| is_his(active.origin));
    }

    /// The new table.
    pub const fn rows(&self) -> &[Option<RegionRow>] {
        &self.rows
    }

    /// Ends the load and writes the answer. `result` is how replacing the table went.
    pub fn finish(&mut self, result: Result<(), RegionError>, reply: &mut Reply) {
        let Some(active) = self.active.take() else {
            return;
        };
        match result {
            Ok(()) => {
                let regions = self.rows.iter().flatten().count();
                reply.push_args(format_args!("OK - loaded {regions} regions"));
                if active.ignored > 0 {
                    reply.push_args(format_args!(", {} ignored", active.ignored));
                }
            }
            Err(RegionError::NotFound) => reply.push("Err - default region missing"),
            Err(_) => reply.push("Err - unable to load"),
        }
    }
}

/// A region that is in the old table keeps its number and whether it allows floods.
fn add(
    rows: &mut [Option<RegionRow>],
    meta: &mut RegionMeta,
    region: &LoadLine<'_>,
    parent: RegionId,
    old: &Regions<'_>,
) -> Result<RegionId, RegionError> {
    // The old table can grow while the new one is made.
    meta.next_id = meta.next_id.max(old.meta().next_id);
    let known = old.find(region.name).and_then(|id| old.get(id));
    let mut new = RegionsMut::new(rows, meta);
    let free = known.filter(|row| new.as_ref().get(row.id).is_none());
    let id = match free {
        Some(row) => new.put_with_id(region.name, parent, row.id)?,
        None => new.put(region.name, parent)?,
    };
    new.allow_floods(
        id,
        known.map_or(region.allow_floods, |row| row.allow_floods),
    )?;
    Ok(id)
}

struct LoadLine<'a> {
    depth: usize,
    name: &'a str,
    allow_floods: bool,
}

impl<'a> LoadLine<'a> {
    /// `simple_repeater/MyMesh.cpp:1342-1364`. A line without a space in front is not a region.
    fn read(line: &'a str) -> Option<Self> {
        let text = line.trim_start_matches(' ');
        let depth = line.len() - text.len();
        if !(1..=DEPTH).contains(&depth) {
            return None;
        }
        let end = text.find(|c| !is_name_char(c)).unwrap_or(text.len());
        let (name, flags) = text.split_at_checked(end)?;
        // The list that `region` prints marks the home region like this. MeshCore makes it part
        // of the name.
        let name = name.strip_suffix('^').unwrap_or(name);
        let mut flags = flags.chars();
        flags.next();
        Some(Self {
            depth,
            name,
            allow_floods: flags.as_str().contains('F'),
        })
    }
}

/// `RegionMap.cpp:52`. All of `[ \ ] ^ _ { | } ~` are among them, and everything but ASCII.
fn is_name_char(c: char) -> bool {
    matches!(c, '-' | '$' | '#' | '0'..='9' | 'A'..)
}
