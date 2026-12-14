// SPDX-License-Identifier: MPL-2.0
// ADR-14205. Vectors are plain `[f32; 3]` arrays: this crate has no vector type, and lockstep code
// avoids glam's SIMD types. `toward_zero` stops at zero with explicit comparisons instead of std
// `max`/`min` (the lockstep lint denies them because the sign of a zero result differs between
// targets), so a zero result is always `+0.0` and every non-zero result is exact. `normalize_or`
// takes the square root from the world's [`DetMath`] provider, the only door to non-arithmetic math
// on the Strict path.

//! Plain-arithmetic 3-vector helpers on `[x, y, z]` arrays.
//!
//! Every operation is one exactly rounded IEEE 754 step per component (Rust never fuses `a * b + c`),
//! and the products are summed left to right, so the bits are the same on every target.

use crate::DetMath;

/// The squared length below which [`normalize_or`] treats a vector as having no direction.
const MIN_LEN2: f32 = 1e-12;

/// `a + b`, per component.
#[inline]
#[must_use]
pub fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

/// `a - b`, per component.
#[inline]
#[must_use]
pub fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

/// `a * k`, per component.
#[inline]
#[must_use]
pub fn scale(a: [f32; 3], k: f32) -> [f32; 3] {
    [a[0] * k, a[1] * k, a[2] * k]
}

/// The dot product, summed as `(x + y) + z`.
#[inline]
#[must_use]
pub fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// The right-handed cross product `a × b`.
#[inline]
#[must_use]
pub fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// `v / |v|`, or `fallback` when `v` is too short (squared length at most `1e-12`) or not finite
/// to have a direction.
///
/// The squared length is summed as `(x*x + y*y) + z*z`; the components are then multiplied by
/// `1 / DetMath::sqrt(m, len2)` (one division, three products), not divided by `|v|`. Every provider's
/// [`DetMath::sqrt`] is the correctly rounded IEEE square root, so the result does not depend on
/// which provider `m` is.
#[must_use]
pub fn normalize_or<M: DetMath + ?Sized>(m: &M, v: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    let len2 = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
    if len2.is_finite() && len2 > MIN_LEN2 {
        // Path form: det-scan's text pass reads any `.sqrt(` as the std float method.
        let inv = 1.0 / DetMath::sqrt(m, len2);
        [v[0] * inv, v[1] * inv, v[2] * inv]
    } else {
        fallback
    }
}

/// `value` moved toward zero by `amount`, stopping at zero: `max(value - amount, 0)` for a positive
/// `value`, `min(value + amount, 0)` otherwise (a friction or decay step).
///
/// A result that reaches zero, or a NaN difference, is `+0.0`; a NaN `value` takes the second branch
/// and gives `+0.0` too.
#[must_use]
pub fn toward_zero(value: f32, amount: f32) -> f32 {
    if value > 0.0 {
        let r = value - amount;
        if r > 0.0 { r } else { 0.0 }
    } else {
        let r = value + amount;
        if r < 0.0 { r } else { 0.0 }
    }
}

/// `v` if it is finite, else `0.0`.
#[inline]
#[must_use]
pub fn finite_or_zero(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::{add, cross, dot, finite_or_zero, scale, sub, toward_zero};
    use crate::{DetMath, PinnedLibm, PortableTrig};

    fn bits(v: [f32; 3]) -> [u32; 3] {
        v.map(f32::to_bits)
    }

    #[test]
    fn componentwise_ops_and_products() {
        let a = [1.0, -2.0, 3.0];
        let b = [0.5, 4.0, -1.5];
        assert_eq!(add(a, b), [1.5, 2.0, 1.5]);
        assert_eq!(sub(a, b), [0.5, -6.0, 4.5]);
        assert_eq!(scale(a, -2.0), [-2.0, 4.0, -6.0]);
        assert_eq!(dot(a, b), 0.5 - 8.0 - 4.5);
        assert_eq!(cross([1.0, 0.0, 0.0], [0.0, 1.0, 0.0]), [0.0, 0.0, 1.0]);
        assert_eq!(cross([0.0, 1.0, 0.0], [1.0, 0.0, 0.0]), [0.0, 0.0, -1.0]);
        assert_eq!(cross(a, a), [0.0, 0.0, 0.0]);
    }

    /// `dot` sums left to right: with these magnitudes `(x + y) + z` and `x + (y + z)` differ.
    #[test]
    fn dot_sums_left_to_right() {
        let a = [1.0e8, -1.0e8, 1.0];
        let one = [1.0, 1.0, 1.0];
        assert_eq!(dot(a, one), 1.0);
        assert_eq!(1.0e8f32 + (-1.0e8f32 + 1.0), 0.0);
    }

    /// `normalize_or` with each provider; both must give the same bits.
    fn normalize_or(v: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
        let pinned = super::normalize_or(&PinnedLibm, v, fallback);
        let dynamic: &dyn DetMath = &PortableTrig;
        assert_eq!(bits(pinned), bits(super::normalize_or(dynamic, v, fallback)));
        pinned
    }

    #[test]
    fn normalize_or_returns_a_unit_vector_or_the_fallback() {
        let fallback = [0.0, 0.0, 1.0];
        assert_eq!(normalize_or([3.0, 0.0, 4.0], fallback), [0.6, 0.0, 0.8]);
        assert_eq!(normalize_or([0.0, -2.0, 0.0], fallback), [0.0, -1.0, 0.0]);
        // Squared length exactly at and below the threshold, zero, and non-finite: the fallback.
        assert_eq!(normalize_or([1e-6, 0.0, 0.0], fallback), fallback);
        assert_eq!(normalize_or([1e-7, 1e-7, 0.0], fallback), fallback);
        assert_eq!(normalize_or([0.0, 0.0, 0.0], fallback), fallback);
        assert_eq!(normalize_or([f32::NAN, 0.0, 0.0], fallback), fallback);
        assert_eq!(normalize_or([f32::INFINITY, 0.0, 0.0], fallback), fallback);
        // A length whose square overflows has no finite squared length either.
        assert_eq!(normalize_or([3.0e19, 0.0, 0.0], fallback), fallback);
        // The fallback comes back bit for bit, sign of zero included.
        assert_eq!(
            bits(normalize_or([0.0; 3], [-0.0, 0.0, -0.0])),
            [0x8000_0000, 0, 0x8000_0000]
        );
    }

    #[test]
    fn toward_zero_stops_at_positive_zero() {
        assert_eq!(toward_zero(5.0, 2.0), 3.0);
        assert_eq!(toward_zero(-5.0, 2.0), -3.0);
        assert_eq!(toward_zero(1.0, 2.0).to_bits(), 0);
        assert_eq!(toward_zero(-1.0, 2.0).to_bits(), 0);
        // Reaching zero exactly, from either side, and every zero input: `+0.0`.
        assert_eq!(toward_zero(2.0, 2.0).to_bits(), 0);
        assert_eq!(toward_zero(-2.0, 2.0).to_bits(), 0);
        assert_eq!(toward_zero(0.0, 0.0).to_bits(), 0);
        assert_eq!(toward_zero(-0.0, 0.0).to_bits(), 0);
        assert_eq!(toward_zero(-0.0, -0.0).to_bits(), 0);
        // A negative amount pushes away from zero, as the formula says.
        assert_eq!(toward_zero(1.0, -0.5), 1.5);
        assert_eq!(toward_zero(-1.0, -0.5), -1.5);
        // NaN anywhere: `+0.0`.
        assert_eq!(toward_zero(f32::NAN, 1.0).to_bits(), 0);
        assert_eq!(toward_zero(1.0, f32::NAN).to_bits(), 0);
        assert_eq!(toward_zero(-1.0, f32::NAN).to_bits(), 0);
        assert_eq!(toward_zero(f32::INFINITY, f32::INFINITY).to_bits(), 0);
        assert_eq!(toward_zero(f32::INFINITY, 1.0), f32::INFINITY);
    }

    #[test]
    fn finite_or_zero_drops_only_non_finite_values() {
        assert_eq!(finite_or_zero(-3.5), -3.5);
        assert_eq!(finite_or_zero(-0.0).to_bits(), 0x8000_0000);
        assert_eq!(finite_or_zero(f32::MAX), f32::MAX);
        assert_eq!(finite_or_zero(f32::NAN).to_bits(), 0);
        assert_eq!(finite_or_zero(f32::INFINITY).to_bits(), 0);
        assert_eq!(finite_or_zero(f32::NEG_INFINITY).to_bits(), 0);
    }
}
