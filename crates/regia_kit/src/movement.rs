// SPDX-License-Identifier: MPL-2.0
//! 3D movement (spec 143 § 4.2): a kinematic mover with gravity, jumping and ground contact, and a
//! camera that follows it.
//!
//! [`KitMover3d`] integrates its entity's `Transform` once per fixed step from [`KitMoveInput`]:
//! horizontal velocity follows the input (world axes for `ThirdPerson` and `TopDown`, the entity's
//! own heading for `FirstPerson`), gravity pulls it down, and a jump sets the upward speed while
//! grounded. The ground is the nearest collider straight below the feet (a `PhysicsWorld` ray that
//! skips sensors and the mover itself) or [`crate::KitSettings::ground_plane`], whichever is higher.
//! The mover raises `landed`, `jumped` and `fell_out`, and mirrors `grounded` into its blackboard
//! (condition `Key("entity/grounded")`). It is not a physics body: it does not push or slide along
//! walls; a game that needs collision response uses the physics character controller.
//!
//! [`KitCameraFollow`] is presentation: it moves a camera entity toward its target in `Update`.

use regia_ai::BbValue;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_physics::PhysicsWorld;
use regia_physics::queries::{QueryFilter, WorldQueries};
use regia_scene::Transform;

use crate::KitSettings;
use crate::events::{self, FELL_OUT, JUMPED, LANDED};
use crate::input::KitMoveInput;

/// How a [`KitMover3d`] maps its move axis to world directions.
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[reflect(Default)]
pub enum KitMoveStyle {
    /// Forward is the entity's own heading (its rotation about Y).
    FirstPerson,
    /// Forward is world -Z, right is world +X (a camera behind the player).
    #[default]
    ThirdPerson,
    /// Forward is world -Z, right is world +X (a camera above the player).
    TopDown,
}

/// A kinematic 3D mover (module docs).
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct KitMover3d {
    /// How the move axis maps to world directions.
    pub style: KitMoveStyle,
    /// Horizontal speed at full input, meters per second.
    pub speed: f32,
    /// Upward speed a jump starts with, meters per second.
    pub jump: f32,
    /// Downward acceleration, meters per second squared.
    pub gravity: f32,
    /// Distance from the entity's origin down to its feet, meters.
    pub foot_offset: f32,
    /// Off: input is ignored (`kit::SetMoveEnabled`); gravity still applies.
    pub enabled: bool,
    /// The current velocity (written by the kit; `kit::Launch` adds to it).
    pub velocity: Vec3,
    /// Whether the feet are on the ground (written by the kit).
    pub grounded: bool,
    /// Whether `fell_out` was raised and the mover has not come back above the threshold.
    pub fell_out: bool,
}

impl Default for KitMover3d {
    fn default() -> Self {
        Self {
            style: KitMoveStyle::ThirdPerson,
            speed: 5.0,
            jump: 6.0,
            gravity: 20.0,
            foot_offset: 0.0,
            enabled: true,
            velocity: Vec3::ZERO,
            grounded: false,
            fell_out: false,
        }
    }
}

/// The horizontal part of a `kit::Launch`, meters per second. The mover adds it to its walk until it
/// stands on the ground or is teleported. Not saved: a game loaded in the middle of a launch falls
/// straight on.
#[derive(Component, Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct LaunchCarry(pub Vec3);

/// Moves a camera entity toward `target` plus `offset` and turns it to look at the target. A
/// presentation component: it runs in `Update` on every peer.
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct KitCameraFollow {
    /// The entity followed.
    pub target: Option<Entity>,
    /// The camera position relative to the target, meters.
    pub offset: Vec3,
    /// How fast the camera catches up, per second (0 snaps).
    pub smoothing: f32,
}

impl Default for KitCameraFollow {
    fn default() -> Self {
        Self {
            target: None,
            offset: Vec3::new(0.0, 4.0, 8.0),
            smoothing: 8.0,
        }
    }
}

/// How far above the feet the ground ray starts at least, so a mover that sank into a step finds its
/// top.
const STEP_UP: f32 = 0.5;
/// How close the feet must be to the ground to count as standing on it.
const GROUND_SNAP: f32 = 0.05;

/// The world direction of a move axis for `style` and the entity's `rotation`.
#[must_use]
pub fn move_direction(style: KitMoveStyle, rotation: Quat, axis: regia_core::math::Vec2) -> Vec3 {
    let (right, forward) = match style {
        KitMoveStyle::FirstPerson => {
            let f = rotation * Vec3::NEG_Z;
            let f = Vec3::new(f.x, 0.0, f.z).normalize_or(Vec3::NEG_Z);
            (Vec3::new(-f.z, 0.0, f.x), f)
        }
        KitMoveStyle::ThirdPerson | KitMoveStyle::TopDown => (Vec3::X, Vec3::NEG_Z),
    };
    right * axis.x + forward * axis.y
}

/// The ground height under `feet` (`None`: nothing below within `reach`). `reach` also covers this
/// step's fall, so the ray starts no lower than where the feet were and a fast fall cannot pass a
/// thin floor between two steps.
fn ground_below(world: &World, entity: Entity, feet: Vec3, reach: f32, plane: Option<f32>) -> Option<f32> {
    let exclude = [entity];
    let hit = world.get_resource::<PhysicsWorld>().and_then(|pw| {
        let queries = WorldQueries {
            world: pw,
            layers: world.get_resource::<regia_physics::PhysicsLayers>(),
        };
        let above = STEP_UP.max(reach);
        let origin = feet + Vec3::Y * above;
        queries
            .raycast(
                origin,
                Vec3::NEG_Y,
                above + reach,
                QueryFilter::new().exclude_sensors().exclude_entities(&exclude),
            )
            .map(|h| h.point.y)
    });
    let plane = plane.filter(|&h| feet.y <= h + STEP_UP);
    match (hit, plane) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Step system: integrates every [`KitMover3d`] (module docs).
pub(crate) fn kit_movement(
    world: &mut World,
    movers: &mut QueryState<Entity, (With<KitMover3d>, With<Transform>)>,
    mut work: Local<Vec<Entity>>,
) {
    let _span = tracing::trace_span!("kit.movement").entered();
    if crate::game_flow::paused(world) {
        return;
    }
    let dt = crate::fixed_dt(world);
    let settings = world.get_resource::<KitSettings>().cloned().unwrap_or_default();
    work.clear();
    work.extend(movers.iter(world));
    work.sort_unstable_by_key(|e| e.to_bits());
    for &entity in work.iter() {
        let (Some(mut mover), Some(transform)) = (
            world.get::<KitMover3d>(entity).cloned(),
            world.get::<Transform>(entity).copied(),
        ) else {
            continue;
        };
        let input = world.get::<KitMoveInput>(entity).copied().unwrap_or_default();
        let carry = world.get::<LaunchCarry>(entity).copied();
        let mut raised_jump = None;
        if mover.enabled {
            let dir = move_direction(mover.style, transform.rotation, input.axis);
            mover.velocity.x = dir.x * mover.speed;
            mover.velocity.z = dir.z * mover.speed;
            if let Some(LaunchCarry(carry)) = carry {
                mover.velocity += carry;
            }
            if input.jump && mover.grounded {
                mover.velocity.y = mover.jump;
                mover.grounded = false;
                raised_jump = Some(mover.jump);
            }
        } else if mover.grounded {
            mover.velocity.x = 0.0;
            mover.velocity.z = 0.0;
        }
        let was_grounded = mover.grounded;
        mover.velocity.y -= mover.gravity * dt;
        let mut pos = transform.translation + mover.velocity * dt;
        let feet = pos - Vec3::Y * mover.foot_offset;
        let fall = (-mover.velocity.y * dt).max(0.0);
        let mut landed = None;
        mover.grounded = false;
        if mover.velocity.y <= 0.0
            && let Some(ground) = ground_below(world, entity, feet, fall + GROUND_SNAP, settings.ground_plane)
            && feet.y <= ground + GROUND_SNAP
        {
            pos.y = ground + mover.foot_offset;
            if !was_grounded {
                landed = Some(-mover.velocity.y);
            }
            mover.velocity.y = 0.0;
            mover.grounded = true;
        }
        let below = pos.y - mover.foot_offset < settings.fell_out_y;
        let fell = !mover.fell_out && below;
        if fell {
            mover.fell_out = true;
        } else if mover.fell_out && !below {
            mover.fell_out = false;
        }
        let grounded = mover.grounded;
        if grounded && carry.is_some() {
            world.entity_mut(entity).remove::<LaunchCarry>();
        }
        if let Some(mut t) = world.get_mut::<Transform>(entity) {
            t.translation = pos;
        }
        if let Some(mut m) = world.get_mut::<KitMover3d>(entity)
            && *m != mover
        {
            *m = mover;
        }
        if let Some(speed) = raised_jump {
            events::raise(world, entity, JUMPED, None, Some(BbValue::Float(speed)), None);
        }
        if let Some(speed) = landed {
            events::raise(world, entity, LANDED, None, Some(BbValue::Float(speed)), None);
        }
        if fell {
            events::raise(world, entity, FELL_OUT, None, None, None);
        }
        events::mirror(world, entity, "grounded", &BbValue::Bool(grounded));
    }
}

/// Presentation system: moves every [`KitCameraFollow`] camera toward its target.
pub(crate) fn kit_camera_follow(
    time: Res<regia_app::Time>,
    targets: Query<&Transform, Without<KitCameraFollow>>,
    mut cameras: Query<(&KitCameraFollow, &mut Transform)>,
) {
    let _span = tracing::trace_span!("kit.camera_follow").entered();
    let dt = time.delta_secs();
    for (follow, mut transform) in &mut cameras {
        let Some(target) = follow.target.and_then(|t| targets.get(t).ok()) else {
            continue;
        };
        let goal = target.translation + follow.offset;
        let blend = if follow.smoothing <= 0.0 {
            1.0
        } else {
            1.0 - (-follow.smoothing * dt).exp()
        };
        let next = transform.translation.lerp(goal, blend);
        let look = target.translation - next;
        let rotation = if look.length_squared() > 1e-6 {
            let yaw = (-look.x).atan2(-look.z);
            let pitch = look.y.atan2(Vec3::new(look.x, 0.0, look.z).length());
            Quat::from_euler(regia_core::math::EulerRot::YXZ, yaw, pitch, 0.0)
        } else {
            transform.rotation
        };
        if transform.translation != next || transform.rotation != rotation {
            transform.translation = next;
            transform.rotation = rotation;
        }
    }
}
