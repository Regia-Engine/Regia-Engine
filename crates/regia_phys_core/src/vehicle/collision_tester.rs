// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Vehicle/VehicleCollisionTester.h and VehicleCollisionTester.cpp, MIT licence.
// SPDX-FileCopyrightText: 2026 Erin Catto
// Portions ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// shared/wagon.c (wheel ring and contact normal reconstruction), MIT license.
//! Wheel-to-ground collision testers (ray, sphere cast, and cylinder/disc cast) and deterministic
//! query interface over the solver world.
//!
//! Wheel casts run in ascending wheel index order and visit candidate bodies in ascending
//! [`BodyId`] order so contacts are strictly deterministic across platforms and modes.

use crate::body::Filter;
use crate::constants::{FLT_MAX, PI};
use crate::det_math::DetMath;
use crate::float::{det_clamp, det_max, det_min};
use crate::geom::shape::Shape;
use crate::geom::tri_source::TriangleSource;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Aabb, TINY_SQ, Transform, Vec2, Vec3, mul_add, mul_sub, sqrt};
use crate::narrow::distance::{ShapeCastPairInput, ShapeProxy, shape_cast};
use crate::narrow::hull::{Capsule, Hull, Sphere, transform_aabb};
use crate::narrow::vec_math::{Plane, invert_transform, mul_transforms};
use crate::query::unified::{HitSource, RayInput};
use crate::state::{DetReader, DetStateError, DetWriter};
use crate::world::{BodyId, World};

/// Number of radial samples on the rounded wheel ring proxy used for cylinder wheel casts.
pub const WHEEL_RING_COUNT: usize = 12;

/// Closest wheel-ground hit returned by a [`WheelCastQuery`] or [`VehicleCollisionTester`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WheelCastHit {
    /// Body hit by the wheel cast.
    pub body_id: BodyId,
    /// Contact point in world space.
    pub point: Vec3,
    /// Outward surface normal in world space (pointing away from the ground).
    pub normal: Vec3,
    /// Cast fraction in `[0, 1]`.
    pub fraction: f32,
    /// Surface friction coefficient of the hit body's material.
    pub friction: f32,
    /// True if the shape cast started overlapped (`fraction == 0.0`).
    pub overlapped: bool,
    /// Resulting suspension length in `[0, max_suspension_length]`.
    pub suspension_length: f32,
}

impl WheelCastHit {
    /// Save to `DetWriter`.
    pub fn save(&self, w: &mut DetWriter) {
        w.i32(self.body_id.raw());
        self.point.save(w);
        self.normal.save(w);
        w.f32(self.fraction);
        w.f32(self.friction);
        w.bool(self.overlapped);
        w.f32(self.suspension_length);
    }

    /// Restore from `DetReader`.
    pub fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            body_id: BodyId::from_raw(r.i32()?),
            point: Vec3::load(r)?,
            normal: Vec3::load(r)?,
            fraction: r.f32()?,
            friction: r.f32()?,
            overlapped: r.bool()?,
            suspension_length: r.f32()?,
        })
    }
}

impl StateHash for WheelCastHit {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(i64::from(self.body_id.raw()) as u64);
        self.point.hash_into(m);
        self.normal.hash_into(m);
        m.f32(self.fraction);
        m.f32(self.friction);
        m.u64(u64::from(self.overlapped));
        m.f32(self.suspension_length);
    }
}

/// Geometry of one wheel passed to a [`VehicleCollisionTester`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WheelCastSpec {
    /// World-space suspension mount origin (hub position at full compression, `length == 0`).
    pub origin: Vec3,
    /// Unit world-space suspension extension direction (pointing from mount toward ground).
    pub direction: Vec3,
    /// Unit world-space wheel forward direction (steered).
    pub forward: Vec3,
    /// Unit world-space wheel axle (right) direction (steered).
    pub axle: Vec3,
    /// Wheel radius (m).
    pub radius: f32,
    /// Wheel half-width (m).
    pub half_width: f32,
    /// Maximum suspension travel (m).
    pub max_suspension_length: f32,
    /// Collision filter for the wheel cast.
    pub filter: Filter,
    /// Vehicle chassis body id to ignore during casts.
    pub ignore_body: BodyId,
}

/// Filtering and slope-rejection criteria for a [`WheelCastQuery`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WheelCastFilter {
    /// Collision filter for the wheel cast.
    pub filter: Filter,
    /// Vehicle chassis body id to ignore during casts.
    pub ignore_body: BodyId,
    /// Unit up direction used to test ground slope.
    pub up: Vec3,
    /// Minimum allowed `dot(normal, up)` for an accepted ground hit.
    pub min_up_dot: f32,
}

/// Deterministic ray and convex shape-cast query seam used by [`VehicleCollisionTester`].
///
/// Implemented directly for [`World`] via [`WorldWheelQuery`] (ascending [`BodyId`] scan with
/// fat-AABB culling), and designed to adapt cleanly to the dynamic AABB tree broadphase.
pub trait WheelCastQuery {
    /// Cast a ray from `origin` along `translation` (`p(t) = origin + t * translation`, `t in [0, 1]`),
    /// respecting `cast_filter`.
    fn cast_ray_closest(
        &self,
        origin: Vec3,
        translation: Vec3,
        cast_filter: WheelCastFilter,
    ) -> Option<WheelCastHit>;

    /// Cast a convex proxy (points in world space relative to `origin`, plus external `radius`)
    /// along `translation`, respecting `cast_filter`.
    fn cast_shape_closest(
        &self,
        origin: Vec3,
        proxy: &ShapeProxy<'_>,
        translation: Vec3,
        cast_filter: WheelCastFilter,
    ) -> Option<WheelCastHit>;
}

/// Deterministic [`WheelCastQuery`] adapter over a solver [`World`].
pub struct WorldWheelQuery<'a> {
    world: &'a World,
}

impl<'a> WorldWheelQuery<'a> {
    /// Wrap `world` for wheel collision queries.
    #[must_use]
    pub const fn new(world: &'a World) -> Self {
        Self { world }
    }
}

impl WheelCastQuery for WorldWheelQuery<'_> {
    fn cast_ray_closest(
        &self,
        origin: Vec3,
        translation: Vec3,
        cast_filter: WheelCastFilter,
    ) -> Option<WheelCastHit> {
        let end = origin + translation;
        let ray_aabb = Aabb {
            lower: origin.min(end),
            upper: origin.max(end),
        };
        let mut best: Option<WheelCastHit> = None;
        let mut best_fraction = 1.0f32;

        for (idx, body) in self.world.bodies.iter().enumerate() {
            let id = BodyId::from_raw(idx as i32);
            if !body.alive || id == cast_filter.ignore_body || body.shape.is_sensor {
                continue;
            }
            if !Filter::should_collide(cast_filter.filter, body.shape.filter) {
                continue;
            }
            if !body.shape.fat_aabb.overlaps(ray_aabb) {
                continue;
            }
            if let Some((fraction, normal)) = ray_cast_shape(
                &body.shape.geometry,
                body.transform,
                origin,
                translation,
                best_fraction,
            ) && normal.dot(cast_filter.up) >= cast_filter.min_up_dot
                && fraction < best_fraction
            {
                best_fraction = fraction;
                best = Some(WheelCastHit {
                    body_id: id,
                    point: mul_add(origin, fraction, translation),
                    normal,
                    fraction,
                    friction: body.shape.material.friction,
                    overlapped: fraction <= 0.0,
                    suspension_length: 0.0,
                });
            }
        }
        best
    }

    fn cast_shape_closest(
        &self,
        origin: Vec3,
        proxy: &ShapeProxy<'_>,
        translation: Vec3,
        cast_filter: WheelCastFilter,
    ) -> Option<WheelCastHit> {
        let mut proxy_min = Vec3::new(FLT_MAX, FLT_MAX, FLT_MAX);
        let mut proxy_max = Vec3::new(-FLT_MAX, -FLT_MAX, -FLT_MAX);
        for &p in proxy.points {
            proxy_min = proxy_min.min(p);
            proxy_max = proxy_max.max(p);
        }
        let r = Vec3::new(proxy.radius, proxy.radius, proxy.radius);
        let start_aabb = Aabb {
            lower: origin + proxy_min - r,
            upper: origin + proxy_max + r,
        };
        let end_aabb = Aabb {
            lower: origin + translation + proxy_min - r,
            upper: origin + translation + proxy_max + r,
        };
        let sweep_aabb = Aabb {
            lower: start_aabb.lower.min(end_aabb.lower),
            upper: start_aabb.upper.max(end_aabb.upper),
        };

        let mut best: Option<WheelCastHit> = None;
        let mut best_fraction = 1.0f32;

        for (idx, body) in self.world.bodies.iter().enumerate() {
            let id = BodyId::from_raw(idx as i32);
            if !body.alive || id == cast_filter.ignore_body || body.shape.is_sensor {
                continue;
            }
            if !Filter::should_collide(cast_filter.filter, body.shape.filter) {
                continue;
            }
            if !body.shape.fat_aabb.overlaps(sweep_aabb) {
                continue;
            }
            if let Some((fraction, point, normal)) = shape_cast_against_shape(
                &body.shape.geometry,
                body.transform,
                origin,
                proxy,
                translation,
                best_fraction,
            ) {
                let overlapped = fraction <= 0.0;
                if (overlapped || normal.dot(cast_filter.up) >= cast_filter.min_up_dot)
                    && fraction < best_fraction
                {
                    best_fraction = fraction;
                    best = Some(WheelCastHit {
                        body_id: id,
                        point,
                        normal,
                        fraction,
                        friction: body.shape.material.friction,
                        overlapped,
                        suspension_length: 0.0,
                    });
                }
            }
        }
        best
    }
}

/// Wheel collision tester shape (ported from Jolt's `VehicleCollisionTester` hierarchy).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VehicleCollisionTester {
    /// Ray cast along the suspension axis (`VehicleCollisionTesterRay`).
    Ray {
        /// World-space up direction used to reject vertical walls.
        up: Vec3,
        /// Cosine of the maximum accepted ground slope angle (default `cos(80 deg)`).
        cos_max_slope_angle: f32,
    },
    /// Sphere cast along the suspension axis (`VehicleCollisionTesterCastSphere`).
    Sphere {
        /// Cast sphere radius (m).
        radius: f32,
        /// World-space up direction used to reject vertical walls.
        up: Vec3,
        /// Cosine of the maximum accepted ground slope angle (default `cos(80 deg)`).
        cos_max_slope_angle: f32,
    },
    /// Rounded cylinder/disc cast matching the wheel's radius and width
    /// (`VehicleCollisionTesterCastCylinder` with Box3D's rounded ring proxy and overlap ray fallback).
    Cylinder {
        /// Fraction of `min(half_width, radius)` used as rounding radius (`[0, 1]`).
        convex_radius_fraction: f32,
        /// World-space up direction used to reject vertical walls.
        up: Vec3,
        /// Cosine of the maximum accepted ground slope angle (default `cos(85 deg)`).
        cos_max_slope_angle: f32,
    },
}

impl Default for VehicleCollisionTester {
    fn default() -> Self {
        // cos(85 deg) ~= 0.08715574
        Self::Cylinder {
            convex_radius_fraction: 1.0,
            up: Vec3::Y,
            cos_max_slope_angle: 0.087_155_74,
        }
    }
}

impl VehicleCollisionTester {
    /// Construct a ray collision tester with `max_slope_angle` in radians via `DetMath`.
    #[must_use]
    pub fn ray(up: Vec3, max_slope_angle: f32, math: &dyn DetMath) -> Self {
        Self::Ray {
            up: up.normalize(),
            cos_max_slope_angle: DetMath::cos(math, max_slope_angle),
        }
    }

    /// Construct a sphere-cast collision tester with `max_slope_angle` in radians via `DetMath`.
    #[must_use]
    pub fn sphere(radius: f32, up: Vec3, max_slope_angle: f32, math: &dyn DetMath) -> Self {
        Self::Sphere {
            radius,
            up: up.normalize(),
            cos_max_slope_angle: DetMath::cos(math, max_slope_angle),
        }
    }

    /// Construct a cylinder/disc collision tester with `max_slope_angle` in radians via `DetMath`.
    #[must_use]
    pub fn cylinder(convex_radius_fraction: f32, up: Vec3, max_slope_angle: f32, math: &dyn DetMath) -> Self {
        Self::Cylinder {
            convex_radius_fraction: det_clamp(convex_radius_fraction, 0.0, 1.0),
            up: up.normalize(),
            cos_max_slope_angle: DetMath::cos(math, max_slope_angle),
        }
    }

    /// Execute the wheel collision test against `query`.
    #[must_use]
    pub fn collide(
        &self,
        query: &dyn WheelCastQuery,
        spec: &WheelCastSpec,
        math: &dyn DetMath,
    ) -> Option<WheelCastHit> {
        match *self {
            Self::Ray {
                up,
                cos_max_slope_angle,
            } => {
                let ray_length = spec.max_suspension_length + spec.radius;
                let mut hit = query.cast_ray_closest(
                    spec.origin,
                    spec.direction.scale(ray_length),
                    WheelCastFilter {
                        filter: spec.filter,
                        ignore_body: spec.ignore_body,
                        up,
                        min_up_dot: cos_max_slope_angle,
                    },
                )?;
                hit.suspension_length = det_clamp(
                    ray_length * hit.fraction - spec.radius,
                    0.0,
                    spec.max_suspension_length,
                );
                Some(hit)
            }
            Self::Sphere {
                radius,
                up,
                cos_max_slope_angle,
            } => {
                let r = det_max(radius, 1.0e-3);
                let lift = 0.5 * spec.radius;
                let cast_origin = mul_sub(spec.origin, lift, spec.direction);
                let cast_length = lift + spec.max_suspension_length + spec.radius - r;
                if cast_length <= 0.0 {
                    return None;
                }
                let center = [Vec3::ZERO];
                let proxy = ShapeProxy::new(&center, r);
                let cast_filter = WheelCastFilter {
                    filter: spec.filter,
                    ignore_body: spec.ignore_body,
                    up,
                    min_up_dot: cos_max_slope_angle,
                };
                let hit = query.cast_shape_closest(
                    cast_origin,
                    &proxy,
                    spec.direction.scale(cast_length),
                    cast_filter,
                );
                if let Some(mut h) = hit
                    && !h.overlapped
                {
                    let travel = cast_length * h.fraction - lift + r - spec.radius;
                    h.suspension_length = det_clamp(travel, 0.0, spec.max_suspension_length);
                    return Some(h);
                }
                // Fallback ray if sphere started inside ground.
                let ray_origin = mul_sub(spec.origin, lift + spec.radius, spec.direction);
                let ray_len = lift + spec.max_suspension_length + 2.0 * spec.radius;
                let mut rh =
                    query.cast_ray_closest(ray_origin, spec.direction.scale(ray_len), cast_filter)?;
                rh.overlapped = hit.is_some_and(|h| h.overlapped);
                let travel = ray_len * rh.fraction - (lift + spec.radius) - spec.radius;
                rh.suspension_length = det_clamp(travel, 0.0, spec.max_suspension_length);
                Some(rh)
            }
            Self::Cylinder {
                convex_radius_fraction,
                up,
                cos_max_slope_angle,
            } => {
                // Build a 12-gon rounded wheel ring in the wheel plane (Box3D `CastWheel` + Jolt
                // cylinder cast). Using a small lift above the mount lets a fully compressed wheel
                // still start outside the ground, and reaching 5 cm past full extension catches
                // landing wheels one step early for the speculative spring.
                let wheel_up = -spec.direction;
                let rounding = det_clamp(
                    det_min(spec.half_width, spec.radius) * convex_radius_fraction,
                    1.0e-3,
                    spec.radius * 0.99,
                );
                let ring_radius = det_max(spec.radius - rounding, 0.0);
                let points = build_wheel_ring_points(wheel_up, spec.forward, ring_radius, math);
                let axle_offset = det_max(spec.half_width - rounding, 0.0);
                let mut cylinder_points = [Vec3::ZERO; 2 * WHEEL_RING_COUNT];
                for (i, &point) in points.iter().enumerate() {
                    cylinder_points[i] = mul_add(point, axle_offset, spec.axle);
                    cylinder_points[i + WHEEL_RING_COUNT] = mul_sub(point, axle_offset, spec.axle);
                }
                let proxy_points = if axle_offset == 0.0 {
                    points.as_slice()
                } else {
                    cylinder_points.as_slice()
                };
                let proxy = ShapeProxy::new(proxy_points, rounding);

                let lift = 0.5 * spec.radius;
                let reach = lift + spec.max_suspension_length + 0.05;
                let cast_origin = mul_sub(spec.origin, lift, spec.direction);

                let raw_hit = query.cast_shape_closest(
                    cast_origin,
                    &proxy,
                    spec.direction.scale(reach),
                    WheelCastFilter {
                        filter: spec.filter,
                        ignore_body: spec.ignore_body,
                        up,
                        min_up_dot: -1.0, // Keep closest hit first so steep walls don't silently get skipped.
                    },
                );

                let mut overlapped = false;
                if let Some(mut h) = raw_hit {
                    overlapped = h.overlapped;
                    if !overlapped {
                        // Rebuild the round-wheel normal in the wheel plane while preserving sideways lean
                        // (Box3D `CastWheel`, removing 12-gon facet snapping on curbs and edges).
                        if axle_offset == 0.0 {
                            let hub = mul_add(cast_origin, h.fraction * reach, spec.direction);
                            let mut to_hub = hub - h.point;
                            to_hub = mul_sub(to_hub, to_hub.dot(spec.axle), spec.axle);
                            let (dist, in_plane) = to_hub.length_and_normalize();
                            let lean = h.normal.dot(spec.axle);
                            let upright = sqrt(det_max(0.0, 1.0 - lean * lean));
                            if dist > 0.5 * spec.radius {
                                h.normal = Vec3::blend2(upright, in_plane, lean, spec.axle);
                            }
                            let contact_radius = (spec.radius - spec.half_width) * upright + spec.half_width;
                            h.point = mul_sub(hub, contact_radius, h.normal);
                        }

                        if h.normal.dot(up) >= cos_max_slope_angle {
                            let travel = h.fraction * reach - lift;
                            h.suspension_length = det_clamp(travel, 0.0, spec.max_suspension_length);
                            return Some(h);
                        }
                    }
                }

                // Fallback ray from above the mount if the disc began overlapped or brushed a steep wall.
                if raw_hit.is_some() {
                    let ray_origin = mul_sub(spec.origin, lift + spec.radius, spec.direction);
                    let ray_len = reach + 2.0 * spec.radius;
                    let mut rh = query.cast_ray_closest(
                        ray_origin,
                        spec.direction.scale(ray_len),
                        WheelCastFilter {
                            filter: spec.filter,
                            ignore_body: spec.ignore_body,
                            up,
                            min_up_dot: cos_max_slope_angle,
                        },
                    )?;
                    rh.overlapped = overlapped;
                    let travel = ray_len * rh.fraction - (lift + spec.radius) - spec.radius;
                    rh.suspension_length = det_clamp(travel, 0.0, spec.max_suspension_length);
                    return Some(rh);
                }
                None
            }
        }
    }

    /// Extrapolate contact point and suspension length onto the previous contact plane when skipping
    /// a full cast (ported from Jolt's `PredictContactProperties`).
    pub fn predict_contact_properties(
        &self,
        spec: &WheelCastSpec,
        contact_point: &mut Vec3,
        contact_normal: Vec3,
        suspension_length: &mut f32,
    ) {
        let d_dot_n = spec.direction.dot(contact_normal);
        if d_dot_n >= -1.0e-6 {
            *suspension_length = spec.max_suspension_length;
            return;
        }
        match *self {
            Self::Ray { .. } => {
                let t = (*contact_point - spec.origin).dot(contact_normal) / d_dot_n;
                *contact_point = mul_add(spec.origin, t, spec.direction);
                *suspension_length = det_clamp(
                    (*contact_point - spec.origin).dot(spec.direction) - spec.radius,
                    0.0,
                    spec.max_suspension_length,
                );
            }
            Self::Sphere { radius, .. } => {
                let oc_dot_n = (*contact_point - spec.origin).dot(contact_normal);
                let fraction = (radius + oc_dot_n) / d_dot_n;
                *contact_point = mul_sub(
                    mul_add(spec.origin, fraction, spec.direction),
                    radius,
                    contact_normal,
                );
                *suspension_length =
                    det_clamp(fraction + radius - spec.radius, 0.0, spec.max_suspension_length);
            }
            Self::Cylinder {
                convex_radius_fraction,
                ..
            } => {
                let lean = contact_normal.dot(spec.axle);
                let upright = sqrt(det_max(0.0, 1.0 - lean * lean));
                let rounding = det_clamp(
                    det_min(spec.half_width, spec.radius) * convex_radius_fraction,
                    1.0e-3,
                    spec.radius * 0.99,
                );
                let axle_offset = det_max(spec.half_width - rounding, 0.0);
                // Project the disc, axle segment and rounding sphere onto the contact normal.
                let contact_radius = (spec.radius - rounding) * upright + axle_offset * lean.abs() + rounding;
                let oc_dot_n = (*contact_point - spec.origin).dot(contact_normal);
                let fraction = (contact_radius + oc_dot_n) / d_dot_n;
                *contact_point = mul_sub(
                    mul_add(spec.origin, fraction, spec.direction),
                    contact_radius,
                    contact_normal,
                );
                *suspension_length = det_clamp(fraction, 0.0, spec.max_suspension_length);
            }
        }
    }

    /// Save to `DetWriter`.
    pub fn save(&self, w: &mut DetWriter) {
        match *self {
            Self::Ray {
                up,
                cos_max_slope_angle,
            } => {
                w.u8(0);
                up.save(w);
                w.f32(cos_max_slope_angle);
            }
            Self::Sphere {
                radius,
                up,
                cos_max_slope_angle,
            } => {
                w.u8(1);
                w.f32(radius);
                up.save(w);
                w.f32(cos_max_slope_angle);
            }
            Self::Cylinder {
                convex_radius_fraction,
                up,
                cos_max_slope_angle,
            } => {
                w.u8(2);
                w.f32(convex_radius_fraction);
                up.save(w);
                w.f32(cos_max_slope_angle);
            }
        }
    }

    /// Restore from `DetReader`.
    pub fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(match r.u8()? {
            0 => Self::Ray {
                up: Vec3::load(r)?,
                cos_max_slope_angle: r.f32()?,
            },
            1 => Self::Sphere {
                radius: r.f32()?,
                up: Vec3::load(r)?,
                cos_max_slope_angle: r.f32()?,
            },
            2 => Self::Cylinder {
                convex_radius_fraction: r.f32()?,
                up: Vec3::load(r)?,
                cos_max_slope_angle: r.f32()?,
            },
            t => return Err(DetStateError::bad_value(format_args!("collision tester tag {t}"))),
        })
    }
}

impl StateHash for VehicleCollisionTester {
    fn hash_into(&self, m: &mut Mix) {
        match *self {
            Self::Ray {
                up,
                cos_max_slope_angle,
            } => {
                m.u64(0);
                up.hash_into(m);
                m.f32(cos_max_slope_angle);
            }
            Self::Sphere {
                radius,
                up,
                cos_max_slope_angle,
            } => {
                m.u64(1);
                m.f32(radius);
                up.hash_into(m);
                m.f32(cos_max_slope_angle);
            }
            Self::Cylinder {
                convex_radius_fraction,
                up,
                cos_max_slope_angle,
            } => {
                m.u64(2);
                m.f32(convex_radius_fraction);
                up.hash_into(m);
                m.f32(cos_max_slope_angle);
            }
        }
    }
}

/// Build the 12-point ring in the wheel plane (Box3D `CastWheel`) using `DetMath::sin_cos`.
#[must_use]
pub fn build_wheel_ring_points(
    up: Vec3,
    forward: Vec3,
    ring_radius: f32,
    math: &dyn DetMath,
) -> [Vec3; WHEEL_RING_COUNT] {
    let delta_angle = 2.0 * PI / (WHEEL_RING_COUNT as f32);
    let (sine, cosine) = DetMath::sin_cos(math, delta_angle);
    let mut radial = Vec2::new(ring_radius, 0.0);
    let mut points = [Vec3::ZERO; WHEEL_RING_COUNT];
    for slot in &mut points {
        *slot = Vec3::blend2(radial.x, up, radial.y, forward);
        radial = Vec2::new(
            cosine * radial.x - sine * radial.y,
            sine * radial.x + cosine * radial.y,
        );
    }
    points
}

// ---------------------------------------------------------------------------------------------------
// Ray casts and shape casts against `Shape`: exact primitives for Sphere, Capsule, Hull and HalfSpace;
// triangle sources (Mesh, HeightField) per overlapped triangle; Compound per overlapped child.
// ---------------------------------------------------------------------------------------------------

fn ray_cast_shape(
    shape: &Shape,
    xf: Transform,
    world_origin: Vec3,
    world_translation: Vec3,
    max_fraction: f32,
) -> Option<(f32, Vec3)> {
    let local_origin = xf.q.inv_rotate(world_origin - xf.p);
    let local_dir = xf.q.inv_rotate(world_translation);
    let (fraction, local_normal) = match shape {
        Shape::Sphere(s) => ray_cast_sphere(s, local_origin, local_dir, max_fraction)?,
        Shape::Capsule(c) => ray_cast_capsule(c, local_origin, local_dir, max_fraction)?,
        Shape::Hull(h) => ray_cast_hull(h, local_origin, local_dir, max_fraction)?,
        Shape::HalfSpace(p) => ray_cast_half_space(p, local_origin, local_dir, max_fraction)?,
        Shape::Mesh(_) | Shape::HeightField(_) | Shape::Compound(_) => {
            return ray_cast_query_shape(shape, xf, world_origin, world_translation, max_fraction);
        }
    };
    Some((fraction, xf.q.rotate(local_normal)))
}

fn ray_cast_half_space(plane: &Plane, origin: Vec3, dir: Vec3, max_fraction: f32) -> Option<(f32, Vec3)> {
    let dist = plane.normal.dot(origin) - plane.offset;
    if dist <= 0.0 {
        return Some((0.0, plane.normal));
    }
    let denom = plane.normal.dot(dir);
    if denom >= -1.0e-7 {
        return None;
    }
    let t = -dist / denom;
    if t >= 0.0 && t <= max_fraction {
        Some((t, plane.normal))
    } else {
        None
    }
}

fn ray_cast_sphere(sphere: &Sphere, origin: Vec3, dir: Vec3, max_fraction: f32) -> Option<(f32, Vec3)> {
    let m = origin - sphere.center;
    let c = m.dot(m) - sphere.radius * sphere.radius;
    if c <= 0.0 {
        let n = m.normalize();
        return Some((0.0, if n.length_squared() > 0.0 { n } else { Vec3::Y }));
    }
    let a = dir.dot(dir);
    if a <= TINY_SQ {
        return None;
    }
    let b = m.dot(dir);
    if b >= 0.0 {
        return None;
    }
    let discr = b * b - a * c;
    if discr < 0.0 {
        return None;
    }
    let t = (-b - sqrt(discr)) / a;
    if t < 0.0 || t > max_fraction {
        return None;
    }
    let hit = mul_add(origin, t, dir);
    Some((t, (hit - sphere.center).normalize()))
}

fn ray_cast_capsule(capsule: &Capsule, origin: Vec3, dir: Vec3, max_fraction: f32) -> Option<(f32, Vec3)> {
    let d = capsule.center2 - capsule.center1;
    let dd = d.dot(d);
    if dd <= TINY_SQ {
        return ray_cast_sphere(
            &Sphere {
                center: capsule.center1,
                radius: capsule.radius,
            },
            origin,
            dir,
            max_fraction,
        );
    }
    // Check overlap at start.
    let m = origin - capsule.center1;
    let proj_start = det_clamp(m.dot(d) / dd, 0.0, 1.0);
    let closest_start = mul_add(capsule.center1, proj_start, d);
    let diff_start = origin - closest_start;
    if diff_start.length_squared() <= capsule.radius * capsule.radius {
        let n = diff_start.normalize();
        return Some((0.0, if n.length_squared() > 0.0 { n } else { Vec3::Y }));
    }

    // Ray against infinite cylinder, then clamp to segment endpoints plus hemispherical caps.
    let mut best_t = max_fraction + 1.0;
    let mut best_n = Vec3::Y;

    let md = m.dot(d);
    let nd = dir.dot(d);
    let a = dd * dir.dot(dir) - nd * nd;
    let k = m.dot(m) - capsule.radius * capsule.radius;
    let c = dd * k - md * md;
    let b = dd * m.dot(dir) - nd * md;
    if a > TINY_SQ {
        let discr = b * b - a * c;
        if discr >= 0.0 {
            let t = (-b - sqrt(discr)) / a;
            if t >= 0.0 && t <= max_fraction {
                let s = md + t * nd;
                if s >= 0.0 && s <= dd {
                    let hit = mul_add(origin, t, dir);
                    let axis_pt = mul_add(capsule.center1, s / dd, d);
                    best_t = t;
                    best_n = (hit - axis_pt).normalize();
                }
            }
        }
    }

    for cap_center in [capsule.center1, capsule.center2] {
        if let Some((t, n)) = ray_cast_sphere(
            &Sphere {
                center: cap_center,
                radius: capsule.radius,
            },
            origin,
            dir,
            det_min(max_fraction, best_t),
        ) && t < best_t
        {
            best_t = t;
            best_n = n;
        }
    }

    if best_t <= max_fraction {
        Some((best_t, best_n))
    } else {
        None
    }
}

/// Slab-clipping ray cast against a convex half-space hull (`dot(plane.normal, p) <= plane.offset`).
fn ray_cast_hull(hull: &Hull, origin: Vec3, dir: Vec3, max_fraction: f32) -> Option<(f32, Vec3)> {
    let mut t_min = 0.0f32;
    let mut t_max = max_fraction;
    let mut hit_normal: Option<Vec3> = None;

    for plane in &hull.planes {
        let num = plane.offset - plane.normal.dot(origin);
        let denom = plane.normal.dot(dir);
        if denom == 0.0 {
            if num < 0.0 {
                return None;
            }
        } else {
            let t = num / denom;
            if denom < 0.0 {
                // Entering half-space.
                if t > t_min {
                    t_min = t;
                    hit_normal = Some(plane.normal);
                }
            } else if t < t_max {
                // Exiting half-space.
                t_max = t;
            }
            if t_min > t_max {
                return None;
            }
        }
    }

    if let Some(n) = hit_normal {
        Some((t_min, n))
    } else {
        // Ray origin started inside the hull; report fraction 0 with shallowest outward plane normal.
        let mut best_dist = -FLT_MAX;
        let mut best_normal = Vec3::Y;
        for plane in &hull.planes {
            let d = plane.normal.dot(origin) - plane.offset;
            if d > best_dist {
                best_dist = d;
                best_normal = plane.normal;
            }
        }
        Some((0.0, best_normal))
    }
}

fn shape_cast_against_shape(
    shape: &Shape,
    xf: Transform,
    world_origin: Vec3,
    world_proxy: &ShapeProxy<'_>,
    world_translation: Vec3,
    max_fraction: f32,
) -> Option<(f32, Vec3, Vec3)> {
    match shape {
        Shape::HalfSpace(plane) => {
            let world_normal = xf.q.rotate(plane.normal);
            let world_offset = world_normal.dot(xf.p) + plane.offset;
            // Lowest support point of `world_proxy` along `-world_normal`.
            let mut min_support = FLT_MAX;
            let mut min_point = world_origin;
            for &p in world_proxy.points {
                let wp = world_origin + p;
                let d = wp.dot(world_normal);
                if d < min_support {
                    min_support = d;
                    min_point = wp;
                }
            }
            let dist = min_support - world_proxy.radius - world_offset;
            if dist <= 0.0 {
                let contact = mul_sub(min_point, world_proxy.radius, world_normal);
                return Some((0.0, contact, world_normal));
            }
            let denom = world_normal.dot(world_translation);
            if denom >= -1.0e-7 {
                return None;
            }
            let t = -dist / denom;
            if t < 0.0 || t > max_fraction {
                return None;
            }
            let hit_center = mul_add(min_point, t, world_translation);
            let contact = mul_sub(hit_center, world_proxy.radius, world_normal);
            Some((t, contact, world_normal))
        }
        Shape::Sphere(s) => {
            let pts = [s.center];
            let proxy_a = ShapeProxy::new(&pts, s.radius);
            run_shape_cast(
                xf,
                proxy_a,
                world_origin,
                world_proxy,
                world_translation,
                max_fraction,
            )
        }
        Shape::Capsule(c) => {
            let pts = [c.center1, c.center2];
            let proxy_a = ShapeProxy::new(&pts, c.radius);
            run_shape_cast(
                xf,
                proxy_a,
                world_origin,
                world_proxy,
                world_translation,
                max_fraction,
            )
        }
        Shape::Hull(h) => {
            let proxy_a = ShapeProxy::new(&h.points, 0.0);
            run_shape_cast(
                xf,
                proxy_a,
                world_origin,
                world_proxy,
                world_translation,
                max_fraction,
            )
        }
        Shape::Mesh(mesh) => shape_cast_triangles(
            mesh,
            xf,
            world_origin,
            world_proxy,
            world_translation,
            max_fraction,
        ),
        Shape::HeightField(hf) => {
            shape_cast_triangles(hf, xf, world_origin, world_proxy, world_translation, max_fraction)
        }
        Shape::Compound(compound) => {
            // Children whose bounds meet the sweep, in ascending index order; the nearest hit wins and
            // the earlier child keeps a tie.
            let local_sweep = transform_aabb(
                invert_transform(xf),
                proxy_sweep_aabb(world_origin, world_proxy, world_translation, max_fraction),
            );
            let mut best: Option<(f32, Vec3, Vec3)> = None;
            let mut best_fraction = max_fraction;
            for child_idx in compound.overlapping_children(local_sweep) {
                let Some(child) = compound.child(child_idx) else {
                    continue;
                };
                if let Some(hit) = shape_cast_against_shape(
                    &child.shape,
                    mul_transforms(xf, child.transform),
                    world_origin,
                    world_proxy,
                    world_translation,
                    best_fraction,
                ) && (best.is_none() || hit.0 < best_fraction)
                {
                    best_fraction = hit.0;
                    best = Some(hit);
                }
            }
            best
        }
    }
}

/// The nearest ray hit on a triangle source or compound, through the shared world query
/// (`query::unified`): triangles are one-sided, compound children are tested in index order.
fn ray_cast_query_shape(
    shape: &Shape,
    xf: Transform,
    world_origin: Vec3,
    world_translation: Vec3,
    max_fraction: f32,
) -> Option<(f32, Vec3)> {
    let mut hits = Vec::new();
    crate::query::unified::ray_cast_shape(
        shape,
        xf,
        RayInput {
            origin: world_origin,
            translation: world_translation,
            max_fraction,
        },
        HitSource::Body,
        0,
        &mut hits,
    );
    // `min_by` keeps the first of equal fractions, so ties go to the earlier triangle or child.
    hits.iter()
        .filter(|h| h.fraction <= max_fraction)
        .min_by(|a, b| a.fraction.total_cmp(&b.fraction))
        .map(|h| (h.fraction, h.normal))
}

/// The world AABB swept by `world_proxy` (points relative to `world_origin`) over
/// `world_translation * max_fraction`.
fn proxy_sweep_aabb(
    world_origin: Vec3,
    world_proxy: &ShapeProxy<'_>,
    world_translation: Vec3,
    max_fraction: f32,
) -> Aabb {
    let mut lower = Vec3::new(FLT_MAX, FLT_MAX, FLT_MAX);
    let mut upper = Vec3::new(-FLT_MAX, -FLT_MAX, -FLT_MAX);
    for &p in world_proxy.points {
        lower = lower.min(p);
        upper = upper.max(p);
    }
    let r = Vec3::new(world_proxy.radius, world_proxy.radius, world_proxy.radius);
    let start_lower = world_origin + lower - r;
    let start_upper = world_origin + upper + r;
    let delta = world_translation.scale(max_fraction);
    Aabb {
        lower: start_lower.min(start_lower + delta),
        upper: start_upper.max(start_upper + delta),
    }
}

/// Shape cast against every triangle of `source` that the sweep's bound overlaps, in the source's
/// pinned order; the nearest hit wins and the earlier triangle keeps a tie.
fn shape_cast_triangles(
    source: &dyn TriangleSource,
    xf: Transform,
    world_origin: Vec3,
    world_proxy: &ShapeProxy<'_>,
    world_translation: Vec3,
    max_fraction: f32,
) -> Option<(f32, Vec3, Vec3)> {
    let local_sweep = transform_aabb(
        invert_transform(xf),
        proxy_sweep_aabb(world_origin, world_proxy, world_translation, max_fraction),
    );
    let mut best: Option<(f32, Vec3, Vec3)> = None;
    let mut best_fraction = max_fraction;
    source.visit_overlaps(local_sweep, &mut |tri| {
        let proxy_a = ShapeProxy::new(&tri.vertices, 0.0);
        if let Some(hit) = run_shape_cast(
            xf,
            proxy_a,
            world_origin,
            world_proxy,
            world_translation,
            best_fraction,
        ) && (best.is_none() || hit.0 < best_fraction)
        {
            best_fraction = hit.0;
            best = Some(hit);
        }
        true
    });
    best
}

fn run_shape_cast(
    xf_a: Transform,
    proxy_a: ShapeProxy<'_>,
    world_origin_b: Vec3,
    world_proxy_b: &ShapeProxy<'_>,
    world_translation_b: Vec3,
    max_fraction: f32,
) -> Option<(f32, Vec3, Vec3)> {
    // Express moving proxy B in body A's local frame (world_proxy_b points are already in world axes
    // relative to world_origin_b, so `transform` maps B's world-aligned frame into A's local frame).
    let local_p = xf_a.q.inv_rotate(world_origin_b - xf_a.p);
    let local_q = xf_a.q.conjugate();
    let local_translation = xf_a.q.inv_rotate(world_translation_b);
    let input = ShapeCastPairInput {
        proxy_a,
        proxy_b: *world_proxy_b,
        transform: Transform::new(local_p, local_q),
        translation_b: local_translation,
        max_fraction,
        can_encroach: false,
    };
    let out = shape_cast(&input);
    if !out.hit {
        return None;
    }
    let world_point = xf_a.apply(out.point);
    let world_normal = xf_a.q.rotate(out.normal);
    Some((out.fraction, world_point, world_normal))
}
