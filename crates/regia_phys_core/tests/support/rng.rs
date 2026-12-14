// SPDX-License-Identifier: MPL-2.0
//! Seeded PCG32 (XSH-RR, 64-bit state) for the oracle and golden tests.
//!
//! Bit-identical to `regia_core::math::Rng` (same default stream, same seeding sequence, same `f32`/`f64`
//! mantissa construction), so goldens folded from these draws keep their bits. It lives here because
//! `regia_phys_core` has no `regia_core` dependency, not even for tests: the crate's closure is `libm`,
//! `serde` and `tracing`. `rng_matches_the_reference_sequence` pins the stream against the reference
//! `pcg32_srandom` output.

#![allow(dead_code)]

use std::ops::Range;

const MULTIPLIER: u64 = 6_364_136_223_846_793_005;

/// A seedable PCG32 generator: the same seed and stream give the same sequence on every platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rng {
    state: u64,
    inc: u64,
}

impl Rng {
    /// Stream used by [`Rng::new`].
    pub const DEFAULT_STREAM: u64 = 0xcafe_f00d_d15e_a5e5;

    /// A generator seeded with `seed` on the default stream.
    pub fn new(seed: u64) -> Self {
        Self::with_stream(seed, Self::DEFAULT_STREAM)
    }

    /// A generator with an explicit stream (the reference `pcg32_srandom(seed, stream)`).
    pub fn with_stream(seed: u64, stream: u64) -> Self {
        let mut rng = Self {
            state: 0,
            inc: (stream << 1) | 1,
        };
        rng.next_u32();
        rng.state = rng.state.wrapping_add(seed);
        rng.next_u32();
        rng
    }

    /// The next 32 random bits.
    pub fn next_u32(&mut self) -> u32 {
        let old = self.state;
        self.state = old.wrapping_mul(MULTIPLIER).wrapping_add(self.inc);
        let xorshifted = (((old >> 18) ^ old) >> 27) as u32;
        let rot = (old >> 59) as u32;
        xorshifted.rotate_right(rot)
    }

    /// The next 64 random bits (two 32-bit outputs, high word first).
    pub fn next_u64(&mut self) -> u64 {
        let hi = u64::from(self.next_u32());
        let lo = u64::from(self.next_u32());
        (hi << 32) | lo
    }

    /// Uniform in `[0, 1)` with 24 bits of precision.
    pub fn f32(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 * (1.0 / (1u32 << 24) as f32)
    }

    /// Uniform in `[0, 1)` with 53 bits of precision.
    pub fn f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }

    /// A fair coin flip (the top bit of one draw).
    pub fn bool(&mut self) -> bool {
        self.next_u32() >> 31 == 1
    }

    /// `true` with probability `p`.
    pub fn chance(&mut self, p: f32) -> bool {
        self.f32() < p
    }

    /// Uniform in the half-open integer range `a..b`; an empty range returns its start and draws nothing.
    pub fn range<T, R: SampleRange<T>>(&mut self, range: R) -> T {
        range.sample(self)
    }

    /// Uniform in `[0, bound)` without modulo bias (rejection as in the reference `pcg32_boundedrand`).
    fn below_u32(&mut self, bound: u32) -> u32 {
        let threshold = bound.wrapping_neg() % bound;
        loop {
            let r = self.next_u32();
            if r >= threshold {
                return r % bound;
            }
        }
    }

    /// The 64-bit form of [`Rng::below_u32`], drawing two-word values.
    fn below_u64(&mut self, bound: u64) -> u64 {
        let threshold = bound.wrapping_neg() % bound;
        loop {
            let r = self.next_u64();
            if r >= threshold {
                return r % bound;
            }
        }
    }
}

/// Integer ranges [`Rng::range`] can sample from: `u32` draws one word, `u64` and `usize` two.
pub trait SampleRange<T> {
    /// Draws one value.
    fn sample(self, rng: &mut Rng) -> T;
}

impl SampleRange<u32> for Range<u32> {
    fn sample(self, rng: &mut Rng) -> u32 {
        if self.start >= self.end {
            return self.start;
        }
        self.start
            .wrapping_add(rng.below_u32(self.end.wrapping_sub(self.start)))
    }
}

impl SampleRange<u64> for Range<u64> {
    fn sample(self, rng: &mut Rng) -> u64 {
        if self.start >= self.end {
            return self.start;
        }
        self.start
            .wrapping_add(rng.below_u64(self.end.wrapping_sub(self.start)))
    }
}

impl SampleRange<usize> for Range<usize> {
    fn sample(self, rng: &mut Rng) -> usize {
        if self.start >= self.end {
            return self.start;
        }
        let span = self.end.wrapping_sub(self.start) as u64;
        self.start.wrapping_add(rng.below_u64(span) as usize)
    }
}
