//! How long a frame is on air.
//!
//! The formula is in section 6.1.4 of Semtech's SX1261/2 data sheet. Symbol times
//! are cut to whole microseconds and low data rate optimisation starts at 16 ms, as
//! in RadioLib, so the results equal those of nodes that use RadioLib.

use crate::config::LoraParams;
use crate::radio::MAX_FRAME;
use crate::units::{Duration, Hertz};

/// Symbols in the preamble. Both ends of a link must use the same number.
#[must_use]
pub const fn preamble_symbols(sf: u8) -> u16 {
    if sf <= 8 { 32 } else { 16 }
}

/// The length of one symbol, in whole microseconds, rounded down.
///
/// Settings out of range are treated as in [`time_on_air`].
#[must_use]
pub fn symbol_time(lora: &LoraParams) -> Duration {
    let (bandwidth, sf, _) = in_range(lora);
    Duration::from_micros((1_000_000 << sf) / bandwidth)
}

/// Whether low data rate optimisation is on. Both ends of a link must agree.
///
/// Settings out of range are treated as in [`time_on_air`].
#[must_use]
pub fn low_data_rate(lora: &LoraParams) -> bool {
    let (bandwidth, sf, _) = in_range(lora);
    (1_000_000 << sf) >= 16_000 * bandwidth
}

/// Time on air of a frame of `len` bytes, with an explicit header, a checksum and
/// the preamble from [`preamble_symbols`].
///
/// A value no chip accepts counts as the nearest one possible, and `len` as at most
/// [`MAX_FRAME`].
#[must_use]
pub fn time_on_air(lora: &LoraParams, len: usize) -> Duration {
    const HEADER_AND_CHECKSUM: u64 = 20 + 16;

    let (_, sf, cr) = in_range(lora);
    let len = len.min(MAX_FRAME) as u64;
    // Symbols are counted in quarters.
    let (sync_x4, extra_bits) = if sf <= 6 { (25, 0) } else { (17, 8) };
    let preamble_x4 = (u64::from(preamble_symbols(lora.sf)) + 8) * 4 + sync_x4;

    let bits = (8 * len + HEADER_AND_CHECKSUM + extra_bits).saturating_sub(4 * sf);
    let bits_per_block = 4 * if low_data_rate(lora) { sf - 2 } else { sf };
    let data_x4 = bits.div_ceil(bits_per_block) * cr * 4;

    Duration::from_micros(symbol_time(lora).as_micros() * (preamble_x4 + data_x4) / 4)
}

fn in_range(lora: &LoraParams) -> (u64, u64, u64) {
    let Hertz(bandwidth) = lora.bandwidth;
    (
        bandwidth.clamp(7_800, 500_000).into(),
        lora.sf.clamp(5, 12).into(),
        lora.cr.clamp(5, 8).into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn lora(bandwidth: u32, sf: u8, cr: u8) -> LoraParams {
        LoraParams {
            bandwidth: Hertz(bandwidth),
            sf,
            cr,
        }
    }

    fn all_settings() -> impl Iterator<Item = LoraParams> {
        LoraParams::BANDWIDTHS.into_iter().flat_map(|bandwidth| {
            (5..=12).flat_map(move |sf| (5..=8).map(move |cr| LoraParams { bandwidth, sf, cr }))
        })
    }

    /// Microseconds from `SX126x::calculateTimeOnAir` of RadioLib 7.8.1.
    #[test]
    fn airtime_known_points() {
        const LENGTHS: [usize; 4] = [1, 20, 100, 255];
        for (bandwidth, sf, cr, expected) in [
            (7_800, 5, 7, [247_145, 448_143, 1_366_991, 3_147_259]),
            (10_400, 8, 5, [1_212_288, 2_073_813, 5_273_763, 11_673_663]),
            (20_800, 6, 8, [166_873, 339_129, 978_937, 2_258_553]),
            (41_700, 9, 6, [420_521, 715_193, 2_041_217, 4_545_929]),
            (62_500, 7, 5, [100_864, 162_304, 397_824, 848_384]),
            (62_500, 8, 5, [201_728, 304_128, 713_728, 1_512_448]),
            (
                62_500,
                12,
                8,
                [2_375_680, 3_948_544, 12_337_152, 28_590_080],
            ),
            (
                125_000,
                12,
                8,
                [1_187_840, 1_974_272, 6_168_576, 14_295_040],
            ),
            (250_000, 10, 5, [136_192, 218_112, 545_792, 1_180_672]),
            (500_000, 5, 5, [3_600, 5_840, 16_080, 35_920]),
        ] {
            let lora = lora(bandwidth, sf, cr);
            assert_eq!(
                LENGTHS.map(|len| time_on_air(&lora, len).as_micros()),
                expected,
                "{lora:?}"
            );
        }
    }

    /// The data sheet starts it at 16.38 ms and RadioLib at 16 ms.
    #[test]
    fn low_data_rate_is_the_same_by_both_definitions() {
        for lora in all_settings() {
            let micros = f64::from(1_u32 << lora.sf) * 1e6 / f64::from(lora.bandwidth.0);
            assert_eq!(low_data_rate(&lora), micros >= 16_380.0, "{lora:?}");
        }
    }

    #[test]
    fn longer_frames_never_take_less_time() {
        for lora in all_settings() {
            for len in 0..MAX_FRAME {
                assert!(
                    time_on_air(&lora, len) <= time_on_air(&lora, len + 1),
                    "{lora:?} {len}"
                );
            }
        }
    }

    proptest! {
        #[test]
        fn any_input_counts_as_the_nearest_possible(
            bandwidth: u32, sf: u8, cr: u8, len: usize,
        ) {
            let nearest = lora(bandwidth.clamp(7_800, 500_000), sf.clamp(5, 12), cr.clamp(5, 8));
            prop_assert_eq!(
                time_on_air(&lora(bandwidth, sf, cr), len),
                time_on_air(&nearest, len.min(MAX_FRAME))
            );
        }
    }

    #[test]
    fn is_valid_accepts_what_a_chip_accepts() {
        assert!(all_settings().all(|lora| lora.is_valid()));
        for wrong in [
            lora(62_501, 8, 5),
            lora(0, 8, 5),
            lora(62_500, 4, 5),
            lora(62_500, 13, 5),
            lora(62_500, 8, 4),
            lora(62_500, 8, 9),
        ] {
            assert!(!wrong.is_valid(), "{wrong:?}");
        }
    }
}
