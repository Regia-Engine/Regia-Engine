// SPDX-License-Identifier: MPL-2.0
//! Deterministic 2D spatial queries on `z = 0` backed by `regia_phys_core::query::unified`
//! (ADR-15739): raycasts, shape casts, point/AABB/shape overlaps, and closest point.

use std::collections::BTreeSet;

use regia_core::math::Vec2;
use regia_ecs::prelude::Entity;
use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::linalg::{
    Quaternion as CoreQuat, Transform as CoreTransform, Vec3 as CoreVec3, sqrt as core_sqrt,
};
use regia_phys_core::query::unified::{
    BodyTypeMask, BruteForceBodyBackend, ClosestPointInput, EmptyStaticBackend, OverlapQuery,
    QueryFilter as CoreQueryFilter, QueryHit, RayInput, ShapeCastInput, UnifiedQueryWorld,
};
use regia_phys_core::{BodyId, Shape};

use super::shapes::{ColliderShape2d, build_query_shape};
use super::world::{LAYER_SENSOR, LAYER_SOLID, PhysicsWorld2d};

/// Maximum finite raycast or shape-cast range when a caller supplies `f32::INFINITY`.
const MAX_FINITE_QUERY_RANGE: f32 = 1.0e6;

/// Filter controlling which 2D colliders a spatial query sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryFilter2d {
    /// Include static colliders (including free colliders and tilemap chunks).
    pub include_static: bool,
    /// Include kinematic rigid bodies.
    pub include_kinematic: bool,
    /// Include dynamic rigid bodies.
    pub include_dynamic: bool,
    /// When `true`, sensor colliders are ignored.
    pub exclude_sensors: bool,
    /// Optional entity whose colliders (and tilemap chunks) are ignored by the query.
    pub exclude_entity: Option<Entity>,
}

impl Default for QueryFilter2d {
    fn default() -> Self {
        Self {
            include_static: true,
            include_kinematic: true,
            include_dynamic: true,
            exclude_sensors: false,
            exclude_entity: None,
        }
    }
}

/// A 2D raycast hit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RaycastHit2d {
    /// The entity owning the hit collider.
    pub entity: Entity,
    /// World hit point in XY.
    pub point: Vec2,
    /// Outward surface normal at the hit in XY (zero when the ray starts inside a solid).
    pub normal: Vec2,
    /// Distance along the normalised ray.
    pub distance: f32,
}

/// A 2D swept shape-cast hit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeCastHit2d {
    /// The entity owning the hit collider.
    pub entity: Entity,
    /// Time of impact along `velocity` (in `[0, max_toi]`).
    pub toi: f32,
    /// World contact point in XY.
    pub point: Vec2,
    /// Outward surface normal on the hit collider in XY.
    pub normal: Vec2,
    /// True when the query shape already overlapped the collider at `toi == 0`.
    pub started_overlapping: bool,
}

/// Closest point on a 2D collider to a query point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClosestPoint2d {
    /// The entity owning the collider.
    pub entity: Entity,
    /// Closest point on the collider in XY.
    pub point: Vec2,
    /// Euclidean distance from the query point to `point` (`0.0` if inside).
    pub distance: f32,
}

#[inline]
fn core_z_quat(angle: f32) -> CoreQuat {
    let a = if angle.is_finite() { angle } else { 0.0 };
    let (s, c) = regia_core::math::det_sin_cos(a * 0.5);
    CoreQuat::new(CoreVec3::new(0.0, 0.0, s), c)
}

#[inline]
fn normalize_2d_det(v: Vec2) -> Option<Vec2> {
    if !v.is_finite() {
        return None;
    }
    let len_sq = v.x * v.x + v.y * v.y;
    if !(len_sq.is_finite() && len_sq > 1.0e-12) {
        return None;
    }
    let inv = 1.0 / core_sqrt(len_sq);
    Some(Vec2::new(v.x * inv, v.y * inv))
}

#[inline]
fn drop_z_normal(n: CoreVec3) -> Vec2 {
    let len_sq = n.x * n.x + n.y * n.y;
    if len_sq > 1.0e-12 {
        let inv = 1.0 / core_sqrt(len_sq);
        Vec2::new(n.x * inv, n.y * inv)
    } else {
        Vec2::ZERO
    }
}

fn core_filter(filter: QueryFilter2d) -> CoreQueryFilter {
    let mask = BodyTypeMask {
        static_bodies: filter.include_static,
        dynamic_bodies: filter.include_dynamic,
        kinematic_bodies: filter.include_kinematic,
    };
    let layer_mask = if filter.exclude_sensors {
        LAYER_SOLID
    } else {
        LAYER_SOLID | LAYER_SENSOR
    };
    CoreQueryFilter {
        include_statics: false,
        include_bodies: true,
        body_types: mask,
        layer_mask,
        exclude_static: None,
        exclude_body: None,
        custom: None,
        geometry: regia_phys_core::body::QueryGeometry::Simple,
    }
}

/// Maps a core query hit back to `(collider_handle_raw, entity)` while enforcing `exclude_entity`.
fn resolve_hit_owner(
    world: &PhysicsWorld2d,
    hit: &QueryHit,
    exclude_entity: Option<Entity>,
) -> Option<((u32, u32), Entity)> {
    let body_id = BodyId::from_index(hit.stable_id as u32);
    let (handle_parts, entity) = world.owner_of_core_body(body_id)?;
    if exclude_entity == Some(entity) {
        return None;
    }
    Some((handle_parts, entity))
}

/// Returns all raycast hits in ascending distance order (breaking ties by collider handle).
pub(crate) fn raycast_all_in(
    world: &PhysicsWorld2d,
    origin: Vec2,
    direction: Vec2,
    max_distance: f32,
    filter: QueryFilter2d,
) -> Vec<RaycastHit2d> {
    if !origin.is_finite() || max_distance.is_nan() || max_distance < 0.0 {
        return Vec::new();
    }
    let Some(dir) = normalize_2d_det(direction) else {
        return Vec::new();
    };
    let range = if max_distance.is_finite() {
        det_min(max_distance, MAX_FINITE_QUERY_RANGE)
    } else {
        MAX_FINITE_QUERY_RANGE
    };
    if range == 0.0 {
        return point_overlaps_in(world, origin, filter)
            .into_iter()
            .map(|entity| RaycastHit2d {
                entity,
                point: origin,
                normal: Vec2::ZERO,
                distance: 0.0,
            })
            .collect();
    }
    let ray = RayInput {
        origin: CoreVec3::new(origin.x, origin.y, 0.0),
        translation: CoreVec3::new(dir.x * range, dir.y * range, 0.0),
        max_fraction: 1.0,
    };
    let cf = core_filter(filter);
    let backend = BruteForceBodyBackend::new(world.core_world()).with_layers(world.query_layer_masks());
    let uq = UnifiedQueryWorld::new(&EmptyStaticBackend, &backend);
    let hits = uq.ray_cast_all(ray, &cf, world.mode());

    let mut seen_entities: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut out = Vec::new();
    for hit in hits {
        let Some((handle_parts, entity)) = resolve_hit_owner(world, &hit, filter.exclude_entity) else {
            continue;
        };
        // Keep the closest hit per collider (compound/outline shapes can report multiple features).
        if !seen_entities.insert(handle_parts) {
            continue;
        }
        let distance = hit.fraction * range;
        out.push(RaycastHit2d {
            entity,
            point: Vec2::new(hit.point.x, hit.point.y),
            normal: drop_z_normal(hit.normal),
            distance,
        });
    }
    out
}

/// Closest raycast hit along `direction` up to `max_distance`.
pub(crate) fn raycast_in(
    world: &PhysicsWorld2d,
    origin: Vec2,
    direction: Vec2,
    max_distance: f32,
    filter: QueryFilter2d,
) -> Option<RaycastHit2d> {
    raycast_all_in(world, origin, direction, max_distance, filter)
        .into_iter()
        .next()
}

/// Returns all swept shape-cast hits in ascending `toi` order (breaking ties by collider handle).
pub(crate) fn shape_cast_all_in(
    world: &PhysicsWorld2d,
    shape: &ColliderShape2d,
    origin: Vec2,
    angle: f32,
    velocity: Vec2,
    max_toi: f32,
    filter: QueryFilter2d,
) -> Vec<ShapeCastHit2d> {
    if !origin.is_finite() || !angle.is_finite() || !velocity.is_finite() || max_toi.is_nan() || max_toi < 0.0
    {
        return Vec::new();
    }
    let Some(core_shape) = build_query_shape(shape, world.slab()) else {
        return Vec::new();
    };
    let clamped_toi = if max_toi.is_finite() {
        det_min(max_toi, MAX_FINITE_QUERY_RANGE)
    } else {
        MAX_FINITE_QUERY_RANGE
    };
    let xf = CoreTransform::new(CoreVec3::new(origin.x, origin.y, 0.0), core_z_quat(angle));
    let cast = ShapeCastInput {
        shape: &core_shape,
        transform: xf,
        translation: CoreVec3::new(velocity.x * clamped_toi, velocity.y * clamped_toi, 0.0),
        max_fraction: 1.0,
    };
    let cf = core_filter(filter);
    let backend = BruteForceBodyBackend::new(world.core_world()).with_layers(world.query_layer_masks());
    let uq = UnifiedQueryWorld::new(&EmptyStaticBackend, &backend);
    let hits = uq.shape_cast_all(&cast, &cf, world.mode());

    let mut seen: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut out = Vec::new();
    for hit in hits {
        let Some((handle_parts, entity)) = resolve_hit_owner(world, &hit, filter.exclude_entity) else {
            continue;
        };
        if !seen.insert(handle_parts) {
            continue;
        }
        out.push(ShapeCastHit2d {
            entity,
            toi: hit.fraction * clamped_toi,
            point: Vec2::new(hit.point.x, hit.point.y),
            normal: drop_z_normal(hit.normal),
            started_overlapping: hit.started_overlapping,
        });
    }
    out
}

/// Closest swept shape-cast hit.
pub(crate) fn shape_cast_in(
    world: &PhysicsWorld2d,
    shape: &ColliderShape2d,
    pose: (Vec2, f32),
    velocity: Vec2,
    max_toi: f32,
    filter: QueryFilter2d,
) -> Option<ShapeCastHit2d> {
    shape_cast_all_in(world, shape, pose.0, pose.1, velocity, max_toi, filter)
        .into_iter()
        .next()
}

/// Entities whose colliders contain `point`, ordered deterministically by collider handle.
pub(crate) fn point_overlaps_in(world: &PhysicsWorld2d, point: Vec2, filter: QueryFilter2d) -> Vec<Entity> {
    if !point.is_finite() {
        return Vec::new();
    }
    let query = ClosestPointInput {
        point: CoreVec3::new(point.x, point.y, 0.0),
        max_distance: 0.0,
    };
    let cf = core_filter(filter);
    let backend = BruteForceBodyBackend::new(world.core_world()).with_layers(world.query_layer_masks());
    let uq = UnifiedQueryWorld::new(&EmptyStaticBackend, &backend);
    let hits = uq.closest_point_all(query, &cf, world.mode());

    let mut ordered: Vec<((u32, u32), Entity)> = Vec::new();
    let mut seen: BTreeSet<(u32, u32)> = BTreeSet::new();
    for hit in hits {
        let Some((handle_parts, entity)) = resolve_hit_owner(world, &hit, filter.exclude_entity) else {
            continue;
        };
        if seen.insert(handle_parts) {
            ordered.push((handle_parts, entity));
        }
    }
    ordered.sort_by_key(|(parts, _)| *parts);
    ordered.into_iter().map(|(_, entity)| entity).collect()
}

/// Entities whose colliders overlap the axis-aligned box `[min, max]`, in collider-handle order.
pub(crate) fn aabb_overlaps_in(
    world: &PhysicsWorld2d,
    min: Vec2,
    max: Vec2,
    filter: QueryFilter2d,
) -> Vec<Entity> {
    if !(min.is_finite() && max.is_finite()) {
        return Vec::new();
    }
    let lo_x = det_min(min.x, max.x);
    let lo_y = det_min(min.y, max.y);
    let hi_x = det_max(min.x, max.x);
    let hi_y = det_max(min.y, max.y);
    let hx = det_max(0.5 * (hi_x - lo_x), 1.0e-4);
    let hy = det_max(0.5 * (hi_y - lo_y), 1.0e-4);
    let center = Vec2::new(0.5 * (lo_x + hi_x), 0.5 * (lo_y + hi_y));
    let Ok(box_shape) = Shape::planar_box(hx, hy, world.slab()) else {
        return Vec::new();
    };
    overlap_core_shape_in(world, &box_shape, center, 0.0, filter)
}

/// Entities whose colliders overlap `shape` placed at `(position, angle)`, in collider-handle order.
pub(crate) fn shape_overlaps_in(
    world: &PhysicsWorld2d,
    shape: &ColliderShape2d,
    position: Vec2,
    angle: f32,
    filter: QueryFilter2d,
) -> Vec<Entity> {
    if !position.is_finite() || !angle.is_finite() {
        return Vec::new();
    }
    let Some(core_shape) = build_query_shape(shape, world.slab()) else {
        return Vec::new();
    };
    overlap_core_shape_in(world, &core_shape, position, angle, filter)
}

fn overlap_core_shape_in(
    world: &PhysicsWorld2d,
    shape: &Shape,
    position: Vec2,
    angle: f32,
    filter: QueryFilter2d,
) -> Vec<Entity> {
    let query = OverlapQuery {
        shape,
        transform: CoreTransform::new(CoreVec3::new(position.x, position.y, 0.0), core_z_quat(angle)),
    };
    let cf = core_filter(filter);
    let backend = BruteForceBodyBackend::new(world.core_world()).with_layers(world.query_layer_masks());
    let uq = UnifiedQueryWorld::new(&EmptyStaticBackend, &backend);
    let hits = uq.overlap_all(&query, &cf, world.mode());

    let mut ordered: Vec<((u32, u32), Entity)> = Vec::new();
    let mut seen: BTreeSet<(u32, u32)> = BTreeSet::new();
    for hit in hits {
        let Some((handle_parts, entity)) = resolve_hit_owner(world, &hit, filter.exclude_entity) else {
            continue;
        };
        if seen.insert(handle_parts) {
            ordered.push((handle_parts, entity));
        }
    }
    ordered.sort_by_key(|(parts, _)| *parts);
    ordered.into_iter().map(|(_, entity)| entity).collect()
}

/// Closest point on any matching collider to `point`.
pub(crate) fn closest_point_in(
    world: &PhysicsWorld2d,
    point: Vec2,
    filter: QueryFilter2d,
) -> Option<ClosestPoint2d> {
    if !point.is_finite() {
        return None;
    }
    let query = ClosestPointInput {
        point: CoreVec3::new(point.x, point.y, 0.0),
        max_distance: f32::INFINITY,
    };
    let cf = core_filter(filter);
    let backend = BruteForceBodyBackend::new(world.core_world()).with_layers(world.query_layer_masks());
    let uq = UnifiedQueryWorld::new(&EmptyStaticBackend, &backend);
    let hits = uq.closest_point_all(query, &cf, world.mode());

    for hit in hits {
        let Some((_, entity)) = resolve_hit_owner(world, &hit, filter.exclude_entity) else {
            continue;
        };
        return Some(ClosestPoint2d {
            entity,
            point: Vec2::new(hit.point.x, hit.point.y),
            distance: hit.fraction,
        });
    }
    None
}
