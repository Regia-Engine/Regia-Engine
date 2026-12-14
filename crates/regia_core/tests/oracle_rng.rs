// SPDX-License-Identifier: MPL-2.0
// ADR-14205. Test only. The `oracle` module is the reference generator, copied token for token
// (rustfmt layout only), that the differential test below compares `regia_core::math::Rng` with.

//! Differential oracle: `regia_core::math::Rng` against the partner game's PCG32, bit for bit.
//!
//! Seeds, streams, draw kinds and bounds come from a fixed-seed `Rng`; every case builds both
//! generators from the same words and compares each draw (`next_u32`, `next_u64`, the 24-bit float,
//! the bounded integer) and the `(state, inc)` words after it, then round-trips the words mid-stream.

use regia_core::math::Rng;

mod oracle {
    //! The reference generator, unchanged.

    /// PCG multiplier for the 64-bit LCG step.
    const MULT: u64 = 6_364_136_223_846_793_005;

    /// Stream selector used by [`Pcg32::new`].
    const DEFAULT_STREAM: u64 = 0xda3e_39cb_94b9_5bdb;

    /// A PCG32 generator.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Pcg32 {
        state: u64,
        inc: u64,
    }

    impl Pcg32 {
        /// A generator on the default stream, seeded with `seed`.
        pub fn new(seed: u64) -> Self {
            Self::with_stream(seed, DEFAULT_STREAM)
        }

        /// A generator seeded with `seed` on the stream numbered `stream`. Different streams give
        /// unrelated sequences for the same seed.
        pub fn with_stream(seed: u64, stream: u64) -> Self {
            let mut rng = Pcg32 {
                state: 0,
                inc: (stream << 1) | 1,
            };
            rng.next_u32();
            rng.state = rng.state.wrapping_add(seed);
            rng.next_u32();
            rng
        }

        /// Rebuild a generator from the two words returned by [`Pcg32::to_parts`]. `inc` is forced
        /// odd, as the algorithm requires.
        pub fn from_parts(state: u64, inc: u64) -> Self {
            Pcg32 { state, inc: inc | 1 }
        }

        /// The internal `(state, inc)` words, for snapshots.
        pub fn to_parts(self) -> (u64, u64) {
            (self.state, self.inc)
        }

        /// The next 32 random bits.
        pub fn next_u32(&mut self) -> u32 {
            let old = self.state;
            self.state = old.wrapping_mul(MULT).wrapping_add(self.inc);
            let xorshifted = (((old >> 18) ^ old) >> 27) as u32;
            let rot = (old >> 59) as u32;
            xorshifted.rotate_right(rot)
        }

        /// The next 64 random bits (two draws, high word first).
        pub fn next_u64(&mut self) -> u64 {
            let hi = u64::from(self.next_u32());
            (hi << 32) | u64::from(self.next_u32())
        }

        /// A float in `[0, 1)` with 24 random bits; exact, no rounding involved.
        pub fn next_f32(&mut self) -> f32 {
            (self.next_u32() >> 8) as f32 * (1.0 / 16_777_216.0)
        }

        /// An unbiased integer in `0..bound` (rejection sampling). `bound == 0` returns 0 without
        /// drawing.
        pub fn below(&mut self, bound: u32) -> u32 {
            if bound == 0 {
                return 0;
            }
            let threshold = bound.wrapping_neg() % bound;
            loop {
                let r = self.next_u32();
                if r >= threshold {
                    return r % bound;
                }
            }
        }
    }
}

use oracle::Pcg32;

/// The partner game's default stream: its `new(seed)` is `Rng::with_stream(seed, PARTNER_STREAM)`.
/// A fixture value; `Rng::new` keeps Regia's own default stream.
const PARTNER_STREAM: u64 = 0xda3e_39cb_94b9_5bdb;

/// Differential cases (each a fresh seed and stream, then a run of mixed draws).
const CASES: usize = 12_000;

/// Draws per case.
const DRAWS: usize = 40;

/// A bound for `below`: zero, small, a power of two, just above `2^31` (heavy rejection) or any word.
fn pick_bound(meta: &mut Rng) -> u32 {
    match meta.next_u32() % 6 {
        0 => 0,
        1 => 1 + meta.next_u32() % 16,
        2 => 1 << (meta.next_u32() % 32),
        3 => 0x8000_0000 + meta.next_u32() % 1024,
        4 => u32::MAX - meta.next_u32() % 1024,
        _ => meta.next_u32(),
    }
}

/// One draw of the kind `kind` from both generators; panics with the case on any differing bit.
fn draw_both(case: usize, step: usize, kind: u32, bound: u32, ours: &mut Rng, theirs: &mut Pcg32) {
    match kind {
        0 => assert_eq!(
            ours.next_u32(),
            theirs.next_u32(),
            "case {case} step {step} next_u32"
        ),
        1 => assert_eq!(
            ours.next_u64(),
            theirs.next_u64(),
            "case {case} step {step} next_u64"
        ),
        2 => assert_eq!(
            ours.f32().to_bits(),
            theirs.next_f32().to_bits(),
            "case {case} step {step} f32"
        ),
        _ => assert_eq!(
            ours.range(0..bound),
            theirs.below(bound),
            "case {case} step {step} below({bound})"
        ),
    }
    assert_eq!(
        ours.to_parts(),
        theirs.to_parts(),
        "case {case} step {step} parts"
    );
}

#[test]
fn rng_matches_the_partner_generator_bit_for_bit() {
    let mut meta = Rng::with_stream(0x5eed_0001, 0x0dd5_7ea3);
    for case in 0..CASES {
        let seed = meta.next_u64();
        // Every fourth case uses the partner's default stream through its `new`.
        let (mut ours, mut theirs) = if case % 4 == 0 {
            (Rng::with_stream(seed, PARTNER_STREAM), Pcg32::new(seed))
        } else {
            let stream = meta.next_u64();
            (Rng::with_stream(seed, stream), Pcg32::with_stream(seed, stream))
        };
        assert_eq!(ours.to_parts(), theirs.to_parts(), "case {case} seeding");
        for step in 0..DRAWS {
            let kind = meta.next_u32() % 4;
            let bound = pick_bound(&mut meta);
            draw_both(case, step, kind, bound, &mut ours, &mut theirs);
            if step == DRAWS / 2 {
                // Mid-stream snapshot: both rebuild from the words (with `inc` sometimes made even,
                // which `from_parts` forces odd again) and continue identically.
                let (state, inc) = ours.to_parts();
                let inc = if meta.bool() { inc & !1 } else { inc };
                ours = Rng::from_parts(state, inc);
                theirs = Pcg32::from_parts(state, inc);
                assert_eq!(ours.to_parts(), theirs.to_parts(), "case {case} from_parts");
            }
        }
    }
}

/// The fixture stream really is the partner default: same first words for a spread of seeds.
#[test]
fn partner_stream_is_the_partner_default() {
    for seed in [0u64, 1, 42, u64::MAX, 0x0123_4567_89ab_cdef] {
        let mut ours = Rng::with_stream(seed, PARTNER_STREAM);
        let mut theirs = Pcg32::new(seed);
        for _ in 0..8 {
            assert_eq!(ours.next_u32(), theirs.next_u32(), "seed {seed}");
        }
    }
    // Regia's own default stream is a different one: `Rng::new` is not the partner's `new`.
    assert_ne!(Rng::new(42).to_parts(), Pcg32::new(42).to_parts());
}
