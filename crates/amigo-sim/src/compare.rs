//! Compares arrangements of the same mesh, for example MeshCore's nodes only against a mix.
//!
//! Each arrangement runs with the same seeds. One is worse than another if it delivers less, or uses more
//! airtime, by more than 2 % on average over the seeds, and the 95 % interval of the difference does not
//! include zero. The random numbers of two arrangements do not follow the same order, so one seed says
//! nothing.
//!
//! Where the first arrangement itself delivers less than 90 %, chance decides too much. Such a comparison is
//! a stress test: it reports its numbers and is not judged.

use std::fmt;

use amigo_radio::Duration;

/// How much worse is accepted.
const ACCEPTED: f64 = 0.02;
/// The delivery rate below which a comparison is a stress test.
const STRESS: f64 = 0.9;

/// What came of one run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Messages that should have arrived, once for each receiver.
    pub expected: u32,
    /// How long each message that arrived was on its way.
    pub delays: Vec<Duration>,
    pub airtime: Duration,
    pub frames: u64,
}

impl Outcome {
    /// The share of messages that arrived.
    pub fn delivery(&self) -> f64 {
        self.delays.len() as f64 / f64::from(self.expected.max(1))
    }

    pub fn median_delay(&self) -> Option<Duration> {
        let mut delays = self.delays.clone();
        delays.sort_unstable();
        delays.get(delays.len() / 2).copied()
    }
}

/// The runs of one arrangement, one for each seed.
#[derive(Clone, Debug)]
pub struct Runs {
    pub name: String,
    pub outcomes: Vec<Outcome>,
}

impl Runs {
    fn mean(&self, value: impl Fn(&Outcome) -> f64) -> f64 {
        mean(&self.outcomes.iter().map(value).collect::<Vec<_>>())
    }
}

/// An average difference and its 95 % interval.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Difference {
    pub mean: f64,
    /// `None` with fewer than two seeds.
    pub interval: Option<(f64, f64)>,
}

impl Difference {
    /// From one difference for each seed.
    pub fn of(differences: &[f64]) -> Difference {
        let n = differences.len();
        let mean = mean(differences);
        let interval = (n >= 2).then(|| {
            let squares: f64 = differences.iter().map(|d| (d - mean) * (d - mean)).sum();
            let error = (squares / (n - 1) as f64 / n as f64).sqrt();
            (mean - t95(n - 1) * error, mean + t95(n - 1) * error)
        });
        Difference { mean, interval }
    }

    fn is_above(&self, limit: f64) -> bool {
        self.mean > limit && self.interval.is_some_and(|(low, _)| low > 0.0)
    }

    fn is_below(&self, limit: f64) -> bool {
        self.mean < limit && self.interval.is_some_and(|(_, high)| high < 0.0)
    }
}

impl fmt::Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:+.1} %", self.mean * 100.0)?;
        match self.interval {
            Some((low, high)) => write!(f, " ({:+.1} to {:+.1})", low * 100.0, high * 100.0),
            None => write!(f, " (one seed)"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Not worse, as far as these seeds show.
    Fine,
    Worse,
    /// Not judged: a stress test, or fewer than two seeds.
    Unjudged,
}

/// One arrangement against the first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Judged {
    /// In shares of all messages.
    pub delivery: Difference,
    /// In shares of the airtime of the first arrangement.
    pub airtime: Difference,
    pub verdict: Verdict,
}

/// The runs of all arrangements. The first is what the others are compared with.
#[derive(Clone, Debug, Default)]
pub struct Comparison {
    pub runs: Vec<Runs>,
}

impl Comparison {
    /// Runs an arrangement with each seed.
    pub fn add(&mut self, name: &str, seeds: &[u64], run: impl Fn(u64) -> Outcome) {
        let outcomes: Vec<Outcome> = seeds.iter().map(|seed| run(*seed)).collect();
        if let Some(first) = self.runs.first() {
            assert_eq!(first.outcomes.len(), outcomes.len(), "use the same seeds");
        }
        self.runs.push(Runs {
            name: name.to_owned(),
            outcomes,
        });
    }

    /// Whether the first arrangement delivers too little to judge the others by.
    pub fn is_stress_test(&self) -> bool {
        self.runs
            .first()
            .is_some_and(|runs| runs.mean(Outcome::delivery) < STRESS)
    }

    /// Arrangement `i` against the first.
    pub fn judge(&self, i: usize) -> Judged {
        let pairs = || self.runs[0].outcomes.iter().zip(&self.runs[i].outcomes);
        let delivery: Vec<f64> = pairs().map(|(a, b)| b.delivery() - a.delivery()).collect();
        let airtime: Vec<f64> = pairs()
            .map(|(a, b)| {
                let [a, b] = [a, b].map(|o| o.airtime.as_micros() as f64);
                (b - a) / a.max(1.0)
            })
            .collect();
        let (delivery, airtime) = (Difference::of(&delivery), Difference::of(&airtime));
        let verdict = if self.is_stress_test() || delivery.interval.is_none() {
            Verdict::Unjudged
        } else if delivery.is_below(-ACCEPTED) || airtime.is_above(ACCEPTED) {
            Verdict::Worse
        } else {
            Verdict::Fine
        };
        Judged {
            delivery,
            airtime,
            verdict,
        }
    }

    /// Prints the numbers, and panics if an arrangement is worse than the first.
    pub fn check(&self) {
        println!("{self}");
        for (i, runs) in self.runs.iter().enumerate().skip(1) {
            let judged = self.judge(i);
            assert_ne!(judged.verdict, Verdict::Worse, "{} is worse", runs.name);
        }
    }
}

impl fmt::Display for Comparison {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seeds = self.runs.first().map_or(0, |runs| runs.outcomes.len());
        write!(f, "{seeds} seeds, averages")?;
        if self.is_stress_test() {
            write!(f, "; a stress test, not judged")?;
        }
        for (i, runs) in self.runs.iter().enumerate() {
            let delay = |o: &Outcome| o.median_delay().map_or(0.0, |d| d.as_micros() as f64 / 1e6);
            write!(
                f,
                "\n{:24} delivered {:5.1} %, airtime {:7.1} s, frames {:6.1}, median delay {:5.2} s",
                runs.name,
                runs.mean(Outcome::delivery) * 100.0,
                runs.mean(|o| o.airtime.as_micros() as f64 / 1e6),
                runs.mean(|o| o.frames as f64),
                runs.mean(delay),
            )?;
            if i > 0 {
                let judged = self.judge(i);
                write!(
                    f,
                    "\n{:24} delivery {}, airtime {}: {:?}",
                    "", judged.delivery, judged.airtime, judged.verdict
                )?;
            }
        }
        Ok(())
    }
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len().max(1) as f64
}

/// The factor for a 95 % interval, for this many degrees of freedom.
fn t95(freedom: usize) -> f64 {
    const TABLE: [f64; 30] = [
        12.706, 4.303, 3.182, 2.776, 2.571, 2.447, 2.365, 2.306, 2.262, 2.228, 2.201, 2.179, 2.160,
        2.145, 2.131, 2.120, 2.110, 2.101, 2.093, 2.086, 2.080, 2.074, 2.069, 2.064, 2.060, 2.056,
        2.052, 2.048, 2.045, 2.042,
    ];
    match TABLE.get(freedom.wrapping_sub(1)) {
        Some(t) => *t,
        None => 1.96 + 2.45 / freedom as f64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(delivered: usize, airtime: u64) -> Outcome {
        Outcome {
            expected: 100,
            delays: vec![Duration::from_secs(1); delivered],
            airtime: Duration::from_secs(airtime),
            frames: 1,
        }
    }

    fn judge(first: [(usize, u64); 5], second: [(usize, u64); 5]) -> Verdict {
        let mut comparison = Comparison::default();
        for (name, runs) in [("first", first), ("second", second)] {
            comparison.add(name, &[0, 1, 2, 3, 4], |i| {
                let (delivered, airtime) = runs[i as usize];
                outcome(delivered, airtime)
            });
        }
        comparison.judge(1).verdict
    }

    const BASE: [(usize, u64); 5] = [(98, 100), (97, 102), (99, 98), (96, 101), (98, 99)];

    #[test]
    fn worse_needs_size_and_certainty() {
        assert_eq!(judge(BASE, BASE), Verdict::Fine);
        // 5 points less, in every run.
        assert_eq!(judge(BASE, BASE.map(|(d, a)| (d - 5, a))), Verdict::Worse);
        // 1 point less, in every run.
        assert_eq!(judge(BASE, BASE.map(|(d, a)| (d - 1, a))), Verdict::Fine);
        // 5 points less on average, but only by one bad run.
        let mut one = BASE;
        one[2].0 -= 25;
        assert_eq!(judge(BASE, one), Verdict::Fine);
        assert_eq!(judge(BASE, BASE.map(|(d, a)| (d, a + 5))), Verdict::Worse);
        assert_eq!(
            judge(BASE, BASE.map(|(d, a)| (d + 2, a - 9))),
            Verdict::Fine
        );
    }

    #[test]
    fn stress_tests_and_single_seeds_are_not_judged() {
        let low = BASE.map(|(d, a)| (d - 20, a));
        assert_eq!(
            judge(low, low.map(|(d, a)| (d - 9, a * 2))),
            Verdict::Unjudged
        );
        let mut one = Comparison::default();
        one.add("first", &[1], |_| outcome(100, 1));
        one.add("second", &[1], |_| outcome(0, 9));
        assert_eq!(one.judge(1).verdict, Verdict::Unjudged);
    }

    /// The example of a paired test: differences 1 to 5 have mean 3 and deviation 1.581.
    #[test]
    fn interval_is_that_of_students_t() {
        let difference = Difference::of(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        let (low, high) = difference.interval.unwrap();
        assert!((low - 1.037).abs() < 0.001 && (high - 4.963).abs() < 0.001);
        assert!((t95(31) - 2.040).abs() < 0.002 && (t95(100) - 1.984).abs() < 0.002);
    }

    #[test]
    fn median() {
        let mut outcome = outcome(0, 1);
        assert_eq!(outcome.median_delay(), None);
        outcome.delays = [5, 1, 9].map(Duration::from_secs).to_vec();
        assert_eq!(outcome.median_delay(), Some(Duration::from_secs(5)));
    }
}
