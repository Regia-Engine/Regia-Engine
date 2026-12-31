// SPDX-License-Identifier: MPL-2.0
//! Kinematic character controller (specs/15 § 4).
//!
//! Wraps rapier's `KinematicCharacterController`: `move_character` sweeps a capsule through
//! the world with autostep, slope limits, snap-to-ground, slide and a skin width
//! (`offset`), then applies impulses to the dynamic bodies it ran into (proportional to
//! the character's mass). Regia Engine adds the ground report (entity, normal, velocity at the
//! character's position — so moving *and rotating* platforms carry the character), ceiling
//! detection and a pre-move ground probe so a character standing still stays grounded.
//!
//! The framework's `CollisionQuery` adapter (`regia_framework::character`) calls
//! [`move_character`] and writes the [`CharacterGround`](crate::CharacterGround) state; the
//! movement state machine itself lives in the framework.
//!
//! Provenance: rapier3d `control::KinematicCharacterController` public API (Apache-2.0);
//! ground-velocity-at-point `v + ω × (point − center of mass)` is the standard rigid-body
//! point-velocity formula (`RigidBody::velocity_at_point`; `v` is the center-of-mass velocity).

#[cfg(test)]
use rapier3d::control::{CharacterCollision, CharacterLength, KinematicCharacterController};
#[cfg(test)]
use rapier3d::pipeline::QueryFilter;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;

use crate::components::{BodyHandle, CharacterBody};
use crate::convert::from_rapier_vec3;
#[cfg(test)]
use crate::convert::to_rapier_pose;
use crate::world::PhysicsWorld;
/// The result of one character move (spec 15 § 4).
#[derive(Debug, Clone)]
pub struct CharacterMove {
    /// The world-space translation to apply to the character's transform. It already
    /// includes the ground platform's motion this step (`ground_velocity * dt`), except from
    /// [`move_anchored_character`].
    pub translation: Vec3,
    /// Whether the character rests on ground after the move.
    pub grounded: bool,
    /// The ground surface normal (world space, up-ish when grounded).
    pub ground_normal: Vec3,
    /// The entity whose collider is the ground (placeholder if none).
    pub ground_entity: Entity,
    /// The ground body's velocity at the character's position (m/s). Informational: the
    /// platform's motion is already part of `translation`, so adding `ground_velocity * dt`
    /// again would move the character twice as far.
    pub ground_velocity: Vec3,
    /// The ground body's yaw rate (rad/s).
    pub ground_yaw_rate: f32,
    /// Whether the character's head touched a ceiling.
    pub ceiling_hit: bool,
    /// Whether the character is sliding down a too-steep slope.
    pub sliding: bool,
    /// Every entity whose collider the move touched (including walls and ceiling).
    pub hits: Vec<Entity>,
}

/// Moves a capsule character through the world, resolving collisions (spec 15 § 4).
///
/// `pose` is the capsule's world pose (centre); `desired_translation` is where gameplay
/// wants to go this step. `max_slope_climb_angle`, `step_height` and `snap_to_ground` come
/// from the framework's movement settings; the rest from `settings` ([`CharacterBody`]).
/// `exclude_body` names the character's own rigid body (its collider is ignored by the
/// sweep, the ground probe and the push impulses — the classic setup where a gameplay
/// capsule body exists only so sensors can see the character).
///
/// `dt` is the duration of the whole fixed step this move belongs to (it sets the push
/// impulse target, `remaining_translation / dt`). `carry_dt` is this move's own share of
/// that step for the additive moving-platform carry (`ground_velocity * carry_dt`): a caller
/// that splits one step's motion into several sub-moves (root-motion quanta) passes
/// `carry_dt = dt / quanta` per sub-move so the carry totals one step, while the impulses
/// stay scaled to the whole step.
///
/// Over moving kinematic ground the move has two parts (ADR-5972): the character first moves
/// with the ground, stopping at whatever does not move with it, and then makes its own move over
/// the ground as [`move_anchored_character`] does. The ground carries the character once,
/// whatever its sweep touches.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all, target = "regia_physics")]
pub fn move_character(
    world: &mut PhysicsWorld,
    settings: &CharacterBody,
    radius: f32,
    half_height: f32,
    pose: (Vec3, Quat),
    desired_translation: Vec3,
    max_slope_climb_angle: f32,
    step_height: f32,
    snap_to_ground: f32,
    exclude_body: Option<BodyHandle>,
    dt: f32,
    carry_dt: f32,
) -> CharacterMove {
    let exclude_body = exclude_body.map(|h| h.to_handle());
    {
        crate::backend::phys_v2_character::move_character_v2(
            world,
            crate::backend::phys_v2_character::CharacterSweepInput {
                settings,
                radius,
                half_height,
                pose,
                desired_translation,
                max_slope_climb_angle,
                step_height,
                snap_to_ground,
                exclude_body,
                dt,
                carry_dt,
                carried_by_ground: true,
                unpushed: &[],
            },
        )
    }
}
/// [`move_character`] for a character its caller keeps on the ground itself (spec 73 § 6.6): the
/// ground is reported as usual, but its motion is not part of the move. The move runs as if the
/// ground stood still at its pose: it leaves out the carry [`move_character`] adds, and also
/// the carry rapier's controller adds on its own for kinematic ground once its cast has stopped
/// at a contact (ADR-5972). The same move over a kinematic body that moves and over one that
/// stands still gives the same translation. That holds for every kinematic body the sweep
/// touches, not only the ground: one that moves into the character does not push it in this
/// move.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all, target = "regia_physics")]
pub fn move_anchored_character(
    world: &mut PhysicsWorld,
    settings: &CharacterBody,
    radius: f32,
    half_height: f32,
    pose: (Vec3, Quat),
    desired_translation: Vec3,
    max_slope_climb_angle: f32,
    step_height: f32,
    snap_to_ground: f32,
    exclude_body: Option<BodyHandle>,
    dt: f32,
    carry_dt: f32,
) -> CharacterMove {
    let exclude_body = exclude_body.map(|h| h.to_handle());
    {
        crate::backend::phys_v2_character::move_character_v2(
            world,
            crate::backend::phys_v2_character::CharacterSweepInput {
                settings,
                radius,
                half_height,
                pose,
                desired_translation,
                max_slope_climb_angle,
                step_height,
                snap_to_ground,
                exclude_body,
                dt,
                carry_dt,
                carried_by_ground: false,
                unpushed: &[],
            },
        )
    }
}
/// [`move_character`] (`anchored == false`) or [`move_anchored_character`] (`anchored == true`)
/// that leaves the bodies in `unpushed` without an impulse, because the caller pushes them itself.
/// They still block, carry and are reported like any other body, and every other body is pushed as
/// usual. With an empty `unpushed` the move and its impulses are exactly the plain function's.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all, target = "regia_physics")]
pub fn move_character_unpushed(
    world: &mut PhysicsWorld,
    settings: &CharacterBody,
    radius: f32,
    half_height: f32,
    pose: (Vec3, Quat),
    desired_translation: Vec3,
    max_slope_climb_angle: f32,
    step_height: f32,
    snap_to_ground: f32,
    exclude_body: Option<BodyHandle>,
    dt: f32,
    carry_dt: f32,
    anchored: bool,
    unpushed: &[BodyHandle],
) -> CharacterMove {
    let exclude_body = exclude_body.map(|h| h.to_handle());
    crate::backend::phys_v2_character::move_character_v2(
        world,
        crate::backend::phys_v2_character::CharacterSweepInput {
            settings,
            radius,
            half_height,
            pose,
            desired_translation,
            max_slope_climb_angle,
            step_height,
            snap_to_ground,
            exclude_body,
            dt,
            carry_dt,
            carried_by_ground: !anchored,
            unpushed,
        },
    )
}
/// The geometry of one [`step_over_stair`] attempt.
#[cfg(test)]
struct StairStep {
    /// The horizontal part of the desired move (world space, metres).
    horizontal: Vec3,
    /// How far along `horizontal` the controller's own move got.
    blocked_advance: f32,
    /// Highest step to climb (metres).
    step_height: f32,
    /// Free width the step must offer ahead of the character (metres).
    min_width: f32,
    /// The controller's skin width (metres).
    offset: f32,
    /// Cosine of the steepest walkable slope.
    ground_up: f32,
    /// The time the raised move's controller may carry the character with kinematic ground
    /// over, seconds: the fixed step, or 0 for an anchored move (ADR-5972).
    dt: f32,
}
/// Climbs a stair rapier's autostep left the character stuck at (ADR-1387): casts the capsule
/// up by at most `step_height`, sweeps the horizontal move from there and casts it back down.
/// The step is taken only when the raised capsule has `min_width` of room ahead, walkable
/// ground lies under that point within the rise (the same tests rapier's autostep makes), the
/// raised move gets further than the blocked one, and the capsule lands on walkable footing:
/// a short move that would leave it on the stair's edge is lengthened up to `min_width` (the
/// step then carries the character a little further than asked, like rapier's own nudge). The
/// capsule never ends below its start. Returns the translation of the raised sweep and
/// writes that sweep's collisions into `collisions` (cleared on every attempt).
#[cfg(test)]
fn step_over_stair(
    world: &PhysicsWorld,
    filter: QueryFilter<'_>,
    controller: &KinematicCharacterController,
    shape: &dyn rapier3d::geometry::Shape,
    start: &rapier3d::math::Pose,
    step: StairStep,
    collisions: &mut Vec<CharacterCollision>,
) -> Option<Vec3> {
    {
        let _ = (filter, collisions);
        let mut hits = Vec::new();
        crate::backend::phys_v2_character::step_over_stair_v2(
            world,
            shape,
            start,
            crate::backend::phys_v2_character::StairSweepInput {
                horizontal: step.horizontal,
                blocked_advance: step.blocked_advance,
                step_height: step.step_height,
                min_width: step.min_width,
                offset: step.offset,
                slide: controller.slide,
                max_slope_climb_angle: controller.max_slope_climb_angle,
                min_slope_slide_angle: controller.min_slope_slide_angle,
                ground_up: step.ground_up,
                dt: step.dt,
                exclude_body: filter.exclude_rigid_body,
            },
            &mut hits,
        )
    }
}
/// Whether a capsule (`radius`, `half_height`, centred at `center`, upright) can rise by
/// `rise` metres plus the skin `offset` without touching a non-sensor collider (spec 93
/// § 2.2: a crouched character standing up). `exclude_body` is the character's own body.
/// Contacts the capsule already has and moves away from (the floor) do not count.
pub fn capsule_has_headroom(
    world: &PhysicsWorld,
    radius: f32,
    half_height: f32,
    center: Vec3,
    rise: f32,
    offset: f32,
    exclude_body: Option<BodyHandle>,
) -> bool {
    let exclude_body = exclude_body.map(|h| h.to_handle());
    {
        crate::backend::phys_v2_character::capsule_has_headroom_v2(
            world,
            radius,
            half_height,
            center,
            rise,
            offset,
            exclude_body,
        )
    }
}

/// The velocity of a collider's parent body at `point` (m/s): `v + ω × r` (spec 15 § 4
/// moving/rotating platform support). Rapier's `linvel` is the velocity of the center of mass, so
/// `r` runs from the center of mass, not from the body origin.
pub(crate) fn ground_point_velocity(
    world: &PhysicsWorld,
    collider: rapier3d::geometry::ColliderHandle,
    point: Vec3,
) -> Vec3 {
    {
        let v2 = world.backend.v2.read();
        let Some(parent) = v2.store.collider(collider).and_then(|c| c.parent) else {
            return Vec3::ZERO;
        };
        if world.bodies.has_pending_change_for(parent)
            && let Some(Some(vel)) = world.bodies.with_existing_compat(|store| {
                let body = store.set.get(parent)?;
                let linvel = from_rapier_vec3(body.linvel());
                let angvel = from_rapier_vec3(body.angvel());
                let com = from_rapier_vec3(body.center_of_mass());
                Some(linvel + angvel.cross(point - com))
            })
        {
            return vel;
        }
        v2.body_point_velocity(parent, point).unwrap_or(Vec3::ZERO)
    }
}
/// The yaw rate of a collider's parent body (rad/s around world up).
pub(crate) fn ground_yaw(world: &PhysicsWorld, collider: rapier3d::geometry::ColliderHandle) -> f32 {
    {
        let v2 = world.backend.v2.read();
        let Some(parent) = v2.store.collider(collider).and_then(|c| c.parent) else {
            return 0.0;
        };
        if world.bodies.has_pending_change_for(parent)
            && let Some(Some(yaw)) = world
                .bodies
                .with_existing_compat(|store| store.set.get(parent).map(|body| body.angvel().y))
        {
            return yaw;
        }
        v2.body_yaw_rate(parent).unwrap_or(0.0)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn character_move_defaults() {
        let m = CharacterMove {
            translation: Vec3::ZERO,
            grounded: false,
            ground_normal: Vec3::Y,
            ground_entity: Entity::PLACEHOLDER,
            ground_velocity: Vec3::ZERO,
            ground_yaw_rate: 0.0,
            ceiling_hit: false,
            sliding: false,
            hits: Vec::new(),
        };
        assert!(!m.grounded);
        assert_eq!(m.ground_normal, Vec3::Y);
    }
    /// The clearance on the raised step is `min_width`, as the docs and rapier's own autostep
    /// test, not the whole desired move: a 0.40 m move at a stair whose 0.35 m tread ends at a
    /// wall climbs it.
    #[test]
    fn a_long_move_climbs_a_tread_that_ends_within_the_move() {
        use crate::components::{Collider, ColliderShape, RigidBody};
        use regia_app::{App, FixedTime, TimeUpdateStrategy};
        use regia_scene::Transform;

        const RADIUS: f32 = 0.3;
        const HALF_HEIGHT: f32 = 0.6;
        const OFFSET: f32 = 0.02;
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs_f64(1.0 / 60.0),
        ));
        let mut fixed = FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed).add_plugins(crate::PhysicsPlugin);
        let mut static_box = |half: Vec3, centre: Vec3| {
            app.world_mut().spawn((
                Transform::from_translation(centre),
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Box { half_extents: half },
                    ..Collider::default()
                },
            ));
        };
        // Ground at y = 0; a 0.15 m riser at x = 0.5, then a 0.35 m tread up to a wall at
        // x = 0.85 (tall, so the raised capsule cannot pass over it the way its rounded bottom
        // clears a low riser's corner).
        static_box(Vec3::new(20.0, 0.5, 20.0), Vec3::new(0.0, -0.5, 0.0));
        static_box(Vec3::new(2.25, 0.075, 3.0), Vec3::new(2.75, 0.075, 0.0));
        static_box(Vec3::new(2.075, 0.75, 3.0), Vec3::new(2.925, 0.75, 0.0));
        for _ in 0..5 {
            app.update();
        }
        let world = app.world().resource::<PhysicsWorld>();
        let shape = rapier3d::geometry::SharedShape::capsule_y(HALF_HEIGHT, RADIUS);
        let controller = KinematicCharacterController {
            offset: CharacterLength::Absolute(OFFSET),
            ..KinematicCharacterController::default()
        };
        // Stopped 1 cm outside the skin width in front of the first riser, standing on the
        // ground (where the controller's sweep leaves it; exactly at the skin width the upward
        // cast already counts the riser face as a hit).
        let start = to_rapier_pose(
            Vec3::new(0.5 - RADIUS - OFFSET - 0.01, HALF_HEIGHT + RADIUS + OFFSET, 0.0),
            Quat::IDENTITY,
        );
        let mut collisions = Vec::new();
        let stepped = step_over_stair(
            world,
            QueryFilter::default(),
            &controller,
            &*shape,
            &start,
            StairStep {
                horizontal: Vec3::new(0.40, 0.0, 0.0),
                blocked_advance: 0.0,
                step_height: 0.2,
                min_width: 0.15,
                offset: OFFSET,
                ground_up: 0.64,
                dt: 1.0 / 60.0,
            },
            &mut collisions,
        );
        let translation = stepped.expect("the 0.35 m tread has min_width of room: climb");
        assert!(
            (translation.y - 0.15).abs() < 0.03,
            "risen by the 0.15 m riser: {translation:?}"
        );
        assert!(
            translation.x > 0.15 && translation.x < 0.37,
            "onto the tread, short of the wall: {translation:?}"
        );

        // A tread narrower than min_width is still refused (the existing contract).
        let narrow = step_over_stair(
            world,
            QueryFilter::default(),
            &controller,
            &*shape,
            &start,
            StairStep {
                horizontal: Vec3::new(0.40, 0.0, 0.0),
                blocked_advance: 0.0,
                step_height: 0.2,
                min_width: 0.40,
                offset: OFFSET,
                ground_up: 0.64,
                dt: 1.0 / 60.0,
            },
            &mut collisions,
        );
        assert!(narrow.is_none(), "{narrow:?}");
    }
}
