// SPDX-License-Identifier: MPL-2.0
//! Seeded random numbers of the cloth trainer.

/// SplitMix64 generator (Steele, Lea and Flood, "Fast splittable pseudorandom number generators", 2014).
///
/// Every random choice of a training run comes from a generator keyed by the run seed and a counter, so a
/// checkpoint holds counters and no generator state.
#[derive(Debug, Clone)]
pub struct SeededRng {
    state: u64,
}

impl SeededRng {
    /// Creates a generator from `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Creates a generator from several keys; the order of the keys matters.
    #[must_use]
    pub fn keyed(keys: &[u64]) -> Self {
        let mut state = 0x6A09_E667_F3BC_C908_u64;
        for key in keys {
            state = Self::new(state ^ *key).next_u64();
        }
        Self { state }
    }

    /// Next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform number in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1_u64 << 53) as f64
    }

    /// Uniform number in `[low, high)`.
    pub fn range(&mut self, low: f64, high: f64) -> f64 {
        low + (high - low) * self.unit()
    }

    /// Number in `[low, high)` whose logarithm is uniform. Both bounds must be positive.
    pub fn log_range(&mut self, low: f64, high: f64) -> f64 {
        self.range(low.ln(), high.ln()).exp()
    }

    /// Uniform index in `0..count`; `0` when `count` is zero.
    pub fn index(&mut self, count: usize) -> usize {
        ((self.unit() * count as f64) as usize).min(count.saturating_sub(1))
    }

    /// True with probability `p`.
    pub fn chance(&mut self, p: f64) -> bool {
        self.unit() < p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_and_keys() {
        let mut rng = SeededRng::keyed(&[1, 2]);
        for _ in 0..1000 {
            let v = rng.log_range(1e-5, 1e-1);
            assert!((1e-5..1e-1).contains(&v));
            assert!(rng.index(7) < 7);
        }
        assert_eq!(rng.index(0), 0);
        let first = SeededRng::keyed(&[1, 2]).next_u64();
        assert_eq!(first, SeededRng::keyed(&[1, 2]).next_u64());
        assert_ne!(first, SeededRng::keyed(&[2, 1]).next_u64());
    }
}
