// SPDX-License-Identifier: MPL-2.0
//! Portable float `min`, `max` and `clamp`, and the canonical NaN and zero (ADR-8012 A-4, ADR-8085).
//!
//! IEEE 754 leaves two things open that a lockstep sim can trip over:
//!
//! - **The sign of a zero from `min`/`max`.** `f32::max` and `f32::min` lower to `maxNum`-style
//!   operations that may return either zero when the operands are `+0` and `-0`. Measured with
//!   inputs the optimizer cannot see: x86-64 returns the second operand (`0.0f32.max(-0.0)` is `-0`,
//!   and a standalone `-O3` build gave `-0` for `(-0.0f32).max(0.0)` too, where `-O0` gives `+0`);
//!   on aarch64, `max` of two zeros is always `+0` and `min` always `-0`.
//! - **The sign and payload of a NaN the hardware makes.** `0.0 / 0.0` or `sqrt(-1)` is
//!   `0xffc0_0000` on x86-64 and `0x7fc0_0000` on aarch64.
//!
//! Neither matters to `+ - * /` on its own, but a sign-sensitive step after it does: `atan2`, `1 / x`,
//! `copysign`, `signum`, `is_sign_negative`, or `to_bits` into a hash. `atan2(a.max(b), -1.0)` is `-π`
//! on one peer and `+π` on another, and the match desyncs.
//!
//! Except for [`canon_zero`], which preserves NaN bits and only folds zero signs, the functions
//! here give one answer on every host and at every optimization level:
//!
//! - **Zero rule:** a zero result is `+0`, never `-0`.
//! - **NaN rule:** a NaN result is the canonical quiet NaN `0x7fc0_0000` (`f32`) or
//!   `0x7ff8_0000_0000_0000` (`f64`), whatever the sign or payload of the NaN that produced it.
//! - **NaN operands** of `det_min`/`det_max` are ignored, as std does: the other operand is the
//!   result; two NaNs give the canonical NaN.
//!
//! These are the same two rules as the desync hash's float rule (any NaN hashes as `0x7fc0_0000`,
//! any zero as `+0`), so a value that passes through [`canonical`] hashes the same as the raw value.
//! Away from a zero or NaN result, every function gives exactly std's bits, so swapping
//! `x.max(y)` for `det_max(x, y)` moves no other value.
//!
//! The selection uses only IEEE comparisons, and the result goes through an integer test on its bits,
//! so how the compiler lowers the comparison (a branch, a `select`, `maxss`, `fmaxnm`) cannot change
//! the answer.
//!
//! ```
//! use regia_phys_core::float::{canonical, det_clamp, det_max, det_min};
//! use regia_phys_core::math;
//!
//! assert_eq!(det_max(-0.0, 0.0).to_bits(), 0); // +0 on every host
//! assert_eq!(det_min(0.0, -0.0).to_bits(), 0);
//! assert_eq!(math::atan2(det_max(-0.0, 0.0), -1.0), core::f32::consts::PI);
//! assert_eq!(det_max(f32::NAN, 2.0), 2.0);
//! assert_eq!(det_clamp(-3.0, -0.0, 1.0).to_bits(), 0);
//! let zero = std::hint::black_box(0.0_f32);
//! assert_eq!(canonical(zero / zero).to_bits(), 0x7fc0_0000);
//! ```

/// The canonical `f32` NaN, a positive quiet NaN with an empty payload.
pub const CANONICAL_NAN_BITS: u32 = 0x7fc0_0000;

/// The canonical `f64` NaN, a positive quiet NaN with an empty payload.
pub const CANONICAL_NAN_BITS_F64: u64 = 0x7ff8_0000_0000_0000;

pub use crate::hash::canonical_f32_bits;

/// Preserve nonzero values and NaN payloads; map either signed zero (`+0.0` or `-0.0`) to `+0.0`.
///
/// Unlike [`canonical`], a NaN input keeps its original sign bit and payload unchanged.
/// Used before sign-sensitive zero cuts such as [`crate::LibmBare`]'s `atan2` (ADR-14321).
#[inline]
#[must_use]
pub const fn canon_zero(x: f32) -> f32 {
    if x == 0.0 { 0.0 } else { x }
}

/// `x` with every NaN replaced by the canonical NaN ([`CANONICAL_NAN_BITS`]) and `-0` replaced by
/// `+0`; every other value (subnormals and infinities included) unchanged, bit for bit.
///
/// Use it on a value before a sign-sensitive step (`atan2`, `1 / x`, `copysign`, `signum`,
/// `is_sign_negative`, `to_bits`) when the value may be a zero or a NaN that came from `min`, `max`,
/// `0 / 0`, `inf - inf` or `sqrt` of a negative.
#[inline]
#[must_use]
pub const fn canonical(x: f32) -> f32 {
    // Integer tests on the bits: no float compare, so no lowering or float mode changes the answer.
    let bits = x.to_bits();
    f32::from_bits(match bits & 0x7fff_ffff {
        0 => 0,
        magnitude if magnitude > 0x7f80_0000 => CANONICAL_NAN_BITS,
        _ => bits,
    })
}

/// The `f64` form of [`canonical`]: NaN to [`CANONICAL_NAN_BITS_F64`], `-0` to `+0`.
#[inline]
#[must_use]
pub const fn canonical_f64(x: f64) -> f64 {
    let bits = x.to_bits();
    f64::from_bits(match bits & 0x7fff_ffff_ffff_ffff {
        0 => 0,
        magnitude if magnitude > 0x7ff0_0000_0000_0000 => CANONICAL_NAN_BITS_F64,
        _ => bits,
    })
}

/// The larger of `a` and `b`, the same on every host: use it in place of `f32::max` on the tick.
///
/// A NaN operand is ignored (the other one is the result); two NaNs give the canonical NaN; a zero
/// result is `+0` (so `det_max(-0.0, 0.0)` and `det_max(0.0, -0.0)` are both `+0`). Otherwise the
/// result equals `a.max(b)` bit for bit.
#[inline]
#[must_use]
pub const fn det_max(a: f32, b: f32) -> f32 {
    canonical(if a.is_nan() || a < b { b } else { a })
}

/// The smaller of `a` and `b`, the same on every host: use it in place of `f32::min` on the tick.
///
/// A NaN operand is ignored (the other one is the result); two NaNs give the canonical NaN; a zero
/// result is `+0` (so `det_min(-0.0, 0.0)` is `+0`, not `-0`). Otherwise the result equals
/// `a.min(b)` bit for bit.
#[inline]
#[must_use]
pub const fn det_min(a: f32, b: f32) -> f32 {
    canonical(if a.is_nan() || a > b { b } else { a })
}

/// `x` limited to `[lo, hi]`, the same on every host: use it in place of `f32::clamp` on the tick.
///
/// The steps are std's: `lo` if `x < lo`, then `hi` if that is `> hi`, else `x`. A NaN `x` gives the
/// canonical NaN (std gives a NaN of the host's sign); a zero result is `+0`. Unlike std it never
/// panics: a NaN bound is ignored and `lo > hi` gives `hi`, so a peer built with debug assertions and
/// one built without take the same path. Otherwise the result equals `x.clamp(lo, hi)` bit for bit.
#[inline]
#[must_use]
pub const fn det_clamp(x: f32, lo: f32, hi: f32) -> f32 {
    let mut r = x;
    if r < lo {
        r = lo;
    }
    if r > hi {
        r = hi;
    }
    canonical(r)
}

/// The `f64` form of [`det_max`] (zero result `+0`, NaN result [`CANONICAL_NAN_BITS_F64`]).
#[inline]
#[must_use]
pub const fn det_max_f64(a: f64, b: f64) -> f64 {
    canonical_f64(if a.is_nan() || a < b { b } else { a })
}

/// The `f64` form of [`det_min`] (zero result `+0`, NaN result [`CANONICAL_NAN_BITS_F64`]).
#[inline]
#[must_use]
pub const fn det_min_f64(a: f64, b: f64) -> f64 {
    canonical_f64(if a.is_nan() || a > b { b } else { a })
}

/// The `f64` form of [`det_clamp`] (never panics; zero result `+0`, NaN result canonical).
#[inline]
#[must_use]
pub const fn det_clamp_f64(x: f64, lo: f64, hi: f64) -> f64 {
    let mut r = x;
    if r < lo {
        r = lo;
    }
    if r > hi {
        r = hi;
    }
    canonical_f64(r)
}

/// A total order on `f32`, the same on every host: `total_cmp` of the [`canonical`] values. Use it for a
/// nearest-first pick or a sort key on the tick (ADR-8655).
///
/// `-0` and `+0` compare equal (both are `+0` after [`canonical`]), every NaN compares equal to every other NaN
/// and greater than every number (`+inf` included), and every other pair orders as `<` does. So a tie never
/// depends on the zero sign or the NaN payload a target produced, and unlike `partial_cmp` it never returns
/// `None`.
#[inline]
#[must_use]
pub fn det_cmp(a: f32, b: f32) -> core::cmp::Ordering {
    canonical(a).total_cmp(&canonical(b))
}

/// Deterministic minimum with canonical zero and NaN rules (ADR-14321).
///
/// - **Zero rule:** any zero result is `+0.0` (`fmin(-0.0, +0.0) = +0.0`, `fmin(+0.0, -0.0) = +0.0`,
///   `fmin(-0.0, -0.0) = +0.0`, `fmin(1.0, -0.0) = +0.0`).
/// - **NaN rule:** one NaN selects the other operand (canonicalized); two NaNs produce
///   [`CANONICAL_NAN_BITS`] (`0x7fc0_0000`).
///
/// Bit-identical to [`det_min`] for every pair of `f32` bit patterns.
#[inline]
#[must_use]
pub const fn fmin(a: f32, b: f32) -> f32 {
    det_min(a, b)
}

/// Deterministic maximum with canonical zero and NaN rules (ADR-14321).
///
/// - **Zero rule:** any zero result is `+0.0` (`fmax(-0.0, +0.0) = +0.0`, `fmax(+0.0, -0.0) = +0.0`,
///   `fmax(-0.0, -0.0) = +0.0`, `fmax(-1.0, -0.0) = +0.0`).
/// - **NaN rule:** one NaN selects the other operand (canonicalized); two NaNs produce
///   [`CANONICAL_NAN_BITS`] (`0x7fc0_0000`).
///
/// Bit-identical to [`det_max`] for every pair of `f32` bit patterns.
#[inline]
#[must_use]
pub const fn fmax(a: f32, b: f32) -> f32 {
    det_max(a, b)
}

/// Deterministic clamp with ordered, non-NaN bounds and canonical zero and NaN rules (ADR-14321).
///
/// - **Bounds:** panics if `!(lo <= hi)` (including when either bound is NaN). For a non-panicking
///   clamp that treats out-of-order bounds without asserting, use [`det_clamp`].
/// - **Zero rule:** any zero result is `+0.0` (`fclamp(-0.0, -1.0, 1.0) = +0.0`,
///   `fclamp(-2.0, -0.0, 1.0) = +0.0`).
/// - **NaN rule:** a NaN input `x` produces [`CANONICAL_NAN_BITS`] (`0x7fc0_0000`).
///
/// Bit-identical to [`det_clamp`] for every `lo <= hi`.
#[inline]
#[must_use]
pub const fn fclamp(x: f32, lo: f32, hi: f32) -> f32 {
    assert!(lo <= hi, "fclamp bounds must satisfy lo <= hi");
    det_clamp(x, lo, hi)
}

/// Total ordering of canonical `f32` values (ADR-14321).
///
/// - **Zero rule:** `-0.0` and `+0.0` compare [`core::cmp::Ordering::Equal`].
/// - **NaN rule:** all NaNs compare [`core::cmp::Ordering::Equal`] to each other and
///   [`core::cmp::Ordering::Greater`] than `+inf`.
/// - **Finite and infinite values:** retain IEEE ordering.
///
/// Identical to [`det_cmp`] for every pair of `f32` bit patterns.
#[inline]
#[must_use]
pub fn total_cmp(a: f32, b: f32) -> core::cmp::Ordering {
    det_cmp(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn det_cmp_is_a_total_order_that_ignores_zero_sign_and_nan_payload() {
        use core::cmp::Ordering::{Equal, Greater, Less};
        assert_eq!(det_cmp(-0.0, 0.0), Equal);
        assert_eq!(det_cmp(1.0, 2.0), Less);
        assert_eq!(det_cmp(-1.0, -2.0), Greater);
        assert_eq!(
            det_cmp(f32::from_bits(0xffc0_0000), f32::from_bits(0x7fc0_0001)),
            Equal
        );
        assert_eq!(det_cmp(f32::NAN, f32::INFINITY), Greater);
        assert_eq!(det_cmp(f32::NEG_INFINITY, -f32::MAX), Less);
    }

    // Compile-time evaluation agrees with the run-time rules (the bit tests with `black_box` inputs
    // are in `tests/float_order_bits.rs`).
    const MAX_ZEROS: f32 = det_max(-0.0, 0.0);
    const MIN_ZEROS: f32 = det_min(0.0, -0.0);
    const CLAMP_NEG: f32 = det_clamp(-2.0, -0.0, 1.0);

    #[test]
    fn const_evaluation_follows_the_zero_rule() {
        assert_eq!(MAX_ZEROS.to_bits(), 0);
        assert_eq!(MIN_ZEROS.to_bits(), 0);
        assert_eq!(CLAMP_NEG.to_bits(), 0);
        assert_eq!(canonical(f32::NAN).to_bits(), CANONICAL_NAN_BITS);
        assert_eq!(canonical_f64(-f64::NAN).to_bits(), CANONICAL_NAN_BITS_F64);
    }

    #[test]
    fn canon_zero_and_compat_float_helpers_follow_documented_rules() {
        use core::cmp::Ordering::{Equal, Greater, Less};

        // canon_zero maps ±0 to +0 and keeps NaN payloads untouched.
        assert_eq!(canon_zero(-0.0).to_bits(), 0);
        assert_eq!(canon_zero(0.0).to_bits(), 0);
        let odd_nan = f32::from_bits(0xffc0_1234);
        assert_eq!(canon_zero(odd_nan).to_bits(), 0xffc0_1234);
        assert_eq!(canonical_f32_bits(odd_nan), CANONICAL_NAN_BITS);
        assert_eq!(canonical_f32_bits(-0.0), 0);

        // fmin / fmax zero and NaN rules.
        assert_eq!(fmin(-0.0, 0.0).to_bits(), 0);
        assert_eq!(fmin(0.0, -0.0).to_bits(), 0);
        assert_eq!(fmax(-0.0, 0.0).to_bits(), 0);
        assert_eq!(fmax(0.0, -0.0).to_bits(), 0);
        assert_eq!(fmin(odd_nan, -0.0).to_bits(), 0);
        assert_eq!(fmax(-0.0, odd_nan).to_bits(), 0);
        assert_eq!(fmin(odd_nan, f32::NAN).to_bits(), CANONICAL_NAN_BITS);
        assert_eq!(fmax(odd_nan, f32::NAN).to_bits(), CANONICAL_NAN_BITS);

        // fclamp zero and NaN rules.
        assert_eq!(fclamp(-0.0, -1.0, 1.0).to_bits(), 0);
        assert_eq!(fclamp(-2.0, -0.0, 1.0).to_bits(), 0);
        assert_eq!(fclamp(odd_nan, -1.0, 1.0).to_bits(), CANONICAL_NAN_BITS);

        // total_cmp matches det_cmp.
        assert_eq!(total_cmp(-0.0, 0.0), Equal);
        assert_eq!(total_cmp(odd_nan, f32::NAN), Equal);
        assert_eq!(total_cmp(odd_nan, f32::INFINITY), Greater);
        assert_eq!(total_cmp(-1.0, 1.0), Less);
    }

    #[test]
    #[should_panic(expected = "lo <= hi")]
    fn fclamp_rejects_inverted_bounds() {
        let _ = fclamp(0.5, 2.0, 1.0);
    }
}
