//! Makes lines out of bytes.

use core::fmt;

use heapless::Vec;

use crate::start::MAX_LINE;

/// Starts a control frame, which this version does not know. It is never part of UTF-8.
pub const FRAME: u8 = 0xF8;

const BACKSPACE: u8 = 0x08;
const DELETE: u8 = 0x7F;

/// What a byte has done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing to show.
    Nothing,
    /// Show this byte.
    Echo(u8),
    /// Take the last character off the screen.
    Erase,
    /// The line has ended. It is there until [`Editor::clear`].
    End,
    /// A control frame has begun, and the line is gone. Everything is ignored until
    /// [`Editor::silence`].
    Frame,
}

/// Why a line is no command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadLine {
    TooLong,
    NotText,
}

impl fmt::Display for BadLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLong => "Err - line too long",
            Self::NotText => "Err - not UTF-8",
        })
    }
}

/// The line that is being typed.
#[derive(Debug, Default)]
pub struct Editor {
    line: Vec<u8, MAX_LINE>,
    too_long: bool,
    /// So that the LF of a CR LF is no second line.
    after_cr: bool,
    in_frame: bool,
}

impl Editor {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            line: Vec::new(),
            too_long: false,
            after_cr: false,
            in_frame: false,
        }
    }

    /// Takes the next byte. After [`Step::End`], [`clear`](Self::clear) must come first.
    pub fn feed(&mut self, byte: u8) -> Step {
        if self.in_frame {
            return Step::Nothing;
        }
        let after_cr = core::mem::replace(&mut self.after_cr, byte == b'\r');
        match byte {
            b'\n' if after_cr => Step::Nothing,
            b'\r' | b'\n' => Step::End,
            FRAME => {
                self.clear();
                self.in_frame = true;
                Step::Frame
            }
            BACKSPACE | DELETE => self.erase(),
            _ => {
                if self.line.push(byte).is_err() {
                    self.too_long = true;
                }
                Step::Echo(byte)
            }
        }
    }

    /// Removes one character, which may have several bytes.
    fn erase(&mut self) -> Step {
        // What did not fit was not kept, so nobody knows what the last character is.
        if self.too_long || self.line.is_empty() {
            return Step::Nothing;
        }
        // A character has at most three bytes after its first.
        for _ in 0..4 {
            let is_later_byte = |byte: u8| byte & 0xC0 == 0x80;
            if !self.line.pop().is_some_and(is_later_byte) {
                break;
            }
        }
        Step::Erase
    }

    /// The line so far.
    ///
    /// # Errors
    ///
    /// If it cannot be a command.
    pub fn line(&self) -> Result<&str, BadLine> {
        if self.too_long {
            return Err(BadLine::TooLong);
        }
        str::from_utf8(&self.line).map_err(|_| BadLine::NotText)
    }

    /// Begins a new line.
    pub fn clear(&mut self) {
        // A command may hold a password or a key.
        zeroize::Zeroize::zeroize(self.line.as_mut_slice());
        self.line.clear();
        self.too_long = false;
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.line.is_empty() && !self.too_long
    }

    #[must_use]
    pub const fn is_in_frame(&self) -> bool {
        self.in_frame
    }

    /// Nothing more has come for long enough, so the frame is over.
    pub const fn silence(&mut self) {
        self.in_frame = false;
    }

    /// The line so far, to show it once more: with `*` for what may be a password or a key, and
    /// `?` for what is no text. It has as many characters as the line.
    pub fn again(&self) -> impl Iterator<Item = char> + '_ {
        let start = secret_start(&self.line).unwrap_or(self.line.len());
        let (open, secret) = self.line.split_at_checked(start).unwrap_or_default();
        let chars = |bytes| {
            <[u8]>::utf8_chunks(bytes).flat_map(|chunk| {
                let bad = (!chunk.invalid().is_empty()).then_some('?');
                chunk.valid().chars().chain(bad)
            })
        };
        chars(open).map(printable).chain(chars(secret).map(|_| '*'))
    }
}

/// Where the part of a line begins that may be secret: after a word such as `password`, or at a
/// long number in hex, which may be a private key with a mistyped command before it.
fn secret_start(line: &[u8]) -> Option<usize> {
    const WORDS: [&[u8]; 4] = [b"pass", b"prv", b"priv", b"secret"];
    /// Half a public key.
    const LONG: usize = 32;

    let mut start = 0;
    for word in line.split(|byte| *byte == b' ') {
        let names_a_secret = WORDS.iter().any(|name| {
            word.windows(name.len())
                .any(|part| part.eq_ignore_ascii_case(name))
        });
        if names_a_secret {
            return Some(line.len().min(start + word.len() + 1));
        }
        if word.len() >= LONG && word.iter().all(u8::is_ascii_hexdigit) {
            return Some(start);
        }
        start += word.len() + 1;
    }
    None
}

/// Names come from other people, and must not control the operator's terminal.
pub(super) const fn printable(c: char) -> char {
    if c.is_control() { '?' } else { c }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::String;
    use std::vec::Vec;

    use super::*;

    fn type_in(editor: &mut Editor, bytes: &[u8]) -> Vec<Step> {
        bytes.iter().map(|byte| editor.feed(*byte)).collect()
    }

    fn after(bytes: &[u8]) -> Editor {
        let mut editor = Editor::new();
        type_in(&mut editor, bytes);
        editor
    }

    #[test]
    fn crlf_one_line() {
        let mut editor = Editor::new();
        assert_eq!(type_in(&mut editor, b"v\r"), [Step::Echo(b'v'), Step::End]);
        assert_eq!(editor.line(), Ok("v"));
        editor.clear();
        assert_eq!(editor.feed(b'\n'), Step::Nothing);
        // A blank line is one too.
        assert_eq!(type_in(&mut editor, b"\r\n"), [Step::End, Step::Nothing]);
        assert_eq!(editor.line(), Ok(""));
    }

    #[test]
    fn lf_only() {
        let mut editor = after(b"ver\n");
        assert_eq!(editor.line(), Ok("ver"));
        editor.clear();
        assert_eq!(type_in(&mut editor, b"\n"), [Step::End]);
        assert_eq!(type_in(&mut editor, b"a\n"), [Step::Echo(b'a'), Step::End]);
    }

    #[test]
    fn backspace_utf8() {
        for key in [BACKSPACE, DELETE] {
            for text in ["a", "\u{e9}", "\u{20ac}", "\u{1f4e1}"] {
                let mut editor = after(b"x");
                type_in(&mut editor, text.as_bytes());
                assert_eq!(editor.feed(key), Step::Erase);
                assert_eq!(editor.line(), Ok("x"));
            }
        }
        // Bytes that are no text do not take the text before them along.
        let mut editor = after(b"abcdef\x80\x80\x80\x80\x80");
        assert_eq!(editor.feed(DELETE), Step::Erase);
        assert_eq!(editor.feed(DELETE), Step::Erase);
        assert_eq!(editor.line(), Ok("abcde"));
    }

    #[test]
    fn backspace_at_start() {
        let mut editor = after(b"a\x08");
        assert_eq!(type_in(&mut editor, b"\x08\x7f"), [Step::Nothing; 2]);
        assert!(editor.is_empty());
    }

    #[test]
    fn line_159() {
        let text = [b'x'; MAX_LINE];
        assert_eq!(after(&text).line().map(str::len), Ok(159));
        let mut editor = after(&text);
        assert_eq!(editor.feed(b'y'), Step::Echo(b'y'));
        assert_eq!(editor.line(), Err(BadLine::TooLong));
    }

    #[test]
    fn line_1000() {
        let mut editor = Editor::new();
        for _ in 0..1000 {
            assert_eq!(editor.feed(b'x'), Step::Echo(b'x'));
        }
        assert_eq!(editor.feed(BACKSPACE), Step::Nothing);
        assert_eq!(editor.feed(b'\r'), Step::End);
        assert_eq!(editor.line(), Err(BadLine::TooLong));
        editor.clear();
        type_in(&mut editor, b"ver\r");
        assert_eq!(editor.line(), Ok("ver"));
    }

    #[test]
    fn a_frame_takes_the_line_along() {
        let mut editor = after(b"erase conf");
        assert_eq!(editor.feed(FRAME), Step::Frame);
        assert_eq!(type_in(&mut editor, b"\rreboot\r\xf8"), [Step::Nothing; 9]);
        assert!(editor.is_empty() && editor.is_in_frame());
        editor.silence();
        type_in(&mut editor, b"irm\r");
        assert_eq!(editor.line(), Ok("irm"));
    }

    #[test]
    fn no_secret_is_shown_again() {
        let key = "5A".repeat(64);
        for (line, shown) in [
            ("set name Hill", "set name Hill"),
            ("password", "password"),
            ("password ", "password "),
            ("password a b", "password ***"),
            ("1a|password ab", "1a|password **"),
            ("  PassWord \u{e9}", "  PassWord *"),
            ("set guest.password me", "set guest.password **"),
            ("set prv.key 12", "set prv.key **"),
            ("get public.key", "get public.key"),
            ("set name \u{1b}[2J", "set name ?[2J"),
        ] {
            assert_eq!(after(line.as_bytes()).again().collect::<String>(), shown);
        }
        // Also with a mistyped command.
        let typed = std::format!("set pvr.key {key}");
        let shown: String = after(typed.as_bytes()).again().collect();
        assert_eq!(shown, std::format!("set pvr.key {}", "*".repeat(128)));
        let shown: String = after(b"a\xffb\xe2\x82").again().collect();
        assert_eq!(shown, "a?b?");
    }
}
