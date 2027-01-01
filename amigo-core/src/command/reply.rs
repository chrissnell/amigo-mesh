//! The answer to a command.

use core::fmt;

use crate::limits::MAX_COMMAND_REPLY;
use crate::types::Origin;
use crate::types::ReplyText;

/// The text of an answer, with the prefix of the command in front.
///
/// Write to it with `write!`. After the prefix there is room for [`MAX_COMMAND_REPLY`] bytes. A
/// longer text is cut at a whole character, and writing never fails.
///
/// `Debug` shows only the length, because the text can be a password.
#[derive(Clone, PartialEq, Eq)]
pub struct Reply {
    bytes: [u8; ReplyText::MAX],
    len: usize,
    prefix: usize,
    cut: bool,
}

impl Reply {
    /// For the answer to a [`Line`](super::Line) with this prefix.
    pub fn new(prefix: &str) -> Self {
        let mut reply = Self {
            bytes: [0; ReplyText::MAX],
            len: 0,
            prefix: ReplyText::MAX - MAX_COMMAND_REPLY,
            cut: false,
        };
        reply.push(prefix);
        reply.prefix = reply.len;
        reply
    }

    /// With the prefix. Empty if there is nothing to send: MeshCore also sends a prefix alone.
    pub fn as_str(&self) -> &str {
        let text = self.bytes.get(..self.len).unwrap_or_default();
        core::str::from_utf8(text).unwrap_or_default()
    }

    /// Without the prefix.
    pub fn text(&self) -> &str {
        self.as_str().get(self.prefix..).unwrap_or_default()
    }

    /// Whether something did not fit.
    pub const fn is_cut(&self) -> bool {
        self.cut
    }

    pub(crate) fn push(&mut self, text: &str) {
        if self.cut {
            return;
        }
        let limit = (self.prefix + MAX_COMMAND_REPLY).min(ReplyText::MAX);
        let fits = text.floor_char_boundary(limit.saturating_sub(self.len));
        self.cut = fits < text.len();
        let to = self.bytes.iter_mut().skip(self.len);
        for (to, from) in to.zip(text.bytes().take(fits)) {
            *to = from;
        }
        self.len += fits;
    }

    /// Writes all of it, or nothing. Returns whether it did.
    pub(crate) fn push_whole(&mut self, text: fmt::Arguments<'_>) -> bool {
        let before = self.len;
        self.push_args(text);
        if self.cut {
            self.len = before;
        }
        !self.cut
    }

    /// What somebody typed, in a reply to them. Over the mesh it stops before a key.
    pub(crate) fn push_typed(&mut self, typed: &str, origin: Origin) {
        self.push(if origin.is_remote() {
            before_key(typed)
        } else {
            typed
        });
    }

    /// Two digits for each byte, in capitals.
    pub(crate) fn push_hex(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.push_args(format_args!("{byte:02X}"));
        }
    }

    pub(crate) fn push_args(&mut self, text: fmt::Arguments<'_>) {
        // Writing to a reply cannot fail, and neither can formatting a number or a text.
        let _ = fmt::Write::write_fmt(self, text);
    }
}

impl fmt::Write for Reply {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.push(text);
        Ok(())
    }
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Reply({} bytes)", self.len)
    }
}

/// The text up to the first 64 hex digits in a row. With a mistake in a command that has a
/// key, the answer would otherwise send the key once more.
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
