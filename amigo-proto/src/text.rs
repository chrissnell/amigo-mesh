//! Texts from one node to another, once decrypted.

use crate::bytes::Reader;
use crate::{ParseError, advert::until_zero};

/// What a text is for (`src/helpers/TxtDataHelpers.h:6-9`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
pub enum TextKind {
    /// Type 0: from a person. It is acknowledged.
    Plain,
    /// Type 1: the reply to a command, or a command from an older client.
    CliData,
    /// Type 2: from a room server, which names the author.
    Signed,
    /// Type 3: a command.
    CliCommand,
    /// Any other type, up to 63.
    Other(u8),
}

impl TextKind {
    const fn from_number(number: u8) -> Self {
        match number {
            0 => Self::Plain,
            1 => Self::CliData,
            2 => Self::Signed,
            3 => Self::CliCommand,
            other => Self::Other(other),
        }
    }
}

/// A text (`src/helpers/BaseChatMesh.cpp:238-318`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Text<'a> {
    /// The sender's clock, in Unix seconds.
    pub timestamp: u32,
    /// What it is for.
    pub kind: TextKind,
    /// Which attempt to send it this is, from 0.
    pub attempt: u8,
    /// For [`TextKind::Signed`], the first bytes of the author's key.
    pub author: Option<[u8; 4]>,
    text: &'a [u8],
    acknowledged: &'a [u8],
    extended_attempt: Option<u8>,
}

impl<'a> Text<'a> {
    /// Reads decrypted data. The padding after the text is checked too.
    pub fn parse(plain: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(plain);
        let mut fixed = || {
            let timestamp = from.u32()?;
            let flags = from.u8()?;
            let kind = TextKind::from_number(flags >> 2);
            let author = match kind {
                TextKind::Signed => Some(from.array()?),
                _ => None,
            };
            Some((timestamp, flags, kind, author))
        };
        let (timestamp, flags, kind, author) = fixed().ok_or(ParseError::Malformed)?;
        let (text, extended_attempt) = split_padding(from.0).ok_or(ParseError::InvalidText)?;
        let acknowledged = plain.len() - from.0.len() + text.len();
        Ok(Self {
            timestamp,
            kind,
            attempt: extended_attempt.unwrap_or(flags & 0x03),
            author,
            text,
            acknowledged: plain.get(..acknowledged).unwrap_or_default(),
            extended_attempt,
        })
    }

    /// The text without padding.
    ///
    /// It can hold sequences that Rust does not count as UTF-8, because MeshCore checks only the
    /// form of each sequence. Such a text must still be accepted and acknowledged, or the sender
    /// tries again.
    pub const fn text(&self) -> &'a [u8] {
        self.text
    }

    /// The text, if it is valid UTF-8.
    pub fn as_str(&self) -> Option<&'a str> {
        core::str::from_utf8(self.text).ok()
    }

    /// The part that the acknowledgement covers: everything from the timestamp to the end of the
    /// text. See [`crate::hash_input::ack`].
    pub const fn acknowledged(&self) -> &'a [u8] {
        self.acknowledged
    }

    /// The fifth byte of a chat node's acknowledgement (`src/helpers/BaseChatMesh.cpp:257`):
    /// the attempt if it is above 3, otherwise 0. It makes the acknowledgements of repeated
    /// attempts different packets.
    pub fn ack_extra(&self) -> u8 {
        self.extended_attempt.unwrap_or(0)
    }
}

/// Whether a node accepts these bytes as the text of a message: well-formed sequences, and no
/// control characters except tab, line feed and carriage return. It must not contain zeros.
pub fn is_valid_text(text: &[u8]) -> bool {
    let mut rest = text;
    while let Some((&first, after)) = rest.split_first() {
        let following = match first {
            b'\t' | b'\n' | b'\r' | 0x20..=0x7F => 0,
            0xC2..=0xDF => 1,
            0xE0..=0xEF => 2,
            0xF0..=0xF4 => 3,
            _ => return false,
        };
        let Some((following, after)) = after.split_at_checked(following) else {
            return false;
        };
        if following.iter().any(|byte| byte & 0xC0 != 0x80) {
            return false;
        }
        rest = after;
    }
    true
}

/// The text and the extended attempt, by the rule in `src/helpers/UTF8Helpers.h:56-100`.
///
/// Only zeros may follow the text, except for one byte directly after the first zero: the full
/// attempt number, from 4 to 254.
fn split_padding(bytes: &[u8]) -> Option<(&[u8], Option<u8>)> {
    let text = until_zero(bytes);
    if !is_valid_text(text) {
        return None;
    }
    let (attempt, zeros) = match bytes.get(text.len()..)? {
        [0, attempt @ 4..=0xFE, zeros @ ..] => (Some(*attempt), zeros),
        zeros => (None, zeros),
    };
    zeros
        .iter()
        .all(|&byte| byte == 0)
        .then_some((text, attempt))
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::vec::Vec;

    use super::*;

    fn plain(flags: u8, rest: &[u8]) -> Vec<u8> {
        [&[1, 2, 3, 4, flags], rest].concat()
    }

    fn check(rest: &[u8]) -> bool {
        Text::parse(&plain(0, rest)).is_ok()
    }

    /// `src/helpers/BaseChatMesh.cpp:239-251`, `src/helpers/TxtDataHelpers.h:6-9`
    #[test]
    fn text_layout() {
        let data = plain(0x02, b"hello\0\0\0\0\0\0");
        let text = Text::parse(&data).unwrap();
        assert_eq!((text.timestamp, text.kind), (0x0403_0201, TextKind::Plain));
        assert_eq!((text.attempt, text.author), (2, None));
        assert_eq!((text.text(), text.as_str()), (&b"hello"[..], Some("hello")));
        assert_eq!((text.acknowledged(), text.ack_extra()), (&data[..10], 0));

        let kind = |number: u8| Text::parse(&plain(number << 2, b"x")).unwrap().kind;
        assert_eq!(kind(1), TextKind::CliData);
        assert_eq!(kind(3), TextKind::CliCommand);
        assert_eq!(kind(4), TextKind::Other(4));
        assert_eq!(kind(63), TextKind::Other(63));
    }

    /// `src/helpers/BaseChatMesh.cpp:246-247,301-309`
    #[test]
    fn signed_text_layout() {
        // The author's key may hold any bytes.
        let data = plain(0x09, b"\x00\xFF\x01\x02hello\0\0");
        let text = Text::parse(&data).unwrap();
        assert_eq!((text.kind, text.attempt), (TextKind::Signed, 1));
        assert_eq!(text.author, Some([0x00, 0xFF, 0x01, 0x02]));
        assert_eq!(
            (text.text(), text.acknowledged()),
            (&b"hello"[..], &data[..14])
        );
        assert_eq!(Text::parse(&data[..9]).unwrap().text(), b"");
        assert_eq!(Text::parse(&data[..8]), Err(ParseError::Malformed));
    }

    #[test]
    fn short_text_refused() {
        for len in 0..5 {
            assert_eq!(Text::parse(&[0; 5][..len]), Err(ParseError::Malformed));
        }
    }

    /// `src/helpers/UTF8Helpers.h:56-100`
    #[test]
    fn text_padding_rules() {
        assert!(check(b""));
        assert!(check(b"\0\0\0"));
        assert!(check(b"a\0\0\0"));
        assert!(!check(b"a\0\0b"));
        assert!(!check(b"a\0\0\x04"));
        assert!(!check(b"a\0\x04\x04"));
        assert!(check(b"a\tb\nc\rd\x7F"));
        for control in (1..0x20).filter(|byte| !b"\t\n\r".contains(byte)) {
            assert!(!check(&[b'a', control]));
        }
        for start in [0x80, 0xBF, 0xC0, 0xC1, 0xF5, 0xFF] {
            assert!(!check(&[start, 0x80, 0x80, 0x80]));
        }
        assert!(check("é€😀".as_bytes()));
        for cut in ["é", "€", "😀"] {
            let bytes = cut.as_bytes();
            assert!(!check(&bytes[..bytes.len() - 1]));
            assert!(!check(&[&bytes[..bytes.len() - 1], b"\0"].concat()));
        }
    }

    /// `src/helpers/BaseChatMesh.cpp:257,477-480`, `src/helpers/UTF8Helpers.h:65`
    #[test]
    fn text_extended_attempt() {
        for byte in 0..=255u8 {
            let data = plain(byte & 3, &[b'a', 0, byte, 0]);
            match (byte, Text::parse(&data)) {
                (0, Ok(text)) => assert_eq!((text.attempt, text.ack_extra()), (0, 0)),
                (4..=254, Ok(text)) => {
                    assert_eq!((text.attempt, text.ack_extra()), (byte, byte));
                    assert_eq!((text.text(), text.acknowledged()), (&b"a"[..], &data[..6]));
                }
                (1..=3 | 255, Err(error)) => assert_eq!(error, ParseError::InvalidText),
                (_, other) => panic!("{byte}: {other:?}"),
            }
        }
    }

    #[test]
    fn text_that_fills_its_block_has_no_extra_ack_byte() {
        for rest in [&b"hello world"[..], b"hello worl\0"] {
            let data = plain(0, rest);
            assert_eq!(data.len(), 16);
            assert_eq!(Text::parse(&data).unwrap().ack_extra(), 0);
        }
    }

    /// `src/helpers/UTF8Helpers.h:82-94`
    #[test]
    fn text_invalid_for_str_still_accepted() {
        // Overlong, surrogate, and above the last code point.
        for bytes in [
            &b"\xE0\x80\x80"[..],
            b"\xED\xA0\x80",
            b"\xF0\x80\x80\x80",
            b"\xF4\x90\x80\x80",
        ] {
            let data = plain(0, bytes);
            let text = Text::parse(&data).unwrap();
            assert_eq!((text.text(), text.as_str()), (bytes, None));
        }
    }
}
