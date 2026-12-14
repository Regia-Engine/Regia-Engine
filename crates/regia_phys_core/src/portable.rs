// SPDX-License-Identifier: MPL-2.0
// ADR-14144: `clamp_keep_sign` uses two IEEE comparisons so a `-0.0` input keeps its sign (the
// lockstep `det_clamp` folds `-0.0` to `+0.0`, and clippy denies std `clamp`); `sqrt` calls
// `crate::math::sqrt`, which returns the same correctly rounded IEEE square root for every
// argument these functions pass it.

//! Portable trigonometry from `+ - * /`, comparisons, `floor` and the IEEE square root.
//!
//! Every operation here is exactly rounded by IEEE 754 on every target, so the bits do not depend on a
//! platform libm, a libm version or the optimizer (Rust never fuses `a * b + c`). This is the math a
//! sim selects for core trig and exp through [`crate::PortableTrig`]; its widened [`crate::DetMath`]
//! methods inherit the canonical-NaN pinned-libm defaults.
//!
//! [`sin_cos_angle`], [`atan2`] and [`exp_neg`] retain their compatibility bit streams. Locked
//! tests compare fixed inputs bit for bit so a change to an arithmetic term or its evaluation order
//! is visible in the checksums.
//!
//! Accuracy: [`atan2`] is within `1e-6` rad of the true angle, [`sin_cos_angle`] within about `2e-6`,
//! [`acos`] within about `2e-6`, [`exp`] within 2 ulp of the correctly rounded `e^x` on its range,
//! and the cheap [`exp_neg`] within a relative `1e-5` below 10 and `1.25e-3` up to 30.

// The IEEE square root is correctly rounded on every target, with a canonical NaN result.
// det-scan: allow(math_bypass): canonical IEEE square root for the portable core.
use crate::math::sqrt;

pub mod vec;

/// `x` limited to `[lo, hi]` with two IEEE comparisons, as std's `f32::clamp` body does: a `-0.0` or
/// NaN `x` inside the bounds comes back unchanged (the copied functions rely on those bits).
#[inline]
const fn clamp_keep_sign(x: f32, lo: f32, hi: f32) -> f32 {
    let mut r = x;
    if r < lo {
        r = lo;
    }
    if r > hi {
        r = hi;
    }
    r
}

/// `(sin x, cos x)` for a small angle, by Taylor polynomials (sin to `x^9`, cos to `x^8`).
///
/// `x` is clamped to `±0.5` rad; there the truncation error is below `1e-9` for sin and `1e-8` for
/// cos. A tick turns at most `omega * dt` (a few hundredths of a radian), far inside that range.
#[must_use]
pub fn sin_cos_small(x: f32) -> (f32, f32) {
    let x = clamp_keep_sign(x, -0.5, 0.5);
    let x2 = x * x;
    let sin =
        x * (1.0 + x2 * (-1.0 / 6.0 + x2 * (1.0 / 120.0 + x2 * (-1.0 / 5040.0 + x2 * (1.0 / 362_880.0)))));
    let cos = 1.0 + x2 * (-0.5 + x2 * (1.0 / 24.0 + x2 * (-1.0 / 720.0 + x2 * (1.0 / 40_320.0))));
    (sin, cos)
}

/// Sine and cosine over `[-π/2, π/2]` (an elevation range), using two angle doublings of
/// [`sin_cos_small`] at a quarter of the angle. Angles outside the range are clamped to it.
#[must_use]
pub fn sin_cos_elevation(angle: f32) -> (f32, f32) {
    let (mut s, mut c) = sin_cos_small(
        clamp_keep_sign(angle, -std::f32::consts::FRAC_PI_2, std::f32::consts::FRAC_PI_2) * 0.25,
    );
    for _ in 0..2 {
        (s, c) = (2.0 * s * c, c * c - s * s);
    }
    (s, c)
}

/// Deterministic `(sin angle, cos angle)` for any finite angle in radians, built from
/// [`sin_cos_elevation`] with plain IEEE arithmetic (no platform libm).
///
/// A non-finite angle returns `(0.0, 1.0)`.
#[must_use]
pub fn sin_cos_angle(angle: f32) -> (f32, f32) {
    if !angle.is_finite() {
        return (0.0, 1.0);
    }
    let tau = std::f32::consts::TAU;
    let pi = std::f32::consts::PI;
    let turns = ((angle + pi) / tau).floor();
    let mut a = angle - turns * tau;
    let mut sign_cos = 1.0f32;
    if a > std::f32::consts::FRAC_PI_2 {
        a = pi - a;
        sign_cos = -1.0;
    } else if a < -std::f32::consts::FRAC_PI_2 {
        a = -pi - a;
        sign_cos = -1.0;
    }
    let (s, c) = sin_cos_elevation(a);
    (s, c * sign_cos)
}

/// Deterministic `atan2(y, x)` in radians (`[-π, π]`) for any finite `(y, x)`, built from
/// `+ - * /`, comparisons and `sqrt` (no platform libm).
///
/// Non-finite inputs and `(0.0, 0.0)` return `0.0`.
#[must_use]
pub fn atan2(y: f32, x: f32) -> f32 {
    if !y.is_finite() || !x.is_finite() {
        return 0.0;
    }
    if x == 0.0 {
        return if y > 0.0 {
            std::f32::consts::FRAC_PI_2
        } else if y < 0.0 {
            -std::f32::consts::FRAC_PI_2
        } else {
            0.0
        };
    }
    if y == 0.0 {
        return if x < 0.0 { std::f32::consts::PI } else { 0.0 };
    }
    let ax = x.abs();
    let ay = y.abs();
    let (t, swap) = if ay <= ax {
        (ay / ax, false)
    } else {
        (ax / ay, true)
    };
    // Two half-angle reductions (`atan(t) = 2 * atan(t / (1 + sqrt(1 + t^2)))`) bring `t` from
    // `[0, 1]` into `[0, tan(pi/16)]` (~0.1989), where a degree-9 Taylor polynomial has
    // truncation error below `2e-9` (well inside `f32` precision).
    // det-scan: allow(math_bypass): canonical IEEE square root for the portable core.
    let u = t / (1.0 + sqrt(1.0 + t * t));
    let u = u / (1.0 + sqrt(1.0 + u * u)); // det-scan: allow(math_bypass): IEEE square root, as above.
    let u2 = u * u;
    let base =
        (4.0 * u) * (1.0 + u2 * (-1.0 / 3.0 + u2 * (1.0 / 5.0 + u2 * (-1.0 / 7.0 + u2 * (1.0 / 9.0)))));
    let mut angle = if swap {
        std::f32::consts::FRAC_PI_2 - base
    } else {
        base
    };
    if x < 0.0 {
        angle = std::f32::consts::PI - angle;
    }
    if y < 0.0 { -angle } else { angle }
}

/// `e^-x` for `x >= 0` (negative or NaN `x` gives 1, `x >= 30` gives 0), with plain arithmetic:
/// a degree-7 Taylor polynomial of `e^-(x/32)`, squared five times. The squarings multiply the
/// polynomial's truncation error (`y^8 / 8!` at `y = x / 32`) by 32, so the relative error grows with
/// `x`: below `1e-5` for `x < 10`, below `1.25e-3` up to 30. Cheap, for damping curves where that is
/// enough; [`exp`] is the accurate one.
#[must_use]
pub fn exp_neg(x: f32) -> f32 {
    if x.is_nan() || x <= 0.0 {
        return 1.0;
    }
    if x >= 30.0 {
        return 0.0;
    }
    let y = x / 32.0;
    let mut e = 1.0
        - y * (1.0
            - y / 2.0
                * (1.0 - y / 3.0 * (1.0 - y / 4.0 * (1.0 - y / 5.0 * (1.0 - y / 6.0 * (1.0 - y / 7.0))))));
    for _ in 0..5 {
        e *= e;
    }
    e
}

/// The canonical quiet NaN, the one NaN this module returns.
const NAN: f32 = f32::from_bits(crate::float::CANONICAL_NAN_BITS);

/// `acos(x)` in `[0, π]` as `atan2(sqrt((1 - x)(1 + x)), x)` through [`atan2`].
///
/// `x` outside `[-1, 1]` and a NaN `x` give the canonical NaN, as IEEE `acos` gives a NaN there.
/// `(1 - x)` and `(1 + x)` are formed separately so the radicand keeps its precision near `±1`
/// (for `x` in `[0.5, 1]`, `1 - x` is exact).
#[must_use]
pub fn acos(x: f32) -> f32 {
    // `contains` is false for a NaN, so a NaN takes this branch too.
    if !(-1.0..=1.0).contains(&x) {
        return NAN;
    }
    // det-scan: allow(math_bypass): canonical IEEE square root for the portable core.
    atan2(sqrt((1.0 - x) * (1.0 + x)), x)
}

/// `ln 2` split for Cody-Waite reduction: `LN2_HI` has 15 significant bits, so `k * LN2_HI` is exact
/// for every `|k| <= 255`, and `LN2_HI + LN2_LO` is `ln 2` to about 2^-45.
const LN2_HI: f32 = f32::from_bits(0x3f31_7200);
/// The low part of `ln 2` (see [`LN2_HI`]).
const LN2_LO: f32 = f32::from_bits(0x35bf_be8e);
/// `1 / ln 2`, rounded to f32.
const LOG2_E: f32 = std::f32::consts::LOG2_E;
/// Above this `e^x` overflows f32 (`ln(f32::MAX)` rounded down to f32).
const EXP_OVERFLOW: f32 = 88.722_83;
/// Below this `e^x` rounds to zero (`ln` of half the smallest subnormal).
const EXP_UNDERFLOW: f32 = -103.972_08;

/// `2^k` as an f32 for `k` in `[-126, 127]`, built from the exponent bits (exact).
#[inline]
const fn pow2(k: i32) -> f32 {
    f32::from_bits(((k + 127) as u32) << 23)
}

/// `e^x` from `+ - *`, `floor` and an exact power of two.
///
/// Reduction: `k = floor(x / ln 2 + 1/2)`, `r = x - k ln 2` by the two-part Cody-Waite constant, so
/// `|r| <= ln 2 / 2` (plus rounding). `e^r` is the degree-7 Taylor polynomial (truncation below
/// `6e-9` relative on that range), and the result is `e^r * 2^k`, with the scale split in two steps
/// near overflow and for subnormal results. NaN gives the canonical NaN, `+inf` and any `x` above
/// `ln(f32::MAX)` give `+inf`, `-inf` and any `x` below the subnormal range give `+0`.
///
/// The bits are this crate's own (not libm's `expf`), the same on every target.
#[must_use]
pub fn exp(x: f32) -> f32 {
    if x.is_nan() {
        return NAN;
    }
    if x > EXP_OVERFLOW {
        return f32::INFINITY;
    }
    if x < EXP_UNDERFLOW {
        return 0.0;
    }
    let kf = (x * LOG2_E + 0.5).floor();
    let r = (x - kf * LN2_HI) - kf * LN2_LO;
    let p = 1.0
        + r * (1.0
            + r * (1.0 / 2.0
                + r * (1.0 / 6.0
                    + r * (1.0 / 24.0 + r * (1.0 / 120.0 + r * (1.0 / 720.0 + r * (1.0 / 5040.0)))))));
    // `kf` is an integer in [-150, 128] here, so the cast is exact.
    let k = kf as i32;
    if k > 127 {
        p * pow2(127) * pow2(k - 127)
    } else if k < -126 {
        // Two normal scales; only the last multiply can round into the subnormal range.
        p * pow2(k + 64) * pow2(-64)
    } else {
        p * pow2(k)
    }
}

#[cfg(test)]
mod tests {
    use super::{acos, atan2, exp, exp_neg, sin_cos_angle, sin_cos_elevation, sin_cos_small};

    /// Locked bit patterns computed from pure IEEE-754 single-precision arithmetic so any change
    /// to rounding or polynomial terms across targets shows up immediately.
    const LOCKED_ATAN2: &[(f32, f32, u32)] = &[
        (0.0, 0.0, 0x0000_0000),
        (0.0, 1.0, 0x0000_0000),
        (1.0, 0.0, 0x3fc9_0fdb),
        (0.0, -1.0, 0x4049_0fdb),
        (-1.0, 0.0, 0xbfc9_0fdb),
        (1.0, 1.0, 0x3f49_0fda),
        (1.0, -1.0, 0x4016_cbe4),
        (-1.0, -1.0, 0xc016_cbe4),
        (-1.0, 1.0, 0xbf49_0fda),
        (1.0, 2.0, 0x3eed_6339),
        (2.0, 1.0, 0x3f8d_b70d),
        (1.0, -2.0, 0x402b_6374),
        (2.0, -1.0, 0x4002_3454),
        (-1.0, -2.0, 0xc02b_6374),
        (-2.0, -1.0, 0xc002_3454),
        (-1.0, 2.0, 0xbeed_6339),
        (-2.0, 1.0, 0xbf8d_b70d),
        (0.5, 1.0, 0x3eed_6339),
        (-0.5, 1.0, 0xbeed_6339),
        (3.0, 4.0, 0x3f24_bc7e),
        (-3.0, 4.0, 0xbf24_bc7e),
        (3.0, -4.0, 0x401f_e0bc),
        (-3.0, -4.0, 0xc01f_e0bc),
        (10.0, 1.0, 0x3fbc_4dea),
        (-10.0, 1.0, 0xbfbc_4dea),
        (1e-6, 1.0, 0x3586_37bd),
        (1.0, 1e-6, 0x3fc9_0fd3),
    ];

    #[test]
    fn atan2_matches_locked_angle_table() {
        for &(y, x, expected_bits) in LOCKED_ATAN2 {
            let got = atan2(y, x);
            assert_eq!(
                got.to_bits(),
                expected_bits,
                "atan2({y}, {x}) bits differed: got 0x{:08x} ({got}), expected 0x{expected_bits:08x}",
                got.to_bits(),
            );
            let reference = libm::atan2(f64::from(y), f64::from(x));
            let err = (f64::from(got) - reference).abs();
            assert!(
                err < 1e-6,
                "atan2({y}, {x}) = {got}, reference = {reference}, err = {err}"
            );
        }
    }

    #[test]
    fn atan2_handles_extreme_and_non_finite_inputs() {
        for (y, x) in [
            (f32::NAN, 1.0),
            (1.0, f32::NAN),
            (f32::INFINITY, 1.0),
            (1.0, f32::NEG_INFINITY),
            (f32::INFINITY, f32::INFINITY),
            (-0.0, 0.0),
            (0.0, -0.0),
        ] {
            assert_eq!(atan2(y, x).to_bits(), 0x0000_0000, "atan2({y}, {x})");
        }
        assert_eq!(atan2(f32::MAX, f32::MAX).to_bits(), 0x3f49_0fda);
        assert_eq!(atan2(f32::MIN_POSITIVE, f32::MIN_POSITIVE).to_bits(), 0x3f49_0fda);
        assert_eq!(atan2(1e-40, 1e-40).to_bits(), 0x3f49_0fda);
        assert_eq!(
            atan2(f32::MAX, 1.0).to_bits(),
            std::f32::consts::FRAC_PI_2.to_bits()
        );
        assert_eq!(atan2(1.0, f32::MAX).to_bits(), 0x0020_0000);
        assert_eq!(atan2(1e-40, f32::MAX).to_bits(), 0x0000_0000);
        assert_eq!(atan2(-0.0, -1.0).to_bits(), std::f32::consts::PI.to_bits());
    }

    #[test]
    fn atan2_tracks_reference_across_full_circle() {
        for deg in -179..=180 {
            let rad = f64::from(deg).to_radians();
            let (s, c) = (libm::sin(rad) as f32, libm::cos(rad) as f32);
            let got = atan2(s, c);
            let reference = libm::atan2(f64::from(s), f64::from(c));
            let mut diff = (f64::from(got) - reference).abs();
            if diff > std::f64::consts::PI {
                diff = std::f64::consts::TAU - diff;
            }
            assert!(diff < 1e-6, "deg {deg}: got {got}, ref {reference}, diff {diff}");

            // Round-trip through `sin_cos_angle`.
            let (ds, dc) = sin_cos_angle(rad as f32);
            let wrapped = atan2(ds, dc);
            let mut wrap_diff = (f64::from(wrapped) - rad).abs();
            if wrap_diff > std::f64::consts::PI {
                wrap_diff = std::f64::consts::TAU - wrap_diff;
            }
            assert!(
                wrap_diff < 2e-6,
                "deg {deg}: wrapped {wrapped}, rad {rad}, diff {wrap_diff}"
            );
        }
    }

    /// The clamp keeps a `-0.0` input's sign.
    #[test]
    fn small_angle_clamp_keeps_negative_zero() {
        assert_eq!(sin_cos_small(-0.0).0.to_bits(), 0x8000_0000);
        assert_eq!(sin_cos_elevation(-0.0).0.to_bits(), 0x8000_0000);
        assert_eq!(sin_cos_small(2.0), sin_cos_small(0.5));
    }

    #[test]
    fn sin_cos_angle_tracks_reference_and_non_finite_is_unit_cos() {
        let mut a = -20.0f32;
        while a <= 20.0 {
            let (s, c) = sin_cos_angle(a);
            let rs = libm::sin(f64::from(a));
            let rc = libm::cos(f64::from(a));
            assert!((f64::from(s) - rs).abs() < 3e-6, "sin({a}) = {s}, ref {rs}");
            assert!((f64::from(c) - rc).abs() < 3e-6, "cos({a}) = {c}, ref {rc}");
            a += 0.013;
        }
        for v in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(sin_cos_angle(v), (0.0, 1.0));
        }
    }

    #[test]
    fn exp_neg_range_and_error() {
        assert_eq!(exp_neg(-1.0), 1.0);
        assert_eq!(exp_neg(f32::NAN), 1.0);
        assert_eq!(exp_neg(0.0), 1.0);
        assert_eq!(exp_neg(30.0), 0.0);
        let mut x = 0.01f32;
        while x < 30.0 {
            let r = libm::exp(-f64::from(x));
            let rel = ((f64::from(exp_neg(x)) - r) / r).abs();
            // 32 * (30/32)^8 / 8! * e^(30/32) = 1.21e-3 is the truncation bound at the top of the range.
            let bound = if x < 10.0 { 1e-5 } else { 1.25e-3 };
            assert!(rel < bound, "exp_neg({x}) rel err {rel}");
            x += 0.037;
        }
    }

    #[test]
    fn acos_endpoints_domain_and_error() {
        assert_eq!(acos(1.0).to_bits(), 0);
        assert_eq!(acos(-1.0).to_bits(), std::f32::consts::PI.to_bits());
        assert_eq!(acos(0.0).to_bits(), std::f32::consts::FRAC_PI_2.to_bits());
        for v in [1.000_001f32, -1.000_001, f32::NAN, f32::INFINITY] {
            assert_eq!(acos(v).to_bits(), crate::float::CANONICAL_NAN_BITS, "acos({v})");
        }
        let mut x = -1.0f32;
        while x <= 1.0 {
            let r = libm::acos(f64::from(x));
            assert!(
                (f64::from(acos(x)) - r).abs() < 3e-6,
                "acos({x}) = {}, ref {r}",
                acos(x)
            );
            x += 0.0007;
        }
    }

    /// Distance in ulps between an f32 result and the f64 reference rounded to f32.
    fn ulps(got: f32, reference: f64) -> u32 {
        let want = reference as f32;
        got.to_bits().abs_diff(want.to_bits())
    }

    #[test]
    fn exp_within_two_ulp_on_its_range() {
        let mut worst = 0;
        let mut x = -103.0f32;
        while x < 88.7 {
            let u = ulps(exp(x), libm::exp(f64::from(x)));
            worst = worst.max(u);
            x += 0.0173;
        }
        // Small arguments, where the polynomial dominates.
        let mut x = -0.5f32;
        while x < 0.5 {
            worst = worst.max(ulps(exp(x), libm::exp(f64::from(x))));
            x += 0.000_37;
        }
        assert!(worst <= 2, "worst exp error {worst} ulp");
    }

    #[test]
    fn exp_special_values() {
        assert_eq!(exp(0.0).to_bits(), 1.0f32.to_bits());
        assert_eq!(exp(-0.0).to_bits(), 1.0f32.to_bits());
        assert_eq!(exp(f32::NAN).to_bits(), crate::float::CANONICAL_NAN_BITS);
        assert_eq!(exp(f32::INFINITY), f32::INFINITY);
        assert_eq!(exp(89.0), f32::INFINITY);
        assert_eq!(exp(f32::NEG_INFINITY).to_bits(), 0);
        assert_eq!(exp(-104.0).to_bits(), 0);
        assert!(exp(88.72).is_finite());
        // Subnormal results stay subnormal and positive.
        let tiny = exp(-100.0);
        assert!(tiny > 0.0 && tiny < f32::MIN_POSITIVE);
        assert!(ulps(tiny, libm::exp(-100.0)) <= 2);
    }
}
