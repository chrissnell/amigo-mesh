//! Who may do what: clients with rights, signers, and the relay identity.

use core::fmt;

use super::parse::Command;
use super::reply::Reply;
use super::{Awaited, CommandError, CommandId, FRAMED, Style};
use crate::core::Ctx;
use crate::limits::MAX_COMMAND_REPLY;
use crate::roles;
use crate::server;
use crate::settings::RelayMode;
use crate::signer::{self, SignerEdit};
use crate::types::{
    ClientEntry, ClientRole, IdentitySlot, LocalOrigin, Origin, SignerRow, SignerSource,
};

// ---- Changes ----

/// What another module carries out for a command.
#[derive(Clone, Copy, Debug)]
pub(super) enum Change {
    Permissions,
    AddSigner,
    RemoveSigner,
    ClearSigner,
    /// Whether the relay identity is enabled.
    Relay(bool),
}

impl Change {
    /// Writes the answer once it is done.
    pub fn done(self, ctx: &Ctx<'_, '_>, reply: &mut Reply) {
        reply.push(match self {
            Self::Relay(false) => "OK - relay disabled",
            Self::Relay(true) => "OK - relay enabled",
            _ => "OK",
        });
        let mode = roles::relay_mode(&ctx.m.roles, ctx.cfg.settings());
        if matches!(self, Self::Relay(true)) && mode == RelayMode::Paused {
            reply.push(", still paused");
        }
    }

    /// The text for an error that means something else for each of these.
    pub fn refused(self, error: &CommandError) -> Option<&'static str> {
        Some(match (self, error) {
            (Self::Relay(_), CommandError::Key(_)) => "Error, no usable key",
            (Self::Permissions, CommandError::NotAllowed) => "Error, no identity",
            // MeshCore's text for a start of a key that fits nobody.
            (Self::Permissions, CommandError::NotFound) => "Err - invalid params",
            (Self::AddSigner, CommandError::NotAllowed) => "Err - key of this node",
            (Self::RemoveSigner, CommandError::NotAllowed) => "Err - set by the application",
            (_, CommandError::Key(_)) => "Err - bad pubkey",
            _ => return None,
        })
    }
}

/// Hands a change to the module that makes it. Returns what to wait for.
pub(super) fn change(
    ctx: &mut Ctx<'_, '_>,
    to: IdentitySlot,
    command: &Command<'_>,
    reply: &mut Reply,
) -> Option<(u32, Awaited)> {
    let number = ctx.number();
    let id = CommandId(number);
    let (what, result) = match command {
        Command::SetPermissions { key, permissions } => {
            if permissions.role() != ClientRole::Guest && key.whole().is_none() {
                reply.push("Err - invalid params");
                return None;
            }
            let key = key.as_bytes();
            let result = server::set_permissions(ctx, id, to, key, *permissions);
            (Change::Permissions, result)
        }
        Command::AddSigner(key) => {
            let result = signer::edit(ctx, id, SignerEdit::Add(key));
            (Change::AddSigner, result)
        }
        Command::RemoveSigner(key) => {
            let result = signer::edit(ctx, id, SignerEdit::Remove(key.as_bytes()));
            (Change::RemoveSigner, result)
        }
        Command::ClearSigner(key) => {
            let result = signer::edit(ctx, id, SignerEdit::Clear(key.as_bytes()));
            (Change::ClearSigner, result)
        }
        Command::EnableRelay(enabled) => {
            let result = roles::enable_relay(ctx, id, *enabled);
            (Change::Relay(*enabled), result)
        }
        _ => return None,
    };
    let what = Awaited::Access(what);
    match result {
        Ok(()) => Some((number, what)),
        Err(error) => {
            error.write(what, reply);
            None
        }
    }
}

/// `relay`
pub(super) fn relay(ctx: &Ctx<'_, '_>, reply: &mut Reply) {
    let settings = ctx.cfg.settings();
    reply.push(if roles::is_allowed(&settings.rules) {
        match roles::relay_mode(&ctx.m.roles, settings) {
            RelayMode::On => "> enabled",
            RelayMode::Paused => "> paused",
            RelayMode::Disabled => "> disabled",
        }
    } else {
        "> not allowed"
    });
}

// ---- Lists ----

/// A list that can be too long for one reply.
#[derive(Clone, Copy, Debug)]
pub(super) enum List {
    /// `get acl`, for this identity.
    Clients(IdentitySlot),
    Signers,
}

/// The part of a list that is not shown yet.
#[derive(Clone, Copy, Debug)]
pub(super) struct Rest {
    list: List,
    row: u8,
}

/// For `... N more`, which ends a list over the mesh.
const NOTE: usize = "\n... 8 more".len();

impl List {
    /// At the node itself the list goes on with [`go_on`]. Over the mesh there is only this reply,
    /// and it says how many lines are missing.
    pub fn show(self, ctx: &mut Ctx<'_, '_>, origin: Origin, reply: &mut Reply) -> Style {
        let all = Rest { list: self, row: 0 };
        if matches!(self, Self::Clients(_)) {
            reply.push("ACL:");
        } else if all.lines(ctx).next().is_none() {
            reply.push("-none-");
            return FRAMED;
        }
        let local = match origin {
            Origin::Usb => LocalOrigin::Usb,
            Origin::Application => LocalOrigin::Application,
            _ => {
                if let Some(rest) = all.write(ctx, MAX_COMMAND_REPLY - NOTE, reply) {
                    let more = rest.lines(ctx).count();
                    reply.push_args(format_args!("\n... {more} more"));
                }
                return FRAMED;
            }
        };
        let rest = all.write(ctx, MAX_COMMAND_REPLY, reply);
        ctx.m.command.console_mut(local).rest = rest;
        Style {
            // MeshCore prints its list without the arrow in front.
            framed: matches!(self, Self::Signers),
            more: rest.is_some(),
        }
    }
}

/// The next part of the list that this console is shown.
pub(super) fn go_on(ctx: &mut Ctx<'_, '_>, from: LocalOrigin, reply: &mut Reply) -> Style {
    let rest = ctx.m.command.console_mut(from).rest.take();
    let rest = rest.and_then(|rest| rest.write(ctx, MAX_COMMAND_REPLY, reply));
    ctx.m.command.console_mut(from).rest = rest;
    Style {
        framed: false,
        more: rest.is_some(),
    }
}

impl Rest {
    fn lines<'c>(self, ctx: &'c Ctx<'_, '_>) -> impl Iterator<Item = (u8, Line<'c>)> {
        let clients = match self.list {
            List::Clients(identity) => Some((ctx.clients.values(), identity)),
            List::Signers => None,
        };
        let clients = clients.into_iter().flat_map(|(rows, identity)| {
            (0..).zip(rows).filter_map(move |(row, client)| {
                let client = client.as_ref()?;
                // A signer without rights of its own, or a guest.
                let counts = client.identity == identity && client.permissions.0 != 0;
                counts.then_some((row, Line::Client(client)))
            })
        });
        let signers = match self.list {
            List::Clients(_) => &[][..],
            List::Signers => &ctx.signers.rows,
        };
        let signers = (0..).zip(signers);
        let signers =
            signers.filter_map(|(row, signer)| Some((row, Line::Signer(signer.as_ref()?))));
        clients
            .chain(signers)
            .filter(move |(row, _)| *row >= self.row)
    }

    /// As many lines as fit in `limit` bytes, each after a line break, except at the start of a
    /// list. Returns what is left.
    fn write(self, ctx: &Ctx<'_, '_>, limit: usize, reply: &mut Reply) -> Option<Self> {
        for (row, line) in self.lines(ctx) {
            let is_first = self.row == 0 && reply.text().is_empty();
            let end = if is_first { "" } else { "\n" };
            if reply.text().len() + end.len() + line.len() > limit {
                return Some(Self { row, ..self });
            }
            reply.push_args(format_args!("{end}{line}"));
        }
        None
    }
}

enum Line<'c> {
    Client(&'c ClientEntry),
    Signer(&'c SignerRow),
}

impl Line<'_> {
    fn len(&self) -> usize {
        let mut text = Reply::new("");
        text.push_args(format_args!("{self}"));
        text.text().len()
    }
}

impl fmt::Display for Line<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client(client) => {
                write!(f, "{:02X} ", client.permissions.0)?;
                hex(&client.key.0, f)
            }
            Self::Signer(signer) => {
                hex(signer.key.0.iter().take(4), f)?;
                f.write_str(match signer.source {
                    SignerSource::Code => " code",
                    SignerSource::Operator => " operator",
                })?;
                if signer.removed {
                    f.write_str(" removed")?;
                }
                write!(f, " {}", signer.last_number)
            }
        }
    }
}

fn hex<'b>(bytes: impl IntoIterator<Item = &'b u8>, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    bytes
        .into_iter()
        .try_for_each(|byte| write!(f, "{byte:02X}"))
}
