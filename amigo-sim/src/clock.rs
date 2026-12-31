//! Virtual time and repeatable randomness.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

use amigo_radio::Instant;
use rand_chacha::ChaCha20Rng;
use rand_chacha::rand_core::{Rng, SeedableRng};
use sha2::{Digest, Sha256};

/// Things to come, ordered by time, and by order of entry when the time is the same.
pub(crate) struct Queue<T> {
    heap: BinaryHeap<Entry<T>>,
    next: u64,
}

struct Entry<T> {
    key: Reverse<(Instant, u64)>,
    item: T,
}

impl<T> PartialEq for Entry<T> {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl<T> Eq for Entry<T> {}

impl<T> PartialOrd for Entry<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for Entry<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}

impl<T> Queue<T> {
    pub fn new() -> Self {
        Queue {
            heap: BinaryHeap::new(),
            next: 0,
        }
    }

    pub fn push(&mut self, at: Instant, item: T) {
        self.heap.push(Entry {
            key: Reverse((at, self.next)),
            item,
        });
        self.next += 1;
    }

    /// The first item, if it is due by `until`.
    pub fn pop(&mut self, until: Instant) -> Option<(Instant, T)> {
        let Reverse((at, _)) = self.heap.peek()?.key;
        if at > until {
            return None;
        }
        self.heap.pop().map(|entry| (at, entry.item))
    }
}

/// The seed of a run. All its randomness comes from here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seed(pub u64);

impl Seed {
    /// The random stream with this name. It depends on nothing but the seed and the name.
    pub fn stream(self, name: &str) -> Stream {
        Stream(self.chacha(name))
    }

    /// The same as a plain generator, for code that wants one.
    pub fn chacha(self, name: &str) -> ChaCha20Rng {
        let hash = Sha256::new()
            .chain_update(self.0.to_le_bytes())
            .chain_update(name.as_bytes())
            .finalize();
        ChaCha20Rng::from_seed(hash.into())
    }
}

/// A random stream. See [`Seed::stream`].
#[derive(Clone, Debug)]
pub struct Stream(ChaCha20Rng);

impl Stream {
    pub fn draw(&mut self) -> u64 {
        self.0.next_u64()
    }

    /// Evenly from 0 to `n` - 1; 0 if `n` is 0.
    pub fn below(&mut self, n: u64) -> u64 {
        ((u128::from(self.draw()) * u128::from(n)) >> 64) as u64
    }

    /// True this many times in a million.
    pub fn chance(&mut self, per_million: u32) -> bool {
        self.below(1_000_000) < per_million.into()
    }

    pub fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut bytes = [0; N];
        self.0.fill_bytes(&mut bytes);
        bytes
    }

    /// About normally distributed, with this standard deviation: the sum of twelve even draws. Whole numbers
    /// only, so that every computer gives the same.
    pub(crate) fn normal(&mut self, deviation: i64) -> i64 {
        const ONE: i64 = 1 << 20;
        let sum: i64 = (0..12).map(|_| self.below(ONE as u64) as i64).sum();
        (sum - 6 * ONE) * deviation / ONE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_keeps_order_of_entry() {
        let at = Instant::from_micros;
        let mut queue = Queue::new();
        for (time, item) in [(5, 'c'), (3, 'a'), (5, 'd'), (3, 'b'), (9, 'e')] {
            queue.push(at(time), item);
        }
        let order: Vec<_> = std::iter::from_fn(|| queue.pop(at(5))).collect();
        assert_eq!(
            order,
            [(at(3), 'a'), (at(3), 'b'), (at(5), 'c'), (at(5), 'd')]
        );
        assert_eq!(queue.pop(at(8)), None);
        assert_eq!(queue.pop(at(9)), Some((at(9), 'e')));
    }

    #[test]
    fn streams_depend_on_seed_and_name_only() {
        let first = |seed, name: &str| Seed(seed).stream(name).draw();
        assert_eq!(first(1, "node A"), first(1, "node A"));
        assert_ne!(first(1, "node A"), first(1, "node B"));
        assert_ne!(first(1, "node A"), first(2, "node A"));
        // Fixed, so that a seed from an old report still gives the same run.
        assert_eq!(first(1, "node A"), 1_862_374_910_270_850_234);
    }

    #[test]
    fn draws_are_in_range() {
        let mut stream = Seed(1).stream("draws");
        assert!((0..10_000).all(|_| stream.below(7) < 7));
        assert_eq!(stream.below(0), 0);
        let hits = (0..100_000).filter(|_| stream.chance(100_000)).count();
        assert!((9_000..11_000).contains(&hits), "{hits}");
        let normal: Vec<i64> = (0..10_000).map(|_| stream.normal(1000)).collect();
        let mean = normal.iter().sum::<i64>() / 10_000;
        let within = normal.iter().filter(|n| n.abs() < 1000).count();
        assert!(mean.abs() < 50, "{mean}");
        assert!((6_500..7_200).contains(&within), "{within}");
    }
}
