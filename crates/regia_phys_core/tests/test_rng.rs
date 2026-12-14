// SPDX-License-Identifier: MPL-2.0
//! Pins the tests' local PCG32 (`tests/support/rng.rs`) to the reference `pcg32_srandom(42, 54)`
//! stream, so every golden folded from its draws keeps its bits.

#[path = "support/rng.rs"]
mod rng;

use rng::Rng;

/// The reference pcg32 demo's first six outputs for `pcg32_srandom(42, 54)`.
#[test]
fn rng_matches_the_reference_sequence() {
    let mut rng = Rng::with_stream(42, 54);
    let out: Vec<u32> = (0..6).map(|_| rng.next_u32()).collect();
    assert_eq!(
        out,
        [
            0xa15c02b7, 0x7b47f409, 0xba1d3330, 0x83d2f293, 0xbfa4784b, 0xcbed606e
        ]
    );
}

/// The 24-bit floats and the two-draw 64-bit words (high word first) on the same stream.
#[test]
fn rng_floats_and_words_match_the_reference() {
    let mut rng = Rng::with_stream(42, 54);
    let floats: Vec<u32> = (0..6).map(|_| rng.f32().to_bits()).collect();
    assert_eq!(
        floats,
        [
            0x3f21_5c02,
            0x3ef6_8fe8,
            0x3f3a_1d33,
            0x3f03_d2f2,
            0x3f3f_a478,
            0x3f4b_ed60
        ]
    );
    let mut rng = Rng::with_stream(42, 54);
    let words: Vec<u64> = (0..4).map(|_| rng.next_u64()).collect();
    assert_eq!(
        words,
        [
            0xa15c_02b7_7b47_f409,
            0xba1d_3330_83d2_f293,
            0xbfa4_784b_cbed_606e,
            0xbfc6_a3ad_812f_ff6d
        ]
    );
}

/// `new` is the default stream, `0xcafe_f00d_d15e_a5e5`.
#[test]
fn rng_new_uses_the_default_stream() {
    let mut a = Rng::new(7);
    let mut b = Rng::with_stream(7, 0xcafe_f00d_d15e_a5e5);
    for _ in 0..16 {
        assert_eq!(a.next_u32(), b.next_u32());
    }
}

/// Rejection-sampled `range(0..bound)`, with a bound just above `2^31` where about half the draws are
/// rejected, and the empty range, which draws nothing.
#[test]
fn rng_bounded_ranges_match_the_reference() {
    let mut rng = Rng::with_stream(42, 54);
    let bounds = [1u32, 2, 3, 6, 7, 10, 100, 1000, 0x8000_0001, 0xffff_ffff];
    let below: Vec<u32> = bounds.iter().map(|&b| rng.range(0..b)).collect();
    assert_eq!(below, [0, 1, 2, 1, 3, 6, 85, 445, 1_713_320_025, 4_181_216_144]);
    let mut after = rng.clone();
    assert_eq!(rng.range(0u32..0), 0);
    assert_eq!(rng.next_u32(), after.next_u32(), "an empty range draws nothing");
}

/// `u64` and `usize` ranges draw two-word values, so they agree with each other on one stream.
#[test]
fn rng_wide_ranges_agree() {
    let mut a = Rng::new(9);
    let mut b = Rng::new(9);
    for bound in [3u64, 250, 600, 900, 1 << 40] {
        assert_eq!(a.range(0u64..bound), b.range(0usize..bound as usize) as u64);
    }
}
