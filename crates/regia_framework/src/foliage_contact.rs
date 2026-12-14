// SPDX-License-Identifier: MPL-2.0
//! Automatic foliage pushers (spec 141 § 6.1, § 6.3 item 2; ADR-11019): every character
//! (`CharacterBody`) and every dynamic or kinematic rigid body with a collider brushes vegetation,
//! with no component to add.
//!
//! - [`extract_foliage_pushers`] (`PostUpdate`, before the foliage run time) offers one
//!   [`FoliagePusher`] per such entity to [`FoliagePushers`]: the proxy capsules of its collider
//!   ([`collider_proxy`]: spheres and capsules as they are, boxes, cylinders, cones, hulls and
//!   meshes as the enclosing capsule along their longest axis, compounds as up to four capsules from
//!   their largest children), its velocity (the `Velocity` component, the character's
//!   `CharacterState`, else the transform's change over the foliage ticks), its mass
//!   (`CharacterBody::mass`, an explicit `Mass`, else collider volume × density) and its rank
//!   (a `Player` first, then characters, then bodies). Characters, kinematic bodies and bodies with
//!   `VehicleInput` are driven; other dynamic bodies are passive.
//! - Colliders on child entities without a rigid body of their own push for their nearest ancestor
//!   body (the physics attaches them to it): their capsules join the body's own (at most eight)
//!   and their volumes its mass.
//! - A character with ragdoll bodies within [`LIMB_CAPSULE_DISTANCE_M`] of the camera pushes with
//!   up to eight limb capsules (the lowest bodies first: feet, shins, thighs, hips, hands) instead of
//!   its body capsule; the ragdoll bodies are not extracted on their own.
//! - [`FoliageContact`] overrides: `Off` (no pusher), `ProxyOnly` (these capsules instead of the
//!   collider's), `Strength` (scales the contact force).
//! - [`apply_foliage_reactions`] gives each passive dynamic body the velocity change its paid
//!   energy implies (the plant's elastic work out of its kinetic energy) as an `ExternalImpulse`.

use std::collections::{BTreeMap, BTreeSet};

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_ecs::ecs::system::SystemParam;
use regia_physics::vehicle::VehicleInput;
use regia_physics::{
    BodyKind, CharacterBody, Collider, ColliderShape, ExternalImpulse, Mass, RigidBody, ShapeAxis, Velocity,
};
use regia_render::Camera;
use regia_render::foliage_dynamics::FoliageClock;
use regia_render::foliage_dynamics::contact::{
    FoliageContact, FoliageContactState, FoliagePusher, FoliagePushers, LIMB_CAPSULE_DISTANCE_M,
    MAX_PUSHER_CAPSULES, PusherCapsule, PusherDrive, PusherRank,
};
use regia_scene::GlobalTransform;

use crate::character::CharacterState;
use crate::player::Player;
use crate::ragdoll::RagdollBodies;
use crate::wind_wakes::AttachedColliders;

/// Capsules a compound collider keeps at most (spec 141 § 6.1).
pub const MAX_COMPOUND_CAPSULES: usize = 4;

/// The proxy capsules of a collider shape in the collider's own frame (spec 141 § 6.1). A height
/// field (static ground) has none.
pub fn collider_proxy(shape: &ColliderShape) -> Vec<PusherCapsule> {
    let axis_vec = |a: ShapeAxis| match a {
        ShapeAxis::X => Vec3::X,
        ShapeAxis::Y => Vec3::Y,
        ShapeAxis::Z => Vec3::Z,
    };
    match shape {
        ColliderShape::Sphere { radius } => vec![PusherCapsule::sphere(Vec3::ZERO, *radius)],
        ColliderShape::Capsule {
            half_height,
            radius,
            axis,
        } => {
            let d = axis_vec(*axis) * *half_height;
            vec![PusherCapsule::new(-d, d, *radius)]
        }
        ColliderShape::Box { half_extents } => vec![box_capsule(Vec3::ZERO, *half_extents)],
        ColliderShape::Cylinder {
            half_height,
            radius,
            axis,
        }
        | ColliderShape::Cone {
            half_height,
            radius,
            axis,
        } => {
            // The enclosing capsule along the axis (radius r, the full height), or a sphere for a
            // flat one.
            let u = axis_vec(*axis);
            if *half_height >= *radius {
                let d = u * *half_height;
                vec![PusherCapsule::new(-d, d, (*radius).max(0.0))]
            } else {
                vec![PusherCapsule::sphere(
                    Vec3::ZERO,
                    (*radius * *radius + *half_height * *half_height).sqrt(),
                )]
            }
        }
        ColliderShape::ConvexHull { points } => points_capsule(points),
        ColliderShape::TriMesh { vertices, .. } => points_capsule(vertices),
        ColliderShape::HeightField { .. } => Vec::new(),
        ColliderShape::Compound { shapes } => {
            let mut parts: Vec<(f32, PusherCapsule)> = shapes
                .iter()
                .flat_map(|(t, s)| {
                    collider_proxy(s).into_iter().map(move |c| {
                        let c = PusherCapsule::new(t.transform_point(c.a), t.transform_point(c.b), c.radius);
                        let size = c.a.distance(c.b) + 2.0 * c.radius;
                        (size, c)
                    })
                })
                .collect();
            parts.sort_by(|a, b| b.0.total_cmp(&a.0));
            parts.truncate(MAX_COMPOUND_CAPSULES);
            parts.into_iter().map(|(_, c)| c).collect()
        }
    }
}

/// The enclosing capsule of a box (centre `c`, half-extents `h`) along its longest axis.
fn box_capsule(c: Vec3, h: Vec3) -> PusherCapsule {
    let h = h.abs();
    let (u, long, a, b) = if h.x >= h.y && h.x >= h.z {
        (Vec3::X, h.x, h.y, h.z)
    } else if h.y >= h.z {
        (Vec3::Y, h.y, h.x, h.z)
    } else {
        (Vec3::Z, h.z, h.x, h.y)
    };
    // The segment spans the long axis; the radius is the cross-section's half diagonal.
    let d = u * long;
    PusherCapsule::new(c - d, c + d, (a * a + b * b).sqrt())
}

/// The enclosing capsule of a point set: along its bounding box's longest axis.
fn points_capsule(points: &[Vec3]) -> Vec<PusherCapsule> {
    if points.is_empty() {
        return Vec::new();
    }
    let (mut lo, mut hi) = (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY));
    for p in points {
        lo = lo.min(*p);
        hi = hi.max(*p);
    }
    if !lo.is_finite() || !hi.is_finite() {
        return Vec::new();
    }
    vec![box_capsule((lo + hi) * 0.5, (hi - lo) * 0.5)]
}

/// The volume of a collider shape, m³ (for `Mass::Auto`).
fn shape_volume(shape: &ColliderShape) -> f32 {
    use std::f32::consts::PI;
    match shape {
        ColliderShape::Sphere { radius } => 4.0 / 3.0 * PI * radius.powi(3),
        ColliderShape::Capsule {
            half_height, radius, ..
        } => PI * radius * radius * (2.0 * half_height + 4.0 / 3.0 * radius),
        ColliderShape::Box { half_extents } => 8.0 * half_extents.x * half_extents.y * half_extents.z,
        ColliderShape::Cylinder {
            half_height, radius, ..
        } => PI * radius * radius * 2.0 * half_height,
        ColliderShape::Cone {
            half_height, radius, ..
        } => PI * radius * radius * 2.0 * half_height / 3.0,
        ColliderShape::ConvexHull { points } | ColliderShape::TriMesh { vertices: points, .. } => {
            let (mut lo, mut hi) = (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY));
            for p in points {
                lo = lo.min(*p);
                hi = hi.max(*p);
            }
            let d = (hi - lo).max(Vec3::ZERO);
            if d.is_finite() { d.x * d.y * d.z } else { 0.0 }
        }
        ColliderShape::HeightField { .. } => 0.0,
        ColliderShape::Compound { shapes } => shapes.iter().map(|(_, s)| shape_volume(s)).sum(),
    }
}

/// The world-space proxy capsules of `collider` on an entity at `gt`.
fn world_capsules(gt: &GlobalTransform, collider: &Collider) -> Vec<PusherCapsule> {
    let offset = collider.offset;
    let proxy = collider_proxy(&collider.shape)
        .into_iter()
        .map(|c| PusherCapsule::new(offset.transform_point(c.a), offset.transform_point(c.b), c.radius))
        .collect::<Vec<_>>();
    posed_capsules(gt, &proxy)
}

/// Entity-local capsules posed at `gt` (radius scaled by the transform's mean scale).
fn posed_capsules(gt: &GlobalTransform, caps: &[PusherCapsule]) -> Vec<PusherCapsule> {
    let scale = gt.0.matrix3.determinant().abs().cbrt();
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    caps.iter()
        .take(MAX_PUSHER_CAPSULES)
        .map(|c| {
            PusherCapsule::new(
                gt.0.transform_point3(c.a),
                gt.0.transform_point3(c.b),
                c.radius * scale,
            )
        })
        .collect()
}

/// The last position of each extracted entity and the foliage tick it was seen on (velocity of
/// bodies without a `Velocity`).
#[derive(Resource, Default, Debug, Clone)]
pub struct FoliagePusherHistory {
    last: BTreeMap<Entity, (Vec3, u64)>,
}

/// What [`extract_foliage_pushers`] reads of a pusher candidate. Its own collider is optional: a
/// rigid body may carry its colliders on child entities instead.
pub type PusherBody = (
    Entity,
    &'static GlobalTransform,
    Option<&'static Collider>,
    Option<&'static RigidBody>,
    Option<&'static CharacterBody>,
    Option<&'static Velocity>,
    Option<&'static Mass>,
    Option<&'static FoliageContact>,
    Option<&'static Player>,
    Option<&'static CharacterState>,
    Option<&'static VehicleInput>,
);

/// The ragdolls of characters and the poses and colliders of their limb bodies (what
/// [`extract_foliage_pushers`] reads for limb capsules).
#[derive(SystemParam)]
pub struct RagdollLimbs<'w, 's> {
    /// Each character's ragdoll bodies.
    pub ragdolls: Query<'w, 's, (Entity, &'static RagdollBodies)>,
    /// The limb bodies' poses and colliders.
    pub limbs: Query<'w, 's, (&'static GlobalTransform, &'static Collider)>,
}

/// Offers every character and every dynamic or kinematic body with a collider as a foliage pusher
/// (module docs).
pub fn extract_foliage_pushers(
    mut pushers: ResMut<FoliagePushers>,
    mut history: ResMut<FoliagePusherHistory>,
    clock: Option<Res<FoliageClock>>,
    cameras: Query<&GlobalTransform, With<Camera>>,
    bodies: Query<PusherBody>,
    attached_colliders: AttachedColliders,
    ragdoll: RagdollLimbs,
) {
    let _span = tracing::info_span!("foliage_contact::extract").entered();
    let eye = cameras.iter().next().map(|c| c.translation()).unwrap_or_default();
    let (tick, hz) = clock.map_or((0, 60.0), |c| (c.tick, c.hz.max(1.0)));
    // The ragdoll bodies of every character, merged into their owner's pusher.
    let mut limb_bodies: BTreeSet<Entity> = BTreeSet::new();
    let mut owner_limbs: BTreeMap<Entity, Vec<Entity>> = BTreeMap::new();
    for (owner, rb) in &ragdoll.ragdolls {
        let list: Vec<Entity> = rb.bodies.iter().map(|b| b.entity).collect();
        limb_bodies.extend(list.iter().copied());
        owner_limbs.insert(owner, list);
    }
    // Colliders on child entities without a rigid body of their own, by the rigid body the physics
    // attaches them to (their nearest ancestor body; entity order, so deterministic).
    let mut attached: BTreeMap<Entity, Vec<(&GlobalTransform, &Collider)>> = BTreeMap::new();
    for (_, collider, parent, cgt) in &attached_colliders.children {
        let Some(cgt) = cgt.filter(|_| !collider.sensor) else {
            continue;
        };
        let owner = attached_colliders.owner(parent.parent(), |x| bodies.get(x).is_ok_and(|b| b.3.is_some()));
        if let Some(owner) = owner {
            attached.entry(owner).or_default().push((cgt, collider));
        }
    }
    let mut seen: BTreeSet<Entity> = BTreeSet::new();
    for (e, gt, collider, body, character, velocity, mass, contact, player, cstate, vehicle) in &bodies {
        let own = collider.filter(|c| !c.sensor);
        let parts = attached.get(&e).map(Vec::as_slice).unwrap_or_default();
        if limb_bodies.contains(&e) || (own.is_none() && parts.is_empty()) {
            continue;
        }
        let kind = body.map(|b| b.kind);
        if character.is_none() && !matches!(kind, Some(BodyKind::Dynamic | BodyKind::Kinematic)) {
            continue;
        }
        if matches!(contact, Some(FoliageContact::Off)) {
            continue;
        }
        let center = gt.translation();
        seen.insert(e);
        let prev = history.last.insert(e, (center, tick));
        let mut capsules = match contact {
            Some(FoliageContact::ProxyOnly(local)) => posed_capsules(gt, local),
            _ => {
                let mut all = own.map(|c| world_capsules(gt, c)).unwrap_or_default();
                for (cgt, c) in parts {
                    all.extend(world_capsules(cgt, c));
                }
                all.truncate(MAX_PUSHER_CAPSULES);
                all
            }
        };
        // Limb capsules for a nearby character with a ragdoll.
        if character.is_some()
            && center.distance(eye) <= LIMB_CAPSULE_DISTANCE_M
            && !matches!(contact, Some(FoliageContact::ProxyOnly(_)))
            && let Some(list) = owner_limbs.get(&e)
        {
            let mut limb_caps: Vec<PusherCapsule> = list
                .iter()
                .filter_map(|l| ragdoll.limbs.get(*l).ok())
                .flat_map(|(lgt, lc)| world_capsules(lgt, lc))
                .collect();
            limb_caps.sort_by(|a, b| a.a.y.min(a.b.y).total_cmp(&b.a.y.min(b.b.y)));
            limb_caps.truncate(MAX_PUSHER_CAPSULES);
            if !limb_caps.is_empty() {
                capsules = limb_caps;
            }
        }
        if capsules.is_empty() {
            continue;
        }
        let measured = prev.and_then(|(p, t)| (tick > t).then(|| (center - p) * (hz / (tick - t) as f32)));
        let (linear, angular) = match (velocity, cstate) {
            (Some(v), _) if v.linear != Vec3::ZERO || v.angular != Vec3::ZERO => (v.linear, v.angular),
            (_, Some(s)) if s.velocity != Vec3::ZERO => (s.velocity, Vec3::ZERO),
            _ => (measured.unwrap_or(Vec3::ZERO), Vec3::ZERO),
        };
        let mass_kg = match (character, mass) {
            (Some(c), _) => c.mass,
            (None, Some(Mass::Explicit { mass, .. })) => *mass,
            _ => own
                .into_iter()
                .chain(parts.iter().map(|(_, c)| *c))
                .map(|c| shape_volume(&c.shape) * c.density.max(0.0))
                .sum(),
        };
        let driven = character.is_some() || kind == Some(BodyKind::Kinematic) || vehicle.is_some();
        let rank = if player.is_some() {
            PusherRank::Player
        } else if character.is_some() {
            PusherRank::Character
        } else {
            PusherRank::Body
        };
        pushers.pushers.push(FoliagePusher {
            key: e.to_bits(),
            rank,
            drive: if driven {
                PusherDrive::Driven
            } else {
                PusherDrive::Passive
            },
            capsules,
            velocity: if linear.is_finite() { linear } else { Vec3::ZERO },
            angular_velocity: if angular.is_finite() { angular } else { Vec3::ZERO },
            center,
            mass_kg: if mass_kg.is_finite() {
                mass_kg.max(0.0)
            } else {
                0.0
            },
            strength: match contact {
                Some(FoliageContact::Strength(s)) if s.is_finite() => s.max(0.0),
                _ => 1.0,
            },
            gameplay: character.is_some() || vehicle.is_some(),
        });
    }
    history.last.retain(|e, _| seen.contains(e));
}

/// What [`apply_foliage_reactions`] reads and writes on a passive dynamic body.
pub type ReactionBody = (
    Entity,
    &'static RigidBody,
    Option<&'static Mass>,
    Option<&'static Collider>,
    Option<&'static mut ExternalImpulse>,
);

/// Gives each passive dynamic body the velocity change of the energy the plants took from it
/// (spec 141 § 6.3 item 2) as an `ExternalImpulse` on the next physics step, using the same
/// body-plus-attached-child-collider mass that pusher extraction used and accumulating onto any
/// existing impulse.
pub fn apply_foliage_reactions(
    mut commands: Commands,
    contacts: Res<FoliageContactState>,
    mut bodies: Query<ReactionBody>,
    attached_colliders: AttachedColliders,
) {
    if !contacts.reactions.iter().any(|r| r.energy_j > 0.0) {
        return;
    }
    let mut attached_mass: BTreeMap<Entity, f32> = BTreeMap::new();
    for (_, collider, parent, cgt) in &attached_colliders.children {
        if collider.sensor || cgt.is_none() {
            continue;
        }
        let owner = attached_colliders.owner(parent.parent(), |x| bodies.get(x).is_ok());
        if let Some(owner) = owner {
            *attached_mass.entry(owner).or_default() +=
                shape_volume(&collider.shape) * collider.density.max(0.0);
        }
    }
    for r in &contacts.reactions {
        if r.energy_j <= 0.0 {
            continue;
        }
        // Synthetic pushers' ids are not entities.
        let Some(e) = Entity::try_from_bits(r.pusher).into_iter().next() else {
            continue;
        };
        let Ok((e, body, mass, collider, existing)) = bodies.get_mut(e) else {
            continue;
        };
        if body.kind != BodyKind::Dynamic {
            continue;
        }
        let m = match mass {
            Some(Mass::Explicit { mass, .. }) => *mass,
            _ => {
                let own_m = collider
                    .filter(|c| !c.sensor)
                    .map_or(0.0, |c| shape_volume(&c.shape) * c.density.max(0.0));
                own_m + attached_mass.get(&e).copied().unwrap_or(0.0)
            }
        };
        let dv = Vec3::from(r.velocity_change);
        if m.is_finite() && m > 0.0 && dv.is_finite() && dv != Vec3::ZERO {
            let delta = dv * m;
            if let Some(mut imp) = existing {
                imp.impulse += delta;
            } else {
                commands.entity(e).insert(ExternalImpulse {
                    impulse: delta,
                    torque_impulse: Vec3::ZERO,
                });
            }
        }
    }
}

/// Registers the automatic pushers and the passive reactions around the foliage run time, and
/// the automatic wind wakes of moving bodies ([`crate::wind_wakes::WindWakePlugin`]).
pub struct FoliageContactPlugin;

impl Plugin for FoliageContactPlugin {
    fn build(&self, app: &mut App) {
        app.add_plugins(crate::wind_wakes::WindWakePlugin);
        // Every pusher also tramples grass (spec 141 § 6.4, ADR-11174).
        if !app
            .world()
            .contains_resource::<regia_terrain::grass::trample_run::GrassTrample>()
        {
            app.add_plugins(regia_terrain::grass::trample_run::GrassTramplePlugin);
        }
        app.init_resource::<FoliagePushers>();
        app.init_resource::<FoliageContactState>();
        app.init_resource::<FoliagePusherHistory>();
        app.register_type::<FoliageContact>();
        app.add_systems(
            PostUpdate,
            (
                extract_foliage_pushers
                    .after(regia_scene::propagate::propagate_transforms)
                    .before(regia_terrain::grass::trample_run::GrassTrampleSet)
                    .before(regia_render::foliage_dynamics::system::update_foliage_dynamics),
                apply_foliage_reactions
                    .after(regia_render::foliage_dynamics::system::update_foliage_dynamics),
            ),
        );
    }
}
