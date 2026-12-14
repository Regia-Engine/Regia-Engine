// SPDX-License-Identifier: MPL-2.0
//! Rigid debris helpers over the Soft Step [`World`] (`ChunkCollide::Full`, ADR-14320).
//!
//! Rigid chunks are ordinary dynamic bodies in [`World`]: colliding, settling and sleeping are the
//! Soft Step solver's job (no second solver). This module provides:
//!
//! - [`query_static_overlap`] and [`resolve_spawn_overlap`]: exact narrowphase static-geometry
//!   overlap check and deterministic relocate-or-drop spawn rule so no chunk is created inside
//!   static geometry;
//! - [`max_static_penetration`]: exact narrowphase penetration measurement of a body against every
//!   live static body in [`World`];
//! - [`RigidDebrisConfig`], [`SpawnOverlapRule`] and [`should_use_bullet`].

use crate::body::{BodyType, Material};
use crate::contact::sim::{ContactBody, ContactShape, ContactSim, needs_flip};
use crate::float::det_max;
use crate::geom::shape::Shape;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Transform, Vec3};
use crate::state::{DetReader, DetStateError, DetWriter};
use crate::world::{BodyId, World};

use super::quantize::QuantizeGrid;

/// Fixed spawn-time rule when a candidate rigid chunk overlaps static geometry in [`World`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SpawnOverlapRule {
    /// Drop the chunk if any static body overlaps it past `overlap_slop`.
    Drop {
        /// Overlap depth (meters) tolerated without dropping (`0.0` rejects any overlap).
        overlap_slop: f32,
    },
    /// Iteratively push the candidate out along the deepest static contact normal, then re-check
    /// all static bodies. Drops the chunk if overlap remains after `max_iterations` or total push
    /// exceeds `max_push`.
    RelocateOrDrop {
        /// Maximum total push distance allowed (meters).
        max_push: f32,
        /// Maximum push-out iterations.
        max_iterations: u8,
        /// Extra clearance (meters) added beyond the penetration depth per push.
        clearance: f32,
    },
}

impl Default for SpawnOverlapRule {
    fn default() -> Self {
        Self::RelocateOrDrop {
            max_push: 2.0,
            max_iterations: 8,
            clearance: 0.002,
        }
    }
}

impl SpawnOverlapRule {
    pub(crate) fn save(&self, w: &mut DetWriter) {
        match *self {
            Self::Drop { overlap_slop } => {
                w.u32(0);
                w.f32(overlap_slop);
            }
            Self::RelocateOrDrop {
                max_push,
                max_iterations,
                clearance,
            } => {
                w.u32(1);
                w.f32(max_push);
                w.u8(max_iterations);
                w.f32(clearance);
            }
        }
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u32()? {
            0 => Ok(Self::Drop {
                overlap_slop: r.f32()?,
            }),
            1 => Ok(Self::RelocateOrDrop {
                max_push: r.f32()?,
                max_iterations: r.u8()?,
                clearance: r.f32()?,
            }),
            v => Err(DetStateError::bad_value(format_args!("SpawnOverlapRule tag {v}"))),
        }
    }
}

impl StateHash for SpawnOverlapRule {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::Drop { overlap_slop } => {
                mix.u64(0);
                mix.f32(overlap_slop);
            }
            Self::RelocateOrDrop {
                max_push,
                max_iterations,
                clearance,
            } => {
                mix.u64(1);
                mix.f32(max_push);
                mix.u64(u64::from(max_iterations));
                mix.f32(clearance);
            }
        }
    }
}

/// Configuration specific to the rigid tier (`ChunkCollide::Full`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RigidDebrisConfig {
    /// Spawn-time static overlap policy.
    pub spawn_overlap: SpawnOverlapRule,
    /// Optional post-step quantize-on-store grid. `None` keeps full Strict `f32` poses.
    pub quantize: Option<QuantizeGrid>,
    /// Linear damping applied to spawned rigid chunks (1/s).
    pub linear_damping: f32,
    /// Angular damping applied to spawned rigid chunks (1/s).
    pub angular_damping: f32,
    /// Sleep speed threshold (m/s) passed to [`crate::body::BodyDef::sleep_threshold`].
    pub sleep_threshold: f32,
    /// Chunks with minimum extent at most this value (meters) get the bullet (`continuous`) flag.
    pub bullet_max_extent: f32,
    /// Chunks spawned at or above this linear speed (m/s) get the bullet (`continuous`) flag.
    pub bullet_min_speed: f32,
}

impl Default for RigidDebrisConfig {
    fn default() -> Self {
        Self {
            spawn_overlap: SpawnOverlapRule::default(),
            quantize: None,
            linear_damping: 0.05,
            angular_damping: 0.05,
            sleep_threshold: 0.05,
            bullet_max_extent: 0.35,
            bullet_min_speed: 6.0,
        }
    }
}

impl RigidDebrisConfig {
    pub(crate) fn save(&self, w: &mut DetWriter) {
        self.spawn_overlap.save(w);
        match &self.quantize {
            None => w.bool(false),
            Some(grid) => {
                w.bool(true);
                grid.save(w);
            }
        }
        w.f32(self.linear_damping);
        w.f32(self.angular_damping);
        w.f32(self.sleep_threshold);
        w.f32(self.bullet_max_extent);
        w.f32(self.bullet_min_speed);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let spawn_overlap = SpawnOverlapRule::load(r)?;
        let quantize = if r.bool()? {
            Some(QuantizeGrid::load(r)?)
        } else {
            None
        };
        Ok(Self {
            spawn_overlap,
            quantize,
            linear_damping: r.f32()?,
            angular_damping: r.f32()?,
            sleep_threshold: r.f32()?,
            bullet_max_extent: r.f32()?,
            bullet_min_speed: r.f32()?,
        })
    }
}

impl StateHash for RigidDebrisConfig {
    fn hash_into(&self, mix: &mut Mix) {
        self.spawn_overlap.hash_into(mix);
        self.quantize.hash_into(mix);
        mix.f32(self.linear_damping);
        mix.f32(self.angular_damping);
        mix.f32(self.sleep_threshold);
        mix.f32(self.bullet_max_extent);
        mix.f32(self.bullet_min_speed);
    }
}

/// Deepest static overlap found by [`query_static_overlap`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StaticOverlap {
    /// Static body overlapped.
    pub static_body: BodyId,
    /// Positive penetration depth in meters (`-min_separation`).
    pub penetration: f32,
    /// Unit normal pointing out of the static body toward the candidate chunk.
    pub push_normal: Vec3,
}

/// Returns whether a rigid debris chunk should enable [`crate::body::BodyDef::continuous`] (the
/// bullet flag for small or fast chunks).
#[must_use]
pub fn should_use_bullet(shape: &Shape, linear_velocity: Vec3, cfg: &RigidDebrisConfig) -> bool {
    let (min_extent, _) = shape.extent(Vec3::ZERO);
    let speed_sq = linear_velocity.length_squared();
    let min_v = det_max(cfg.bullet_min_speed, 0.0);
    min_extent <= cfg.bullet_max_extent || speed_sq >= min_v * min_v
}

/// Query all live static bodies in `world` (in ascending [`BodyId`] order) for overlap with
/// `(shape, transform)`. Returns the deepest overlap whose penetration exceeds `overlap_slop`.
#[must_use]
pub fn query_static_overlap(
    world: &World,
    shape: &Shape,
    transform: Transform,
    overlap_slop: f32,
) -> Option<StaticOverlap> {
    let cand_aabb = shape.compute_aabb(transform);
    let (_, cand_ext) = shape.extent(Vec3::ZERO);
    let cand_body = ContactBody {
        transform,
        center: transform.p,
        local_center: Vec3::ZERO,
        max_extent: cand_ext,
        is_static: false,
        is_fast: false,
    };
    let cand_side = ContactShape {
        shape,
        material: Material::default(),
        enable_hit_events: false,
    };

    let mut worst: Option<StaticOverlap> = None;
    for sid in world.static_body_ids_sorted() {
        let static_aabb = world.aabb(sid);
        if !cand_aabb.overlaps(static_aabb) {
            continue;
        }
        let static_shape = world.shape(sid);
        let static_xf = world.transform(sid);
        let static_body = ContactBody {
            transform: static_xf,
            center: static_xf.p,
            local_center: Vec3::ZERO,
            max_extent: Vec3::ZERO,
            is_static: true,
            is_fast: false,
        };
        let static_side = ContactShape {
            shape: static_shape,
            material: Material::default(),
            enable_hit_events: false,
        };

        let flipped = needs_flip(static_shape, shape);
        let mut sim = ContactSim::new(true, false);
        if flipped {
            sim.update(cand_side, &cand_body, static_side, &static_body);
        } else {
            sim.update(static_side, &static_body, cand_side, &cand_body);
        }

        let mut min_sep = f32::INFINITY;
        for pt in sim.manifold.points() {
            if pt.separation < min_sep {
                min_sep = pt.separation;
            }
        }
        let pen = -min_sep;
        if pen > overlap_slop {
            let push_normal = if flipped {
                -sim.manifold.normal
            } else {
                sim.manifold.normal
            };
            let take = match worst {
                None => true,
                Some(prev) => pen > prev.penetration,
            };
            if take {
                worst = Some(StaticOverlap {
                    static_body: sid,
                    penetration: pen,
                    push_normal,
                });
            }
        }
    }
    worst
}

/// Apply `rule` to a candidate spawn pose against every static body in `world`.
///
/// Returns `Some(resolved_transform)` guaranteed to have no static overlap past the rule's
/// threshold, or `None` when the chunk must be dropped.
#[must_use]
pub fn resolve_spawn_overlap(
    world: &World,
    shape: &Shape,
    initial: Transform,
    rule: &SpawnOverlapRule,
) -> Option<Transform> {
    if !initial.p.is_finite() || !initial.q.v.is_finite() || !initial.q.s.is_finite() {
        return None;
    }
    let start = Transform::new(initial.p, initial.q.normalize());
    match *rule {
        SpawnOverlapRule::Drop { overlap_slop } => {
            let slop = det_max(overlap_slop, 0.0);
            if query_static_overlap(world, shape, start, slop).is_some() {
                None
            } else {
                Some(start)
            }
        }
        SpawnOverlapRule::RelocateOrDrop {
            max_push,
            max_iterations,
            clearance,
        } => {
            let limit = det_max(max_push, 0.0);
            let pad = det_max(clearance, 0.0);
            let mut xf = start;
            let mut resolved = false;
            for _ in 0..=max_iterations {
                let Some(hit) = query_static_overlap(world, shape, xf, 0.0) else {
                    resolved = true;
                    break;
                };
                let n = hit.push_normal.normalize();
                if n.length_squared() == 0.0 {
                    return None;
                }
                xf.p += n.scale(hit.penetration + pad);
                if (xf.p - start.p).length() > limit {
                    return None;
                }
            }
            if !resolved && query_static_overlap(world, shape, xf, 0.0).is_some() {
                return None;
            }
            Some(xf)
        }
    }
}

/// Measure the deepest penetration (positive meters, `0.0` if separated) of live body `id` against
/// every live static body in `world`.
#[must_use]
pub fn max_static_penetration(world: &World, id: BodyId) -> f32 {
    if !world.is_alive(id) || world.body_type(id) == BodyType::Static {
        return 0.0;
    }
    let shape = world.shape(id);
    let xf = world.transform(id);
    query_static_overlap(world, shape, xf, 0.0)
        .map(|o| o.penetration)
        .unwrap_or(0.0)
}
