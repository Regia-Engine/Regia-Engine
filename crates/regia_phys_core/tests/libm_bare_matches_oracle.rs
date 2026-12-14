// SPDX-License-Identifier: MPL-2.0
//! Differential oracle and cross-target KAT for [`regia_phys_core::LibmBare`] and the
//! [`regia_phys_core::float`] canonical helpers (`canon_zero`, `canonical_f32_bits`, `fmin`,
//! `fmax`, `fclamp`, `total_cmp`).
//!
//! Inside one process, every output of `LibmBare` (and of `float`) is compared by `to_bits`
//! against the test-only oracle copy in `tests/oracle/libm_bare.rs` on 100,000 seeded inputs per
//! method plus edge lists covering zeros, denormals, infinities, NaN payloads and branch cuts.
//!
//! Across targets (x86-64 and aarch64), a NaN produced by bare libm arithmetic keeps the host's
//! sign bit; the cross-target golden hash below folds NaNs canonically so every target matches on
//! every non-NaN result and on every NaN's presence. Fixed known-answer cases independently
//! check exact identities and binary32 rounding without either runtime oracle.

#[path = "oracle/libm_bare.rs"]
mod oracle;
#[path = "support/rng.rs"]
mod rng;

use core::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI, TAU};

use regia_phys_core::float::{
    self, canon_zero, canonical_f32_bits, det_clamp, det_cmp, det_max, det_min, fclamp, fmax, fmin, total_cmp,
};
use regia_phys_core::hash::Mix;
use regia_phys_core::{DetMath, LibmBare};
use rng::Rng;

/// Seeded cases per method (in addition to the explicit edge lists).
const CASES: usize = 100_000;

/// Fixed seed base for the oracle KAT.
const SEED_BASE: u64 = 0x1b42_0a7e_5c39_0000;

/// Tag for the cross-target canonicalized golden hash (`RGLMBARE`).
const GOLDEN_TAG: u64 = u64::from_le_bytes(*b"RGLMBARE");

/// Comprehensive `f32` edge list: zeros, denormals, extrema, infinities, NaN payloads, `±1`, `±π`
/// and values bracketing every branch cut and overflow/underflow boundary.
fn f32_edges() -> Vec<f32> {
    let one_bits = 1.0f32.to_bits();
    let neg_one_bits = (-1.0f32).to_bits();
    let half_pi_bits = FRAC_PI_2.to_bits();
    let neg_half_pi_bits = (-FRAC_PI_2).to_bits();
    let pi_bits = PI.to_bits();
    let neg_pi_bits = (-PI).to_bits();
    vec![
        0.0,
        -0.0,
        // Smallest and largest subnormals (denormals).
        f32::from_bits(1),
        f32::from_bits(0x8000_0001),
        f32::from_bits(0x007f_ffff),
        f32::from_bits(0x807f_ffff),
        // Smallest positive/negative normals and epsilon.
        f32::MIN_POSITIVE,
        -f32::MIN_POSITIVE,
        f32::EPSILON,
        -f32::EPSILON,
        // Unit and branch-cut neighbors for asin/acos/ln_1p/log.
        1.0,
        -1.0,
        f32::from_bits(one_bits - 1),
        f32::from_bits(one_bits + 1),
        f32::from_bits(neg_one_bits - 1),
        f32::from_bits(neg_one_bits + 1),
        0.5,
        -0.5,
        2.0,
        -2.0,
        10.0,
        -10.0,
        // Trig branch cuts and quadrant multiples.
        FRAC_PI_4,
        -FRAC_PI_4,
        FRAC_PI_2,
        -FRAC_PI_2,
        f32::from_bits(half_pi_bits - 1),
        f32::from_bits(half_pi_bits + 1),
        f32::from_bits(neg_half_pi_bits - 1),
        f32::from_bits(neg_half_pi_bits + 1),
        3.0 * FRAC_PI_4,
        -3.0 * FRAC_PI_4,
        PI,
        -PI,
        f32::from_bits(pi_bits - 1),
        f32::from_bits(pi_bits + 1),
        f32::from_bits(neg_pi_bits - 1),
        f32::from_bits(neg_pi_bits + 1),
        TAU,
        -TAU,
        // Exp / exp2 / hypot boundaries.
        88.722_83,
        89.0,
        -103.972_08,
        -104.0,
        127.0,
        128.0,
        -126.0,
        -150.0,
        1.0e-38,
        -1.0e-38,
        1.0e38,
        -1.0e38,
        // Extrema, infinities, canonical and non-canonical NaNs (positive/negative, quiet/signaling).
        f32::MAX,
        f32::MIN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        -f32::NAN,
        f32::from_bits(0x7fc0_0000),
        f32::from_bits(0xffc0_0000),
        f32::from_bits(0x7fc0_1234),
        f32::from_bits(0xffc0_1234),
        f32::from_bits(0x7f80_0001),
        f32::from_bits(0xff80_0001),
    ]
}

/// Comprehensive `f64` edge list for `sqrt_f64`.
fn f64_edges() -> Vec<f64> {
    vec![
        0.0,
        -0.0,
        f64::from_bits(1),
        f64::from_bits(0x8000_0000_0000_0001),
        f64::from_bits(0x000f_ffff_ffff_ffff),
        f64::from_bits(0x800f_ffff_ffff_ffff),
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
        f64::EPSILON,
        -f64::EPSILON,
        0.25,
        0.5,
        1.0,
        -1.0,
        2.0,
        4.0,
        core::f64::consts::PI,
        -core::f64::consts::PI,
        1.0e100,
        1.0e-100,
        f64::MAX,
        f64::MIN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        -f64::NAN,
        f64::from_bits(0x7ff8_0000_0000_0000),
        f64::from_bits(0xfff8_0000_0000_0000),
        f64::from_bits(0x7ff8_0000_0000_1234),
        f64::from_bits(0xfff8_0000_0000_1234),
        f64::from_bits(0x7ff0_0000_0000_0001),
        f64::from_bits(0xfff0_0000_0000_0001),
    ]
}

/// Draws a mixed `f32` test input: uniform in `[-limit, limit)`, wide exponential range, or raw
/// arbitrary 32-bit pattern (covering subnormals, extrema, infinities and arbitrary NaN payloads).
fn draw_f32(rng: &mut Rng, limit: f32) -> f32 {
    match rng.next_u32() & 7 {
        0 => f32::from_bits(rng.next_u32()),
        1 => {
            let exp = rng.next_u32() % 254;
            let sign = (rng.next_u32() & 1) << 31;
            let mant = rng.next_u32() & 0x007f_ffff;
            f32::from_bits(sign | (exp << 23) | mant)
        }
        _ => (rng.f32() * 2.0 - 1.0) * limit,
    }
}

/// Draws a mixed `f64` test input for `sqrt_f64`.
fn draw_f64(rng: &mut Rng) -> f64 {
    match rng.next_u32() & 7 {
        0 => f64::from_bits(rng.next_u64()),
        1 => (rng.f64() * 2.0 - 1.0) * 1.0e12,
        _ => rng.f64() * 1.0e6,
    }
}

/// Folds a single `f32` into `mix` with NaNs canonicalized (preserving `-0.0` vs `+0.0`, since
/// signed-zero outputs of libm are bit-identical across x86-64 and aarch64).
fn fold_f32_cross_target(mix: &mut Mix, v: f32) {
    let bits = if v.is_nan() {
        float::CANONICAL_NAN_BITS
    } else {
        v.to_bits()
    };
    mix.u64(u64::from(bits));
}

/// Folds a single `f64` into `mix` with NaNs canonicalized (preserving signed zeros).
fn fold_f64_cross_target(mix: &mut Mix, v: f64) {
    let bits = if v.is_nan() {
        float::CANONICAL_NAN_BITS_F64
    } else {
        v.to_bits()
    };
    mix.u64(bits);
}

/// Checks one unary `f32 -> f32` method on all edges + 100,000 seeded inputs through both
/// `&LibmBare` and `&dyn DetMath`, returning the canonicalized cross-target hash.
fn check_unary(
    slot: u64,
    label: &str,
    limit: f32,
    got_fn: impl Fn(&(dyn DetMath + 'static), f32) -> f32,
    oracle_fn: impl Fn(f32) -> f32,
) -> u64 {
    let dyn_m: &'static dyn DetMath = &LibmBare;
    let mut mix = Mix::new_raw(GOLDEN_TAG ^ slot);
    let edges = f32_edges();
    for (idx, &x) in edges.iter().enumerate() {
        let got = got_fn(dyn_m, x);
        let want = oracle_fn(x);
        assert_eq!(
            got.to_bits(),
            want.to_bits(),
            "{label} edge[{idx}] x={x:e} ({:#010x}): got {:#010x}, want {:#010x}",
            x.to_bits(),
            got.to_bits(),
            want.to_bits(),
        );
        fold_f32_cross_target(&mut mix, got);
    }
    let mut rng = Rng::new(SEED_BASE + slot);
    for case in 0..CASES {
        let x = draw_f32(&mut rng, limit);
        let got = got_fn(dyn_m, x);
        let want = oracle_fn(x);
        assert_eq!(
            got.to_bits(),
            want.to_bits(),
            "{label} case {case} x={x:e} ({:#010x}): got {:#010x}, want {:#010x}",
            x.to_bits(),
            got.to_bits(),
            want.to_bits(),
        );
        fold_f32_cross_target(&mut mix, got);
    }
    mix.finish()
}

/// Checks one binary `(f32, f32) -> f32` method on the full edge × edge product + 100,000 seeded
/// pairs, returning the canonicalized cross-target hash.
fn check_binary(
    slot: u64,
    label: &str,
    limit_a: f32,
    limit_b: f32,
    got_fn: impl Fn(&(dyn DetMath + 'static), f32, f32) -> f32,
    oracle_fn: impl Fn(f32, f32) -> f32,
) -> u64 {
    let dyn_m: &'static dyn DetMath = &LibmBare;
    let mut mix = Mix::new_raw(GOLDEN_TAG ^ slot);
    let edges = f32_edges();
    for (i, &a) in edges.iter().enumerate() {
        for (j, &b) in edges.iter().enumerate() {
            let got = got_fn(dyn_m, a, b);
            let want = oracle_fn(a, b);
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "{label} edge[{i},{j}] ({a:e}, {b:e}) [{:#010x}, {:#010x}]: got {:#010x}, want {:#010x}",
                a.to_bits(),
                b.to_bits(),
                got.to_bits(),
                want.to_bits(),
            );
            fold_f32_cross_target(&mut mix, got);
        }
    }
    let mut rng = Rng::new(SEED_BASE + slot);
    for case in 0..CASES {
        let a = draw_f32(&mut rng, limit_a);
        let b = draw_f32(&mut rng, limit_b);
        let got = got_fn(dyn_m, a, b);
        let want = oracle_fn(a, b);
        assert_eq!(
            got.to_bits(),
            want.to_bits(),
            "{label} case {case} ({a:e}, {b:e}) [{:#010x}, {:#010x}]: got {:#010x}, want {:#010x}",
            a.to_bits(),
            b.to_bits(),
            got.to_bits(),
            want.to_bits(),
        );
        fold_f32_cross_target(&mut mix, got);
    }
    mix.finish()
}

/// Every `DetMath` method on `LibmBare` and every canonical helper in `regia_phys_core::float`
/// matches the verbatim oracle copy bit for bit on all edge cases and 100,000 seeded inputs per
/// function.
#[test]
fn libm_bare_matches_oracle() {
    assert_eq!(LibmBare.name(), "libm-bare");

    let mut method_hashes = [0u64; 21];
    method_hashes[0] = check_unary(0, "sqrt", 1000.0, DetMath::sqrt, oracle::sqrt);
    method_hashes[1] = check_unary(1, "sin", 100.0, DetMath::sin, oracle::sin);
    method_hashes[2] = check_unary(2, "cos", 100.0, DetMath::cos, oracle::cos);
    method_hashes[3] = check_unary(3, "tan", 100.0, DetMath::tan, oracle::tan);
    method_hashes[4] = check_unary(4, "asin", 1.5, DetMath::asin, oracle::asin);
    method_hashes[5] = check_unary(5, "acos", 1.5, DetMath::acos, oracle::acos);
    method_hashes[6] = check_unary(6, "atan", 100.0, DetMath::atan, oracle::atan);
    method_hashes[7] = check_binary(7, "atan2", 100.0, 100.0, DetMath::atan2, oracle::atan2);
    method_hashes[8] = check_unary(8, "exp", 110.0, DetMath::exp, oracle::exp);
    method_hashes[9] = check_unary(9, "exp2", 160.0, DetMath::exp2, oracle::exp2);
    method_hashes[10] = check_unary(10, "exp_m1", 110.0, DetMath::exp_m1, oracle::exp_m1);
    method_hashes[11] = check_unary(11, "ln", 1000.0, DetMath::ln, oracle::ln);
    method_hashes[12] = check_unary(12, "ln_1p", 1000.0, DetMath::ln_1p, oracle::ln_1p);
    method_hashes[13] = check_binary(13, "log", 1000.0, 100.0, DetMath::log, oracle::log);
    method_hashes[14] = check_unary(14, "log2", 1000.0, DetMath::log2, oracle::log2);
    method_hashes[15] = check_unary(15, "log10", 1000.0, DetMath::log10, oracle::log10);
    method_hashes[16] = check_binary(16, "powf", 20.0, 10.0, DetMath::powf, oracle::powf);
    method_hashes[17] = check_unary(17, "cbrt", 1000.0, DetMath::cbrt, oracle::cbrt);
    method_hashes[18] = check_binary(18, "hypot", 1000.0, 1000.0, DetMath::hypot, oracle::hypot);

    // sin_cos
    {
        let dyn_m: &dyn DetMath = &LibmBare;
        let mut mix = Mix::new_raw(GOLDEN_TAG ^ 19);
        for (idx, &x) in f32_edges().iter().enumerate() {
            let (gs, gc) = dyn_m.sin_cos(x);
            let (ws, wc) = oracle::sin_cos(x);
            assert_eq!(
                (gs.to_bits(), gc.to_bits()),
                (ws.to_bits(), wc.to_bits()),
                "sin_cos edge[{idx}] x={x:e} ({:#010x})",
                x.to_bits(),
            );
            fold_f32_cross_target(&mut mix, gs);
            fold_f32_cross_target(&mut mix, gc);
        }
        let mut rng = Rng::new(SEED_BASE + 19);
        for case in 0..CASES {
            let x = draw_f32(&mut rng, 100.0);
            let (gs, gc) = dyn_m.sin_cos(x);
            let (ws, wc) = oracle::sin_cos(x);
            assert_eq!(
                (gs.to_bits(), gc.to_bits()),
                (ws.to_bits(), wc.to_bits()),
                "sin_cos case {case} x={x:e} ({:#010x})",
                x.to_bits(),
            );
            fold_f32_cross_target(&mut mix, gs);
            fold_f32_cross_target(&mut mix, gc);
        }
        method_hashes[19] = mix.finish();
    }

    // sqrt_f64
    {
        let dyn_m: &dyn DetMath = &LibmBare;
        let mut mix = Mix::new_raw(GOLDEN_TAG ^ 20);
        for (idx, &x) in f64_edges().iter().enumerate() {
            let got = dyn_m.sqrt_f64(x);
            let want = oracle::sqrt_f64(x);
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "sqrt_f64 edge[{idx}] x={x:e} ({:#018x}): got {:#018x}, want {:#018x}",
                x.to_bits(),
                got.to_bits(),
                want.to_bits(),
            );
            fold_f64_cross_target(&mut mix, got);
        }
        let mut rng = Rng::new(SEED_BASE + 20);
        for case in 0..CASES {
            let x = draw_f64(&mut rng);
            let got = dyn_m.sqrt_f64(x);
            let want = oracle::sqrt_f64(x);
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "sqrt_f64 case {case} x={x:e} ({:#018x}): got {:#018x}, want {:#018x}",
                x.to_bits(),
                got.to_bits(),
                want.to_bits(),
            );
            fold_f64_cross_target(&mut mix, got);
        }
        method_hashes[20] = mix.finish();
    }

    // float helpers: canon_zero, canonical_f32_bits, fmin/det_min, fmax/det_max, fclamp/det_clamp, total_cmp/det_cmp
    let edges = f32_edges();

    // canon_zero & canonical_f32_bits
    {
        for (idx, &x) in edges.iter().enumerate() {
            assert_eq!(
                canon_zero(x).to_bits(),
                oracle::canon_zero(x).to_bits(),
                "canon_zero edge[{idx}] ({:#010x})",
                x.to_bits()
            );
            assert_eq!(
                canonical_f32_bits(x),
                oracle::canonical_f32_bits(x),
                "canonical_f32_bits edge[{idx}] ({:#010x})",
                x.to_bits()
            );
        }
        let mut rng = Rng::new(SEED_BASE + 100);
        for case in 0..CASES {
            let x = draw_f32(&mut rng, 1000.0);
            assert_eq!(
                canon_zero(x).to_bits(),
                oracle::canon_zero(x).to_bits(),
                "canon_zero case {case} ({:#010x})",
                x.to_bits()
            );
            assert_eq!(
                canonical_f32_bits(x),
                oracle::canonical_f32_bits(x),
                "canonical_f32_bits case {case} ({:#010x})",
                x.to_bits()
            );
        }
    }

    // fmin, fmax, total_cmp (and equivalence with det_min, det_max, det_cmp)
    {
        for (i, &a) in edges.iter().enumerate() {
            for (j, &b) in edges.iter().enumerate() {
                let want_min = oracle::fmin(a, b).to_bits();
                assert_eq!(
                    fmin(a, b).to_bits(),
                    want_min,
                    "fmin edge[{i},{j}] ({:#010x}, {:#010x})",
                    a.to_bits(),
                    b.to_bits()
                );
                assert_eq!(
                    det_min(a, b).to_bits(),
                    want_min,
                    "det_min edge[{i},{j}] ({:#010x}, {:#010x})",
                    a.to_bits(),
                    b.to_bits()
                );

                let want_max = oracle::fmax(a, b).to_bits();
                assert_eq!(
                    fmax(a, b).to_bits(),
                    want_max,
                    "fmax edge[{i},{j}] ({:#010x}, {:#010x})",
                    a.to_bits(),
                    b.to_bits()
                );
                assert_eq!(
                    det_max(a, b).to_bits(),
                    want_max,
                    "det_max edge[{i},{j}] ({:#010x}, {:#010x})",
                    a.to_bits(),
                    b.to_bits()
                );

                let want_cmp = oracle::total_cmp(a, b);
                assert_eq!(
                    total_cmp(a, b),
                    want_cmp,
                    "total_cmp edge[{i},{j}] ({:#010x}, {:#010x})",
                    a.to_bits(),
                    b.to_bits()
                );
                assert_eq!(
                    det_cmp(a, b),
                    want_cmp,
                    "det_cmp edge[{i},{j}] ({:#010x}, {:#010x})",
                    a.to_bits(),
                    b.to_bits()
                );
            }
        }
        let mut rng = Rng::new(SEED_BASE + 101);
        for case in 0..CASES {
            let a = draw_f32(&mut rng, 1000.0);
            let b = draw_f32(&mut rng, 1000.0);
            let want_min = oracle::fmin(a, b).to_bits();
            assert_eq!(fmin(a, b).to_bits(), want_min, "fmin case {case}");
            assert_eq!(det_min(a, b).to_bits(), want_min, "det_min case {case}");
            let want_max = oracle::fmax(a, b).to_bits();
            assert_eq!(fmax(a, b).to_bits(), want_max, "fmax case {case}");
            assert_eq!(det_max(a, b).to_bits(), want_max, "det_max case {case}");
            let want_cmp = oracle::total_cmp(a, b);
            assert_eq!(total_cmp(a, b), want_cmp, "total_cmp case {case}");
            assert_eq!(det_cmp(a, b), want_cmp, "det_cmp case {case}");
        }
    }

    // fclamp (and equivalence with det_clamp for ordered non-NaN bounds)
    {
        let ordered_bounds: Vec<f32> = edges.iter().copied().filter(|v| !v.is_nan()).collect();
        for &lo in &ordered_bounds {
            for &hi in &ordered_bounds {
                if lo > hi {
                    continue;
                }
                for &x in &edges {
                    let want = oracle::fclamp(x, lo, hi).to_bits();
                    assert_eq!(
                        fclamp(x, lo, hi).to_bits(),
                        want,
                        "fclamp edge ({:#010x}, {:#010x}, {:#010x})",
                        x.to_bits(),
                        lo.to_bits(),
                        hi.to_bits()
                    );
                    assert_eq!(
                        det_clamp(x, lo, hi).to_bits(),
                        want,
                        "det_clamp edge ({:#010x}, {:#010x}, {:#010x})",
                        x.to_bits(),
                        lo.to_bits(),
                        hi.to_bits()
                    );
                }
            }
        }
        let mut rng = Rng::new(SEED_BASE + 102);
        for case in 0..CASES {
            let x = draw_f32(&mut rng, 1000.0);
            let mut a = draw_f32(&mut rng, 1000.0);
            let mut b = draw_f32(&mut rng, 1000.0);
            if a.is_nan() {
                a = -10.0;
            }
            if b.is_nan() {
                b = 10.0;
            }
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            let want = oracle::fclamp(x, lo, hi).to_bits();
            assert_eq!(fclamp(x, lo, hi).to_bits(), want, "fclamp case {case}");
            assert_eq!(det_clamp(x, lo, hi).to_bits(), want, "det_clamp case {case}");
        }
    }

    // Fold the 21 per-method canonicalized cross-target hashes into one summary word and check it
    // against the pinned x86-64 / aarch64 hash so every platform leg verifies non-NaN bit identity.
    const PINNED_COMBINED_HASH: u64 = 0x4fb6_5c30_7367_55e4;
    let mut summary = Mix::new_raw(GOLDEN_TAG);
    for w in method_hashes {
        summary.u64(w);
    }
    let combined = summary.finish();
    println!(
        "PLATFORM LEGS: libm_bare_matches_oracle target={}-{} combined={combined:#018x}",
        std::env::consts::ARCH,
        std::env::consts::OS,
    );
    assert_eq!(
        combined,
        PINNED_COMBINED_HASH,
        "LibmBare canonicalized cross-target hash moved on {}-{}",
        std::env::consts::ARCH,
        std::env::consts::OS,
    );
}

#[test]
#[should_panic]
fn fclamp_panics_on_reversed_bounds() {
    let _ = fclamp(0.0, 2.0, 1.0);
}

#[test]
#[should_panic]
fn fclamp_panics_on_nan_lo_bound() {
    let _ = fclamp(0.0, f32::NAN, 1.0);
}

#[test]
#[should_panic]
fn fclamp_panics_on_nan_hi_bound() {
    let _ = fclamp(0.0, 0.0, f32::NAN);
}

/// Exact identities and binary32 rounding give these answers without either runtime oracle.
/// The tiny inputs also distinguish log1p/expm1 from subtractive formulas that lose low bits.
#[test]
fn providers_match_independent_known_answers() {
    use regia_phys_core::{PinnedLibm, PortableTrig};
    use std::hint::black_box;

    let bare: &dyn DetMath = &LibmBare;
    assert_eq!(bare.name(), "libm-bare");
    assert_eq!(bare.sqrt(black_box(4.0)).to_bits(), 0x4000_0000);
    assert_eq!(bare.sqrt_f64(black_box(9.0)).to_bits(), 0x4008_0000_0000_0000);
    assert_eq!(bare.sin(black_box(-0.0)).to_bits(), 0x8000_0000);
    assert_eq!(bare.cos(black_box(0.0)).to_bits(), 0x3f80_0000);
    let (s, c) = bare.sin_cos(black_box(-0.0));
    assert_eq!((s.to_bits(), c.to_bits()), (0x8000_0000, 0x3f80_0000));
    assert_eq!(bare.acos(black_box(1.0)).to_bits(), 0);
    assert_eq!(bare.exp(black_box(0.0)).to_bits(), 0x3f80_0000);

    // ±0 inputs are both +0 before atan2, including its negative-axis branch cut.
    for y in [0.0, -0.0] {
        assert_eq!(bare.atan2(black_box(y), black_box(-1.0)).to_bits(), 0x4049_0fdb);
        for x in [0.0, -0.0] {
            assert_eq!(bare.atan2(black_box(y), black_box(x)).to_bits(), 0);
        }
    }
    assert_eq!(bare.atan2(black_box(-1.0), black_box(f32::INFINITY)).to_bits(), 0);
    assert_eq!(
        bare.atan2(black_box(f32::from_bits(0xffc0_1234)), 1.0).to_bits(),
        0x7fc0_0000
    );

    // The widened defaults on both existing providers and LibmBare agree on these finite bits.
    for m in [bare, &PinnedLibm as &dyn DetMath, &PortableTrig as &dyn DetMath] {
        assert_eq!(m.tan(black_box(-0.0)).to_bits(), 0x8000_0000, "{} tan", m.name());
        assert_eq!(
            m.asin(black_box(-0.0)).to_bits(),
            0x8000_0000,
            "{} asin",
            m.name()
        );
        assert_eq!(
            m.atan(black_box(-0.0)).to_bits(),
            0x8000_0000,
            "{} atan",
            m.name()
        );
        assert_eq!(
            m.powf(black_box(-2.0), black_box(3.0)).to_bits(),
            0xc100_0000,
            "{} powf",
            m.name()
        );
        assert_eq!(m.exp2(black_box(3.0)).to_bits(), 0x4100_0000, "{} exp2", m.name());
        assert_eq!(
            m.exp_m1(black_box(-0.0)).to_bits(),
            0x8000_0000,
            "{} exp_m1",
            m.name()
        );
        assert_eq!(m.ln(black_box(1.0)).to_bits(), 0, "{} ln", m.name());
        assert_eq!(
            m.ln_1p(black_box(-0.0)).to_bits(),
            0x8000_0000,
            "{} ln_1p",
            m.name()
        );
        assert_eq!(
            m.log(black_box(1.0), black_box(0.5)).to_bits(),
            0x8000_0000,
            "{} log",
            m.name()
        );
        assert_eq!(m.log2(black_box(8.0)).to_bits(), 0x4040_0000, "{} log2", m.name());
        assert_eq!(
            m.log10(black_box(100.0)).to_bits(),
            0x4000_0000,
            "{} log10",
            m.name()
        );
        assert_eq!(
            m.cbrt(black_box(-8.0)).to_bits(),
            0xc000_0000,
            "{} cbrt",
            m.name()
        );
        assert_eq!(
            m.hypot(black_box(3.0), black_box(4.0)).to_bits(),
            0x40a0_0000,
            "{} hypot",
            m.name()
        );
        for bits in [0x3300_0000, 0xb300_0000, 1, 0x8000_0001] {
            let x = black_box(f32::from_bits(bits));
            assert_eq!(m.exp_m1(x).to_bits(), bits, "{} exp_m1({bits:#x})", m.name());
            assert_eq!(m.ln_1p(x).to_bits(), bits, "{} ln_1p({bits:#x})", m.name());
        }
    }
}

/// Defaults preserve every non-NaN libm bit, including negative zero, and fold only NaNs.
#[test]
fn widened_defaults_match_independent_wrapper_oracle() {
    use regia_phys_core::{PinnedLibm, PortableTrig};

    let mut rng = Rng::new(SEED_BASE + 200);
    let inputs = f32_edges()
        .into_iter()
        .chain((0..CASES).map(|_| draw_f32(&mut rng, 1000.0)));
    for x in inputs {
        for m in [&PinnedLibm as &dyn DetMath, &PortableTrig as &dyn DetMath] {
            macro_rules! check {
                ($method:ident $(, $arg:expr)*) => {{
                    let expected = oracle::$method(x $(, $arg)*);
                    let expected_bits = if expected.is_nan() { 0x7fc0_0000 } else { expected.to_bits() };
                    assert_eq!(m.$method(x $(, $arg)*).to_bits(), expected_bits,
                        "{} {}({:#010x})", m.name(), stringify!($method), x.to_bits());
                }};
            }
            check!(tan);
            check!(asin);
            check!(atan);
            check!(exp2);
            check!(exp_m1);
            check!(ln);
            check!(ln_1p);
            check!(log2);
            check!(log10);
            check!(cbrt);
            for y in [-2.0, -0.0, 0.5, 2.0, f32::INFINITY, f32::from_bits(0xffc0_1234)] {
                check!(powf, y);
                check!(log, y);
                check!(hypot, y);
            }
        }
    }
}
