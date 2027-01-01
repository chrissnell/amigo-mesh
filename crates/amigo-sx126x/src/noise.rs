//! The noise floor, measured as stock does it (`RadioLibWrappers.cpp:62-110`).

use amigo_radio::{Duration, FrontEnd, Instant};

use crate::bus::Link;
use crate::regs::irq;
use crate::{Error, PowerSwitch, State, Sx126x, cmd};

const SAMPLES: u8 = 64;
/// Samples this far above the floor, in dB, are a signal and not noise.
const SIGNAL_ABOVE: i32 = 14;
const LOWEST: i32 = -120;
/// `Dispatcher.cpp:67-71`.
const MEASURE_EVERY: Duration = Duration::from_millis(2_000);

/// Stock takes a sample each time round its main loop. That would keep the processor
/// awake.
const SAMPLE_EVERY: Duration = Duration::from_millis(250);
const SAMPLES_AT_ONCE: u8 = 8;

/// All values are in whole dBm at the chip, as in stock. The gain of a front end is in
/// both the floor and what is compared with it.
#[derive(Clone, Copy, Debug)]
pub struct NoiseFloor {
    floor: i32,
    sum: i32,
    count: u8,
    sampled: Option<Instant>,
    started: Option<Instant>,
}

impl NoiseFloor {
    /// Starts at 0, so the first samples are always accepted.
    pub const fn new() -> Self {
        Self {
            floor: 0,
            sum: 0,
            count: 0,
            sampled: None,
            started: None,
        }
    }

    /// The floor in dBm, once it has been measured.
    pub fn measured(&self) -> Option<i8> {
        i8::try_from(self.floor).ok().filter(|floor| *floor != 0)
    }

    /// Adds a sample as the chip gives it: half dBm, without the sign.
    fn add(&mut self, raw: u8) {
        if self.count >= SAMPLES {
            return;
        }
        // Stock cuts the half dB off, towards 0.
        let rssi = -i32::from(raw / 2);
        if rssi < self.floor + SIGNAL_ABOVE {
            self.count += 1;
            self.sum += rssi;
        }
        if self.count == SAMPLES && self.sum != 0 {
            self.floor = (self.sum / i32::from(SAMPLES)).max(LOWEST);
        }
    }

    /// Starts a new measurement, unless one is still running.
    fn restart(&mut self) {
        if self.count >= SAMPLES {
            self.count = 0;
            self.sum = 0;
        }
    }

    /// Whether it is time for some samples. Starts a new measurement when that is due.
    fn is_due(&mut self, now: Instant) -> bool {
        if is_over(self.started, MEASURE_EVERY, now) {
            self.started = Some(now);
            self.restart();
        }
        if self.count >= SAMPLES || !is_over(self.sampled, SAMPLE_EVERY, now) {
            return false;
        }
        self.sampled = Some(now);
        true
    }

    /// Whether a signal is more than `threshold` dB above the floor
    /// (`RadioLibWrappers.cpp:203`). Here the half dB counts.
    pub fn is_exceeded(&self, raw: u8, threshold: u8) -> bool {
        -i32::from(raw) > 2 * (self.floor + i32::from(threshold))
    }
}

fn is_over(since: Option<Instant>, time: Duration, now: Instant) -> bool {
    since.is_none_or(|since| now.since(since) >= time)
}

impl<L: Link, F: FrontEnd, P: PowerSwitch> Sx126x<L, F, P> {
    pub(crate) async fn rssi_now(&mut self) -> Result<u8, Error> {
        let [_, _, raw] = self.link.read(cmd::get_rssi()).await?;
        Ok(raw)
    }

    /// Takes the samples that are due, while nothing arrives.
    pub(crate) async fn sample_noise(&mut self) -> Result<(), Error> {
        if self.state != State::Receiving || !self.noise.is_due(self.link.now()) {
            return Ok(());
        }
        for _ in 0..SAMPLES_AT_ONCE {
            let flags = self.flags().await?;
            if flags & irq::RX_DONE != 0 || self.packet_arriving(flags).await? {
                break;
            }
            let raw = self.rssi_now().await?;
            self.noise.add(raw);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use amigo_stock::{Functions, Version};
    use proptest::prelude::*;
    use proptest::test_runner::TestRunner;

    /// The same samples and restarts give the same floor. Stock works the floor out one
    /// pass after the last sample, so it gets one more pass before each comparison.
    #[test]
    fn noise_floor_matches_stock() {
        let mut stock = Functions::open(Version::Current).unwrap();
        let sample = prop_oneof![
            6 => 180..=250_u8,
            2 => any::<u8>(),
            1 => Just(0_u8),
            1 => Just(255_u8),
        ];
        // The level moves from round to round, so that samples are refused as well.
        let round = (0..60_u8, proptest::collection::vec(sample, 0..100));
        let runs = proptest::collection::vec(round, 1..8);
        let mut runner = TestRunner::new(ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::with_cases(2_000)
        });
        let stock = core::cell::RefCell::new(&mut stock);
        runner
            .run(&runs, |rounds| {
                let stock = &mut **stock.borrow_mut();
                stock.noise_reset();
                let mut ours = NoiseFloor::new();
                for (louder, samples) in rounds {
                    ours.restart();
                    let mut restart = true;
                    for raw in samples {
                        let raw = raw.saturating_sub(louder);
                        ours.add(raw);
                        let floor = stock.noise_sample(-f32::from(raw) / 2.0, restart);
                        restart = false;
                        if ours.count < SAMPLES {
                            prop_assert_eq!(ours.floor, floor);
                        } else {
                            // Complete, so this level is not taken as a sample.
                            prop_assert_eq!(ours.floor, stock.noise_sample(0.0, false));
                        }
                    }
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn floor_is_never_below_minus_120() {
        let mut noise = NoiseFloor::new();
        assert_eq!(noise.measured(), None);
        for _ in 0..SAMPLES {
            noise.add(255);
        }
        assert_eq!(noise.measured(), Some(-120));
    }

    #[test]
    fn threshold_is_strict_and_counts_half_a_db() {
        let mut noise = NoiseFloor::new();
        for _ in 0..SAMPLES {
            noise.add(220);
        }
        assert_eq!(noise.measured(), Some(-110));
        assert!(!noise.is_exceeded(200, 10));
        assert!(noise.is_exceeded(199, 10));
    }

    #[test]
    fn a_measurement_takes_two_seconds_and_then_starts_again() {
        let mut noise = NoiseFloor::new();
        let mut taken = 0;
        for quarter in 0..32_u64 {
            let now = Instant::from_micros(quarter * 250_000);
            if noise.is_due(now) {
                (0..SAMPLES_AT_ONCE).for_each(|_| noise.add(220));
                taken += 1;
            }
            assert!(!noise.is_due(now + Duration::from_millis(249)));
        }
        assert_eq!(taken, 32);
    }
}
