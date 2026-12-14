// SPDX-License-Identifier: MPL-2.0
//! Uniform integer draws from a half-open range on top of the test-local `pcg::Rng`.
//!
//! The draws match the engine's `Rng::range` for half-open integer ranges, so the oracles' seeded inputs do
//! not depend on which crate supplies the generator:
//! - an empty range (`start >= end`) returns `start` and draws nothing;
//! - otherwise `span = end - start` (wrapping) and the result is `start + below(span)` (wrapping), where
//!   `below` is the reference `pcg32_boundedrand` rejection: `threshold = (0 - span) % span`, draw until the
//!   raw value is at least `threshold`, return `raw % span`;
//! - `u32` draws 32-bit raw values (`next_u32`); `u64` and `usize` draw 64-bit raw values (`next_u64`, high
//!   word first), with a `usize` span widened to `u64`.

#![allow(
    dead_code,
    reason = "each test binary uses a part of this (ADR-1640: shared test helpers)"
)]

use core::ops::Range;

use crate::pcg::Rng;

/// Unsigned integers a half-open range can be drawn from.
pub trait UniformInt: Copy {
    /// One uniform draw from `range`.
    fn draw(range: Range<Self>, rng: &mut Rng) -> Self;
}

/// `range` on the test-local generator.
pub trait RangeDraw {
    /// Uniform in `range` (`start..end`); an empty range returns its start.
    fn range<T: UniformInt>(&mut self, range: Range<T>) -> T;
}

impl RangeDraw for Rng {
    fn range<T: UniformInt>(&mut self, range: Range<T>) -> T {
        T::draw(range, self)
    }
}

/// Uniform in `[0, bound)` from 32-bit draws; `bound` is non-zero.
fn below_u32(rng: &mut Rng, bound: u32) -> u32 {
    let threshold = bound.wrapping_neg() % bound;
    loop {
        let r = rng.next_u32();
        if r >= threshold {
            return r % bound;
        }
    }
}

/// Uniform in `[0, bound)` from 64-bit draws; `bound` is non-zero.
fn below_u64(rng: &mut Rng, bound: u64) -> u64 {
    let threshold = bound.wrapping_neg() % bound;
    loop {
        let r = rng.next_u64();
        if r >= threshold {
            return r % bound;
        }
    }
}

impl UniformInt for u32 {
    fn draw(range: Range<Self>, rng: &mut Rng) -> Self {
        if range.start >= range.end {
            return range.start;
        }
        range
            .start
            .wrapping_add(below_u32(rng, range.end.wrapping_sub(range.start)))
    }
}

impl UniformInt for u64 {
    fn draw(range: Range<Self>, rng: &mut Rng) -> Self {
        if range.start >= range.end {
            return range.start;
        }
        range
            .start
            .wrapping_add(below_u64(rng, range.end.wrapping_sub(range.start)))
    }
}

impl UniformInt for usize {
    fn draw(range: Range<Self>, rng: &mut Rng) -> Self {
        if range.start >= range.end {
            return range.start;
        }
        let span = range.end.wrapping_sub(range.start) as u64;
        range.start.wrapping_add(below_u64(rng, span) as usize)
    }
}

/// Known-answer vectors for the range draws, from the reference `pcg32` sequence and the
/// `pcg32_boundedrand` rejection: the first draws of `0..12` and a fold over 10,000 rounds of mixed
/// ranges, two of which (`0..0xc000_0000` and `0..3 << 62`) reject a quarter of their raw values. A change
/// to this copy fails here before it moves an oracle input.
pub fn range_vectors_hold() -> bool {
    let mut rng = Rng::new(0x6865_6967_6874_0001);
    let first: [u32; 8] = core::array::from_fn(|_| rng.range(0u32..12));

    let mut rng = Rng::new(0x6669_656c_6400_0001);
    let mut fold: u64 = 0xcbf2_9ce4_8422_2325;
    for _ in 0..10_000 {
        let round = [
            u64::from(rng.range(0u32..12)),
            rng.range(0u64..600),
            rng.range(2usize..48) as u64,
            rng.range(30usize..60) as u64,
            u64::from(rng.range(0u32..0xc000_0000)),
            rng.range(0u64..3 << 62),
            rng.range(5u64..3 << 62),
        ];
        for v in round {
            fold = (fold ^ v).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    first == [8, 8, 10, 2, 11, 11, 6, 1] && fold == 0xf0fb_801e_5e23_8bf3
}
