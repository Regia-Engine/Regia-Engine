// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// include/box3d/math_functions.h (`b3Atan2`, `b3UnwindAngle`, `b3AbsFloat`, `b3MinFloat`,
// `b3MaxFloat`), src/math_functions.c (`b3ComputeCosSin`) and src/timer.c (`b3Hash`), MIT licence.
//! Box3D's own approximate `atan2` and `cos`/`sin` as a [`DetMath`] provider, and its state hash.
//!
//! These exist so the reference-trace tests can run the port with the exact functions upstream used
//! when it recorded the traces. Every expression keeps upstream's operand order and rounding steps
//! (f32 throughout, no fused multiply-add).

use regia_phys_core::{DetMath, PortableTrig};

/// `B3_PI` (upstream writes `3.14159265359f`, which rounds to this f32, `0x40490FDB`).
pub const B3_PI: f32 = std::f32::consts::PI;

/// Upstream's `1.57079637f` literal in `b3Atan2` (`0x3FC90FDB`).
const HALF_PI_LITERAL: f32 = std::f32::consts::FRAC_PI_2;

/// Upstream's `3.14159274f` literal in `b3Atan2` (`0x40490FDB`).
const PI_LITERAL: f32 = std::f32::consts::PI;

/// `B3_HASH_INIT`: the seed of a `b3Hash` chain.
pub const B3_HASH_INIT: u32 = 5381;

/// `b3AbsFloat`: `a < 0 ? -a : a` (so `-0.0` stays `-0.0`).
#[inline]
fn abs_float(a: f32) -> f32 {
    if a < 0.0 { -a } else { a }
}

/// `b3MinFloat`: `a < b ? a : b`.
#[inline]
fn min_float(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}

/// `b3MaxFloat`: `a > b ? a : b`.
#[inline]
fn max_float(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}

/// `b3Atan2`: a minimax polynomial for `atan` on `[0, 1]` mapped to the full circle; `(0, 0)` is 0.
/// The coefficients are upstream's literals as written.
#[allow(clippy::excessive_precision)]
pub fn atan2(y: f32, x: f32) -> f32 {
    if x == 0.0 && y == 0.0 {
        return 0.0;
    }

    let ax = abs_float(x);
    let ay = abs_float(y);
    let mx = max_float(ay, ax);
    let mn = min_float(ay, ax);
    let a = mn / mx;

    let s = a * a;
    let c = s * a;
    let q = s * s;
    let mut r = 0.024_840_285 * q + 0.186_814_18;
    let t = -0.094_097_948 * q - 0.332_130_72;
    r = r * s + t;
    r = r * c + a;

    if ay > ax {
        r = HALF_PI_LITERAL - r;
    }
    if x < 0.0 {
        r = PI_LITERAL - r;
    }
    if y < 0.0 {
        r = -r;
    }
    r
}

/// `b3UnwindAngle`: the IEEE remainder of the angle by `2π` (exact, so any correct `remainderf` gives
/// the same bits).
#[inline]
pub fn unwind_angle(radians: f32) -> f32 {
    libm::remainderf(radians, 2.0 * B3_PI)
}

/// `b3ComputeCosSin`: Bhaskara-style rational approximations of cosine and sine on the unwound angle,
/// then scaled to unit length. Returns `(cos, sin)`.
pub fn compute_cos_sin(radians: f32) -> (f32, f32) {
    let x = unwind_angle(radians);
    let pi2 = B3_PI * B3_PI;

    let c = if x < -0.5 * B3_PI {
        let y = x + B3_PI;
        let y2 = y * y;
        -(pi2 - 4.0 * y2) / (pi2 + y2)
    } else if x > 0.5 * B3_PI {
        let y = x - B3_PI;
        let y2 = y * y;
        -(pi2 - 4.0 * y2) / (pi2 + y2)
    } else {
        let y2 = x * x;
        (pi2 - 4.0 * y2) / (pi2 + y2)
    };

    let s = if x < 0.0 {
        let y = x + B3_PI;
        -16.0 * y * (B3_PI - y) / (5.0 * pi2 - 4.0 * y * (B3_PI - y))
    } else {
        16.0 * x * (B3_PI - x) / (5.0 * pi2 - 4.0 * x * (B3_PI - x))
    };

    let mag = regia_phys_core::math::sqrt(s * s + c * c);
    let inv_mag = if mag > 0.0 { 1.0 / mag } else { 0.0 };
    (c * inv_mag, s * inv_mag)
}

/// `b3Hash`: djb2-style `h * 33 + w`, over the little-endian 32-bit halves of each 8-byte word, then
/// over the trailing bytes one at a time.
pub fn hash(seed: u32, data: &[u8]) -> u32 {
    let mut result = seed;
    let (words, tail) = data.as_chunks::<8>();
    for chunk in words {
        let word = u64::from_le_bytes(*chunk);
        result = (result << 5).wrapping_add(result).wrapping_add(word as u32);
        result = (result << 5)
            .wrapping_add(result)
            .wrapping_add((word >> 32) as u32);
    }
    for &b in tail {
        result = (result << 5).wrapping_add(result).wrapping_add(u32::from(b));
    }
    result
}

/// Box3D's own transcendentals as a [`DetMath`] provider: `atan2` is `b3Atan2`, `sin` and `cos` are
/// `b3ComputeCosSin`. Box3D has no `acos` or `exp` of its own in the solver paths the traces cover,
/// so those two are [`PortableTrig`]'s.
#[derive(Clone, Copy, Debug, Default)]
pub struct UpstreamMath;

impl DetMath for UpstreamMath {
    fn name(&self) -> &'static str {
        "box3d-upstream"
    }
    fn sin(&self, x: f32) -> f32 {
        compute_cos_sin(x).1
    }
    fn cos(&self, x: f32) -> f32 {
        compute_cos_sin(x).0
    }
    fn sin_cos(&self, x: f32) -> (f32, f32) {
        let (c, s) = compute_cos_sin(x);
        (s, c)
    }
    fn atan2(&self, y: f32, x: f32) -> f32 {
        atan2(y, x)
    }
    fn acos(&self, x: f32) -> f32 {
        PortableTrig.acos(x)
    }
    fn exp(&self, x: f32) -> f32 {
        PortableTrig.exp(x)
    }
}
