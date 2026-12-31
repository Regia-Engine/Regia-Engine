// SPDX-License-Identifier: MPL-2.0
//! The floor under a point, answered from an owned copy of the static collision geometry.
//!
//! A [`FloorMap`] answers "which surface is under `(x, z)`, at or below height `y`" over every
//! solid static collider: heightfields with their holes, meshes, boxes and every other shape.
//! A height-only terrain sampler answers per `(x, z)` and cannot tell a ledge from the ground
//! under it, a rock from the terrain it sits on, or a mesh shaft floor from a hole in the
//! heightfield; the floor map takes the probe height and answers every level.
//!
//! The answer is the one a downward ray against the collision world gives
//! ([`crate::queries::PhysicsQuery::raycast`] with sensors and query-only colliders excluded,
//! dynamic and kinematic bodies left out): each collider is cast
//! with the same rules (a probe that starts inside a shape reads the face the ray leaves it by,
//! and a vertical ray exactly on a heightfield cell line takes the inclusive cell-line test,
//! ADR-8715), and the nearest hit wins, the lowest collider handle on a tie. The map is a
//! snapshot: build it with [`PhysicsWorld::floor_map`] once the static world is in place and
//! rebuild it when static colliders change. It holds no reference to the world, so a system
//! without the physics resource can keep and query it.

use rapier3d::dynamics::RigidBodyType;
use rapier3d::geometry::{Collider, ColliderHandle, Ray};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;

use crate::backend::rapier::{INSIDE_START, heightfield_vertical_hit, starts_inside};
use crate::convert::{from_rapier_vec3, to_rapier_vec3};
use crate::world::PhysicsWorld;

/// A floor found under a probe point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FloorHit {
    /// Height of the floor surface (m).
    pub height: f32,
    /// The entity owning the collider that answered.
    pub entity: Entity,
    /// Outward surface normal at the hit: it faces up for a floor reached from above, and down
    /// for the underside a probe that starts inside a shape leaves it by.
    pub normal: Vec3,
}

/// Owned copy of the solid static collision geometry, for floor-under-a-point queries (module
/// docs).
#[derive(Clone, Default)]
pub struct FloorMap {
    /// Solid static colliders in handle order, with their owning entities.
    colliders: Vec<(ColliderHandle, Entity, Collider)>,
}

impl std::fmt::Debug for FloorMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FloorMap")
            .field("colliders", &self.colliders.len())
            .finish()
    }
}

impl FloorMap {
    /// Number of colliders in the map.
    pub fn len(&self) -> usize {
        self.colliders.len()
    }

    /// `true` when the map holds no collider.
    pub fn is_empty(&self) -> bool {
        self.colliders.is_empty()
    }

    /// Height of the floor under `(x, z)` at or below `y`, or `None` over a gap in every
    /// collider (a heightfield hole with nothing beneath it, or off the map).
    pub fn floor_under(&self, x: f32, y: f32, z: f32) -> Option<f32> {
        self.floor_hit(x, y, z).map(|hit| hit.height)
    }

    /// The floor under `(x, z)` at or below `y` with the entity and normal that answered (see
    /// [`FloorMap::floor_under`]).
    pub fn floor_hit(&self, x: f32, y: f32, z: f32) -> Option<FloorHit> {
        let origin = Vec3::new(x, y, z);
        if !origin.is_finite() {
            return None;
        }
        let ray = Ray::new(to_rapier_vec3(origin), to_rapier_vec3(Vec3::NEG_Y));
        let mut best: Option<(f32, Vec3, Entity)> = None;
        for (_, entity, collider) in &self.colliders {
            let Some((toi, normal)) = cast_down(collider, &ray, origin) else {
                continue;
            };
            if best.is_none_or(|(nearest, _, _)| toi < nearest) {
                best = Some((toi, normal, *entity));
            }
        }
        best.map(|(toi, normal, entity)| FloorHit {
            height: y - toi,
            entity,
            normal,
        })
    }
}

/// The time of impact and upward-facing normal of the downward `ray` against one collider, with
/// the rules of the facade's closest-hit ray.
fn cast_down(collider: &Collider, ray: &Ray, origin: Vec3) -> Option<(f32, Vec3)> {
    let shape = collider.shape();
    let pose = collider.position();
    let mut hit = shape.cast_ray_and_get_normal(pose, ray, f32::MAX, true);
    let mut exit = false;
    if hit
        .as_ref()
        .is_some_and(|h| h.time_of_impact <= INSIDE_START && starts_inside(collider, origin))
    {
        hit = shape.cast_ray_and_get_normal(pose, ray, f32::MAX, false);
        exit = hit.is_some();
    }
    if let Some(hit) = hit {
        let mut normal = from_rapier_vec3(hit.normal);
        // A hollow cast from inside reports the exit face with its normal into the shape.
        if exit && normal.y > 0.0 {
            normal = -normal;
        }
        return Some((hit.time_of_impact, normal));
    }
    let field = shape.as_heightfield()?;
    heightfield_vertical_hit(field, pose, ray, f32::MAX).map(|(toi, normal)| (toi, from_rapier_vec3(normal)))
}

impl PhysicsWorld {
    /// A [`FloorMap`] of the current solid static colliders: enabled, not sensors, not
    /// query-only and not complex query shapes, on a fixed body or on no body.
    pub fn floor_map(&self) -> FloorMap {
        let mut colliders: Vec<(ColliderHandle, Entity, Collider)> = self
            .colliders
            .iter()
            .filter(|(handle, co)| {
                co.is_enabled()
                    && !co.is_sensor()
                    && !self.query_only.contains_key(handle)
                    && !self.query_twins.contains_key(handle)
                    && co.parent().is_none_or(|body| {
                        self.bodies
                            .get(body)
                            .is_some_and(|rb| rb.body_type() == RigidBodyType::Fixed)
                    })
            })
            .filter_map(|(handle, co)| Some((handle, self.entity_of_collider_raw(handle)?, co.clone())))
            .collect();
        colliders.sort_by_key(|(handle, _, _)| handle.into_raw_parts());
        FloorMap { colliders }
    }
}
