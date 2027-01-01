//! Numbers in commands, read and written as MeshCore does.
//!
//! The C functions read as much as makes a number and ignore the rest, so `62.5.0` is 62.5 and
//! `abc` is 0. The website that sets up a node over USB writes numbers like the first.

use core::fmt;

/// C's `isspace`.
const fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t'..=b'\r')
}

fn skip_spaces(text: &str) -> &str {
    text.trim_start_matches(|c: char| u8::try_from(c).is_ok_and(is_space))
}

fn split_sign(text: &str) -> (bool, &str) {
    if let Some(rest) = text.strip_prefix('-') {
        (true, rest)
    } else {
        (false, text.strip_prefix('+').unwrap_or(text))
    }
}

/// How many bytes at the start are digits of this radix.
fn digits(text: &str, radix: u32) -> usize {
    text.chars().take_while(|c| c.is_digit(radix)).count()
}

/// Digits, a point, digits: the length, or `None` without any digit.
fn mantissa(text: &str, radix: u32) -> Option<usize> {
    let whole = digits(text, radix);
    let after = text.get(whole..)?;
    let Some(fraction) = after.strip_prefix('.') else {
        return (whole > 0).then_some(whole);
    };
    let fraction = digits(fraction, radix);
    (whole + fraction > 0).then_some(whole + 1 + fraction)
}

/// The length of an exponent after `mark`, or 0 if there is none with a digit.
fn exponent(text: &str, mark: char) -> usize {
    let Some(rest) = text.strip_prefix([mark, mark.to_ascii_uppercase()]) else {
        return 0;
    };
    let (_, unsigned) = split_sign(rest);
    match digits(unsigned, 10) {
        0 => 0,
        count => text.len() - unsigned.len() + count,
    }
}

fn starts_with(text: &str, word: &str) -> bool {
    text.get(..word.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(word))
}

/// The start of a text that C takes as a number with a fraction, without its sign.
enum Float<'a> {
    Decimal(&'a str),
    /// The value is `mantissa` times two to the power of `exponent`.
    Hex {
        mantissa: u64,
        exponent: i32,
    },
    Infinite,
    NotANumber,
}

fn scan_float(text: &str) -> Option<(bool, Float<'_>)> {
    let (negative, text) = split_sign(skip_spaces(text));
    let float = if starts_with(text, "inf") {
        Float::Infinite
    } else if starts_with(text, "nan") {
        Float::NotANumber
    } else if let Some(hex) = scan_hex(text) {
        hex
    } else {
        let len = mantissa(text, 10)?;
        let len = len + exponent(text.get(len..)?, 'e');
        Float::Decimal(text.get(..len)?)
    };
    Some((negative, float))
}

fn scan_hex(text: &str) -> Option<Float<'static>> {
    let text = text.strip_prefix("0x").or(text.strip_prefix("0X"))?;
    let len = mantissa(text, 16)?;
    let (number, rest) = text.split_at_checked(len)?;
    let (mut mantissa, mut shift) = (0_u64, 0_i32);
    let mut in_fraction = false;
    for c in number.chars() {
        let Some(digit) = c.to_digit(16) else {
            in_fraction = true;
            continue;
        };
        if mantissa >> 60 == 0 {
            mantissa = mantissa << 4 | u64::from(digit);
            shift -= if in_fraction { 4 } else { 0 };
        } else {
            // What does not fit still decides how to round.
            mantissa |= u64::from(digit != 0);
            shift += if in_fraction { 0 } else { 4 };
        }
    }
    let exponent = rest
        .get(1..exponent(rest, 'p'))
        .map_or(0, parse_int)
        .clamp(-10_000, 10_000);
    Some(Float::Hex {
        mantissa,
        exponent: shift + exponent,
    })
}

/// C's `strtof`. `None` if nothing at the start is a number.
pub fn strtof(text: &str) -> Option<f32> {
    let (negative, float) = scan_float(text)?;
    let value = match float {
        Float::Decimal(number) => number.parse().ok()?,
        Float::Hex { mantissa, exponent } => libm::scalbnf(mantissa as f32, exponent),
        Float::Infinite => f32::INFINITY,
        Float::NotANumber => f32::NAN,
    };
    Some(if negative { -value } else { value })
}

/// C's `atof`. 0 if nothing at the start is a number.
pub fn atof(text: &str) -> f64 {
    let read = || {
        let (negative, float) = scan_float(text)?;
        let value = match float {
            Float::Decimal(number) => number.parse().ok()?,
            Float::Hex { mantissa, exponent } => libm::scalbn(mantissa as f64, exponent),
            Float::Infinite => f64::INFINITY,
            Float::NotANumber => f64::NAN,
        };
        Some(if negative { -value } else { value })
    };
    read().unwrap_or(0.0)
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "MeshCore keeps most settings with this precision"
)]
pub(crate) const fn single(value: f64) -> f32 {
    value as f32
}

/// C's `atoi`. 0 if nothing at the start is a number. One that is too large becomes the largest,
/// as on the ESP32.
pub fn atoi(text: &str) -> i32 {
    parse_int(skip_spaces(text))
}

fn parse_int(text: &str) -> i32 {
    let (negative, digits) = split_sign(text);
    digits
        .chars()
        .map_while(|c| c.to_digit(10))
        .filter_map(|digit| i32::try_from(digit).ok())
        .fold(0, |n: i32, digit| {
            let n = n.saturating_mul(10);
            if negative {
                n.saturating_sub(digit)
            } else {
                n.saturating_add(digit)
            }
        })
}

/// MeshCore's own function for some numbers, without spaces or a sign (`CommonCLI.cpp:13`).
///
/// There, a number that is too large starts again from 0. Here it becomes the largest, so that it
/// is refused as out of range.
pub fn digits_only(text: &str) -> u32 {
    text.chars()
        .map_while(|c| c.to_digit(10))
        .fold(0, |n: u32, digit| {
            n.saturating_mul(10).saturating_add(digit)
        })
}

/// MeshCore's check for some numbers, which refuses `nan`, `inf` and words
/// (`CommonRadioPrefs.cpp:14`).
pub fn looks_like_a_number(text: &str) -> bool {
    let (_, rest) = split_sign(skip_spaces(text));
    rest.starts_with(|c: char| c == '.' || c.is_ascii_digit())
}

/// Writes up to 7 decimals, cut and not rounded, and at least one (`TxtDataHelpers.cpp:53`).
/// What is too large or too small for that becomes `0`.
#[derive(Clone, Copy, Debug)]
pub struct Cut7(pub f32);

impl fmt::Display for Cut7 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 == 0.0 {
            return f.write_str("0.0");
        }
        let bits = self.0.to_bits();
        let mantissa = bits & 0x007F_FFFF | 0x0080_0000;
        // The value is the mantissa, divided by two to the power of 23 - `exponent`.
        let exponent = (bits >> 23 & 0xFF).cast_signed() - 127;
        // With 24 bits after the point, and up to 31 before it.
        let fixed = match u32::try_from(exponent) {
            Ok(31..) => return f.write_str("0"),
            Ok(up) => u64::from(mantissa) << (up + 1),
            Err(_) if exponent < -23 => return f.write_str("0"),
            Err(_) => u64::from(mantissa >> (exponent + 1).unsigned_abs()),
        };
        if self.0 < 0.0 {
            f.write_str("-")?;
        }
        write!(f, "{}.", fixed >> 24)?;
        let mut fraction = fixed & 0xFF_FFFF;
        let mut decimals = 0;
        for _ in 0..7 {
            fraction *= 10;
            decimals = decimals * 10 + (fraction >> 24);
            fraction &= 0xFF_FFFF;
        }
        write_decimals(f, decimals, 7)
    }
}

/// `decimals` has `width` digits. Zeros at the end are left out, except for the first digit.
fn write_decimals(f: &mut fmt::Formatter<'_>, mut decimals: u64, mut width: usize) -> fmt::Result {
    while width > 1 && decimals.is_multiple_of(10) {
        decimals /= 10;
        width -= 1;
    }
    write!(f, "{decimals:0width$}")
}

/// Rounds to 3 decimals, and leaves out zeros at the end and a point without decimals
/// (`TxtDataHelpers.cpp:148`). Between 0 and -1 the sign is lost, as in MeshCore.
#[derive(Clone, Copy, Debug)]
pub struct Rounded3(pub f32);

impl fmt::Display for Rounded3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let half = if self.0 >= 0.0 { 0.5 } else { -0.5 };
        let thousandths = whole(self.0 * 1000.0 + half);
        write!(f, "{}", thousandths / 1000)?;
        let decimals = (thousandths % 1000).unsigned_abs();
        if decimals == 0 {
            return Ok(());
        }
        f.write_str(".")?;
        write_decimals(f, decimals.into(), 3)
    }
}

/// C's cast to `int`, where that is defined. A larger number becomes the largest.
#[allow(
    clippy::cast_possible_truncation,
    reason = "a cast from a float saturates, and the fraction is meant to go"
)]
pub(crate) const fn whole(value: f32) -> i32 {
    value as i32
}
