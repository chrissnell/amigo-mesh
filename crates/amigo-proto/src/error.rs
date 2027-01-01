//! Why bytes were refused, or could not be built.

use core::fmt;

/// Why received bytes were refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// The header names a packet version other than the first.
    Version,
    /// The packed path length uses the reserved hash size, or means more than 64 bytes.
    PathLen,
    /// The frame ends before its header or path does.
    Truncated,
    /// The frame holds more than 184 bytes of payload.
    PayloadTooLarge,
    /// The payload is too short for its fields, or a field contradicts another.
    Malformed,
    /// The text has control characters, broken UTF-8, or something other than padding after it.
    InvalidText,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Version => "unsupported packet version",
            Self::PathLen => "invalid path length",
            Self::Truncated => "frame is cut short",
            Self::PayloadTooLarge => "payload is too large",
            Self::Malformed => "malformed payload",
            Self::InvalidText => "invalid text",
        })
    }
}

impl core::error::Error for ParseError {}

/// Why something could not be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// More data than the format, or MeshCore's own limit for it, allows.
    TooLarge,
    /// The path cannot take another entry.
    PathFull,
    /// A value that the format cannot express, or that no receiver would accept.
    Invalid,
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "too large",
            Self::PathFull => "path is full",
            Self::Invalid => "value cannot be sent",
        })
    }
}

impl core::error::Error for BuildError {}
