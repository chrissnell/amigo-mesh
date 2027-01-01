//! From a line to a command.

use core::fmt;

use amigo_proto::PublicKey;
use amigo_radio::{Hertz, LoraParams};
use zeroize::{Zeroize, ZeroizeOnDrop};

use super::number::{atoi, digits_only};
use super::region::RegionCommand;
use super::reply::Reply;
use super::settings::{BAD_KEY, SIGNATURE_NEEDED, Set, SetText, SettingName, read_radio};
use crate::event::Hidden;
use crate::settings::may_handle_private_key;
use crate::types::{EpochSecs, IdentitySlot, Origin, Permissions};

/// A line without its prefix. `Debug` shows only the length, because it can hold a password.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Line<'a> {
    /// Three bytes that the sender put in front, the third a `|`, or nothing. The reply starts
    /// with them, so that an app knows what it answers.
    pub prefix: &'a str,
    pub command: &'a str,
}

impl<'a> Line<'a> {
    /// Leaves out spaces in front, and everything from the first zero byte on
    /// (`simple_repeater/MyMesh.cpp:1370-1376`).
    ///
    /// Before this, offer the whole line to [`RegionLoad`](super::RegionLoad), where the spaces
    /// have a meaning.
    pub fn new(line: &'a str) -> Self {
        let line = until_zero(line).trim_start_matches(' ');
        if line.len() > 4
            && let Some((prefix, command)) = line.split_at_checked(3)
            && prefix.ends_with('|')
        {
            return Self { prefix, command };
        }
        Self {
            prefix: "",
            command: line,
        }
    }
}

impl fmt::Debug for Line<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Line")
            .field("prefix", &self.prefix)
            .field("command", &Hidden(self.command.len()))
            .finish()
    }
}

/// MeshCore's texts end at the first zero byte.
pub(super) fn until_zero(text: &str) -> &str {
    text.split('\0').next().unwrap_or_default()
}

/// Cuts a text at each separator, as `Utils::parseTextParts` does: two in a row have an empty
/// part between them, but one at the end has none after it.
#[derive(Clone, Copy)]
pub(super) struct Parts<'a> {
    rest: &'a str,
    separator: char,
}

impl<'a> Parts<'a> {
    pub(super) const fn new(rest: &'a str, separator: char) -> Self {
        Self { rest, separator }
    }
}

impl<'a> Iterator for Parts<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        if self.rest.is_empty() {
            return None;
        }
        let (part, rest) = self
            .rest
            .split_once(self.separator)
            .unwrap_or((self.rest, ""));
        self.rest = rest;
        Some(part)
    }
}

/// The first bytes of a public key, or all 32.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyPrefix {
    bytes: [u8; 32],
    len: usize,
}

impl KeyPrefix {
    /// Two digits for each byte. `None` if anything else is there. MeshCore takes other
    /// characters for zeros.
    fn from_hex(hex: &str) -> Option<Self> {
        let mut bytes = [0; 32];
        let len = read_hex(hex, &mut bytes)?;
        Some(Self { bytes, len })
    }

    /// Empty if no key was given. Then it is the start of every key.
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or_default()
    }

    /// If all of it was given.
    pub fn whole(&self) -> Option<PublicKey> {
        (self.len == self.bytes.len()).then_some(PublicKey(self.bytes))
    }
}

/// How many bytes it read. `None` unless the whole text is hex and fits.
fn read_hex(hex: &str, to: &mut [u8]) -> Option<usize> {
    let (pairs, rest) = hex.as_bytes().as_chunks::<2>();
    if !rest.is_empty() || pairs.len() > to.len() {
        return None;
    }
    let digit = |c: u8| {
        char::from(c)
            .to_digit(16)
            .and_then(|n| u8::try_from(n).ok())
    };
    for (to, [high, low]) in to.iter_mut().zip(pairs) {
        *to = digit(*high)? << 4 | digit(*low)?;
    }
    Some(pairs.len())
}

/// A private key that somebody typed, not yet checked. It is erased after use, and `Debug`
/// hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct TypedKey(pub [u8; 64]);

impl Drop for TypedKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl ZeroizeOnDrop for TypedKey {}

impl fmt::Debug for TypedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TypedKey(..)")
    }
}

/// What a line asks for.
///
/// Its texts are not checked, except where this says so. `Debug` shows no secrets.
#[derive(Clone, Debug, PartialEq)]
pub enum Command<'a> {
    Get(SettingName),
    Set(Set<'a>),
    /// `set prv.key`, only over USB.
    SetPrivateKey(TypedKey),
    Region(RegionCommand<'a>),

    /// No reply.
    Reboot,
    /// No reply.
    PowerOff,
    /// `erase confirm`, not over the mesh.
    Erase,
    Advert {
        flood: bool,
    },
    Clock,
    /// Take the sender's time. Nobody has one over USB.
    ClockSync,
    /// Lower the clock mark. Not over the mesh.
    ClockReset,
    /// 0 if it was not a number.
    SetTime(EpochSecs),
    Version,
    Board,
    Power,
    ClearStats,
    /// These three not over the mesh.
    StatsCore,
    StatsRadio,
    StatsPackets,
    Neighbours,
    /// All whose keys start like this. So an empty one removes all, as MeshCore documents.
    RemoveNeighbour(KeyPrefix),
    DiscoverNeighbours,
    /// Use these radio settings for some minutes. The bandwidth, spreading factor and coding
    /// rate are checked, the frequency is not.
    TempRadio {
        frequency: Hertz,
        lora: LoraParams,
        /// At least 1.
        minutes: u32,
    },
    SetPermissions {
        key: KeyPrefix,
        permissions: Permissions,
    },
    /// `get acl`, not over the mesh.
    AccessList,
    SensorGet(Text<'a>),
    SensorSet {
        name: Text<'a>,
        value: Text<'a>,
    },
    SensorList {
        start: u32,
    },

    // From here on, MeshCore does not have them.
    Signers,
    /// This and the next not for an admin with a password.
    AddSigner(PublicKey),
    /// By the whole key or its start, never empty.
    RemoveSigner(KeyPrefix),
    /// Not over the mesh.
    ClearSigner(KeyPrefix),
    Relay,
    /// Not over the mesh.
    EnableRelay(bool),
    Trial,
    /// Not over the mesh.
    ConfirmTrial,
    /// Not over the mesh.
    RevertTrial,
    Crash,
    ClearCrash,
    Events,
    RadioStatus,
    /// Which identity the console talks to. Not over the mesh.
    Use(IdentitySlot),
}

/// Something that was typed. `Debug` shows only its length.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Text<'a>(pub &'a str);

impl fmt::Debug for Text<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Hidden(self.0.len()).fmt(f)
    }
}

/// Why a line is no command.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Refusal<'a> {
    Text(&'static str),
    /// A `get` of this.
    UnknownName(&'a str),
    /// A `set` of this.
    UnknownConfig(&'a str),
}

impl Refusal<'_> {
    pub fn write(&self, origin: Origin, reply: &mut Reply) {
        let (start, typed) = match self {
            Self::Text(text) => return reply.push(text),
            Self::UnknownName(typed) => ("??: ", typed),
            Self::UnknownConfig(typed) => ("unknown config: ", typed),
        };
        reply.push(start);
        reply.push(if origin.is_remote() {
            before_key(typed)
        } else {
            typed
        });
    }
}

/// Without what was typed, which can be a password.
impl fmt::Debug for Refusal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => f.debug_tuple("Text").field(text).finish(),
            Self::UnknownName(typed) => f
                .debug_tuple("UnknownName")
                .field(&Hidden(typed.len()))
                .finish(),
            Self::UnknownConfig(typed) => f
                .debug_tuple("UnknownConfig")
                .field(&Hidden(typed.len()))
                .finish(),
        }
    }
}

/// The text up to the first 64 hex digits in a row. With a mistake in `set prv.key`, the answer
/// would otherwise send the key once more.
fn before_key(text: &str) -> &str {
    let mut run = 0;
    for (at, c) in text.char_indices() {
        run = if c.is_ascii_hexdigit() { run + 1 } else { 0 };
        if run == 64 {
            return text.get(..at - 63).unwrap_or_default();
        }
    }
    text
}

const UNKNOWN: Refusal<'static> = Refusal::Text("Unknown command");
const UNSUPPORTED: Refusal<'static> = Refusal::Text("Error: unsupported");

/// Reads a command, without its prefix. `slot` is the identity that the line was sent to.
///
/// MeshCore looks only at the start of most commands, so `advertise` is `advert`. We do the same
/// with all of its commands except those that restart, switch off or erase. Our own must be
/// typed exactly.
pub fn parse<'a>(
    command: &'a str,
    origin: Origin,
    slot: IdentitySlot,
) -> Result<Command<'a>, Refusal<'a>> {
    let command = until_zero(command);
    if let Some(result) = exact(command, origin) {
        return result;
    }
    if let Some(result) = with_key(command, origin) {
        return result;
    }
    if let Some(name) = command.strip_prefix("get ") {
        return SettingName::to_get(name, origin).map(Command::Get);
    }
    if let Some(rest) = command.strip_prefix("set ") {
        return match Set::read(rest, origin, slot)? {
            SetText::Setting(set) => Ok(Command::Set(set)),
            SetText::PrivateKey(hex) => private_key(hex, origin),
        };
    }
    by_start(command, origin, slot)
}

fn private_key(hex: &str, origin: Origin) -> Result<Command<'static>, Refusal<'static>> {
    if !may_handle_private_key(origin) {
        return Err(Refusal::Text("Error, USB only"));
    }
    let mut key = TypedKey([0; 64]);
    match read_hex(hex, &mut key.0) {
        Some(64) => Ok(Command::SetPrivateKey(key)),
        _ => Err(Refusal::Text(BAD_KEY)),
    }
}

/// Commands that must be typed exactly, and that no other rule may take first.
fn exact<'a>(command: &str, origin: Origin) -> Option<Result<Command<'a>, Refusal<'a>>> {
    let local = |command| {
        if origin.is_remote() {
            Err(Refusal::Text("Error, USB only"))
        } else {
            Ok(command)
        }
    };
    Some(match command {
        "reboot" => Ok(Command::Reboot),
        "poweroff" | "shutdown" => Ok(Command::PowerOff),
        // MeshCore sets the clock to 2024 and restarts.
        "clkreboot" => Err(Refusal::Text("Error, use clock reset over USB")),
        // As if they did not exist, like MeshCore.
        "erase" | "erase confirm" if origin.is_remote() => Err(UNKNOWN),
        "erase" => Err(Refusal::Text(
            "Err - erases all settings and keys, use erase confirm",
        )),
        "erase confirm" => Ok(Command::Erase),
        "power" => Ok(Command::Power),
        "get acl" if !origin.is_remote() => Ok(Command::AccessList),

        "clock reset" => local(Command::ClockReset),
        "signer" => Ok(Command::Signers),
        "relay" => Ok(Command::Relay),
        "relay enable" => local(Command::EnableRelay(true)),
        "relay disable" => local(Command::EnableRelay(false)),
        "trial" => Ok(Command::Trial),
        "trial confirm" => local(Command::ConfirmTrial),
        "trial revert" => local(Command::RevertTrial),
        "crash" => Ok(Command::Crash),
        "crash clear" => Ok(Command::ClearCrash),
        "events" => Ok(Command::Events),
        "radio status" => Ok(Command::RadioStatus),
        "use endpoint" => local(Command::Use(IdentitySlot::Endpoint)),
        "use relay" => local(Command::Use(IdentitySlot::Relay)),
        _ => return None,
    })
}

/// Commands that name a node by its key.
fn with_key<'a>(command: &str, origin: Origin) -> Option<Result<Command<'a>, Refusal<'a>>> {
    if let Some(rest) = command.strip_prefix("setperm ") {
        return Some(set_permissions(rest).map_err(Refusal::Text));
    }
    if let Some(hex) = command.strip_prefix("neighbor.remove ") {
        let key = KeyPrefix::from_hex(hex).ok_or(Refusal::Text("ERR: bad pubkey"));
        return Some(key.map(Command::RemoveNeighbour));
    }

    let rest = command.strip_prefix("signer ")?;
    let (action, hex) = rest.split_once(' ')?;
    let key = || {
        let key = KeyPrefix::from_hex(hex).filter(|key| !key.as_bytes().is_empty());
        key.ok_or(Refusal::Text("Err - bad pubkey"))
    };
    let whole = || {
        key()?
            .whole()
            .ok_or(Refusal::Text("Err - bad pubkey"))
            .map(Command::AddSigner)
    };
    let unsigned = matches!(origin, Origin::StockAdmin { .. });
    Some(match action {
        "add" | "remove" if unsigned => Err(Refusal::Text(SIGNATURE_NEEDED)),
        "clear" if origin.is_remote() => Err(Refusal::Text("Error, USB only")),
        "add" => whole(),
        "remove" => key().map(Command::RemoveSigner),
        "clear" => key().map(Command::ClearSigner),
        _ => return None,
    })
}

/// `simple_repeater/MyMesh.cpp:1379-1400`. Whether the change is possible is only known with the
/// list of clients.
fn set_permissions(rest: &str) -> Result<Command<'static>, &'static str> {
    let (hex, permissions) = rest.split_once(' ').ok_or("Err - bad params")?;
    let key = KeyPrefix::from_hex(hex).ok_or("Err - bad pubkey")?;
    let permissions = u8::try_from(atoi(permissions)).map_err(|_| "Err - invalid params")?;
    Ok(Command::SetPermissions {
        key,
        permissions: Permissions(permissions),
    })
}

/// In MeshCore's order (`CommonCLI.cpp:197-446`), because some names start with another.
fn by_start(command: &str, origin: Origin, slot: IdentitySlot) -> Result<Command<'_>, Refusal<'_>> {
    let starts = |start: &str| command.starts_with(start);
    // What follows a name, if that is nothing or a space.
    let word = |name: &str| {
        let after = command.strip_prefix(name);
        after.is_some_and(|after| after.is_empty() || after.starts_with(' '))
    };

    if let Some(options) = command.strip_prefix("discover.neighbors") {
        return if options.trim_start_matches(' ').is_empty() {
            Ok(Command::DiscoverNeighbours)
        } else {
            Err(Refusal::Text("Err - discover.neighbors has no options"))
        };
    }
    if let Some(time) = command.strip_prefix("time ") {
        return Ok(Command::SetTime(EpochSecs(digits_only(time))));
    }
    if let Some(radio) = command.strip_prefix("tempradio ") {
        return temp_radio(radio).ok_or(Refusal::Text("Error, invalid params"));
    }
    if let Some(password) = command.strip_prefix("password ") {
        return Ok(Command::Set(Set::admin_password(password, slot)));
    }
    if let Some(name) = command.strip_prefix("sensor get ") {
        return Ok(Command::SensorGet(Text(name)));
    }
    if let Some(rest) = command.strip_prefix("sensor set ") {
        let mut parts = Parts::new(rest, ' ');
        return Ok(Command::SensorSet {
            name: Text(parts.next().unwrap_or_default()),
            value: Text(parts.next().unwrap_or("null")),
        });
    }
    if let Some(rest) = command.strip_prefix("sensor list") {
        let mut start = rest.chars();
        start.next();
        return Ok(Command::SensorList {
            start: digits_only(start.as_str()),
        });
    }

    Ok(match command {
        _ if word("advert.zerohop") => Command::Advert { flood: false },
        _ if starts("advert") => Command::Advert { flood: true },
        _ if starts("clock sync") => Command::ClockSync,
        _ if starts("start ota") => return Err(Refusal::Text("Error")),
        _ if starts("clock") => Command::Clock,
        _ if starts("neighbors") => Command::Neighbours,
        _ if starts("clear stats") => Command::ClearStats,
        _ if starts("ver") => Command::Version,
        _ if starts("board") => Command::Board,
        _ if word("gps") => return Err(Refusal::Text("Error, gps provider not found")),
        _ if starts("region") => return RegionCommand::read(command).map(Command::Region),
        _ if starts("powersaving") || starts("log") => return Err(UNSUPPORTED),
        _ if origin.is_remote() => return Err(UNKNOWN),
        _ if word("stats-packets") => Command::StatsPackets,
        _ if word("stats-radio") => Command::StatsRadio,
        _ if word("stats-core") => Command::StatsCore,
        _ => return Err(UNKNOWN),
    })
}

fn temp_radio(text: &str) -> Option<Command<'static>> {
    let mut parts = Parts::new(text, ',');
    let (frequency, lora) = read_radio(&mut parts)?;
    let minutes = u32::try_from(atoi(parts.next()?)).ok()?;
    (minutes > 0).then_some(Command::TempRadio {
        frequency,
        lora,
        minutes,
    })
}
