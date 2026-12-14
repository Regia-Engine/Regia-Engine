// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Portions ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/physics_world.c: `b3World_Explode` and its `ExplosionCallback`, re-expressed in world space as
// the family member `RadialParams::box3d` (the closest point per shape, the centroid when the center
// is inside, the direction floor and `(1, 0, 0)` fallback, the projected area, the linear falloff
// over the outer band, the impulse per area times the shape scale, the wake-up). The plan order, the
// other falloff, strength, occlusion and scale rules, the hooks, the curve and the force field in
// this file are the engine's own design. MIT licence (see docs/ported-sources.toml):
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Deterministic radial impulses and forces (an explosion's push) for the Strict core.
//!
//! A blast has a center, an inner `radius` and a `falloff_width`; every shape (or body) within
//! `outer = radius + falloff_width` is a candidate. For each candidate the core works out a distance, a
//! direction, a falloff factor, an occlusion factor and two scales, multiplies them in one written order,
//! and hands the result to the world's external-impulse path. Every constant is a field of
//! [`RadialParams`]; every rule choice is an enum ([`Falloff`], [`ApplicationPoint`], [`Strength`],
//! [`Occlusion`], [`BodyScale`]) whose `Hook` arm calls [`RadialHooks`]; and
//! [`RadialHooks::escape`] can replace or drop any single push.
//!
//! The default family member is a plain center-of-mass push with linear falloff. One member,
//! [`RadialParams::box3d`], is the shape-surface push of Box3D's `b3World_Explode`: the closest point on
//! each shape, the shape's projected area times an impulse per area, linear falloff over the outer band
//! and a per-shape scale (see "Box3D member" below).
//!
//! # World access
//!
//! The core reads and writes the world only through four small traits, so it runs against any world
//! that can answer them: [`RadialBodies`] (kind, center of mass, mass and the external-impulse path),
//! [`RadialOverlap`] (a sphere query), [`RadialClosestPoint`] (closest point, centroid, projected area
//! and per-shape scale) and [`RadialRay`] (an occlusion ray). [`RadialWorld`] is all four.
//!
//! # Order
//!
//! 1. **Plan** ([`RadialPlan::new`]): validate the parameters, query
//!    [`RadialOverlap::overlap_sphere`] with `(center, outer, mask)`, drop every candidate whose
//!    `layers & mask` is zero, sort by `(body, shape)` ascending and remove duplicates, so the result
//!    does not depend on the order the query returned. Static and kinematic bodies are dropped;
//!    controller bodies are kept and marked. One sample per shape
//!    ([`ApplicationPoint::ClosestPoint`]) or one per body ([`ApplicationPoint::CenterOfMass`]), in
//!    ascending `(body, shape)` order.
//! 2. **Evaluate** ([`RadialPlan::evaluate_range`]): each sample is a pure function of the plan, the
//!    world (read only) and the hooks. Any split of the sample range over any number of workers gives
//!    the same per-sample bits, so [`crate::Mode::Fast`] may evaluate in chunks on a job system and
//!    [`crate::Mode::Strict`] evaluates in one serial pass, with the same [`crate::StateHash`].
//! 3. **Apply** ([`RadialPlan::apply`]): one serial pass in ascending `(body, shape)` order. A dynamic
//!    body's sample calls [`RadialBodies::apply_impulse_at_point`] (which also wakes the body when
//!    [`RadialParams::wake`] is set), so a body with several shapes accumulates its impulses in shape
//!    order. A controller's sample is recorded in [`RadialOutcome::controllers`] and never applied: the
//!    character controller decides what a push does to it.
//!
//! **When.** [`explode`] runs between steps: the impulse changes the velocity before the next step's
//! solve, through the same path as any other external impulse. A [`RadialField`] blast runs at the start
//! of each step (before the solve) and delivers `magnitude · dt` per tick for its tick count.
//!
//! # Per-sample math (exact operation order)
//!
//! With `c` the center, `o = c - bias · up` (a product then a difference per component, two
//! roundings; `o == c` bit for bit when the bias is zero), `outer = radius + falloff_width` (one f32
//! add):
//!
//! - **Closest point** (per shape): `(q, d) = closest_point(body, shape, c)`. Skip when
//!   `shape_scale(body, shape) == 0` (before the query) or `d > outer`. The point `p` is `q`, or the
//!   shape centroid when `d == 0` (the center is inside the shape).
//! - **Center of mass** (per body): `p = center_of_mass(body)`, `d = (p - c).length()`. Skip when
//!   `d > outer`. The shape scale is `1`.
//! - **Direction**: `v = p - o` and `l2 = v.x·v.x + v.y·v.y + v.z·v.z` (left to right, two roundings).
//!   When `l2 > min_direction_sq`, `n = (s·v.x, s·v.y, s·v.z)` with `s = 1 / sqrt(l2)`: the IEEE
//!   square root ([`DetMath::sqrt`], the same for every provider), then one division.
//!   `min_direction_sq` is the only floor, so a tiny but nonzero `v` above it is still a unit
//!   vector. Otherwise `n = fallback_direction` as given (never normalized or scaled; it may be
//!   zero). An exact `v = 0` takes the fallback even at `min_direction_sq = 0` (`0 > 0` is false),
//!   so nothing divides by zero.
//! - **Area** (only [`Strength::PerArea`]): `projected_area(body, shape, n)` per shape; per body, the
//!   sum of its sampled shapes' areas in ascending shape id, starting from `0.0`.
//! - **Base**: [`Strength::Impulse`] `k`; [`Strength::PerArea`] `k · area`; [`Strength::PerMass`]
//!   `k · mass(body)` (a velocity change of `k`).
//! - **Falloff** `f`: see [`Falloff`].
//! - **Occlusion** `g`: see [`Occlusion`].
//! - **Magnitude**: `m = (((base · f) · g) · shape_scale) · body_scale`, left to right; for a force tick
//!   one more multiply, `m = m · dt`. Multiplying by `1.0` is exact, so a neutral factor never moves
//!   bits.
//! - **Impulse**: `j = n.scale(m)`, applied at `p`.
//! - **Escape**: when [`RadialParams::escape`] is set, [`RadialHooks::escape`] sees the whole sample and
//!   keeps it, drops it, or replaces `(j, p)`.
//! - A sample whose impulse or point is not finite is dropped (a hook returned a NaN or an infinity),
//!   so a bad hook never reaches the solver.
//!
//! No transcendental is used: only `+ - * /`, comparisons and the IEEE square root inside
//! [`Vec3::length`] and the direction's `unit_direction`. A hook that needs one takes it from the
//! world's [`crate::DetMath`] provider. No `mul_add` is fused anywhere.
//!
//! # Box3D member
//!
//! [`RadialParams::box3d`] is `b3World_Explode` of Box3D's `src/physics_world.c`, the port this
//! file's header attributes: closest point per shape, skip on zero shape scale or
//! `d > radius + falloff`, centroid when `d == 0`, direction normalized above `100 · ε²` else
//! `(1, 0, 0)`, linear falloff `clamp((radius + falloff - d) / falloff, 0, 1)` when
//! `d > radius && falloff > 0`, magnitude `impulsePerArea · area · scale · explosionScale`, wake the
//! body, apply at the closest point. One stated difference: Box3D measures distance and direction in
//! the shape's local frame and rotates the direction to world; this core works in world space, so
//! the world's closest-point query and the direction's last bits can differ from Box3D's by rounding.

use serde::{Deserialize, Serialize};

use crate::det_math::{DetMath, PinnedLibm};
use crate::float::det_min;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Vec3, clamp};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// The most knots a [`Falloff::Curve`] may have.
pub const MAX_CURVE_KNOTS: usize = 64;

/// The most blasts a [`RadialField`] holds at once; [`RadialField::start_force`] refuses more
/// (`field_full`).
pub const MAX_FIELD_BLASTS: usize = 1024;

/// Box3D's direction floor, `100 · ε²` with `ε = f32::EPSILON`.
pub const BOX3D_MIN_DIRECTION_SQ: f32 = 100.0 * f32::EPSILON * f32::EPSILON;

/// What a body is, as far as a push is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RadialBodyKind {
    /// Pushed through the external-impulse path.
    Dynamic,
    /// Recorded in [`RadialOutcome::controllers`], never pushed.
    Controller,
    /// Ignored.
    Kinematic,
    /// Ignored.
    Static,
}

/// One shape a sphere query found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShapeRef {
    /// The body id.
    pub body: u32,
    /// The shape id (unique within the body).
    pub shape: u32,
    /// The shape's layer bits, tested against [`RadialParams::mask`].
    pub layers: u64,
}

/// The first hit of an occlusion ray.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayHit {
    /// The body hit.
    pub body: u32,
    /// The shape hit.
    pub shape: u32,
    /// Where along the segment, `0..=1`.
    pub fraction: f32,
}

/// Body queries and the external-impulse path.
pub trait RadialBodies {
    /// The body's kind.
    fn kind(&self, body: u32) -> RadialBodyKind;
    /// The body's center of mass, world space.
    fn center_of_mass(&self, body: u32) -> Vec3;
    /// The body's mass (used by [`Strength::PerMass`]).
    fn mass(&self, body: u32) -> f32;
    /// Add `impulse` at the world point `point` (linear and angular), waking the body when `wake`.
    fn apply_impulse_at_point(&mut self, body: u32, impulse: Vec3, point: Vec3, wake: bool);
}

/// The candidate query.
pub trait RadialOverlap {
    /// Append every shape whose bounds touch the sphere `(center, radius)` and whose layers meet
    /// `mask`, in any order (the core sorts). A superset is fine: the core tests the layers and the
    /// distance itself.
    fn overlap_sphere(&self, center: Vec3, radius: f32, mask: u64, out: &mut Vec<ShapeRef>);
}

/// Shape geometry queries.
pub trait RadialClosestPoint {
    /// The point of the shape closest to `p` and its distance, `0` when `p` is inside the shape.
    fn closest_point(&self, body: u32, shape: u32, p: Vec3) -> (Vec3, f32);
    /// The shape's centroid, world space.
    fn centroid(&self, body: u32, shape: u32) -> Vec3;
    /// The shape's area projected on the plane normal to the unit world direction `dir`.
    fn projected_area(&self, body: u32, shape: u32, dir: Vec3) -> f32;
    /// The shape's own push scale (Box3D's `explosionScale`); `0` skips the shape.
    fn shape_scale(&self, body: u32, shape: u32) -> f32 {
        let _ = (body, shape);
        1.0
    }
}

/// The occlusion ray.
pub trait RadialRay {
    /// The nearest hit on the segment `from → to` among shapes whose layers meet `mask`; on equal
    /// fractions the lower `(body, shape)`.
    fn cast_ray(&self, from: Vec3, to: Vec3, mask: u64) -> Option<RayHit>;
}

/// Everything the core needs from a world.
pub trait RadialWorld: RadialBodies + RadialOverlap + RadialClosestPoint + RadialRay {}

impl<T: RadialBodies + RadialOverlap + RadialClosestPoint + RadialRay> RadialWorld for T {}

/// What [`RadialHooks::escape`] does with one sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RadialOverride {
    /// Keep the core's impulse and point.
    Keep,
    /// Drop the sample (no impulse, no wake, no record).
    Skip,
    /// Use this impulse at this point instead.
    Replace {
        /// The impulse.
        impulse: Vec3,
        /// The world point.
        point: Vec3,
    },
}

/// Everything the core worked out for one sample, as the escape hook sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RadialSample {
    /// The body.
    pub body: u32,
    /// The shape, `None` for a center-of-mass sample.
    pub shape: Option<u32>,
    /// The body's kind (dynamic or controller).
    pub kind: RadialBodyKind,
    /// Distance from the center.
    pub distance: f32,
    /// The application point.
    pub point: Vec3,
    /// The unit push direction (or the fallback).
    pub direction: Vec3,
    /// The base before the factors ([`Strength`]).
    pub base: f32,
    /// The falloff factor.
    pub falloff: f32,
    /// The occlusion factor.
    pub occlusion: f32,
    /// The shape scale.
    pub shape_scale: f32,
    /// The body scale.
    pub body_scale: f32,
    /// The final magnitude (times `dt` for a force tick).
    pub magnitude: f32,
    /// `direction.scale(magnitude)`.
    pub impulse: Vec3,
}

/// The rule hooks. Every method has a neutral default, so a world without hooks passes [`NoHooks`].
/// The `hook` argument is the id stored in the parameter's `Hook` arm, so parameters stay plain data
/// (serializable and snapshot-safe) and one hooks value can serve many rules. Hooks must be pure
/// functions of their arguments and the world for determinism.
pub trait RadialHooks {
    /// [`Falloff::Hook`]: the falloff factor at `distance`.
    fn falloff(&self, hook: u32, distance: f32, radius: f32, outer: f32) -> f32 {
        let _ = (hook, distance, radius, outer);
        1.0
    }
    /// [`Occlusion::Hook`]: the occlusion factor between `center` and the sample's `point`.
    fn occlusion(&self, hook: u32, center: Vec3, point: Vec3, body: u32, shape: Option<u32>) -> f32 {
        let _ = (hook, center, point, body, shape);
        1.0
    }
    /// [`BodyScale::Hook`]: the per-body scale.
    fn body_scale(&self, hook: u32, body: u32) -> f32 {
        let _ = (hook, body);
        1.0
    }
    /// [`RadialParams::escape`]: the last word on one sample.
    fn escape(&self, hook: u32, sample: &RadialSample) -> RadialOverride {
        let _ = (hook, sample);
        RadialOverride::Keep
    }
}

/// Hooks that never change anything.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoHooks;

impl RadialHooks for NoHooks {}

/// How the push fades with distance `d` (`radius` is the inner radius, `outer = radius + falloff_width`;
/// beyond `outer` nothing is pushed whatever the rule).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Falloff {
    /// `1`.
    None,
    /// `clamp((outer - d) / falloff_width, 0, 1)` when `d > radius && falloff_width > 0`, else `1`
    /// (Box3D's rule).
    Linear,
    /// `det_min((reference · reference) / (d · d), 1)` when `d > reference` and `d · d > 0`, else `1`.
    InverseSquare {
        /// Distance inside which the factor is `1`.
        reference: f32,
    },
    /// Piecewise linear over `t = d / outer` (`t = 0` when `outer == 0`), knots `[t, value]` with
    /// strictly ascending `t`. Before the first knot its value, after the last knot its value; between
    /// knots `i` and `i + 1` (the first `i` with `t < t[i + 1]`, scanning up),
    /// `v[i] + ((t - t[i]) / (t[i + 1] - t[i])) · (v[i + 1] - v[i])`.
    Curve {
        /// The knots, at most [`MAX_CURVE_KNOTS`].
        knots: Vec<[f32; 2]>,
    },
    /// [`RadialHooks::falloff`] with this id.
    Hook(u32),
}

/// Where the impulse acts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationPoint {
    /// One sample per body at its center of mass (no torque from the push).
    CenterOfMass,
    /// One sample per shape at the shape point closest to the center (Box3D's rule; adds torque).
    ClosestPoint,
}

/// The base strength before the factors. A negative value pulls (an implosion).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strength {
    /// An impulse of this size (N·s), or a force (N) for a field blast.
    Impulse(f32),
    /// This much per unit of projected area (Box3D's `impulsePerArea`).
    PerArea(f32),
    /// This much per unit of mass: a velocity change (m/s), or an acceleration for a field blast.
    PerMass(f32),
}

/// Whether something between the center and the point shields it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Occlusion {
    /// `1`.
    None,
    /// [`RadialRay::cast_ray`] from the center `c` (not the biased origin) to the sample point with
    /// `mask`: `blocked_scale` when the first hit is another body, else `1`.
    Ray {
        /// Layers that block.
        mask: u64,
        /// The factor for a blocked sample (`0` blocks fully).
        blocked_scale: f32,
    },
    /// [`RadialHooks::occlusion`] with this id.
    Hook(u32),
}

/// The per-body scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BodyScale {
    /// `1`.
    One,
    /// [`RadialHooks::body_scale`] with this id.
    Hook(u32),
}

/// A blast's parameters. Every constant is here; nothing is hidden in the core.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RadialParams {
    /// The center, world space.
    #[serde(with = "vec3_wire")]
    pub center: Vec3,
    /// The inner radius (full strength under [`Falloff::Linear`]).
    pub radius: f32,
    /// The width of the outer band; `outer = radius + falloff_width`.
    pub falloff_width: f32,
    /// The falloff rule.
    pub falloff: Falloff,
    /// Where the impulse acts.
    pub application: ApplicationPoint,
    /// The base strength.
    pub strength: Strength,
    /// How far below the center the direction's origin sits (`o = c - bias · up`): a positive bias
    /// tilts every push upward. Distances still use the real center.
    pub upward_bias: f32,
    /// The world up vector for the bias.
    #[serde(with = "vec3_wire")]
    pub up: Vec3,
    /// The direction used when `(point - origin) · (point - origin)` is at most
    /// [`RadialParams::min_direction_sq`]. Used as given: it is not normalized or scaled, so it may
    /// be zero or longer than unit.
    #[serde(with = "vec3_wire")]
    pub fallback_direction: Vec3,
    /// The direction's only floor: the squared length of `point - origin` at or under which the
    /// direction is [`RadialParams::fallback_direction`]. Above it the direction is a unit vector
    /// whatever its length. `0` falls back only at an exact zero.
    pub min_direction_sq: f32,
    /// The occlusion rule.
    pub occlusion: Occlusion,
    /// The per-body scale.
    pub body_scale: BodyScale,
    /// Layers the blast pushes (`layers & mask != 0`).
    pub mask: u64,
    /// Whether a pushed body is woken.
    pub wake: bool,
    /// [`RadialHooks::escape`] with this id on every sample, when set.
    pub escape: Option<u32>,
}

impl RadialParams {
    /// A center-of-mass impulse of `strength` with linear falloff over `[radius, radius +
    /// falloff_width]`, no bias, no occlusion, every layer, waking.
    pub fn new(center: Vec3, radius: f32, falloff_width: f32, strength: Strength) -> Self {
        Self {
            center,
            radius,
            falloff_width,
            falloff: Falloff::Linear,
            application: ApplicationPoint::CenterOfMass,
            strength,
            upward_bias: 0.0,
            up: Vec3::Y,
            fallback_direction: Vec3::Y,
            min_direction_sq: BOX3D_MIN_DIRECTION_SQ,
            occlusion: Occlusion::None,
            body_scale: BodyScale::One,
            mask: u64::MAX,
            wake: true,
            escape: None,
        }
    }

    /// Box3D's `b3World_Explode` (`b3ExplosionDef { position, radius, falloff, impulsePerArea,
    /// maskBits }`): closest point per shape, projected-area strength, linear falloff, `(1, 0, 0)`
    /// fallback direction above `100 · ε²`.
    pub fn box3d(position: Vec3, radius: f32, falloff: f32, impulse_per_area: f32, mask_bits: u64) -> Self {
        Self {
            center: position,
            radius,
            falloff_width: falloff,
            falloff: Falloff::Linear,
            application: ApplicationPoint::ClosestPoint,
            strength: Strength::PerArea(impulse_per_area),
            upward_bias: 0.0,
            up: Vec3::Y,
            fallback_direction: Vec3::X,
            min_direction_sq: BOX3D_MIN_DIRECTION_SQ,
            occlusion: Occlusion::None,
            body_scale: BodyScale::One,
            mask: mask_bits,
            wake: true,
            escape: None,
        }
    }

    /// `radius + falloff_width`, the one f32 add every range test uses.
    pub fn outer(&self) -> f32 {
        self.radius + self.falloff_width
    }

    /// Check every field; the error names the first bad one.
    pub fn validate(&self) -> Result<(), RadialError> {
        if !self.center.is_finite() {
            return Err(RadialError::NonFiniteCenter);
        }
        if !(self.radius.is_finite() && self.radius >= 0.0) {
            return Err(RadialError::BadRadius);
        }
        if !(self.falloff_width.is_finite() && self.falloff_width >= 0.0) {
            return Err(RadialError::BadFalloffWidth);
        }
        if !self.outer().is_finite() {
            return Err(RadialError::BadRadius);
        }
        match &self.falloff {
            Falloff::None | Falloff::Linear | Falloff::Hook(_) => {}
            Falloff::InverseSquare { reference } => {
                if !(reference.is_finite() && *reference >= 0.0) {
                    return Err(RadialError::BadReference);
                }
            }
            Falloff::Curve { knots } => {
                if knots.is_empty() {
                    return Err(RadialError::CurveEmpty);
                }
                if knots.len() > MAX_CURVE_KNOTS {
                    return Err(RadialError::CurveTooLong);
                }
                if knots.iter().any(|k| !(k[0].is_finite() && k[1].is_finite())) {
                    return Err(RadialError::CurveNonFinite);
                }
                if knots.windows(2).any(|w| w[1][0] <= w[0][0]) {
                    return Err(RadialError::CurveUnsorted);
                }
            }
        }
        let strength = match self.strength {
            Strength::Impulse(k) | Strength::PerArea(k) | Strength::PerMass(k) => k,
        };
        if !strength.is_finite() {
            return Err(RadialError::NonFiniteStrength);
        }
        if !(self.upward_bias.is_finite() && self.up.is_finite()) {
            return Err(RadialError::NonFiniteBias);
        }
        if !self.fallback_direction.is_finite() {
            return Err(RadialError::NonFiniteFallback);
        }
        if !(self.min_direction_sq.is_finite() && self.min_direction_sq >= 0.0) {
            return Err(RadialError::BadMinDirection);
        }
        if let Occlusion::Ray { blocked_scale, .. } = self.occlusion
            && !blocked_scale.is_finite()
        {
            return Err(RadialError::BadBlockedScale);
        }
        Ok(())
    }

    fn save(&self, w: &mut DetWriter) {
        self.center.save(w);
        w.f32(self.radius);
        w.f32(self.falloff_width);
        match &self.falloff {
            Falloff::None => w.u8(0),
            Falloff::Linear => w.u8(1),
            Falloff::InverseSquare { reference } => {
                w.u8(2);
                w.f32(*reference);
            }
            Falloff::Curve { knots } => {
                w.u8(3);
                w.seq(knots, |w, k| {
                    w.f32(k[0]);
                    w.f32(k[1]);
                });
            }
            Falloff::Hook(id) => {
                w.u8(4);
                w.u32(*id);
            }
        }
        w.u8(match self.application {
            ApplicationPoint::CenterOfMass => 0,
            ApplicationPoint::ClosestPoint => 1,
        });
        let (tag, k) = match self.strength {
            Strength::Impulse(k) => (0, k),
            Strength::PerArea(k) => (1, k),
            Strength::PerMass(k) => (2, k),
        };
        w.u8(tag);
        w.f32(k);
        w.f32(self.upward_bias);
        self.up.save(w);
        self.fallback_direction.save(w);
        w.f32(self.min_direction_sq);
        match self.occlusion {
            Occlusion::None => w.u8(0),
            Occlusion::Ray { mask, blocked_scale } => {
                w.u8(1);
                w.u64(mask);
                w.f32(blocked_scale);
            }
            Occlusion::Hook(id) => {
                w.u8(2);
                w.u32(id);
            }
        }
        match self.body_scale {
            BodyScale::One => w.u8(0),
            BodyScale::Hook(id) => {
                w.u8(1);
                w.u32(id);
            }
        }
        w.u64(self.mask);
        w.bool(self.wake);
        match self.escape {
            None => w.u8(0),
            Some(id) => {
                w.u8(1);
                w.u32(id);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let center = Vec3::load(r)?;
        let radius = r.f32()?;
        let falloff_width = r.f32()?;
        let falloff = match r.u8()? {
            0 => Falloff::None,
            1 => Falloff::Linear,
            2 => Falloff::InverseSquare { reference: r.f32()? },
            3 => {
                let n = r.length()?;
                if n > MAX_CURVE_KNOTS {
                    return Err(DetStateError::bad_value(
                        "radial curve longer than MAX_CURVE_KNOTS",
                    ));
                }
                let mut knots = Vec::with_capacity(n);
                for _ in 0..n {
                    knots.push([r.f32()?, r.f32()?]);
                }
                Falloff::Curve { knots }
            }
            4 => Falloff::Hook(r.u32()?),
            t => return Err(DetStateError::bad_value(format!("radial falloff tag {t}"))),
        };
        let application = match r.u8()? {
            0 => ApplicationPoint::CenterOfMass,
            1 => ApplicationPoint::ClosestPoint,
            t => return Err(DetStateError::bad_value(format!("radial application tag {t}"))),
        };
        let tag = r.u8()?;
        let k = r.f32()?;
        let strength = match tag {
            0 => Strength::Impulse(k),
            1 => Strength::PerArea(k),
            2 => Strength::PerMass(k),
            t => return Err(DetStateError::bad_value(format!("radial strength tag {t}"))),
        };
        let upward_bias = r.f32()?;
        let up = Vec3::load(r)?;
        let fallback_direction = Vec3::load(r)?;
        let min_direction_sq = r.f32()?;
        let occlusion = match r.u8()? {
            0 => Occlusion::None,
            1 => Occlusion::Ray {
                mask: r.u64()?,
                blocked_scale: r.f32()?,
            },
            2 => Occlusion::Hook(r.u32()?),
            t => return Err(DetStateError::bad_value(format!("radial occlusion tag {t}"))),
        };
        let body_scale = match r.u8()? {
            0 => BodyScale::One,
            1 => BodyScale::Hook(r.u32()?),
            t => return Err(DetStateError::bad_value(format!("radial body scale tag {t}"))),
        };
        let mask = r.u64()?;
        let wake = r.bool()?;
        let escape = match r.u8()? {
            0 => None,
            1 => Some(r.u32()?),
            t => return Err(DetStateError::bad_value(format!("radial escape tag {t}"))),
        };
        let params = Self {
            center,
            radius,
            falloff_width,
            falloff,
            application,
            strength,
            upward_bias,
            up,
            fallback_direction,
            min_direction_sq,
            occlusion,
            body_scale,
            mask,
            wake,
            escape,
        };
        params
            .validate()
            .map_err(|e| DetStateError::bad_value(format!("radial params: {}", e.code())))?;
        Ok(params)
    }
}

impl StateHash for RadialParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.center.hash_into(mix);
        mix.f32(self.radius);
        mix.f32(self.falloff_width);
        match &self.falloff {
            Falloff::None => mix.u64(0),
            Falloff::Linear => mix.u64(1),
            Falloff::InverseSquare { reference } => {
                mix.u64(2);
                mix.f32(*reference);
            }
            Falloff::Curve { knots } => {
                mix.u64(3);
                mix.u64(knots.len() as u64);
                for k in knots {
                    mix.f32(k[0]);
                    mix.f32(k[1]);
                }
            }
            Falloff::Hook(id) => {
                mix.u64(4);
                mix.u64(u64::from(*id));
            }
        }
        mix.u64(match self.application {
            ApplicationPoint::CenterOfMass => 0,
            ApplicationPoint::ClosestPoint => 1,
        });
        let (tag, k) = match self.strength {
            Strength::Impulse(k) => (0, k),
            Strength::PerArea(k) => (1, k),
            Strength::PerMass(k) => (2, k),
        };
        mix.u64(tag);
        mix.f32(k);
        mix.f32(self.upward_bias);
        self.up.hash_into(mix);
        self.fallback_direction.hash_into(mix);
        mix.f32(self.min_direction_sq);
        match self.occlusion {
            Occlusion::None => mix.u64(0),
            Occlusion::Ray { mask, blocked_scale } => {
                mix.u64(1);
                mix.u64(mask);
                mix.f32(blocked_scale);
            }
            Occlusion::Hook(id) => {
                mix.u64(2);
                mix.u64(u64::from(id));
            }
        }
        match self.body_scale {
            BodyScale::One => mix.u64(0),
            BodyScale::Hook(id) => {
                mix.u64(1);
                mix.u64(u64::from(id));
            }
        }
        mix.u64(self.mask);
        mix.u64(u64::from(self.wake));
        match self.escape {
            None => mix.u64(0),
            Some(id) => {
                mix.u64(1);
                mix.u64(u64::from(id));
            }
        }
    }
}

/// Why a blast was refused. [`RadialError::code`] is the stable lowercase code the agent protocol
/// reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadialError {
    /// `non_finite_center`.
    NonFiniteCenter,
    /// `bad_radius`: negative or non-finite radius, or a non-finite `radius + falloff_width`.
    BadRadius,
    /// `bad_falloff_width`: negative or non-finite.
    BadFalloffWidth,
    /// `bad_reference`: an inverse-square reference that is negative or non-finite.
    BadReference,
    /// `curve_empty`.
    CurveEmpty,
    /// `curve_too_long`: more than [`MAX_CURVE_KNOTS`].
    CurveTooLong,
    /// `curve_non_finite`.
    CurveNonFinite,
    /// `curve_unsorted`: knot positions not strictly ascending.
    CurveUnsorted,
    /// `non_finite_strength`.
    NonFiniteStrength,
    /// `non_finite_bias`: the bias or the up vector.
    NonFiniteBias,
    /// `non_finite_fallback`.
    NonFiniteFallback,
    /// `bad_min_direction`: negative or non-finite `min_direction_sq`.
    BadMinDirection,
    /// `bad_blocked_scale`: a non-finite ray occlusion factor.
    BadBlockedScale,
    /// `zero_ticks`: a field blast of no ticks.
    ZeroTicks,
    /// `bad_dt`: a tick length that is not finite and positive.
    BadDt,
    /// `field_full`: [`MAX_FIELD_BLASTS`] blasts are active.
    FieldFull,
    /// `ids_exhausted`: the field has handed out every blast id.
    IdsExhausted,
}

impl RadialError {
    /// The stable lowercase code.
    pub fn code(self) -> &'static str {
        match self {
            Self::NonFiniteCenter => "non_finite_center",
            Self::BadRadius => "bad_radius",
            Self::BadFalloffWidth => "bad_falloff_width",
            Self::BadReference => "bad_reference",
            Self::CurveEmpty => "curve_empty",
            Self::CurveTooLong => "curve_too_long",
            Self::CurveNonFinite => "curve_non_finite",
            Self::CurveUnsorted => "curve_unsorted",
            Self::NonFiniteStrength => "non_finite_strength",
            Self::NonFiniteBias => "non_finite_bias",
            Self::NonFiniteFallback => "non_finite_fallback",
            Self::BadMinDirection => "bad_min_direction",
            Self::BadBlockedScale => "bad_blocked_scale",
            Self::ZeroTicks => "zero_ticks",
            Self::BadDt => "bad_dt",
            Self::FieldFull => "field_full",
            Self::IdsExhausted => "ids_exhausted",
        }
    }
}

impl std::fmt::Display for RadialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for RadialError {}

/// One applied (or, for a controller, computed) push.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RadialHit {
    /// The body.
    pub body: u32,
    /// The shape, `None` for a center-of-mass push.
    pub shape: Option<u32>,
    /// The impulse (this tick's share for a field blast).
    #[serde(with = "vec3_wire")]
    pub impulse: Vec3,
    /// The world point it acts at.
    #[serde(with = "vec3_wire")]
    pub point: Vec3,
}

/// What one blast (or one field tick of one blast) did, in ascending `(body, shape)` order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RadialOutcome {
    /// Pushes applied to dynamic bodies.
    pub pushed: Vec<RadialHit>,
    /// Pushes computed for controller bodies and not applied.
    pub controllers: Vec<RadialHit>,
}

impl StateHash for RadialHit {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.body));
        match self.shape {
            None => mix.u64(0),
            Some(s) => {
                mix.u64(1);
                mix.u64(u64::from(s));
            }
        }
        self.impulse.hash_into(mix);
        self.point.hash_into(mix);
    }
}

impl StateHash for RadialOutcome {
    fn hash_into(&self, mix: &mut Mix) {
        self.pushed.hash_into(mix);
        self.controllers.hash_into(mix);
    }
}

#[derive(Clone, Copy, Debug)]
struct PlanSample {
    body: u32,
    kind: RadialBodyKind,
    /// `Some` per shape; `None` per body, with `shapes` the body's range in [`RadialPlan::shapes`].
    shape: Option<u32>,
    shapes: (usize, usize),
}

/// The result of one sample: `None` when skipped.
pub type SampleResult = Option<RadialSample>;

/// A blast's sorted candidates, ready to evaluate and apply.
#[derive(Clone, Debug)]
pub struct RadialPlan {
    params: RadialParams,
    outer: f32,
    time_scale: Option<f32>,
    shapes: Vec<ShapeRef>,
    samples: Vec<PlanSample>,
}

impl RadialPlan {
    /// Validate `params` and gather the candidates (step 1 of the module's order). `dt` is `None` for
    /// an impulse and `Some(dt)` for a force tick.
    pub fn new<W: RadialBodies + RadialOverlap>(
        world: &W,
        params: &RadialParams,
        dt: Option<f32>,
    ) -> Result<Self, RadialError> {
        let _span = tracing::trace_span!("phys_radial_plan").entered();
        params.validate()?;
        if let Some(dt) = dt
            && !(dt.is_finite() && dt > 0.0)
        {
            return Err(RadialError::BadDt);
        }
        let outer = params.outer();
        let mut found = Vec::new();
        world.overlap_sphere(params.center, outer, params.mask, &mut found);
        found.retain(|s| s.layers & params.mask != 0);
        found.sort_unstable_by_key(|s| (s.body, s.shape));
        found.dedup_by_key(|s| (s.body, s.shape));

        let mut shapes = Vec::with_capacity(found.len());
        let mut samples = Vec::with_capacity(found.len());
        let mut i = 0;
        while i < found.len() {
            let body = found[i].body;
            let mut end = i;
            while end < found.len() && found[end].body == body {
                end += 1;
            }
            let kind = world.kind(body);
            if matches!(kind, RadialBodyKind::Dynamic | RadialBodyKind::Controller) {
                let first = shapes.len();
                shapes.extend_from_slice(&found[i..end]);
                let last = shapes.len();
                match params.application {
                    ApplicationPoint::ClosestPoint => {
                        for s in &found[i..end] {
                            samples.push(PlanSample {
                                body,
                                kind,
                                shape: Some(s.shape),
                                shapes: (first, last),
                            });
                        }
                    }
                    ApplicationPoint::CenterOfMass => samples.push(PlanSample {
                        body,
                        kind,
                        shape: None,
                        shapes: (first, last),
                    }),
                }
            }
            i = end;
        }
        Ok(Self {
            params: params.clone(),
            outer,
            time_scale: dt,
            shapes,
            samples,
        })
    }

    /// The number of samples.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Whether there is nothing to push.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Evaluate the samples `start..start + out.len()` into `out` (step 2). Pure: any split over any
    /// number of workers gives the same bits as one pass.
    pub fn evaluate_range<W, H>(&self, world: &W, hooks: &H, start: usize, out: &mut [SampleResult])
    where
        W: RadialBodies + RadialClosestPoint + RadialRay,
        H: RadialHooks + ?Sized,
    {
        for (slot, sample) in out.iter_mut().zip(self.samples.iter().skip(start)) {
            *slot = self.evaluate(world, hooks, sample);
        }
    }

    /// Evaluate every sample in one serial pass.
    pub fn evaluate_all<W, H>(&self, world: &W, hooks: &H) -> Vec<SampleResult>
    where
        W: RadialBodies + RadialClosestPoint + RadialRay,
        H: RadialHooks + ?Sized,
    {
        let _span = tracing::trace_span!("phys_radial_evaluate", samples = self.samples.len()).entered();
        let mut out = vec![None; self.samples.len()];
        self.evaluate_range(world, hooks, 0, &mut out);
        out
    }

    fn evaluate<W, H>(&self, world: &W, hooks: &H, s: &PlanSample) -> SampleResult
    where
        W: RadialBodies + RadialClosestPoint + RadialRay,
        H: RadialHooks + ?Sized,
    {
        let p = &self.params;
        let c = p.center;
        let (distance, point, shape_scale) = match s.shape {
            Some(shape) => {
                let shape_scale = world.shape_scale(s.body, shape);
                if shape_scale == 0.0 {
                    return None;
                }
                let (closest, d) = world.closest_point(s.body, shape, c);
                if d > self.outer {
                    return None;
                }
                let point = if d == 0.0 {
                    world.centroid(s.body, shape)
                } else {
                    closest
                };
                (d, point, shape_scale)
            }
            None => {
                let com = world.center_of_mass(s.body);
                let d = (com - c).length();
                if d > self.outer {
                    return None;
                }
                (d, com, 1.0)
            }
        };
        let origin = c - p.upward_bias * p.up;
        let v = point - origin;
        let direction = if v.length_squared() > p.min_direction_sq {
            unit_direction(v)
        } else {
            p.fallback_direction
        };
        let base = match p.strength {
            Strength::Impulse(k) => k,
            Strength::PerMass(k) => k * world.mass(s.body),
            Strength::PerArea(k) => {
                let area = match s.shape {
                    Some(shape) => world.projected_area(s.body, shape, direction),
                    None => {
                        let mut sum = 0.0;
                        for r in &self.shapes[s.shapes.0..s.shapes.1] {
                            sum += world.projected_area(r.body, r.shape, direction);
                        }
                        sum
                    }
                };
                k * area
            }
        };
        let falloff = self.falloff(hooks, distance);
        let occlusion = match p.occlusion {
            Occlusion::None => 1.0,
            Occlusion::Ray { mask, blocked_scale } => match world.cast_ray(c, point, mask) {
                Some(hit) if hit.body != s.body => blocked_scale,
                _ => 1.0,
            },
            Occlusion::Hook(id) => hooks.occlusion(id, c, point, s.body, s.shape),
        };
        let body_scale = match p.body_scale {
            BodyScale::One => 1.0,
            BodyScale::Hook(id) => hooks.body_scale(id, s.body),
        };
        let mut magnitude = (((base * falloff) * occlusion) * shape_scale) * body_scale;
        if let Some(dt) = self.time_scale {
            magnitude *= dt;
        }
        let mut sample = RadialSample {
            body: s.body,
            shape: s.shape,
            kind: s.kind,
            distance,
            point,
            direction,
            base,
            falloff,
            occlusion,
            shape_scale,
            body_scale,
            magnitude,
            impulse: direction.scale(magnitude),
        };
        if let Some(id) = p.escape {
            match hooks.escape(id, &sample) {
                RadialOverride::Keep => {}
                RadialOverride::Skip => return None,
                RadialOverride::Replace { impulse, point } => {
                    sample.impulse = impulse;
                    sample.point = point;
                }
            }
        }
        (sample.impulse.is_finite() && sample.point.is_finite()).then_some(sample)
    }

    fn falloff<H: RadialHooks + ?Sized>(&self, hooks: &H, d: f32) -> f32 {
        let p = &self.params;
        match &p.falloff {
            Falloff::None => 1.0,
            Falloff::Linear => {
                if d > p.radius && p.falloff_width > 0.0 {
                    clamp((self.outer - d) / p.falloff_width, 0.0, 1.0)
                } else {
                    1.0
                }
            }
            Falloff::InverseSquare { reference } => {
                let dd = d * d;
                if d > *reference && dd > 0.0 {
                    det_min((reference * reference) / dd, 1.0)
                } else {
                    1.0
                }
            }
            Falloff::Curve { knots } => {
                let t = if self.outer > 0.0 { d / self.outer } else { 0.0 };
                curve_value(knots, t)
            }
            Falloff::Hook(id) => hooks.falloff(*id, d, p.radius, self.outer),
        }
    }

    /// Apply evaluated samples in ascending `(body, shape)` order (step 3). `evaluated` is what
    /// [`RadialPlan::evaluate_all`] (or every [`RadialPlan::evaluate_range`] chunk together) returned.
    pub fn apply<W: RadialBodies + ?Sized>(
        &self,
        world: &mut W,
        evaluated: &[SampleResult],
    ) -> RadialOutcome {
        let _span = tracing::trace_span!("phys_radial_apply", samples = evaluated.len()).entered();
        let mut out = RadialOutcome::default();
        for s in evaluated.iter().flatten() {
            let hit = RadialHit {
                body: s.body,
                shape: s.shape,
                impulse: s.impulse,
                point: s.point,
            };
            match s.kind {
                RadialBodyKind::Controller => out.controllers.push(hit),
                _ => {
                    world.apply_impulse_at_point(s.body, s.impulse, s.point, self.params.wake);
                    out.pushed.push(hit);
                }
            }
        }
        out
    }
}

/// The IEEE square root through [`DetMath::sqrt`], which every provider shares: the lockstep scan
/// sees the provider path here, and no `math::` path leaves the math module.
#[inline]
fn sqrt(x: f32) -> f32 {
    DetMath::sqrt(&PinnedLibm, x)
}

/// `v` as a unit vector, with no length floor of its own (the caller has already compared
/// `v.length_squared()` with the parameter): `l2 = x·x + y·y + z·z` left to right (two roundings),
/// `s = 1 / sqrt(l2)` (one IEEE square root, one division), then `(s·x, s·y, s·z)`.
#[inline]
fn unit_direction(v: Vec3) -> Vec3 {
    let s = 1.0 / sqrt(v.length_squared());
    Vec3::new(s * v.x, s * v.y, s * v.z)
}

/// [`Falloff::Curve`]'s value at `t` (the knots are validated: non-empty, strictly ascending).
fn curve_value(knots: &[[f32; 2]], t: f32) -> f32 {
    let (Some(first), Some(last)) = (knots.first(), knots.last()) else {
        return 1.0;
    };
    if t <= first[0] {
        return first[1];
    }
    if t >= last[0] {
        return last[1];
    }
    for w in knots.windows(2) {
        let (a, b) = (w[0], w[1]);
        if t < b[0] {
            let u = (t - a[0]) / (b[0] - a[0]);
            return a[1] + u * (b[1] - a[1]);
        }
    }
    last[1]
}

/// An instantaneous blast: plan, evaluate in one serial pass, apply. Call it between steps; the
/// impulses act in the next step's solve. Adds no state.
pub fn explode<W, H>(world: &mut W, hooks: &H, params: &RadialParams) -> Result<RadialOutcome, RadialError>
where
    W: RadialWorld,
    H: RadialHooks + ?Sized,
{
    let plan = RadialPlan::new(world, params, None)?;
    let evaluated = plan.evaluate_all(world, hooks);
    Ok(plan.apply(world, &evaluated))
}

/// One force blast in a [`RadialField`].
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveBlast {
    /// The blast's id, unique for the field's life.
    pub id: u32,
    /// Its parameters (strength is a force, or an acceleration for [`Strength::PerMass`]).
    pub params: RadialParams,
    /// Ticks left, `>= 1` while held.
    pub remaining_ticks: u32,
}

/// Force blasts that push for several ticks: saved state ([`DetState`], [`StateHash`]), so a restored
/// field steps to the same bits as the one saved.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RadialField {
    next_id: u32,
    blasts: Vec<ActiveBlast>,
}

impl RadialField {
    /// An empty field.
    pub fn new() -> Self {
        Self::default()
    }

    /// The active blasts, ascending id.
    pub fn blasts(&self) -> &[ActiveBlast] {
        &self.blasts
    }

    /// Start a blast that pushes for `ticks` ticks; returns its id.
    pub fn start_force(&mut self, params: RadialParams, ticks: u32) -> Result<u32, RadialError> {
        params.validate()?;
        if ticks == 0 {
            return Err(RadialError::ZeroTicks);
        }
        if self.blasts.len() >= MAX_FIELD_BLASTS {
            return Err(RadialError::FieldFull);
        }
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(RadialError::IdsExhausted)?;
        self.blasts.push(ActiveBlast {
            id,
            params,
            remaining_ticks: ticks,
        });
        Ok(id)
    }

    /// Stop a blast early; `false` when no blast has that id.
    pub fn cancel(&mut self, id: u32) -> bool {
        let before = self.blasts.len();
        self.blasts.retain(|b| b.id != id);
        self.blasts.len() != before
    }

    /// Push every active blast for one tick of `dt`, in ascending blast id, and drop blasts with no
    /// ticks left. Call it at the start of a step, before the solve. Returns `(blast id, outcome)` per
    /// blast.
    pub fn apply_tick<W, H>(
        &mut self,
        world: &mut W,
        hooks: &H,
        dt: f32,
    ) -> Result<Vec<(u32, RadialOutcome)>, RadialError>
    where
        W: RadialWorld,
        H: RadialHooks + ?Sized,
    {
        let _span = tracing::trace_span!("phys_radial_field_tick", blasts = self.blasts.len()).entered();
        if !(dt.is_finite() && dt > 0.0) {
            return Err(RadialError::BadDt);
        }
        let mut outcomes = Vec::with_capacity(self.blasts.len());
        for blast in &mut self.blasts {
            let plan = RadialPlan::new(world, &blast.params, Some(dt))?;
            let evaluated = plan.evaluate_all(world, hooks);
            outcomes.push((blast.id, plan.apply(world, &evaluated)));
            blast.remaining_ticks -= 1;
        }
        self.blasts.retain(|b| b.remaining_ticks > 0);
        Ok(outcomes)
    }
}

impl DetState for RadialField {
    const STATE_TAG: [u8; 8] = *b"radfield";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.next_id);
        w.seq(&self.blasts, |w, b| {
            w.u32(b.id);
            w.u32(b.remaining_ticks);
            b.params.save(w);
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let next_id = r.u32()?;
        let n = r.length()?;
        if n > MAX_FIELD_BLASTS {
            return Err(DetStateError::bad_value(
                "radial field holds more than MAX_FIELD_BLASTS",
            ));
        }
        let mut blasts: Vec<ActiveBlast> = Vec::with_capacity(n);
        for _ in 0..n {
            let id = r.u32()?;
            let remaining_ticks = r.u32()?;
            let params = RadialParams::load(r)?;
            if remaining_ticks == 0 {
                return Err(DetStateError::bad_value("radial blast with no ticks left"));
            }
            if id >= next_id || blasts.last().is_some_and(|b| b.id >= id) {
                return Err(DetStateError::bad_value(
                    "radial blast ids not ascending below next_id",
                ));
            }
            blasts.push(ActiveBlast {
                id,
                params,
                remaining_ticks,
            });
        }
        Ok(Self { next_id, blasts })
    }
}

impl StateHash for RadialField {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.next_id));
        mix.u64(self.blasts.len() as u64);
        for b in &self.blasts {
            mix.u64(u64::from(b.id));
            mix.u64(u64::from(b.remaining_ticks));
            b.params.hash_into(mix);
        }
    }
}

/// [`Vec3`] on the wire as `[x, y, z]`.
mod vec3_wire {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::linalg::Vec3;

    pub(super) fn serialize<S: Serializer>(v: &Vec3, s: S) -> Result<S::Ok, S::Error> {
        [v.x, v.y, v.z].serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec3, D::Error> {
        let [x, y, z] = <[f32; 3]>::deserialize(d)?;
        Ok(Vec3::new(x, y, z))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One way to break otherwise valid parameters.
    type Break = fn(&mut RadialParams);

    #[test]
    fn curve_clamps_and_interpolates() {
        let k = [[0.0, 1.0], [0.5, 0.5], [1.0, 0.0]];
        assert_eq!(curve_value(&k, -1.0), 1.0);
        assert_eq!(curve_value(&k, 0.25), 0.75);
        assert_eq!(curve_value(&k, 0.75), 0.25);
        assert_eq!(curve_value(&k, 2.0), 0.0);
        assert_eq!(curve_value(&[[0.3, 0.7]], 0.9), 0.7);
    }

    /// Every class `validate` refuses, with the code it names, and the boundaries that pass.
    #[test]
    fn validation_names_the_field() {
        let ok = RadialParams::new(Vec3::ZERO, 1.0, 1.0, Strength::Impulse(1.0));
        assert_eq!(ok.validate(), Ok(()));
        let cases: &[(&str, Break)] = &[
            ("non_finite_center", |p| p.center.z = f32::NAN),
            ("non_finite_center", |p| p.center.x = f32::NEG_INFINITY),
            ("bad_radius", |p| p.radius = -1.0),
            ("bad_radius", |p| p.radius = f32::NAN),
            ("bad_radius", |p| p.radius = f32::INFINITY),
            // Each finite; their sum is not.
            ("bad_radius", |p| {
                p.radius = f32::MAX;
                p.falloff_width = f32::MAX;
            }),
            ("bad_falloff_width", |p| p.falloff_width = -1.0),
            ("bad_falloff_width", |p| p.falloff_width = f32::INFINITY),
            ("bad_reference", |p| {
                p.falloff = Falloff::InverseSquare { reference: -0.5 }
            }),
            ("bad_reference", |p| {
                p.falloff = Falloff::InverseSquare { reference: f32::NAN }
            }),
            ("curve_empty", |p| p.falloff = Falloff::Curve { knots: vec![] }),
            ("curve_too_long", |p| {
                p.falloff = Falloff::Curve {
                    knots: (0..=MAX_CURVE_KNOTS).map(|i| [i as f32, 1.0]).collect(),
                };
            }),
            ("curve_non_finite", |p| {
                p.falloff = Falloff::Curve {
                    knots: vec![[0.0, 1.0], [f32::NAN, 0.0]],
                };
            }),
            ("curve_non_finite", |p| {
                p.falloff = Falloff::Curve {
                    knots: vec![[0.0, f32::INFINITY]],
                };
            }),
            ("curve_unsorted", |p| {
                p.falloff = Falloff::Curve {
                    knots: vec![[0.5, 1.0], [0.5, 0.0]],
                }
            }),
            ("curve_unsorted", |p| {
                p.falloff = Falloff::Curve {
                    knots: vec![[0.75, 1.0], [0.5, 0.0]],
                }
            }),
            ("non_finite_strength", |p| {
                p.strength = Strength::Impulse(f32::NAN)
            }),
            ("non_finite_strength", |p| {
                p.strength = Strength::PerArea(f32::INFINITY)
            }),
            ("non_finite_strength", |p| {
                p.strength = Strength::PerMass(f32::NEG_INFINITY)
            }),
            ("non_finite_bias", |p| p.upward_bias = f32::NAN),
            ("non_finite_bias", |p| p.up = Vec3::new(0.0, f32::INFINITY, 0.0)),
            ("non_finite_fallback", |p| {
                p.fallback_direction = Vec3::new(0.0, 0.0, f32::NAN)
            }),
            ("bad_min_direction", |p| p.min_direction_sq = -0.5),
            ("bad_min_direction", |p| p.min_direction_sq = f32::NAN),
            ("bad_min_direction", |p| p.min_direction_sq = f32::INFINITY),
            ("bad_blocked_scale", |p| {
                p.occlusion = Occlusion::Ray {
                    mask: 1,
                    blocked_scale: f32::NAN,
                }
            }),
            ("bad_blocked_scale", |p| {
                p.occlusion = Occlusion::Ray {
                    mask: 1,
                    blocked_scale: f32::INFINITY,
                }
            }),
        ];
        for (code, break_it) in cases {
            let mut p = ok.clone();
            break_it(&mut p);
            assert_eq!(p.validate().map_err(RadialError::code), Err(*code), "{code}");
        }

        // The first bad field is the one named, and the boundaries pass.
        let mut both = ok.clone();
        both.radius = -1.0;
        both.min_direction_sq = -1.0;
        assert_eq!(both.validate().map_err(RadialError::code), Err("bad_radius"));
        let mut edge = RadialParams::new(Vec3::ZERO, 0.0, 0.0, Strength::Impulse(-2.5));
        edge.falloff = Falloff::InverseSquare { reference: 0.0 };
        edge.upward_bias = -1.5;
        edge.up = Vec3::ZERO;
        edge.fallback_direction = Vec3::ZERO;
        edge.min_direction_sq = 0.0;
        edge.occlusion = Occlusion::Ray {
            mask: 0,
            blocked_scale: 0.0,
        };
        assert_eq!(edge.validate(), Ok(()));
        edge.occlusion = Occlusion::Ray {
            mask: u64::MAX,
            blocked_scale: 2.5,
        };
        assert_eq!(edge.validate(), Ok(()));
        edge.falloff = Falloff::Curve {
            knots: (0..MAX_CURVE_KNOTS).map(|i| [i as f32, -1.0]).collect(),
        };
        assert_eq!(edge.validate(), Ok(()));
    }

    #[test]
    fn params_round_trip_through_the_codec() {
        let mut p = RadialParams::box3d(Vec3::new(1.0, -0.0, 2.0), 3.0, 1.5, 4.0, 0b101);
        p.falloff = Falloff::Curve {
            knots: vec![[0.0, 1.0], [1.0, 0.25]],
        };
        p.occlusion = Occlusion::Ray {
            mask: 7,
            blocked_scale: 0.5,
        };
        p.body_scale = BodyScale::Hook(9);
        p.escape = Some(3);
        let mut w = DetWriter::new();
        p.save(&mut w);
        let bytes = w.into_bytes().unwrap_or_default();
        let mut r = DetReader::new(&bytes, crate::state::DetReadLimits::default()).ok();
        let back = r.as_mut().map(RadialParams::load);
        assert_eq!(back, Some(Ok(p.clone())));
        assert_eq!(
            back.and_then(Result::ok).map(|b| b.state_hash()),
            Some(p.state_hash())
        );
    }
}
