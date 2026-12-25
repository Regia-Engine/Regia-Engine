// SPDX-License-Identifier: MPL-2.0
//! Read-only contact geometry for contact sounds and tools (ADR-3270).
//!
//! [`ContactForce`](crate::events::ContactForce) names two collider entities and a force; a sound
//! also needs where the bodies touch, along which normal, and how each body moves there. These
//! helpers read that from the stepped rapier world without changing it or the event structs other
//! systems read:
//!
//! - [`contact_sample`]: the mean touching point and the normal (from the first entity's collider
//!   towards the second's) of the pair's last step, with both bodies' motion.
//! - [`collider_body_motion`]: the velocities and world center of mass of the body a collider
//!   belongs to (zero motion for a collider without a body).
//! - [`BodyMotion::velocity_at`]: the rigid-body velocity of a world point, `v + ω × (p − c)`.
//! - [`normal_impulse`]: the impulse that changed a pair's relative normal velocity over a step,
//!   from the reduced mass (rapier reports only its last substep's impulse in contact-force
//!   events, so a short impact shows in the velocities, not in the reported force).
//! - [`shape_closest_points`]: nearest points between two shapes at supplied poses.
//!
//! Both backends read contacts and body kinematics in place without materializing lazy
//! compatibility views (allocation-free in steady state for pairs with up to two manifolds).
//! Provenance: the point-velocity formula is textbook rigid-body kinematics; the manifold fields
//! are rapier3d's public narrow-phase API (Apache-2.0).

use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;

use rapier3d::geometry::ColliderHandle;

use crate::components::ColliderShape;
use crate::contact_view::PairRef;
use crate::convert::{from_rapier_pose, from_rapier_vec3, to_rapier_pose};
use crate::step::{shape_axis_rotation, shape_to_shared_shape};
use crate::world::PhysicsWorld;

/// Contact points farther apart than this (metres) are predicted contacts, not touching ones.
pub const CONTACT_TOUCH_TOLERANCE: f32 = 0.005;

/// How one rigid body moves, in world space (all zero for a collider without a body).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BodyMotion {
    /// The body's entity, `None` for a collider without a body.
    pub body: Option<Entity>,
    /// Linear velocity of the center of mass, m/s.
    pub linear: Vec3,
    /// Angular velocity, rad/s.
    pub angular: Vec3,
    /// World-space center of mass.
    pub center_of_mass: Vec3,
    /// `true` for a dynamic body (fixed and kinematic bodies are `false`).
    pub dynamic: bool,
    /// Inverse mass, 1/kg (0 for fixed and kinematic bodies and colliders without a body).
    pub inverse_mass: f32,
}

impl BodyMotion {
    /// The velocity of the body's material at world point `point`: `linear + angular × (point − center)`.
    #[must_use]
    pub fn velocity_at(&self, point: Vec3) -> Vec3 {
        self.linear + self.angular.cross(point - self.center_of_mass)
    }
}

/// What the narrow phase knows about one touching pair after a step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactSample {
    /// Mean of the touching contact points, world space.
    pub point: Vec3,
    /// Unit contact normal pointing from the first entity's collider towards the second's.
    pub normal: Vec3,
    /// Touching contact points the mean was taken over (at least 1).
    pub points: u32,
    /// Motion of the first entity's body.
    pub motion_a: BodyMotion,
    /// Motion of the second entity's body.
    pub motion_b: BodyMotion,
}

/// The motion of the body `collider` (a collider's entity) belongs to; `None` when the entity has
/// neither a rapier collider nor a body. A collider without a parent body has zero motion and
/// `dynamic: false`. An entity with several colliders and no single handle (a tiled terrain, whose
/// tiles hang on its body) answers with its body's motion.
#[must_use]
pub fn collider_body_motion(world: &PhysicsWorld, collider: Entity) -> Option<BodyMotion> {
    let Some(handle) = world.collider_handle_of(collider) else {
        // A tiled terrain has tile colliders but no single handle: its body's motion is what
        // contact sounds on streamed ground read.
        return body_motion(world, world.body_handles.get(&collider).copied()?);
    };
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    {
        let parent = {
            let state = world.backend.v2.read();
            let parent_or_pos = world.colliders.with_untracked(|colliders| {
                let rapier_collider = colliders.get(handle)?;
                match rapier_collider.parent() {
                    Some(parent) => Some(Ok(parent)),
                    None => {
                        let (at, _) = from_rapier_pose(&crate::backend::phys_v2_query::collider_world_pose(
                            world,
                            &state,
                            rapier_collider,
                        ));
                        Some(Err(at))
                    }
                }
            })?;
            match parent_or_pos {
                Ok(parent) => {
                    if !world.bodies.has_pending_change_for(parent) {
                        return body_motion_v2_untracked(world, &state, parent);
                    }
                    parent
                }
                Err(at) => {
                    return Some(BodyMotion {
                        center_of_mass: at,
                        ..BodyMotion::default()
                    });
                }
            }
        };
        body_motion_from_rapier(world, parent)
    }
    #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
    {
        let rapier_collider = world.colliders.get(handle)?;
        let Some(parent) = rapier_collider.parent() else {
            let (at, _) = from_rapier_pose(rapier_collider.position());
            return Some(BodyMotion {
                center_of_mass: at,
                ..BodyMotion::default()
            });
        };
        body_motion_from_rapier(world, parent)
    }
}

/// The motion of body `parent`; `None` when it is gone.
fn body_motion(world: &PhysicsWorld, parent: rapier3d::dynamics::RigidBodyHandle) -> Option<BodyMotion> {
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    if !world.bodies.has_pending_change_for(parent) {
        let state = world.backend.v2.read();
        return body_motion_v2_untracked(world, &state, parent);
    }
    body_motion_from_rapier(world, parent)
}

/// Reads body motion from committed `phys_v2` state (or the untracked staging store when not yet
/// committed) without materializing lazy compatibility views.
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
fn body_motion_v2_untracked(
    world: &PhysicsWorld,
    state: &crate::backend::phys_v2::V2State,
    parent: rapier3d::dynamics::RigidBodyHandle,
) -> Option<BodyMotion> {
    let entity = world.entity_of_body(parent);
    if let Some(motion) = state.body_motion(entity, parent) {
        return Some(motion);
    }
    world.bodies.with_untracked(|store| {
        let body = store.set.get(parent)?;
        let ov = state.pending_overlay(parent);
        let inverse_mass = body.mass_properties().local_mprops.inv_mass;
        let dynamic = body.is_dynamic();
        let center_of_mass = if let Some((t, r)) = ov.and_then(|o| o.pose) {
            t + r * from_rapier_vec3(body.local_center_of_mass())
        } else {
            from_rapier_vec3(body.center_of_mass())
        };
        Some(BodyMotion {
            body: entity,
            linear: ov
                .and_then(|o| o.linear)
                .unwrap_or_else(|| from_rapier_vec3(body.linvel())),
            angular: ov
                .and_then(|o| o.angular)
                .unwrap_or_else(|| from_rapier_vec3(body.angvel())),
            center_of_mass,
            dynamic,
            inverse_mass: if dynamic && inverse_mass.is_finite() {
                inverse_mass
            } else {
                0.0
            },
        })
    })
}

/// The motion of rapier body `parent`; `None` when it is gone.
fn body_motion_from_rapier(
    world: &PhysicsWorld,
    parent: rapier3d::dynamics::RigidBodyHandle,
) -> Option<BodyMotion> {
    let body = world.bodies.get(parent)?;
    let inverse_mass = body.mass_properties().local_mprops.inv_mass;
    Some(BodyMotion {
        body: world.entity_of_body(parent),
        linear: from_rapier_vec3(body.linvel()),
        angular: from_rapier_vec3(body.angvel()),
        center_of_mass: from_rapier_vec3(body.center_of_mass()),
        dynamic: body.is_dynamic(),
        inverse_mass: if body.is_dynamic() && inverse_mass.is_finite() {
            inverse_mass
        } else {
            0.0
        },
    })
}

/// The contact of colliders `a` and `b` (collider entities) after the last step: the mean touching
/// point (or, when no point is within [`CONTACT_TOUCH_TOLERANCE`], the mean of the pair's predicted
/// points: the solver stops a fast body before its shapes meet), the normal from `a` towards `b`,
/// and both bodies' motion. `None` when either entity has no collider, the pair is not in the
/// narrow phase, or it has no contact point at all.
#[must_use]
pub fn contact_sample(world: &PhysicsWorld, a: Entity, b: Entity) -> Option<ContactSample> {
    let (pair, a_first) = pair_of(world, a, b)?;
    let (t, r) = pair.collider1_pose(world)?;
    // Touching points when there are any; otherwise every point of the pair (a speculative contact
    // the solver already pushed on: a fast body is stopped the step before its shapes meet).
    let mut sum = Vec3::ZERO;
    let mut normal = Vec3::ZERO;
    let mut points = 0u32;
    for touching_only in [true, false] {
        for manifold in pair.manifolds() {
            // A compound collider's manifold points are local to the touching sub-shape.
            let (st, sr) = manifold
                .subshape1
                .unwrap_or((Vec3::ZERO, regia_core::math::Quat::IDENTITY));
            let mut used = false;
            for point in manifold.points() {
                if touching_only && point.dist > CONTACT_TOUCH_TOLERANCE {
                    continue; // predicted, not touching
                }
                sum += t + r * (st + sr * point.local_p1);
                points += 1;
                used = true;
            }
            if used {
                normal += manifold.normal;
            }
        }
        if points > 0 {
            break;
        }
    }
    if points == 0 {
        return None;
    }
    let normal = normal.normalize_or_zero();
    if normal == Vec3::ZERO {
        return None;
    }
    let normal = if a_first { normal } else { -normal };
    Some(ContactSample {
        point: sum / points as f32,
        normal,
        points,
        motion_a: collider_body_motion(world, a)?,
        motion_b: collider_body_motion(world, b)?,
    })
}

/// The narrow-phase pair of entities `a` and `b`, and whether `a` owns its first collider. An
/// entity with several colliders and no single handle (a tiled terrain's tiles) is found through
/// the other entity's pairs (a handle lookup alone answers `None` for every contact with
/// streamed ground).
fn pair_of(world: &PhysicsWorld, a: Entity, b: Entity) -> Option<(PairRef<'_>, bool)> {
    match (world.collider_handle_of(a), world.collider_handle_of(b)) {
        (Some(handle_a), Some(handle_b)) => {
            let pair = world.contact_pair(handle_a, handle_b)?;
            let a_first = pair.collider1 == handle_a;
            Some((pair, a_first))
        }
        (Some(handle_a), None) => pair_with_entity(world, handle_a, b).map(|pair| {
            let a_first = pair.collider1 == handle_a;
            (pair, a_first)
        }),
        (None, Some(handle_b)) => pair_with_entity(world, handle_b, a).map(|pair| {
            let a_first = pair.collider1 != handle_b;
            (pair, a_first)
        }),
        (None, None) => None,
    }
}

/// Of `one`'s pairs, the one whose other collider belongs to `other`: the most touching points,
/// then the most points, the narrow phase's order on ties (deterministic for one history).
fn pair_with_entity(world: &PhysicsWorld, one: ColliderHandle, other: Entity) -> Option<PairRef<'_>> {
    let mut best: Option<(PairRef<'_>, (usize, usize))> = None;
    for pair in world.contact_pairs_with(one) {
        if world.entity_of_collider(pair.other(one)) != Some(other) {
            continue;
        }
        let mut score = (0usize, 0usize);
        for point in pair.points() {
            score.0 += usize::from(point.dist <= CONTACT_TOUCH_TOLERANCE);
            score.1 += 1;
        }
        if best.as_ref().is_none_or(|(_, s)| score > *s) {
            best = Some((pair, score));
        }
    }
    best.map(|(pair, _)| pair)
}

/// The normal impulse (N·s) that turned the relative normal velocity `approach_before` (m/s, positive
/// when closing) into `approach_after` for bodies with inverse masses `inverse_mass_a` and
/// `inverse_mass_b`: `max(0, before − after) / (1/m_a + 1/m_b)`, ignoring rotation. Zero when
/// neither body is dynamic or the pair did not slow down.
#[must_use]
pub fn normal_impulse(
    approach_before: f32,
    approach_after: f32,
    inverse_mass_a: f32,
    inverse_mass_b: f32,
) -> f32 {
    let inverse = inverse_mass_a.max(0.0) + inverse_mass_b.max(0.0);
    let change = approach_before - approach_after;
    if !(inverse.is_finite() && change.is_finite()) || inverse <= 0.0 || change <= 0.0 {
        return 0.0;
    }
    change / inverse
}

/// The world-space points of `a` and `b` nearest to each other, at the given poses (translation,
/// rotation). Both are the same point when the shapes touch or overlap. `None` when the gap is
/// wider than `max_gap` meters, for an invalid shape, a pose that is not finite or a pair the
/// query does not support.
#[must_use]
pub fn shape_closest_points(
    a: &ColliderShape,
    pose_a: (Vec3, Quat),
    b: &ColliderShape,
    pose_b: (Vec3, Quat),
    max_gap: f32,
) -> Option<(Vec3, Vec3)> {
    use rapier3d::parry::query::{ClosestPoints, closest_points};
    let finite = |p: (Vec3, Quat)| p.0.is_finite() && p.1.is_finite();
    if !finite(pose_a) || !finite(pose_b) || !max_gap.is_finite() {
        return None;
    }
    let shape_a = shape_to_shared_shape(a)?;
    let shape_b = shape_to_shared_shape(b)?;
    let at_a = to_rapier_pose(pose_a.0, pose_a.1 * shape_axis_rotation(a));
    let at_b = to_rapier_pose(pose_b.0, pose_b.1 * shape_axis_rotation(b));
    match closest_points(&at_a, &*shape_a, &at_b, &*shape_b, max_gap.max(0.0)).ok()? {
        ClosestPoints::Intersecting => Some((pose_a.0, pose_a.0)),
        ClosestPoints::WithinMargin(on_a, on_b) => Some((from_rapier_vec3(on_a), from_rapier_vec3(on_b))),
        ClosestPoints::Disjoint => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_closest_points_names_the_facing_surfaces() {
        use crate::components::ShapeAxis;

        let capsule = ColliderShape::Capsule {
            half_height: 0.9,
            radius: 0.3,
            axis: ShapeAxis::Y,
        };
        let plank = ColliderShape::Box {
            half_extents: Vec3::new(2.0, 0.25, 0.25),
        };
        let at = |x: f32, z: f32| (Vec3::new(x, 0.0, z), Quat::IDENTITY);
        // Beside one end of the plank: the nearest surface is its long face, not its center.
        let (on_capsule, on_plank) =
            shape_closest_points(&capsule, at(0.0, 0.0), &plank, at(1.5, 0.65), 0.2).expect("within 0.2 m");
        assert!(
            (on_capsule.z - 0.3).abs() < 1e-4 && on_capsule.x.abs() < 1e-3,
            "{on_capsule:?}"
        );
        assert!(
            (on_plank.z - 0.4).abs() < 1e-4 && on_plank.x.abs() < 1e-3,
            "{on_plank:?}"
        );
        assert_eq!(
            shape_closest_points(&capsule, at(0.0, 0.0), &plank, at(1.5, 0.65), 0.05),
            None
        );
        let (a, b) =
            shape_closest_points(&capsule, at(0.0, 0.0), &plank, at(1.5, 0.4), 0.05).expect("overlap");
        assert_eq!(a, b);
    }

    #[test]
    fn point_velocity_adds_the_spin() {
        let motion = BodyMotion {
            linear: Vec3::new(1.0, 0.0, 0.0),
            angular: Vec3::new(0.0, 0.0, 2.0),
            center_of_mass: Vec3::new(0.0, 1.0, 0.0),
            ..BodyMotion::default()
        };
        // The bottom of a ball spinning about +z: ω × (0, −1, 0) = (2, 0, 0), plus 1 m/s forward.
        let v = motion.velocity_at(Vec3::ZERO);
        assert!((v - Vec3::new(3.0, 0.0, 0.0)).length() < 1e-6, "{v:?}");
        assert_eq!(motion.velocity_at(motion.center_of_mass), motion.linear);
    }

    /// A ball spawned before a fixed box ground rests on it. The box outranks the ball as a
    /// contact shape, so on a backend that orders a contact by shape kind the contact's first
    /// shape is the later body; the sample must still sit on the ground's top face, with the
    /// normal pointing from the first entity named towards the second.
    #[test]
    fn a_ball_spawned_before_its_ground_samples_the_touching_point() {
        use crate::{Collider, ColliderShape, RigidBody};
        use regia_scene::Transform;

        let mut app = regia_app::App::new();
        app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs_f64(1.0 / 60.0),
        ));
        let mut fixed = regia_app::FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed).add_plugins(crate::PhysicsPlugin);
        let ball = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 0.6, 0.0)),
                RigidBody::dynamic(),
                Collider {
                    shape: ColliderShape::Sphere { radius: 0.5 },
                    ..Collider::default()
                },
            ))
            .id();
        let ground = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::new(5.0, 0.5, 5.0),
                    },
                    ..Collider::default()
                },
            ))
            .id();
        for _ in 0..60 {
            app.update();
        }
        let physics = app.world().resource::<PhysicsWorld>();
        let sample = contact_sample(physics, ball, ground).expect("the ball rests on the ground");
        assert!(
            sample.normal.y < -0.9,
            "ball → ground points down: {:?}",
            sample.normal
        );
        assert!(
            sample.point.y.abs() < 0.05,
            "touching on the ground's top face: {:?}",
            sample.point
        );
        let back = contact_sample(physics, ground, ball).expect("either order");
        assert!(back.normal.y > 0.9, "ground → ball points up: {:?}", back.normal);
        assert!(back.point.y.abs() < 0.05, "{:?}", back.point);
    }

    #[test]
    fn normal_impulse_uses_the_reduced_mass() {
        // A 2 kg body stopping from 3 m/s against the ground: 6 N·s.
        assert!((normal_impulse(3.0, 0.0, 0.5, 0.0) - 6.0).abs() < 1e-6);
        // Two 2 kg bodies closing at 3 m/s and stopping: reduced mass 1 kg, 3 N·s.
        assert!((normal_impulse(3.0, 0.0, 0.5, 0.5) - 3.0).abs() < 1e-6);
        assert_eq!(normal_impulse(0.0, 1.0, 0.5, 0.0), 0.0, "separating: no impulse");
        assert_eq!(normal_impulse(3.0, 0.0, 0.0, 0.0), 0.0, "two fixed bodies");
    }

    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    #[test]
    fn contact_sample_and_motion_never_materialize_compat_views() {
        use crate::{Collider, ColliderShape, RigidBody, Velocity};
        use regia_scene::Transform;

        let mut app = regia_app::App::new();
        app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs_f64(1.0 / 60.0),
        ));
        let mut fixed = regia_app::FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed).add_plugins(crate::PhysicsPlugin);
        let ground = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::new(10.0, 0.5, 10.0),
                    },
                    ..Collider::default()
                },
            ))
            .id();
        let ball = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 0.25, 0.0)),
                RigidBody {
                    can_sleep: false,
                    ..RigidBody::dynamic()
                },
                Collider {
                    shape: ColliderShape::Sphere { radius: 0.25 },
                    ..Collider::default()
                },
                Velocity {
                    linear: Vec3::new(2.0, 0.0, 0.0),
                    angular: Vec3::new(0.0, 0.0, -8.0),
                },
            ))
            .id();
        for _ in 0..30 {
            app.update();
        }
        let physics = app.world().resource::<PhysicsWorld>();
        let sample = contact_sample(physics, ball, ground).expect("rolling ball contacts ground");
        let motion_ball = collider_body_motion(physics, ball).expect("ball motion");
        let motion_ground = collider_body_motion(physics, ground).expect("ground motion");
        assert_eq!(physics.bodies.compat_materializations(), 0);
        assert_eq!(physics.colliders.compat_materializations(), 0);
        assert_eq!(sample.motion_a, motion_ball);
        assert_eq!(sample.motion_b, motion_ground);
        // Materialize compat views afterwards and confirm parity.
        let ball_handle = physics.body_handle_of(ball).expect("ball body handle");
        let ground_handle = physics.body_handle_of(ground).expect("ground body handle");
        let raw_ball = body_motion_from_rapier(physics, ball_handle).expect("raw ball motion");
        let raw_ground = body_motion_from_rapier(physics, ground_handle).expect("raw ground motion");
        assert_eq!(motion_ball, raw_ball);
        assert_eq!(motion_ground, raw_ground);
    }
}
