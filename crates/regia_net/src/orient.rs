// SPDX-License-Identifier: MPL-2.0
//! Orientation blending shared by every client-side interpolator and the rewound hit poses
//! (spec 120 § 8.6, ADR-16168).
//!
//! One rotation blend serves the ECS snapshot buffer, the ECS lag-compensation ring and the
//! ECS-free [`ExternalInterpolator`](crate::external_replication::ExternalInterpolator): a
//! normalized linear blend on the short arc. Every step is plain IEEE `f32` arithmetic in one
//! fixed order (no SIMD horizontal sums, no fused multiply-add, no libm), so the same two samples
//! blend to the same bits on x86_64 and aarch64 (spec 71 § 12). It is the blend the solver's
//! `HitHistory` applies between two recorded ticks, so a client's shown turn and the server's
//! rewound turn follow the same arc.
//!
//! The short arc is chosen by the sign of the quaternion dot product: two samples more than 180°
//! of rotation apart are indistinguishable from the same pair turning the other way, so a target
//! that turns that far between two received samples is shown turning the short way.

use glam::Quat;

/// The short-arc normalized blend of `a` toward `b` at `t` (0 is `a`, 1 is `b`), or `None` when
/// the blend is zero-length or not finite. `b` is negated first when the scalar dot of the two is
/// negative (the same rotation in the other hemisphere), then each component is
/// `a * (1 - t) + b * t` and the sum is normalized in left-to-right order.
pub(crate) fn short_arc(a: Quat, b: Quat, t: f32) -> Option<Quat> {
    let dot = a.x * b.x + a.y * b.y + a.z * b.z + a.w * b.w;
    let b = if dot < 0.0 { -b } else { b };
    let k = 1.0 - t;
    let q = [
        a.x * k + b.x * t,
        a.y * k + b.y * t,
        a.z * k + b.z * t,
        a.w * k + b.w * t,
    ];
    crate::scalar::normalize4(q).map(Quat::from_array)
}

/// The unnormalized short-arc blend, kept for a degenerate input where [`short_arc`] has no
/// answer.
///
/// Interpolation and lag compensation (both behind the `ecs` feature) and this module's tests are
/// the callers, so an ECS-free library build does not compile it.
#[cfg(any(test, feature = "ecs"))]
pub(crate) fn short_arc_raw(a: Quat, b: Quat, t: f32) -> Quat {
    let dot = a.x * b.x + a.y * b.y + a.z * b.z + a.w * b.w;
    let b = if dot < 0.0 { -b } else { b };
    a * (1.0 - t) + b * t
}

/// Whether `q` can stand for a rotation: finite and not zero-length.
fn usable(q: Quat) -> bool {
    crate::scalar::normalize4(q.to_array()).is_some()
}

/// Blends rotation `a` toward `b` at `t` (0 is `a`, 1 is `b`) along the short arc and returns a
/// unit quaternion.
///
/// The inputs may be near-unit (a decoded smallest-three field is) and may sit in opposite
/// hemispheres; the result is normalized and bit-identical on every platform. A zero-length or
/// non-finite input is not a rotation: the blend then returns the other input normalized, or the
/// identity when neither is usable. Antipodal inputs (`a == -b`) are the same rotation and blend
/// to it.
pub fn blend_rotation(a: Quat, b: Quat, t: f32) -> Quat {
    let normal = |q: Quat| crate::scalar::normalize4(q.to_array()).map_or(Quat::IDENTITY, Quat::from_array);
    match (usable(a), usable(b)) {
        (true, true) => short_arc(a, b, t).unwrap_or_else(|| normal(if t < 0.5 { a } else { b })),
        (true, false) => normal(a),
        (false, true) => normal(b),
        (false, false) => Quat::IDENTITY,
    }
}

/// Blends angle `a` toward `b` (radians) at `t` the short way around the circle and returns the
/// result wrapped into `[-π, π)`.
///
/// A heading that crosses ±π between two samples (179° then -179°) blends through 180° instead
/// of sweeping back through 0°. Two angles exactly half a turn apart blend in the positive
/// direction. A non-finite input returns the other input (or `a` when both are not finite).
pub fn blend_angle(a: f32, b: f32, t: f32) -> f32 {
    use core::f32::consts::{PI, TAU};
    if !b.is_finite() {
        return a;
    }
    if !a.is_finite() {
        return b;
    }
    let mut d = b - a;
    // `round` is exact; the remainder is the signed difference wrapped into [-π, π].
    d -= TAU * (d / TAU).round();
    if d <= -PI {
        d += TAU;
    } else if d > PI {
        d -= TAU;
    }
    wrap_angle(a + d * t)
}

/// `x` (radians) wrapped into `[-π, π)`; a non-finite `x` is returned as is.
pub fn wrap_angle(x: f32) -> f32 {
    use core::f32::consts::{PI, TAU};
    if !x.is_finite() {
        return x;
    }
    let mut y = x - TAU * (x / TAU).round();
    if y < -PI {
        y += TAU;
    } else if y >= PI {
        y -= TAU;
    }
    y
}

#[cfg(test)]
mod tests;
