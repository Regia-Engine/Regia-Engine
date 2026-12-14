// SPDX-License-Identifier: MPL-2.0
//! Test-only reference oracle for the bare pinned `libm` math wrappers and canonical float helpers.
//!
//! Never public API. `tests/libm_bare_matches_oracle.rs` compares [`regia_phys_core::LibmBare`]
//! and [`regia_phys_core::float`] against every function below, bit for bit.

/// `sin(x)` via libm (`sinf`).
#[inline]
pub fn sin(x: f32) -> f32 {
    libm::sinf(x)
}

/// `cos(x)` via libm (`cosf`).
#[inline]
pub fn cos(x: f32) -> f32 {
    libm::cosf(x)
}

/// Sim bearing via pinned libm. Signed-zero inputs are +0 so earlier
/// min/max ties cannot select opposite sides of the negative-axis branch cut.
/// Any NaN result is the fixed quiet NaN 0x7fc00000.
#[inline]
pub fn atan2(y: f32, x: f32) -> f32 {
    f32::from_bits(canonical_f32_bits(libm::atan2f(canon_zero(y), canon_zero(x))))
}

/// `sqrt(x)` via libm (`sqrtf`) for a single code path across hosts.
#[inline]
pub fn sqrt(x: f32) -> f32 {
    libm::sqrtf(x)
}

/// `sqrt(x)` for an `f64` ratio (path budgets on a non-square grid).
/// libm, same as [`sqrt`], so hosts agree.
#[inline]
pub fn sqrt_f64(x: f64) -> f64 {
    libm::sqrt(x)
}

/// `powf(x, y)` via libm (`powf`).
#[inline]
pub fn powf(x: f32, y: f32) -> f32 {
    libm::powf(x, y)
}

/// `exp(x)` via libm (`expf`).
#[inline]
pub fn exp(x: f32) -> f32 {
    libm::expf(x)
}

/// `(sin(x), cos(x))` through the same pinned scalar implementations.
#[inline]
pub fn sin_cos(x: f32) -> (f32, f32) {
    (sin(x), cos(x))
}

/// `tan(x)` through pinned libm.
#[inline]
pub fn tan(x: f32) -> f32 {
    libm::tanf(x)
}

/// `asin(x)` through pinned libm.
#[inline]
pub fn asin(x: f32) -> f32 {
    libm::asinf(x)
}

/// `acos(x)` through pinned libm.
#[inline]
pub fn acos(x: f32) -> f32 {
    libm::acosf(x)
}

/// `atan(x)` through pinned libm.
#[inline]
pub fn atan(x: f32) -> f32 {
    libm::atanf(x)
}

/// `exp2(x)` through pinned libm.
#[inline]
pub fn exp2(x: f32) -> f32 {
    libm::exp2f(x)
}

/// `exp_m1(x)` through pinned libm.
#[inline]
pub fn exp_m1(x: f32) -> f32 {
    libm::expm1f(x)
}

/// `ln(x)` through pinned libm.
#[inline]
pub fn ln(x: f32) -> f32 {
    libm::logf(x)
}

/// `ln_1p(x)` through pinned libm.
#[inline]
pub fn ln_1p(x: f32) -> f32 {
    libm::log1pf(x)
}

/// `log2(x)` through pinned libm.
#[inline]
pub fn log2(x: f32) -> f32 {
    libm::log2f(x)
}

/// `log10(x)` through pinned libm.
#[inline]
pub fn log10(x: f32) -> f32 {
    libm::log10f(x)
}

/// `cbrt(x)` through pinned libm.
#[inline]
pub fn cbrt(x: f32) -> f32 {
    libm::cbrtf(x)
}

/// Base-b logarithm through pinned libm.
#[inline]
pub fn log(x: f32, base: f32) -> f32 {
    ln(x) / ln(base)
}

/// Euclidean length through pinned libm.
#[inline]
pub fn hypot(x: f32, y: f32) -> f32 {
    libm::hypotf(x, y)
}

/// Preserve nonzero values; map either signed zero to +0.
#[inline]
pub fn canon_zero(x: f32) -> f32 {
    if x == 0.0 { 0.0 } else { x }
}

/// Snapshot/hash representation: ±0 becomes +0, every NaN becomes 0x7fc00000.
#[inline]
pub fn canonical_f32_bits(value: f32) -> u32 {
    let bits = value.to_bits();
    match bits & 0x7fff_ffff {
        0 => 0,
        magnitude if magnitude > 0x7f80_0000 => 0x7fc0_0000,
        _ => bits,
    }
}

/// Deterministic minimum: zero results are +0; one NaN selects the other
/// operand, two NaNs produce the fixed quiet NaN 0x7fc00000.
#[inline]
pub fn fmin(a: f32, b: f32) -> f32 {
    let v = if a.is_nan() || b < a { b } else { a };
    f32::from_bits(canonical_f32_bits(v))
}

/// Deterministic maximum: zero results are +0; one NaN selects the other
/// operand, two NaNs produce the fixed quiet NaN 0x7fc00000.
#[inline]
pub fn fmax(a: f32, b: f32) -> f32 {
    let v = if a.is_nan() || b > a { b } else { a };
    f32::from_bits(canonical_f32_bits(v))
}

/// Deterministic clamp with ordered, non-NaN bounds. Zero results are +0;
/// a NaN input produces the fixed quiet NaN 0x7fc00000.
#[inline]
pub fn fclamp(x: f32, lo: f32, hi: f32) -> f32 {
    assert!(lo <= hi);
    if x.is_nan() {
        f32::from_bits(0x7fc0_0000)
    } else {
        fmin(fmax(x, lo), hi)
    }
}

/// Total ordering of canonical floats: either zero compares equal, all NaNs
/// compare equal and sort after +infinity. Other values retain IEEE ordering.
#[inline]
pub fn total_cmp(a: f32, b: f32) -> core::cmp::Ordering {
    f32::from_bits(canonical_f32_bits(a)).total_cmp(&f32::from_bits(canonical_f32_bits(b)))
}
