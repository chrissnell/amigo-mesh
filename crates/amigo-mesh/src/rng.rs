//! The seed of the random numbers, from the chip's noise source.
//!
//! Keys made from numbers that others can guess are worthless. So a node without real noise
//! creates no keys and sends nothing. It can still be asked over USB what is wrong.

use core::fmt;

pub use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::SeedableRng;
use zeroize::Zeroizing;

const SEED: usize = 32;

/// The noise source does not work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoNoise;

impl fmt::Display for NoNoise {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the noise source for random numbers does not work")
    }
}

impl core::error::Error for NoNoise {}

/// Takes two draws from a noise source, and makes a generator of the first one.
///
/// # Errors
///
/// If the first is all zeros or all ones, or both are equal.
pub fn seed_from(mut draw: impl FnMut(&mut [u8; SEED])) -> Result<ChaCha20Rng, NoNoise> {
    let mut first = Zeroizing::new([0; SEED]);
    let mut second = Zeroizing::new([0; SEED]);
    draw(&mut first);
    draw(&mut second);
    if *first == [0; SEED] || *first == [0xFF; SEED] || *first == *second {
        return Err(NoNoise);
    }
    Ok(ChaCha20Rng::from_seed(*first))
}

/// Seeds a generator from the chip's noise, and gives ADC1 back for other uses.
///
/// # Errors
///
/// If there is no noise. See [`seed_from`].
#[cfg(feature = "esp32s3")]
pub fn seed<'d>(
    rng: esp_hal::peripherals::RNG<'_>,
    mut adc: esp_hal::peripherals::ADC1<'d>,
) -> Result<(ChaCha20Rng, esp_hal::peripherals::ADC1<'d>), NoNoise> {
    use esp_hal::rng::{Trng, TrngSource};

    let source = TrngSource::new(rng, adc.reborrow());
    let trng = Trng::try_new().map_err(|_| NoNoise)?;
    let seeded = seed_from(|bytes| trng.read(bytes));
    // Dropping the source panics while there is still a generator.
    drop(trng);
    drop(source);
    Ok((seeded?, adc))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draws(first: [u8; SEED], second: [u8; SEED]) -> Result<ChaCha20Rng, NoNoise> {
        let mut draws = [first, second].into_iter();
        seed_from(|bytes| *bytes = draws.next().unwrap())
    }

    #[test]
    fn refuses_what_is_not_noise() {
        assert!(draws([0; SEED], [1; SEED]).is_err());
        assert!(draws([0xFF; SEED], [1; SEED]).is_err());
        assert!(draws([7; SEED], [7; SEED]).is_err());
        assert_eq!(
            draws([7; SEED], [8; SEED]),
            Ok(ChaCha20Rng::from_seed([7; SEED]))
        );
    }
}
