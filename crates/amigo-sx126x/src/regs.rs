//! Registers, flags and tables of the chip.

/// Interrupt flags. Data sheet table 8-4.
pub mod irq {
    pub const TX_DONE: u16 = 1 << 0;
    /// Also set when the packet is damaged.
    pub const RX_DONE: u16 = 1 << 1;
    pub const PREAMBLE: u16 = 1 << 2;
    pub const SYNC_WORD: u16 = 1 << 3;
    pub const HEADER_VALID: u16 = 1 << 4;
    pub const HEADER_ERROR: u16 = 1 << 5;
    pub const CRC_ERROR: u16 = 1 << 6;
    pub const CAD_DONE: u16 = 1 << 7;
    pub const CAD_DETECTED: u16 = 1 << 8;
    pub const TIMEOUT: u16 = 1 << 9;

    /// RadioLib: `SX126x_commands.h:144`. Bit 14 is not in the data sheet.
    pub const ALL: u16 = 0x43FF;
    /// What stock records while receiving, `CustomSX1262.h:103-106`.
    pub const RECEIVE: u16 = RX_DONE | PREAMBLE | HEADER_VALID | HEADER_ERROR | CRC_ERROR | TIMEOUT;
    /// RadioLib: `SX126x.cpp:1034`.
    pub const TRANSMIT: u16 = TX_DONE | TIMEOUT;
    /// RadioLib: `SX126x.cpp:606`.
    pub const SCAN: u16 = CAD_DONE | CAD_DETECTED;
}

/// Registers. Data sheet table 12-1, unless noted.
pub mod reg {
    /// 16 characters. RadioLib: `SX126x_registers.h:13`.
    pub const VERSION: u16 = 0x0320;
    pub const IQ_POLARITY: u16 = 0x0736;
    pub const IQ_STANDARD: u8 = 1 << 2;
    /// The low byte is at the next address.
    pub const SYNC_WORD_HIGH: u16 = 0x0740;
    /// RadioLib: `SX126x_registers.h:58`, `SX126x.cpp:725-737`.
    pub const RX_HEADER: u16 = 0x076B;
    pub const HEADER_HAS_CRC: u8 = 1 << 4;
    pub const TX_MODULATION: u16 = 0x0889;
    /// 0 at 500 kHz, 1 at every other bandwidth.
    pub const TX_MODULATION_NOT_500: u8 = 1 << 2;
    pub const RX_GAIN: u16 = 0x08AC;
    pub const RX_GAIN_BOOSTED: u8 = 0x96;
    pub const RX_GAIN_POWER_SAVING: u8 = 0x94;
    /// `CustomSX1262.h:90-96`. In no data sheet.
    pub const RECEPTION_PATCH: u16 = 0x08B5;
    pub const RECEPTION_PATCH_ON: u8 = 1 << 0;
    pub const TX_CLAMP: u16 = 0x08D8;
    /// Data sheet 15.2. After a reset these bits are not all set.
    pub const TX_CLAMP_BITS: u8 = 0x1E;
    pub const CURRENT_LIMIT: u16 = 0x08E7;
    /// In steps of 2.5 mA.
    pub const CURRENT_LIMIT_140_MA: u8 = 0x38;
    /// A count of registers kept in warm sleep, then their addresses. Data sheet 9.6.
    pub const RETENTION: u16 = 0x029F;
}

/// The private sync word, `0x12` in RadioLib's notation (`CustomSX1262.h:56`).
pub const SYNC_WORD: [u8; 2] = [0x14, 0x24];

/// An SX1262 has the text of an SX1261. RadioLib: `SX1262.h:16`.
pub const VERSION_TEXT: [u8; 6] = *b"SX1261";

/// Bandwidth codes. Data sheet table 13-48.
pub const fn bandwidth_code(hz: u32) -> Option<u8> {
    Some(match hz {
        7_800 => 0x00,
        10_400 => 0x08,
        15_600 => 0x01,
        20_800 => 0x09,
        31_250 => 0x02,
        41_700 => 0x0A,
        62_500 => 0x03,
        125_000 => 0x04,
        250_000 => 0x05,
        500_000 => 0x06,
        _ => return None,
    })
}

/// One row of [`PA_TABLE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaSetting {
    /// At most 4, or the chip may be damaged. Data sheet 13.1.14.
    pub duty: u8,
    /// At most 7, for the same reason.
    pub hp_max: u8,
    pub power: i8,
}

const fn pa(duty: u8, hp_max: u8, power: i8) -> PaSetting {
    PaSetting {
        duty,
        hp_max,
        power,
    }
}

/// The lowest power, in dBm. The first row of [`PA_TABLE`].
pub const MIN_POWER: i8 = -9;
/// The highest power, in dBm. The last row of [`PA_TABLE`].
pub const MAX_POWER: i8 = 22;

// The table is copied from RadioLib 7.8.1, `src/modules/SX126x/SX1262.cpp:9-42`:
//
// MIT License
//
// Copyright (c) 2018 Jan Gromeš
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
/// Amplifier settings for each whole dBm from [`MIN_POWER`] to [`MAX_POWER`].
pub const PA_TABLE: [PaSetting; 32] = [
    pa(2, 2, -5),
    pa(2, 1, 0),
    pa(1, 1, 3),
    pa(1, 2, 0),
    pa(1, 1, 6),
    pa(1, 2, 3),
    pa(2, 2, 2),
    pa(4, 1, 6),
    pa(1, 1, 11),
    pa(2, 1, 11),
    pa(1, 1, 14),
    pa(2, 1, 14),
    pa(1, 1, 20),
    pa(1, 1, 22),
    pa(2, 2, 11),
    pa(3, 1, 21),
    pa(1, 2, 17),
    pa(4, 2, 13),
    pa(1, 2, 20),
    pa(1, 2, 22),
    pa(2, 2, 21),
    pa(3, 2, 21),
    pa(1, 4, 19),
    pa(1, 4, 20),
    pa(3, 3, 20),
    pa(2, 5, 19),
    pa(1, 6, 22),
    pa(2, 5, 22),
    pa(3, 5, 22),
    pa(3, 6, 22),
    pa(4, 6, 22),
    pa(4, 7, 22),
];

/// The row for a power in dBm. A power out of range gets the nearest row.
pub fn pa_setting(dbm: i8) -> PaSetting {
    let row = dbm.clamp(MIN_POWER, MAX_POWER).abs_diff(MIN_POWER);
    PA_TABLE
        .get(usize::from(row))
        .copied()
        .unwrap_or(PA_TABLE[0])
}

/// The two bytes for `CalibrateImage`. RadioLib: `SX126x.cpp:1232-1275`, which takes the
/// five bands of data sheet table 9-2 by whole MHz, and works out 4 MHz to each side for
/// a frequency outside them.
pub fn image_band(hz: u32) -> [u8; 2] {
    match hz / 1_000_000 {
        902..=928 => [0xE1, 0xE9],
        863..=870 => [0xD7, 0xDB],
        779..=787 => [0xC1, 0xC5],
        470..=510 => [0x75, 0x81],
        430..=440 => [0x6B, 0x6F],
        _ => {
            let low = hz.saturating_sub(5_000_000) / 4_000_000;
            let high = hz.saturating_add(5_000_000).div_ceil(4_000_000);
            // Odd: the lower one downwards, the higher one upwards.
            let low = if low % 2 == 1 {
                low
            } else {
                low.saturating_sub(1)
            };
            [low, high | 1].map(|step| u8::try_from(step).unwrap_or(u8::MAX))
        }
    }
}

/// The frequency word that stock sets, from 150 to 960 MHz.
///
/// The chip counts in steps of 32 MHz / 2^25. Stock holds the frequency as a 32-bit
/// float of MHz (RadioLib: `SX126x_config.cpp:793-798`), which has 24 significant bits.
/// So its word is a multiple of 64 from 512 MHz, of 32 from 256 MHz, and of 16 below,
/// up to 31 Hz from the exact one. The same rounding is done here in whole numbers.
pub fn frequency_word(hz: u32) -> u32 {
    let bits = match hz {
        512_000_000.. => 14,
        256_000_000.. => 15,
        _ => 16,
    };
    let nearest = ((u64::from(hz) << (bits + 1)) + 1_000_000) / 2_000_000;
    u32::try_from(nearest << (20 - bits)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use amigo_stock::{Functions, Version};
    use proptest::prelude::*;
    use std::vec::Vec;

    fn sent(commands: &[Vec<u8>], opcode: u8) -> Vec<Vec<u8>> {
        let of_opcode = commands.iter().filter(|c| c[0] == opcode);
        of_opcode.map(|c| c[1..].to_vec()).collect()
    }

    /// The word RadioLib sends for a frequency in MHz, as stock keeps it.
    fn stock_word(stock: &Functions, mhz: f32) -> u32 {
        let words = sent(&stock.chip_params_commands(mhz, 62.5, 8, 5), 0x86);
        assert_eq!(words.len(), 1);
        u32::from_be_bytes(words[0][..].try_into().unwrap())
    }

    /// RadioLib's arithmetic. `radiolib_word_is_what_stock_sends` ties it to RadioLib.
    fn radiolib_word(mhz: f32) -> u32 {
        (mhz * (1_u32 << 25) as f32 / 32.0) as u32
    }

    #[test]
    fn frequency_word_matches_radiolib() {
        let stock = Functions::open(Version::Current).unwrap();
        for khz in 863_000..=928_000_u32 {
            let word = stock_word(&stock, khz as f32 / 1_000.0);
            assert_eq!(frequency_word(khz * 1_000), word, "{khz} kHz");
        }
        assert_eq!(frequency_word(869_618_000), 0x3659_E340);
        assert_eq!(stock_word(&stock, 869.618), 0x3659_E340);
    }

    /// Stock's text commands and its app set whole kHz. Text can also give Hz.
    #[test]
    fn frequency_word_matches_the_formula_of_radiolib_everywhere() {
        for khz in 150_000..=960_000_u32 {
            let ours = frequency_word(khz * 1_000);
            assert_eq!(ours, radiolib_word(khz as f32 / 1_000.0), "{khz} kHz");
            // As stock gets it from text, through a double.
            let from_text = (f64::from(khz) / 1_000.0) as f32;
            assert_eq!(ours, radiolib_word(from_text), "{khz} kHz");
        }
    }

    #[test]
    fn radiolib_word_is_what_stock_sends() {
        let stock = Functions::open(Version::Current).unwrap();
        for khz in (150_000..=960_000_u32).step_by(97) {
            let mhz = khz as f32 / 1_000.0;
            assert_eq!(radiolib_word(mhz), stock_word(&stock, mhz), "{khz} kHz");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::with_cases(200_000) })]
        #[test]
        fn frequency_word_matches_the_formula_for_whole_hertz(hz in 150_000_000..=960_000_000_u32) {
            let mhz = (f64::from(hz) / 1e6) as f32;
            prop_assert_eq!(frequency_word(hz), radiolib_word(mhz));
        }
    }

    #[test]
    fn image_band_matches_radiolib() {
        let stock = Functions::open(Version::Current).unwrap();
        let mut compared = 0;
        for khz in (150_000..=960_000_u32).step_by(125) {
            let commands = stock.chip_params_commands(khz as f32 / 1_000.0, 62.5, 8, 5);
            // RadioLib leaves it out near the frequency it started with.
            if let Some(bytes) = sent(&commands, 0x98).first() {
                assert_eq!(image_band(khz * 1_000)[..], bytes[..], "{khz} kHz");
                compared += 1;
            }
        }
        assert!(compared > 6_000, "{compared}");
        assert_eq!(image_band(869_618_000), [0xD7, 0xDB]);
        assert_eq!(image_band(870_999_000), [0xD7, 0xDB]);
    }

    #[test]
    fn pa_table_all_levels() {
        for dbm in MIN_POWER..=MAX_POWER {
            let row = pa_setting(dbm);
            assert!(row.duty <= 4 && row.hp_max <= 7, "{dbm}: {row:?}");
            assert!((-9..=22).contains(&row.power), "{dbm}: {row:?}");
        }
        assert_eq!(pa_setting(-9), pa(2, 2, -5));
        assert_eq!(pa_setting(0), pa(2, 1, 11));
        assert_eq!(pa_setting(10), pa(1, 2, 22));
        assert_eq!(pa_setting(22), pa(4, 7, 22));
        for dbm in i8::MIN..MIN_POWER {
            assert_eq!(pa_setting(dbm), pa_setting(MIN_POWER));
        }
        for dbm in MAX_POWER..=i8::MAX {
            assert_eq!(pa_setting(dbm), pa_setting(MAX_POWER));
        }
    }
}
