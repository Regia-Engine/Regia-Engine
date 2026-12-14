// SPDX-License-Identifier: MPL-2.0
//! Automatic wind wakes of moving bodies (spec 141 § 5.5 `Vehicle`, § 6.1; ADR-11113): every
//! dynamic or kinematic rigid body with a non-sensor collider that moves faster than
//! [`WAKE_MIN_SPEED_M_PER_S`] pushes the air, with no component to add.
//!
//! [`offer_wind_wakes`] runs in `FixedUpdate` before `regia_scene::wind_field::WindFieldAdvance`
//! while a `WindField` exists. Each such body offers one `WindSourceKind::Vehicle` source
//! (the bow ahead and the wake behind of the field's closed-form model) through
//! `WindAutoSources`, at the body's position, with its velocity (the `Velocity` component, else
//! its motion over the field's ticks) and the frontal area of its collider seen along that
//! velocity ([`frontal_area`]). The field ranks these with the authored `WindSource`s under the
//! same per-tier limit, so a passing car bends the grass and the bushes beside the road, a
//! helicopter's fuselage adds its own push, and cloth and `WindDrag` bodies feel the draught.
//!
//! - Bodies smaller than [`WAKE_MIN_FRONTAL_AREA_M2`] across (a bullet, a pebble) offer none: their
//!   wake would not move a leaf, and their speed would rank them above every real source.
//! - A body that carries its own `WindSource` keeps only that one.
//! - Colliders on child entities without their own rigid body count for their nearest ancestor
//!   body (the physics attaches them to it); their silhouettes are summed with the body's own.
//! - Ragdoll limb bodies offer none (a falling character is not a vehicle).
//! - [`WindWake`] overrides per body: `Off`, or a fixed frontal area.
//!
//! The list is built in entity order on the simulation tick from simulation state only, so the
//! server and every client offer the same sources (spec 141 § 13).
//!
//! Provenance: the frontal (projected) areas are elementary solid geometry (the orthographic
//! silhouette of a sphere, capsule, cylinder and box); the wake itself is the wind field's
//! `Vehicle` model (ADR-1502 generalized, `regia_scene::wind_field`). The code is original.

use std::collections::{BTreeMap, BTreeSet};

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_ecs::ecs::system::SystemParam;
use regia_physics::{BodyKind, CharacterBody, Collider, ColliderShape, RigidBody, ShapeAxis, Velocity};
use regia_scene::wind_field::{
    WindAutoSources, WindField, WindFieldAdvance, WindSource, WindSourceInstance, WindSourceKind,
};
use regia_scene::{GlobalTransform, Transform};

use crate::ragdoll::RagdollBodies;

/// Bodies slower than this offer no wake, m/s (spec 141 § 5.5: "every rigid body above 1 m/s").
pub const WAKE_MIN_SPEED_M_PER_S: f32 = 1.0;
/// Bodies whose frontal area is below this offer no wake, m² (a disc of about 10 cm radius).
pub const WAKE_MIN_FRONTAL_AREA_M2: f32 = 0.03;
/// A frontal area is never taken above this, m² (a large aircraft's cross-section).
pub const WAKE_MAX_FRONTAL_AREA_M2: f32 = 400.0;

/// Per-body override of the automatic wake (optional; reflected, saved with the scene).
#[derive(Component, Reflect, Clone, Copy, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
pub enum WindWake {
    /// The frontal area of the collider along the velocity (the default without the component).
    #[default]
    Auto,
    /// No wake from this body.
    Off,
    /// This frontal area, m², whatever the collider (still subject to the minimum speed).
    FrontalArea(f32),
}

/// The orthographic silhouette area of `shape`, seen along the unit direction `dir` given in
/// the shape's own frame, m². Exact for spheres, capsules, cylinders and boxes; a cone uses its
/// axial disc and its side triangle; hulls and meshes their bounding box; a compound the sum of
/// its children (an upper bound where they overlap); a height field 0.
#[must_use]
pub fn frontal_area(shape: &ColliderShape, dir: Vec3) -> f32 {
    use std::f32::consts::PI;
    let d = dir.normalize_or_zero();
    let axis_vec = |a: ShapeAxis| match a {
        ShapeAxis::X => Vec3::X,
        ShapeAxis::Y => Vec3::Y,
        ShapeAxis::Z => Vec3::Z,
    };
    let area = match shape {
        ColliderShape::Sphere { radius } => PI * radius * radius,
        ColliderShape::Capsule {
            half_height,
            radius,
            axis,
        } => {
            let side = axis_vec(*axis).cross(d).length();
            PI * radius * radius + 2.0 * radius * 2.0 * half_height * side
        }
        ColliderShape::Cylinder {
            half_height,
            radius,
            axis,
        } => {
            let u = axis_vec(*axis);
            PI * radius * radius * u.dot(d).abs() + 2.0 * radius * 2.0 * half_height * u.cross(d).length()
        }
        ColliderShape::Cone {
            half_height,
            radius,
            axis,
        } => {
            let u = axis_vec(*axis);
            PI * radius * radius * u.dot(d).abs() + 2.0 * radius * half_height * u.cross(d).length()
        }
        ColliderShape::Box { half_extents } => box_area(*half_extents, d),
        ColliderShape::ConvexHull { points } | ColliderShape::TriMesh { vertices: points, .. } => {
            let (mut lo, mut hi) = (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY));
            for p in points {
                lo = lo.min(*p);
                hi = hi.max(*p);
            }
            if points.is_empty() || !lo.is_finite() || !hi.is_finite() {
                0.0
            } else {
                box_area((hi - lo) * 0.5, d)
            }
        }
        ColliderShape::HeightField { .. } => 0.0,
        ColliderShape::Compound { shapes } => shapes
            .iter()
            .map(|(t, s)| {
                let s2 = t.scale.abs();
                let k = (s2.x * s2.y * s2.z).cbrt();
                frontal_area(s, t.rotation.inverse() * d) * k * k
            })
            .sum(),
    };
    if area.is_finite() { area.max(0.0) } else { 0.0 }
}

/// The silhouette of a box with half-extents `h` along the unit `d` (box frame): each face pair
/// contributes its area times `|d · n|`.
fn box_area(h: Vec3, d: Vec3) -> f32 {
    let h = h.abs();
    4.0 * (h.y * h.z * d.x.abs() + h.x * h.z * d.y.abs() + h.x * h.y * d.z.abs())
}

/// The last position of each body the wake system saw and the field tick it was seen on (the
/// velocity of bodies without a `Velocity`), plus the ids it offered last tick.
#[derive(Resource, Default, Debug, Clone)]
pub struct WindWakeHistory {
    last: BTreeMap<Entity, (Vec3, u64)>,
    offered: BTreeSet<u64>,
}

impl WindWakeHistory {
    /// The ids of the wakes offered on the last tick (entity bits), in order.
    pub fn offered(&self) -> impl Iterator<Item = u64> + '_ {
        self.offered.iter().copied()
    }
}

/// What [`offer_wind_wakes`] reads of a candidate body. Its own collider is optional: a body
/// may carry its colliders on child entities instead (the physics attaches those to it).
pub type WakeBody = (
    Entity,
    &'static RigidBody,
    Option<&'static Collider>,
    Option<&'static Transform>,
    Option<&'static GlobalTransform>,
    Has<ChildOf>,
    Option<&'static Velocity>,
    Option<&'static WindWake>,
    Has<WindSource>,
);

/// A collider on an entity without a rigid body, attached to its nearest ancestor body (the
/// systems also skip characters: a passenger is not part of its vehicle).
pub type ChildCollider = (
    Entity,
    &'static Collider,
    &'static ChildOf,
    Option<&'static GlobalTransform>,
);

/// The colliders on child entities without a rigid body (and that are not characters) and the
/// parent links to walk from them to their body: one system parameter for the wake and pusher
/// systems.
#[derive(SystemParam)]
pub struct AttachedColliders<'w, 's> {
    /// The child colliders.
    pub children: Query<'w, 's, ChildCollider, (Without<RigidBody>, Without<CharacterBody>)>,
    /// Parent links.
    pub parents: Query<'w, 's, &'static ChildOf>,
}

impl AttachedColliders<'_, '_> {
    /// The body `parent` (a child collider's parent) belongs to: the nearest entity at or above
    /// it for which `is_body` holds.
    pub fn owner(&self, parent: Entity, is_body: impl Fn(Entity) -> bool) -> Option<Entity> {
        nearest_body(parent, |e| self.parents.get(e).ok().map(ChildOf::parent), is_body)
    }
}

/// The nearest entity at or above `start` (following `parent_of`) for which `is_body` holds, at
/// most 64 levels up: the rigid body a child entity's collider belongs to.
pub fn nearest_body(
    start: Entity,
    parent_of: impl Fn(Entity) -> Option<Entity>,
    is_body: impl Fn(Entity) -> bool,
) -> Option<Entity> {
    let mut current = Some(start);
    for _ in 0..64 {
        let e = current?;
        if is_body(e) {
            return Some(e);
        }
        current = parent_of(e);
    }
    None
}

/// Offers one `Vehicle` wind source per moving body (module docs).
pub fn offer_wind_wakes(
    field: Option<Res<WindField>>,
    auto: Option<ResMut<WindAutoSources>>,
    mut history: ResMut<WindWakeHistory>,
    bodies: Query<WakeBody>,
    attached_colliders: AttachedColliders,
    ragdolls: Query<&RagdollBodies>,
) {
    let (Some(field), Some(mut auto)) = (field, auto) else {
        return;
    };
    let _span = tracing::trace_span!("offer_wind_wakes").entered();
    let (tick, hz) = (field.tick, field.tick_hz.max(1.0e-3));
    // Withdraw last tick's offers if nobody drained them (no field advance in this app).
    let offered = std::mem::take(&mut history.offered);
    auto.sources.retain(|s| !offered.contains(&s.id));
    let limbs: BTreeSet<Entity> = ragdolls
        .iter()
        .flat_map(|r| r.bodies.iter().map(|b| b.entity))
        .collect();
    // Colliders on child entities, by the body they belong to (entity order: deterministic).
    let mut attached: BTreeMap<Entity, Vec<(&Collider, Quat, Vec3)>> = BTreeMap::new();
    for (_, collider, parent, global) in &attached_colliders.children {
        if collider.sensor {
            continue;
        }
        let Some(owner) = attached_colliders.owner(parent.parent(), |e| bodies.contains(e)) else {
            continue;
        };
        let (scale, rotation) = global.map_or((Vec3::ONE, Quat::IDENTITY), |g| {
            let (s, r, _) = g.0.to_scale_rotation_translation();
            (s, r)
        });
        attached
            .entry(owner)
            .or_default()
            .push((collider, rotation, scale));
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (e, body, collider, local, global, child, velocity, wake, own_source) in &bodies {
        let own = collider.filter(|c| !c.sensor);
        let parts = attached.get(&e);
        if (own.is_none() && parts.is_none())
            || own_source
            || limbs.contains(&e)
            || !matches!(body.kind, BodyKind::Dynamic | BodyKind::Kinematic)
            || matches!(wake, Some(WindWake::Off))
        {
            continue;
        }
        // Roots read `Transform` (the simulation's pose now); children their propagated pose.
        let (position, rotation, scale) = match (child, local, global) {
            (false, Some(t), _) => (t.translation, t.rotation, t.scale),
            (_, _, Some(g)) => {
                let (s, r, p) = g.0.to_scale_rotation_translation();
                (p, r, s)
            }
            (_, Some(t), None) => (t.translation, t.rotation, t.scale),
            (_, None, None) => continue,
        };
        seen.insert(e);
        let prev = history.last.insert(e, (position, tick));
        let measured = prev.and_then(|(p, t)| (tick > t).then(|| (position - p) * (hz / (tick - t) as f32)));
        let v = match velocity {
            Some(v) if v.linear != Vec3::ZERO => v.linear,
            _ => measured.unwrap_or(Vec3::ZERO),
        };
        let speed = v.length();
        if !(speed.is_finite() && speed >= WAKE_MIN_SPEED_M_PER_S) {
            continue;
        }
        let dir = v / speed;
        let area = match wake {
            Some(WindWake::FrontalArea(a)) => *a,
            _ => {
                let seen_along = |c: &Collider, rotation: Quat, scale: Vec3| {
                    let s = scale.abs();
                    let k = (s.x * s.y * s.z).cbrt();
                    let to_shape: Quat = (rotation * c.offset.rotation).inverse();
                    frontal_area(&c.shape, to_shape * dir) * k * k
                };
                own.map_or(0.0, |c| seen_along(c, rotation, scale))
                    + parts.map_or(0.0, |list| {
                        list.iter().map(|(c, r, s)| seen_along(c, *r, *s)).sum()
                    })
            }
        };
        if !(area.is_finite() && area >= WAKE_MIN_FRONTAL_AREA_M2) {
            continue;
        }
        let id = e.to_bits();
        history.offered.insert(id);
        out.push(WindSourceInstance {
            id,
            position: position.to_array(),
            source: WindSource {
                kind: WindSourceKind::Vehicle {
                    velocity_m_per_s: v,
                    frontal_area_m2: area.min(WAKE_MAX_FRONTAL_AREA_M2),
                },
                gameplay: false,
            },
        });
    }
    history.last.retain(|e, _| seen.contains(e));
    auto.sources.extend(out);
}

/// Registers [`offer_wind_wakes`] before the wind field's advance. It does nothing while no
/// `WindField` exists. `FoliageContactPlugin` adds it; a dedicated server that runs the field
/// adds it itself so its wind matches the clients'.
#[derive(Default)]
pub struct WindWakePlugin;

impl Plugin for WindWakePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<WindAutoSources>()
            .init_resource::<WindWakeHistory>()
            .register_type::<WindWake>()
            .add_systems(FixedUpdate, offer_wind_wakes.before(WindFieldAdvance));
    }
}

#[cfg(test)]
mod tests;
