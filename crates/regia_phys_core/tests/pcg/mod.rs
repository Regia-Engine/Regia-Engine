// SPDX-License-Identifier: MPL-2.0
//! Seeded PCG32 (XSH-RR, 64-bit state) for the geometry tests' point clouds.
//!
//! Algorithm from Melissa E. O'Neill, "PCG: A Family of Simple Fast Space-Efficient Statistically Good
//! Algorithms for Random Number Generation" (2014) and the public `pcg32` reference description. The
//! seeding (`pcg32_srandom` on a fixed default stream), `next_u32`, `next_u64` (high word first), `f32`
//! (top 24 bits) and `bool` (top bit) draw the same sequence as the engine's `Rng`, so the clouds the
//! oracle and the goldens build do not depend on which crate supplies the generator. Layer 0a takes no
//! engine crate, not even as a dev-dependency, so the generator lives here.

#![allow(
    dead_code,
    reason = "each test binary uses a part of this (ADR-1640: shared test helpers)"
)]

/// The PCG32 LCG multiplier.
const MULTIPLIER: u64 = 6_364_136_223_846_793_005;

/// A seeded PCG32 generator.
#[derive(Debug, Clone)]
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

    /// A generator with an explicit stream, as the reference `pcg32_srandom(seed, stream)`.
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

    /// A fair coin flip (the top bit).
    pub fn bool(&mut self) -> bool {
        self.next_u32() >> 31 == 1
    }
}

/// Known-answer vectors: the first outputs of the reference `pcg32_srandom(42, 54)` sequence, so a
/// change to this copy fails here before it moves an oracle cloud or a golden word.
pub fn reference_vectors_hold() -> bool {
    let mut rng = Rng::with_stream(42, 54);
    let got: [u32; 6] = core::array::from_fn(|_| rng.next_u32());
    got == [
        0xa15c_02b7,
        0x7b47_f409,
        0xba1d_3330,
        0x83d2_f293,
        0xbfa4_784b,
        0xcbed_606e,
    ]
}
