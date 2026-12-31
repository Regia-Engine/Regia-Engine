// SPDX-License-Identifier: MPL-2.0
//! Closed-form ray, ground and profile queries with a fixed operation order (ADR-14919).
//!
//! These are the compat arm of the engine's ray queries: each function is a short closed form a
//! lockstep game already ships on, kept here so its answers stay bit for bit across hosts and
//! releases. New code that only needs "does this ray hit this shape" uses the engine's narrowphase
//! casts and world queries; a closed form here differs from them on purpose (an aim-assist cone
//! that widens with distance, a stepped ground march, a plan-view distance test).
//!
//! Every number a game tunes is a parameter. The `compat_fixture()` constructors carry fixture
//! values: one partner game's numbers, used by the contract tests and by a host that wants those
//! exact answers. Nothing here has a default.
//!
//! # Ground rule
//!
//! [`ground_hit`] takes a [`GroundRule`]: [`GroundRule::RawGrid`] reads
//! [`FloorQuery::raw_ground`] (the bare heightfield, which ignores decks and passages), and
//! [`GroundRule::Layered`] reads [`FloorQuery::floor_under`] at the march point's own height, so a
//! shot over a deck stops on the deck and a shot down a passage meets the passage floor.
//!
//! # Operation order
//!
//! Every value is an `f32`, every operation is one IEEE operation, sums are left associated and
//! products are never fused. `dot(a, b) = (a[0] * b[0] + a[1] * b[1]) + a[2] * b[2]`. Square
//! roots, sines and cosines are [`PinnedLibm`]'s: the [`crate::math`] bits (libm 0.2.16), with a
//! NaN result folded to the canonical NaN, which a finite input never gives. Every world mode
//! gets these bits: the closed forms are the compat arm. Minimum, maximum and clamp are
//! [`det_min`](crate::float::det_min), [`det_max`] and [`det_clamp`]: equal to `f32::min`,
//! `f32::max` and `f32::clamp` on every input except a NaN or a signed zero, where they give the
//! canonical value.

use crate::det_math::{DetMath, PinnedLibm};
use crate::float::{det_clamp, det_max};
use crate::query::floor::{FloorQuery, GroundRule};

#[inline]
fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// The march of [`ground_hit`]: where it starts, how far each step goes and how close to the
/// ground counts as a hit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroundHitParams {
    /// Shortest range the march runs to, meters; a shorter `range` is raised to it.
    pub min_range_m: f32,
    /// Distance along the ray of the first sample, meters.
    pub first_t_m: f32,
    /// Distance between samples, meters. Must be positive.
    pub step_m: f32,
    /// A sample this far above the floor or less is a hit, meters.
    pub tolerance_m: f32,
}

impl GroundHitParams {
    /// Fixture values: a 1 m minimum range, the first sample and every step 2 m apart, and a
    /// 0.15 m hit tolerance. One partner game's numbers; not a default.
    #[must_use]
    pub const fn compat_fixture() -> Self {
        Self {
            min_range_m: 1.0,
            first_t_m: 2.0,
            step_m: 2.0,
            tolerance_m: 0.15,
        }
    }
}

/// The answer of [`ground_hit`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroundHit {
    /// The hit point with `y` set to the floor, or the ray's end at the march range on a miss.
    pub point: [f32; 3],
    /// True when a sample met the floor.
    pub hit: bool,
}

/// A ray against the ground, marched in fixed steps.
///
/// `range` is raised to `params.min_range_m`. Samples sit at `t = first_t_m, first_t_m + step_m,
/// ...` while `t <= range`, at `eye + aim * t` per axis. At each sample the floor comes from
/// [`FloorQuery::floor_with_rule`] at the sample's `(x, z)` and height; when the sample is at most
/// `tolerance_m` above it, the hit is `[x, floor, z]`. A sample with no floor (`None`) never hits.
/// With no hit the answer is `eye + aim * range` and `hit` is false. `aim` is not normalized:
/// `t` is in units of its length. The cost is one floor query per step.
pub fn ground_hit<Q: FloorQuery + ?Sized>(
    floor: &Q,
    rule: GroundRule,
    eye: [f32; 3],
    aim: [f32; 3],
    range: f32,
    params: &GroundHitParams,
) -> GroundHit {
    let range = det_max(range, params.min_range_m);
    let mut t = params.first_t_m;
    while t <= range {
        let point = [eye[0] + aim[0] * t, eye[1] + aim[1] * t, eye[2] + aim[2] * t];
        if let Some(ground) = floor.floor_with_rule([point[0], point[2]], point[1], rule)
            && point[1] <= ground.y + params.tolerance_m
        {
            return GroundHit {
                point: [point[0], ground.y, point[2]],
                hit: true,
            };
        }
        let next = t + params.step_m;
        if next <= t {
            // A step of zero, or one below the rounding of `t`, never reaches the range.
            break;
        }
        t = next;
    }
    GroundHit {
        point: [
            eye[0] + aim[0] * range,
            eye[1] + aim[1] * range,
            eye[2] + aim[2] * range,
        ],
        hit: false,
    }
}

/// A ray against a capsule whose radius grows with distance (an aim-assist cone).
///
/// The capsule runs from `a` to `b` with radius `radius`; at ray distance `t` the test radius is
/// `radius + assist_per_m * t`. Returns the ray distance `t` in `(0, reach]` of the closest
/// approach between the ray and the segment when the gap there is inside the grown radius, or
/// `None`. An eye already inside the plain capsule gets `None` (no self-hits from inside a body).
/// `dir` is not normalized: `t` is in units of its length.
///
/// Order: `d = b - a`, `r = eye - a`, `e = dot(d, d)`. The eye's nearest segment parameter is
/// `clamp(dot(r, d) / e, 0, 1)` (or 0 when `e <= 1e-6`); inside the radius returns `None`. Then
/// `f = dot(d, r)`, `c = dot(dir, r)`; for a degenerate segment `t = clamp(-c, 0, reach)`, `s = 0`;
/// otherwise `bb = dot(dir, d)`, `denom = e - bb * bb`, `t = clamp((bb * f - c * e) / denom, 0,
/// reach)` (0 when `denom <= 1e-6`), `s = (bb * t + f) / e`, and `s` outside `[0, 1]` snaps to the
/// end with `t = clamp(-c, 0, reach)` or `t = clamp(bb - c, 0, reach)`.
pub fn capsule_hit(
    eye: [f32; 3],
    dir: [f32; 3],
    reach: f32,
    a: [f32; 3],
    b: [f32; 3],
    radius: f32,
    assist_per_m: f32,
) -> Option<f32> {
    let d2 = sub(b, a);
    let r = sub(eye, a);
    let e = dot(d2, d2);
    let s_eye = if e > 1e-6 {
        det_clamp(dot(r, d2) / e, 0.0, 1.0)
    } else {
        0.0
    };
    let near = sub(
        eye,
        [a[0] + d2[0] * s_eye, a[1] + d2[1] * s_eye, a[2] + d2[2] * s_eye],
    );
    if dot(near, near) <= radius * radius {
        return None;
    }
    let f = dot(d2, r);
    let c = dot(dir, r);
    let (t, s) = if e <= 1e-6 {
        (det_clamp(-c, 0.0, reach), 0.0)
    } else {
        let bb = dot(dir, d2);
        let denom = e - bb * bb;
        let mut t = if denom > 1e-6 {
            det_clamp((bb * f - c * e) / denom, 0.0, reach)
        } else {
            0.0
        };
        let mut s = (bb * t + f) / e;
        if s < 0.0 {
            s = 0.0;
            t = det_clamp(-c, 0.0, reach);
        } else if s > 1.0 {
            s = 1.0;
            t = det_clamp(bb - c, 0.0, reach);
        }
        (t, s)
    };
    if t <= 0.0 {
        return None;
    }
    let p = [eye[0] + dir[0] * t, eye[1] + dir[1] * t, eye[2] + dir[2] * t];
    let q = [a[0] + d2[0] * s, a[1] + d2[1] * s, a[2] + d2[2] * s];
    let gap = sub(p, q);
    let grown = radius + assist_per_m * t;
    (dot(gap, gap) <= grown * grown).then_some(t)
}

/// The shape of a hull for [`hull_hit`]: an ellipsoid lifted over the body's origin, grown with
/// distance from the eye.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HullHitParams {
    /// Height of the ellipsoid's center over the body origin, meters.
    pub lift_m: f32,
    /// Vertical half axis, meters.
    pub half_height_m: f32,
    /// Growth of every half axis per meter between the eye and the center (aim assist).
    pub assist_per_m: f32,
}

impl HullHitParams {
    /// Fixture values: center 0.75 m up, 1.75 m vertical half axis, 0.012 assist per meter. One
    /// partner game's numbers; not a default.
    #[must_use]
    pub const fn compat_fixture() -> Self {
        Self {
            lift_m: 0.75,
            half_height_m: 1.75,
            assist_per_m: 0.012,
        }
    }
}

/// A ray against a yawed ellipsoid hull. Returns the entry distance `t` in `(0, reach]`, or `None`.
///
/// The center is `origin + [0, lift_m, 0]`. The eye and `dir` turn into the hull frame by `yaw`
/// (`local(v) = [v0 * cos - v2 * sin, v1, v0 * sin + v2 * cos]`) and divide per axis by the half
/// axes `[half_width + g, half_height_m + g, radius + g]`, where `g = assist_per_m * |eye -
/// center|`. In that unit-sphere frame, with `e` the eye and `d` the direction: an eye inside
/// (`dot(e, e) <= 1`) gets `None`; `a = dot(d, d)`, `b = dot(e, d)`,
/// `disc = b * b - a * (dot(e, e) - 1)`; `a <= 1e-9`, `disc < 0` or `b >= 0` (moving away) gets
/// `None`; else `t = (-b - sqrt(disc)) / a`. `dir` is not normalized: `t` is in units of its length.
#[allow(clippy::too_many_arguments)]
pub fn hull_hit(
    eye: [f32; 3],
    dir: [f32; 3],
    reach: f32,
    origin: [f32; 3],
    yaw: f32,
    radius: f32,
    half_width: f32,
    params: &HullHitParams,
) -> Option<f32> {
    let centre = [origin[0], origin[1] + params.lift_m, origin[2]];
    let rel = sub(eye, centre);
    let (sy, cy) = (DetMath::sin(&PinnedLibm, yaw), DetMath::cos(&PinnedLibm, yaw));
    let local = |v: [f32; 3]| [v[0] * cy - v[2] * sy, v[1], v[0] * sy + v[2] * cy];
    let range = DetMath::sqrt(&PinnedLibm, dot(rel, rel));
    let grow = params.assist_per_m * range;
    let axes = [half_width + grow, params.half_height_m + grow, radius + grow];
    let e = local(rel);
    let e = [e[0] / axes[0], e[1] / axes[1], e[2] / axes[2]];
    let d = local(dir);
    let d = [d[0] / axes[0], d[1] / axes[1], d[2] / axes[2]];
    let ee = dot(e, e);
    if ee <= 1.0 {
        return None;
    }
    let a = dot(d, d);
    let b = dot(e, d);
    let disc = b * b - a * (ee - 1.0);
    if a <= 1e-9 || disc < 0.0 || b >= 0.0 {
        return None;
    }
    let t = (-b - DetMath::sqrt(&PinnedLibm, disc)) / a;
    (t > 0.0 && t <= reach).then_some(t)
}

/// Squared plan-view (`x`, `z`) distance from `point` to the segment `a`..`b`.
///
/// Order: `ab = b - a`, `ap = point - a` (x and z only), `len_sq = abx * abx + abz * abz`, `t =
/// clamp((apx * abx + apz * abz) / len_sq, 0, 1)` (0 when `len_sq <= 0`), result `dx * dx + dz *
/// dz` with `dx = apx - abx * t`, `dz = apz - abz * t`.
#[must_use]
pub fn plan_distance_sq_to_segment(point: [f32; 3], a: [f32; 3], b: [f32; 3]) -> f32 {
    let (abx, abz) = (b[0] - a[0], b[2] - a[2]);
    let (apx, apz) = (point[0] - a[0], point[2] - a[2]);
    let len_sq = abx * abx + abz * abz;
    let t = if len_sq > 0.0 {
        det_clamp((apx * abx + apz * abz) / len_sq, 0.0, 1.0)
    } else {
        0.0
    };
    let (dx, dz) = (apx - abx * t, apz - abz * t);
    dx * dx + dz * dz
}

/// True when the segment `from`..`to` passes within `radius` of `center` in plan view (`x`, `z`;
/// height ignored), or ends within it.
///
/// The test is a vertical cylinder of `radius` around `center`: a dome or bubble that covers
/// everything over its footprint. Order: `limit = radius * radius`;
/// [`plan_distance_sq_to_segment`]`(center, from, to) <= limit`, else the squared plan distance
/// from `center` to `to` (`dx * dx + dz * dz`) `<= limit`.
#[must_use]
pub fn sphere_hit(center: [f32; 3], radius: f32, from: [f32; 3], to: [f32; 3]) -> bool {
    let limit = radius * radius;
    if plan_distance_sq_to_segment(center, from, to) <= limit {
        return true;
    }
    let dx = center[0] - to[0];
    let dz = center[2] - to[2];
    dx * dx + dz * dz <= limit
}

/// Ground heights along the plan-view line from `from` to `to`, written to `out` (cleared first).
///
/// `len = sqrt(dx * dx + dz * dz)`, `steps = max(ceil(len / sample_m), 1)`; `out` gets
/// `height(from)` and then `height(from + d * (i / steps))` for `i = 1..=steps` (`i as f32 /
/// steps as f32`, a division, then multiply and add per axis). `out` holds `steps + 1` values and
/// its last one is at `to`. Allocation only when `out` must grow. The height callback picks the
/// ground: a raw heightfield, or [`FloorQuery::floor_with_rule`] at a height the caller chooses.
pub fn heights_along(
    from: [f32; 3],
    to: [f32; 3],
    sample_m: f32,
    mut height: impl FnMut(f32, f32) -> f32,
    out: &mut Vec<f32>,
) {
    out.clear();
    let dx = to[0] - from[0];
    let dz = to[2] - from[2];
    let len = DetMath::sqrt(&PinnedLibm, dx * dx + dz * dz);
    let steps = ((len / sample_m).ceil() as i32).max(1);
    out.push(height(from[0], from[2]));
    for index in 1..=steps {
        let t = index as f32 / steps as f32;
        out.push(height(from[0] + dx * t, from[2] + dz * t));
    }
}

/// The largest height change between two neighbor samples, or 0 for fewer than two samples.
/// A NaN step is skipped.
#[must_use]
pub fn max_step(samples: &[f32]) -> f32 {
    samples
        .windows(2)
        .fold(0.0, |most, pair| det_max(most, (pair[1] - pair[0]).abs()))
}

/// True when any neighbor step in `samples` is taller than `limit_m` (a cliff in a profile from
/// [`heights_along`]). A ridge whose steps all stay at or under the limit passes. A NaN step never
/// counts.
#[must_use]
pub fn any_step_over(samples: &[f32], limit_m: f32) -> bool {
    samples.windows(2).any(|pair| (pair[1] - pair[0]).abs() > limit_m)
}
