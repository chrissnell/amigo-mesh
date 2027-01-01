//! Text commands, over USB and over the mesh.
//!
//! MeshCore's commands have its names, its replies and its way of reading numbers, because apps
//! depend on them. Where ours differ, a comment says so.
//!
//! [`on_line`] takes a line from anywhere. [`Line::new`] finds the prefix of a line, [`parse()`]
//! reads the command, and a [`Reply`] holds the answer.

pub mod number;
pub mod parse;
pub mod region;
pub mod reply;
pub mod settings;

use amigo_radio::Instant;

use crate::config::BootState;
use crate::core::Ctx;
use crate::crypto::KeyError;
use crate::event::{Area, ChangeError, PersistError};
use crate::settings::Applied;
use crate::types::{ChangeId, EpochSecs, LocalOrigin, Origin, PersistToken, QuestionId};

pub use parse::{Command, Line, Refusal, parse};
pub use region::{RegionCommand, RegionLoad};
pub use reply::Reply;
pub use settings::{Set, SettingName, Shown};

/// Names a command whose reply comes later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandId(pub u32);

/// Why another module did not carry out a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandError {
    /// Another command of this kind waits, or the queue for slow work is full.
    Busy,
    /// The list or table is full.
    Full,
    NotFound,
    /// The start of a key fits more than one.
    Ambiguous,
    /// The application's code has set it, or the node cannot do this at all.
    NotAllowed,
    /// A signer has to be removed before its row can be cleared.
    NotRemoved,
    Key(KeyError),
    Save(PersistError),
    Change(ChangeError),
    Unsupported,
}

/// How a reply is shown at the node itself. Over the mesh it does not matter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    /// See [`CommandReply::framed`](crate::event::CommandReply::framed).
    pub framed: bool,
    /// See [`CommandReply::more`](crate::event::CommandReply::more).
    pub more: bool,
}

/// What became of a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Answered {
    /// The reply is written. If it is empty, nothing is sent.
    Now(Style),
    /// Something has to be saved or asked first. Then
    /// [`Ctx::command_done`](crate::core::Ctx::command_done) gives the reply, always once.
    Later(CommandId),
}

/// What this module keeps.
#[derive(Debug)]
pub struct State {}

impl State {
    pub fn new(_boot: &BootState, _now: Instant) -> Self {
        Self {}
    }
}

/// When [`on_timer`] has something to do. A time that has passed means at once.
pub fn next_deadline(_state: &State) -> Option<Instant> {
    None
}

/// Does one thing that is due.
pub fn on_timer(_ctx: &mut Ctx<'_, '_>) {}

/// Something else is in use now: [`Area::Settings`], [`Area::Identity`], [`Area::Channels`],
/// [`Area::Regions`], or [`Area::Radio`] if only the radio has other values for a time. No
/// actions: what is to be done goes in the state, for [`on_timer`].
pub fn on_settings(_ctx: &mut Ctx<'_, '_>, _area: Area) {}

/// A line from USB, from the application, from an admin through [`server`](crate::server), or from
/// a signer through [`signer`](crate::signer). Whoever calls this has checked that `origin` may
/// give commands, and that the line is no repeat.
///
/// `sent_at` is the sender's clock, which `clock sync` takes over. `None` at the node itself.
pub fn on_line(
    _ctx: &mut Ctx<'_, '_>,
    _origin: Origin,
    _sent_at: Option<EpochSecs>,
    _line: &str,
    _reply: &mut Reply,
) -> Answered {
    Answered::Now(Style::default())
}

/// The last reply said that there is more, and has been shown.
pub fn on_more(_ctx: &mut Ctx<'_, '_>, _from: LocalOrigin) {}

/// The answer to an [`Action::Ask`](crate::Action::Ask).
pub fn on_answer(_ctx: &mut Ctx<'_, '_>, _question: QuestionId, _text: Result<&str, ()>) {}

/// The result of a save for [`PersistOwner::Command`](crate::PersistOwner::Command).
pub fn on_persisted(
    _ctx: &mut Ctx<'_, '_>,
    _token: PersistToken,
    _result: Result<(), PersistError>,
) {
}

/// The end of any change, also one that somebody else has asked for.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_changed(_ctx: &mut Ctx<'_, '_>, _id: ChangeId, _result: Result<Applied, ChangeError>) {}

/// The end of a command that another module carries out, once for each `Ok` of
/// [`signer::edit`](crate::signer::edit),
/// [`server::set_permissions`](crate::server::set_permissions),
/// [`roles::import_key`](crate::roles::import_key) and
/// [`roles::enable_relay`](crate::roles::enable_relay). Never before that function has returned.
/// At most [`FEW_ACTIONS`](crate::core::FEW_ACTIONS).
pub fn on_done(_ctx: &mut Ctx<'_, '_>, _id: CommandId, _result: Result<(), CommandError>) {}
