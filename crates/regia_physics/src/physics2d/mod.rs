// SPDX-License-Identifier: MPL-2.0
//! 2D rigid-body physics backed by `regia_phys_core` in planar (XY) mode (`docs/specs/22-tier2.md`
//! § T2.10, ADR-15433, ADR-15739), behind the `physics2d` cargo feature.
//!
//! The ECS surface mirrors the 3D wrapper: [`RigidBody2d`] (reusing [`BodyKind`]), [`Collider2d`]
//! with [`ColliderShape2d`], [`Velocity2d`], [`TilemapCollider2d`], [`Joint2d`],
//! [`CharacterBody2d`] with [`move_character_2d`], the [`PhysicsWorld2d`] resource with full 2D
//! spatial queries, and [`Collision2d`] / [`Trigger2d`] messages.
//!
//! [`Physics2dPlugin`] runs the chain in `FixedUpdate` (`Physics2dStep`): removals → additions
//! (bodies, colliders, tilemaps, joints) → kinematic targets and velocity edits → one planar
//! `regia_phys_core` step at `FixedTime` dt → contact/sensor messages → pose/velocity write-back
//! into `Transform` (x, y and the rotation about Z; z is kept as the draw order).
//!
//! Determinism: runs in `regia_phys_core`'s `Mode::Strict` by default (bit-exact across x86_64
//! and aarch64), using deterministic transcendentals and canonical arrival/handle order rather
//! than thread-timing-dependent ECS entity ids (ADR-1347).

pub mod character;
pub mod joints;
pub mod queries;
pub mod shapes;
pub mod tilemap;
pub mod world;

pub use character::{CharacterBody2d, CharacterMove2d, capsule_has_headroom_2d, move_character_2d};
pub use joints::{Joint2d, Joint2dHandle, Joint2dKind, Joint2dMotor, Joint2dSpring, RawJoint2dHandle};
pub use queries::{ClosestPoint2d, QueryFilter2d, RaycastHit2d, ShapeCastHit2d};
pub use shapes::{ColliderShape2d, MAX_POLYLINE_POINTS, OutlineChain2d};
pub use tilemap::{DEFAULT_TILEMAP_CHUNK_SIZE, TileCell2d, TilemapCollider2d, build_tilemap_chunk_shape};
pub use world::{
    Aabb2dView, Body2dStore, Body2dView, Collider2dStore, Collider2dView, IntegrationParameters2d,
    PhysicsWorld2d, RawBody2dHandle, RawCollider2dHandle, Rotation2dView, World2dView,
};

use regia_app::prelude::*;
use regia_core::math::Vec2;
use regia_scene::Transform;
use regia_scene::layers::LayerParked;

use crate::components::BodyKind;

use self::world::{angle_of, quat_from_z};

/// A 2D rigid body. Its pose comes from the entity's `Transform` (x, y, rotation about Z).
#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component, Default)]
#[require(Transform, Velocity2d)]
pub struct RigidBody2d {
    /// Dynamic, kinematic (driven by its `Transform`) or static.
    pub kind: BodyKind,
    /// Linear damping.
    pub linear_damping: f32,
    /// Angular damping.
    pub angular_damping: f32,
    /// Gravity multiplier.
    pub gravity_scale: f32,
    /// Continuous collision detection (fast bodies).
    pub ccd: bool,
    /// Never rotates (characters).
    pub lock_rotation: bool,
}

impl Default for RigidBody2d {
    fn default() -> Self {
        Self {
            kind: BodyKind::Dynamic,
            linear_damping: 0.0,
            angular_damping: 0.0,
            gravity_scale: 1.0,
            ccd: false,
            lock_rotation: false,
        }
    }
}

/// A 2D collider. On an entity with a [`RigidBody2d`] it is attached to that body; otherwise it is
/// static at the entity's `Transform`.
#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component, Default)]
#[require(Transform)]
pub struct Collider2d {
    /// Shape.
    pub shape: ColliderShape2d,
    /// Offset from the entity origin.
    pub offset: Vec2,
    /// Friction coefficient.
    pub friction: f32,
    /// Restitution (bounciness).
    pub restitution: f32,
    /// Density (mass = density × area).
    pub density: f32,
    /// Reports overlaps without a physical response.
    pub sensor: bool,
}

impl Default for Collider2d {
    fn default() -> Self {
        Self {
            shape: ColliderShape2d::default(),
            offset: Vec2::ZERO,
            friction: 0.5,
            restitution: 0.0,
            density: 1.0,
            sensor: false,
        }
    }
}

impl Collider2d {
    /// A box collider of `width`×`height`.
    #[must_use]
    pub fn cuboid(width: f32, height: f32) -> Self {
        Self {
            shape: ColliderShape2d::Cuboid {
                half_extents: Vec2::new(width, height) * 0.5,
            },
            ..Self::default()
        }
    }

    /// A circle collider.
    #[must_use]
    pub fn ball(radius: f32) -> Self {
        Self {
            shape: ColliderShape2d::Ball { radius },
            ..Self::default()
        }
    }
}

/// Linear (units/s) and angular (rad/s) velocity of a 2D body. Written back after every step;
/// a change made by gameplay is pushed into the simulation before the next step.
#[derive(Component, Reflect, Clone, Copy, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct Velocity2d {
    /// Linear velocity.
    pub linear: Vec2,
    /// Angular velocity, counter-clockwise.
    pub angular: f32,
}

/// The handle of a 2D body inside [`PhysicsWorld2d`] (inserted by [`Physics2dPlugin`]).
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Body2dHandle(pub RawBody2dHandle);

/// The handle of a 2D collider inside [`PhysicsWorld2d`] (inserted by [`Physics2dPlugin`]).
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Collider2dHandle(pub RawCollider2dHandle);

/// Two 2D colliders started or stopped touching (or overlapping, for sensors).
///
/// A pair whose collider went away (component removed, body removed or parked, entity
/// despawned) reports its end on the next step; that entity may already be despawned. Within
/// one step every end is written before every begin.
///
/// `a` and `b` follow collider-handle (arrival) order, never entity-id order (ADR-1347).
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Collision2d {
    /// Entity owning the lower collider handle of the pair.
    pub a: Entity,
    /// Entity owning the higher collider handle of the pair.
    pub b: Entity,
    /// True when the contact began this step, false when it ended.
    pub started: bool,
}

/// A 2D sensor overlap began or ended.
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trigger2d {
    /// Entity owning the sensor collider.
    pub sensor: Entity,
    /// Entity visiting the sensor.
    pub other: Entity,
    /// True when `other` entered `sensor`, false when it exited (or either left the world).
    pub entered: bool,
}

/// The 2D physics chain in `FixedUpdate`.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Physics2dStep;

/// Steps [`PhysicsWorld2d`] in `FixedUpdate` and keeps it in sync with the 2D components.
#[derive(Default)]
pub struct Physics2dPlugin;

impl Plugin for Physics2dPlugin {
    fn build(&self, app: &mut App) {
        // One entity can carry both 3D and 2D body components; run the 2D chain after the 3D
        // one and before the platformer so the `Transform` writer that wins is always the same.
        app.configure_sets(
            FixedUpdate,
            Physics2dStep
                .after(crate::PhysicsStep)
                .before(crate::platformer2d::PlatformerStep),
        );
        app.init_resource::<PhysicsWorld2d>()
            .add_observer(record_2d_body_removal)
            .add_observer(record_2d_collider_removal)
            .add_observer(record_2d_joint_removal)
            .add_observer(record_2d_tilemap_removal)
            .add_message::<Collision2d>()
            .add_message::<Trigger2d>()
            .register_type::<RigidBody2d>()
            .register_type::<Collider2d>()
            .register_type::<ColliderShape2d>()
            .register_type::<OutlineChain2d>()
            .register_type::<Velocity2d>()
            .register_type::<TileCell2d>()
            .register_type::<TilemapCollider2d>()
            .register_type::<Joint2d>()
            .register_type::<Joint2dKind>()
            .register_type::<Joint2dMotor>()
            .register_type::<Joint2dSpring>()
            .register_type::<CharacterBody2d>()
            .add_systems(
                FixedUpdate,
                (
                    sync_2d_parked,
                    sync_2d_removed,
                    sync_2d_added,
                    sync_2d_tilemaps,
                    sync_2d_joints,
                    sync_2d_inputs,
                    step_physics_2d,
                    writeback_2d,
                )
                    .chain()
                    .in_set(Physics2dStep),
            )
            .add_message::<regia_scene::streaming::OriginShifted>()
            .add_systems(
                FixedUpdate,
                shift_physics2d_origin
                    .after(regia_scene::streaming::StreamSet::Rebase)
                    .before(regia_scene::streaming::StreamSet::Plan),
            );
        // Insertion follows the order bodies arrive, not entity ids (ADR-1347).
        crate::plugin::must_track_spawn_order::<RigidBody2d>(app.world_mut());
        crate::plugin::must_track_spawn_order::<Collider2d>(app.world_mut());
        crate::plugin::must_track_spawn_order::<Joint2d>(app.world_mut());
        crate::plugin::must_track_spawn_order::<TilemapCollider2d>(app.world_mut());
    }
}

/// Observer: a `RigidBody2d` is leaving its entity (removal or despawn).
fn record_2d_body_removal(on: On<Remove<RigidBody2d>>, world: Option<ResMut<PhysicsWorld2d>>) {
    if let Some(mut world) = world {
        world.removed_bodies.push(on.event().entity);
    }
}

/// Observer: a `Collider2d` is leaving its entity (removal or despawn).
fn record_2d_collider_removal(on: On<Remove<Collider2d>>, world: Option<ResMut<PhysicsWorld2d>>) {
    if let Some(mut world) = world {
        world.removed_colliders.push(on.event().entity);
    }
}

/// Observer: a `Joint2d` is leaving its entity (removal or despawn).
fn record_2d_joint_removal(on: On<Remove<Joint2d>>, world: Option<ResMut<PhysicsWorld2d>>) {
    if let Some(mut world) = world {
        world.removed_joints.push(on.event().entity);
    }
}

/// Observer: a `TilemapCollider2d` is leaving its entity (removal or despawn).
fn record_2d_tilemap_removal(on: On<Remove<TilemapCollider2d>>, world: Option<ResMut<PhysicsWorld2d>>) {
    if let Some(mut world) = world {
        world.removed_tilemaps.push(on.event().entity);
    }
}

/// Queues the 2D objects of parked data-layer members for [`sync_2d_removed`] (spec 37 § 13).
/// Their components stay; [`sync_2d_added`] rebuilds them, velocity included, once they are live.
#[allow(clippy::type_complexity)]
pub fn sync_2d_parked(
    mut world: ResMut<PhysicsWorld2d>,
    bodies: Query<Entity, (With<LayerParked>, With<Body2dHandle>)>,
    colliders: Query<Entity, (With<LayerParked>, With<Collider2dHandle>)>,
    joints: Query<Entity, (With<LayerParked>, With<Joint2dHandle>)>,
    tilemaps: Query<Entity, (With<LayerParked>, With<TilemapCollider2d>)>,
) {
    world.removed_bodies.extend(bodies.iter());
    world.removed_colliders.extend(colliders.iter());
    world.removed_joints.extend(joints.iter());
    world.removed_tilemaps.extend(tilemaps.iter());
}

/// Releases 2D bodies, colliders, joints, and tilemaps of despawned entities or removed components.
pub fn sync_2d_removed(mut commands: Commands, mut world: ResMut<PhysicsWorld2d>) {
    let _span = tracing::debug_span!("sync_2d_removed").entered();

    let mut gone_joints: Vec<Entity> = std::mem::take(&mut world.removed_joints);
    gone_joints.sort_unstable();
    gone_joints.dedup();
    for entity in gone_joints {
        if world.remove_joint_of(entity) {
            commands.entity(entity).try_remove::<Joint2dHandle>();
        }
    }

    let mut gone_tilemaps: Vec<Entity> = std::mem::take(&mut world.removed_tilemaps);
    gone_tilemaps.sort_unstable();
    gone_tilemaps.dedup();
    for entity in gone_tilemaps {
        world.remove_tilemap(entity);
    }

    // Removal order decides which slots are reused next: sort by body handle (arrival order),
    // with entities without a body sorting first by id (ADR-2396).
    let mut gone_bodies: Vec<Entity> = std::mem::take(&mut world.removed_bodies);
    gone_bodies.sort_by_cached_key(|e| (world.bodies_of.get(e).map(|h| h.into_raw_parts()), *e));
    gone_bodies.dedup();
    for entity in &gone_bodies {
        for owner in world.remove_entity(*entity) {
            commands.entity(owner).try_remove::<Collider2dHandle>();
        }
        commands.entity(*entity).try_remove::<Body2dHandle>();
        commands.entity(*entity).try_remove::<Joint2dHandle>();
    }

    let mut gone_colliders: Vec<Entity> = std::mem::take(&mut world.removed_colliders);
    gone_colliders.sort_by_cached_key(|e| (world.colliders_of.get(e).map(|h| h.into_raw_parts()), *e));
    gone_colliders.dedup();
    for entity in gone_colliders {
        if world.remove_collider_of(entity) {
            commands.entity(entity).try_remove::<Collider2dHandle>();
        }
    }
}

/// Adds new bodies, then new colliders (attached to their entity's body when it has one), in
/// the order the components arrived (`regia_ecs::spawn_order`; entity ids are the fallback)
/// so the 2D world is built identically every run on any thread count (ADR-1347).
#[allow(clippy::type_complexity)]
#[tracing::instrument(skip_all, target = "regia_physics")]
pub fn sync_2d_added(
    mut commands: Commands,
    mut world: ResMut<PhysicsWorld2d>,
    bodies: Query<
        (Entity, &RigidBody2d, &Transform, &Velocity2d),
        (Without<Body2dHandle>, Without<LayerParked>),
    >,
    colliders: Query<(Entity, &Collider2d, &Transform), (Without<Collider2dHandle>, Without<LayerParked>)>,
    (body_order, collider_order): (
        Option<Res<regia_ecs::spawn_order::SpawnOrder<RigidBody2d>>>,
        Option<Res<regia_ecs::spawn_order::SpawnOrder<Collider2d>>>,
    ),
) {
    let _span = tracing::debug_span!("sync_2d_added").entered();
    let mut new_bodies: Vec<_> = bodies.iter().collect();
    new_bodies.sort_by_cached_key(|(e, ..)| crate::step::spawn_key(body_order.as_deref(), *e));
    for (entity, body, transform, velocity) in new_bodies {
        world.add_body(entity, body, transform, *velocity);
        if let Some(handle) = world.bodies_of.get(&entity).copied() {
            commands.entity(entity).insert(Body2dHandle(handle));
        }
    }
    let mut new_colliders: Vec<_> = colliders.iter().collect();
    new_colliders.sort_by_cached_key(|(e, ..)| crate::step::spawn_key(collider_order.as_deref(), *e));
    for (entity, collider, transform) in new_colliders {
        if let Some(handle) = world.add_collider(entity, collider, transform) {
            commands.entity(entity).insert(Collider2dHandle(handle));
        }
    }
}

/// Syncs added or changed [`TilemapCollider2d`] components into static planar chunk bodies, and
/// rebuilds those that left the world while parked.
#[allow(clippy::type_complexity)]
#[tracing::instrument(skip_all, target = "regia_physics")]
pub fn sync_2d_tilemaps(
    mut world: ResMut<PhysicsWorld2d>,
    tilemaps: Query<(Entity, Ref<TilemapCollider2d>, &Transform), Without<LayerParked>>,
    order: Option<Res<regia_ecs::spawn_order::SpawnOrder<TilemapCollider2d>>>,
) {
    let _span = tracing::debug_span!("sync_2d_tilemaps").entered();
    let mut pending: Vec<_> = tilemaps
        .iter()
        .filter(|(entity, grid, _)| grid.is_changed() || !world.has_tilemap(*entity))
        .collect();
    if pending.is_empty() {
        return;
    }
    pending.sort_by_cached_key(|(e, ..)| crate::step::spawn_key(order.as_deref(), *e));
    for (entity, grid, transform) in pending {
        world.set_tilemap(entity, &grid, transform.translation.truncate());
    }
}

/// Creates, updates (including mouse targets), and re-creates [`Joint2d`] constraints in
/// component arrival order.
#[allow(clippy::type_complexity)]
#[tracing::instrument(skip_all, target = "regia_physics")]
pub fn sync_2d_joints(
    mut commands: Commands,
    mut world: ResMut<PhysicsWorld2d>,
    joints: Query<(Entity, Ref<Joint2d>, Option<&Joint2dHandle>), Without<LayerParked>>,
    order: Option<Res<regia_ecs::spawn_order::SpawnOrder<Joint2d>>>,
) {
    let _span = tracing::debug_span!("sync_2d_joints").entered();
    let mut pending: Vec<_> = joints
        .iter()
        .filter(|(entity, joint, _)| joint.is_changed() || !world.joint_is_live(*entity))
        .collect();
    if pending.is_empty() {
        return;
    }
    pending.sort_by_cached_key(|(e, ..)| crate::step::spawn_key(order.as_deref(), *e));
    for (entity, joint, existing_handle) in pending {
        // Fast path: retargeting a live Mouse joint moves its anchor and wakes the dragged body.
        if joint.is_changed() && world.joint_is_live(entity) && world.retarget_mouse_joint(entity, &joint) {
            continue;
        }
        if joint.is_changed() {
            world.remove_joint_of(entity);
        }
        if let Some(handle) = world.create_joint_for_entity(entity, &joint) {
            commands.entity(entity).insert(Joint2dHandle(handle));
        } else if existing_handle.is_some() {
            commands.entity(entity).try_remove::<Joint2dHandle>();
        }
    }
}

/// Kinematic bodies follow their `Transform`; velocities changed by gameplay go into the core.
#[allow(clippy::type_complexity)]
#[tracing::instrument(skip_all, target = "regia_physics")]
pub fn sync_2d_inputs(
    fixed: Res<FixedTime>,
    mut world: ResMut<PhysicsWorld2d>,
    kinematic: Query<(&Body2dHandle, &RigidBody2d, &Transform)>,
    velocities: Query<(&Body2dHandle, &Velocity2d), Changed<Velocity2d>>,
) {
    let _span = tracing::debug_span!("sync_2d_inputs").entered();
    let dt = fixed.step().as_secs_f32();
    for (handle, body, transform) in &kinematic {
        if body.kind != BodyKind::Kinematic {
            continue;
        }
        if !transform.translation.is_finite() || !transform.rotation.is_finite() {
            world.non_finite_inputs += 1;
            continue;
        }
        world.set_kinematic_target(
            handle.0,
            transform.translation.truncate(),
            angle_of(transform.rotation),
            dt,
        );
    }
    for (handle, velocity) in &velocities {
        if !velocity.linear.is_finite() || !velocity.angular.is_finite() {
            world.non_finite_inputs += 1;
            continue;
        }
        world.set_dynamic_velocity(handle.0, *velocity);
    }
}

/// One planar `regia_phys_core` step at `FixedTime` dt, then contact/sensor begin/end messages.
#[tracing::instrument(skip_all)]
pub fn step_physics_2d(
    fixed: Res<FixedTime>,
    mut world: ResMut<PhysicsWorld2d>,
    mut events: MessageWriter<Collision2d>,
    mut triggers: MessageWriter<Trigger2d>,
) {
    let _span = tracing::debug_span!("step_physics_2d").entered();
    let dt = fixed.step().as_secs_f32();
    let mut collisions = Vec::new();
    let mut trigger_list = Vec::new();
    world.step_core_and_collect_events(dt, &mut collisions, &mut trigger_list);
    for c in collisions {
        events.write(c);
    }
    for t in trigger_list {
        triggers.write(t);
    }
}

/// Moves every 2D body, free collider, mouse anchor, and tilemap chunk by a floating-origin rebase.
#[tracing::instrument(skip_all, target = "regia_physics")]
pub(crate) fn shift_physics2d_origin(
    mut shifted: MessageReader<regia_scene::streaming::OriginShifted>,
    mut world: ResMut<PhysicsWorld2d>,
) {
    for message in shifted.read() {
        let shift = Vec2::new(message.rebase.shift[0], message.rebase.shift[1]);
        world.shift_origin_2d(shift);
    }
}

/// Dynamic bodies write their pose into `Transform` (z kept) and their velocity into
/// [`Velocity2d`] (without marking it changed, so it is not pushed back).
#[tracing::instrument(skip_all, target = "regia_physics")]
pub fn writeback_2d(
    mut world: ResMut<PhysicsWorld2d>,
    mut bodies: Query<(&Body2dHandle, &mut Transform, &mut Velocity2d)>,
) {
    let _span = tracing::debug_span!("writeback_2d").entered();
    for (handle, mut transform, mut velocity) in &mut bodies {
        let Some((translation, angle, linvel, angvel)) = world.dynamic_body_pose_vel(handle.0) else {
            continue;
        };
        if !translation.is_finite() || !angle.is_finite() || !linvel.is_finite() || !angvel.is_finite() {
            world.non_finite_inputs += 1;
            continue;
        }
        transform.translation.x = translation.x;
        transform.translation.y = translation.y;
        transform.rotation = quat_from_z(angle);
        let v = velocity.bypass_change_detection();
        v.linear = linvel;
        v.angular = angvel;
    }
}

#[cfg(test)]
mod tests {
    use super::shapes::convex_hull_2d;
    use super::*;
    use regia_core::math::{Quat, Vec3};

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, Physics2dPlugin));
        enable_fixed_step(&mut app, 60.0);
        app
    }

    /// A pair that stays touching must not allocate a new contact-set node every step.
    #[test]
    fn a_resting_contact_does_not_grow_the_contact_set() {
        let mut app = app();
        app.world_mut().spawn((
            Collider2d::cuboid(4.0, 1.0),
            Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)),
        ));
        // Ground top is y = 0.5. The ball starts on that surface. Sleep stays off so the
        // resting pair remains an active contact.
        let ball = app
            .world_mut()
            .spawn((
                RigidBody2d {
                    lock_rotation: true,
                    ..RigidBody2d::default()
                },
                Collider2d {
                    restitution: 0.0,
                    ..Collider2d::ball(0.5)
                },
                Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            ))
            .id();
        let mut began = false;
        let mut note = |app: &App| {
            began |= app
                .world()
                .resource::<Messages<Collision2d>>()
                .iter_current_update_messages()
                .any(|c| c.started);
        };
        app.update();
        note(&app);
        {
            let handle = app.world().get::<Body2dHandle>(ball).expect("ball handle").0;
            app.world_mut()
                .resource_mut::<PhysicsWorld2d>()
                .set_body_sleep_enabled(handle, false);
        }
        for _ in 0..40 {
            app.update();
            note(&app);
        }
        assert!(began, "the ball never came to rest on the ground");
        assert!(
            !app.world().resource::<PhysicsWorld2d>().touching.is_empty(),
            "the resting pair left the contact set before the measurement"
        );
        let buffers = |app: &App| {
            let world = app.world().resource::<PhysicsWorld2d>();
            (
                world.touching_inserts,
                world.pending_events.as_ptr() as usize,
                world.pending_events.capacity(),
            )
        };
        let warm = buffers(&app);
        let mut messages = 0usize;
        let mut grown = 0usize;
        for _ in 0..32 {
            app.update();
            messages += app
                .world()
                .resource::<Messages<Collision2d>>()
                .iter_current_update_messages()
                .count();
            if buffers(&app) != warm {
                grown += 1;
            }
        }
        assert!(
            !app.world().resource::<PhysicsWorld2d>().touching.is_empty(),
            "the resting pair left the contact set during the measurement"
        );
        assert_eq!(messages, 0, "a resting pair emitted begin or end");
        assert_eq!(
            grown, 0,
            "the contact set or its event buffer grew on {grown} of 32 resting steps"
        );
    }

    #[test]
    fn a_ball_falls_onto_the_ground_and_reports_the_contact() {
        let mut app = app();
        app.world_mut().spawn((
            Collider2d::cuboid(20.0, 1.0),
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        ));
        let ball = app
            .world_mut()
            .spawn((
                RigidBody2d::default(),
                Collider2d::ball(0.5),
                Transform::from_translation(Vec3::new(0.0, 3.0, 2.0)),
            ))
            .id();
        let mut started = 0;
        for _ in 0..240 {
            app.update();
            let messages = app.world().resource::<Messages<Collision2d>>();
            started += messages
                .iter_current_update_messages()
                .filter(|c| c.started)
                .count();
        }
        let t = app
            .world()
            .get::<Transform>(ball)
            .map(|t| t.translation)
            .unwrap_or_default();
        assert!((t.y - 0.5).abs() < 0.02, "resting on the ground: {t}");
        assert_eq!(t.z, 2.0, "z is the draw order and is kept");
        assert!(started >= 1, "a contact began");
        let hit = app
            .world()
            .resource::<PhysicsWorld2d>()
            .raycast(Vec2::new(0.0, 5.0), -Vec2::Y, 10.0);
        assert_eq!(hit.map(|h| h.entity), Some(ball));
        assert!(hit.is_some_and(|h| (h.point.y - 1.0).abs() < 0.03 && h.normal.y > 0.99));
        assert_eq!(
            app.world()
                .resource::<PhysicsWorld2d>()
                .entities_at(Vec2::new(5.0, -0.5))
                .len(),
            1
        );
    }

    #[test]
    fn contact_events_match_without_rebuilding_the_pair_set() {
        let mut app = app();
        app.world_mut().spawn((
            Collider2d::cuboid(40.0, 1.0),
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        ));
        for i in 0..8 {
            app.world_mut().spawn((
                RigidBody2d::default(),
                Collider2d::cuboid(0.4, 0.4),
                Transform::from_translation(Vec3::new(i as f32 * 2.0 - 7.0, 1.5, 0.0)),
            ));
        }
        for _ in 0..300 {
            app.update();
        }
        let world = app.world().resource::<PhysicsWorld2d>();
        assert!(
            world.touching_inserts >= 8,
            "the boxes reached the floor, inserts {}",
            world.touching_inserts
        );
        assert!(world.all_asleep(), "the stack is at rest");
        let inserts = world.touching_inserts;
        app.update();
        let again: Vec<Collision2d> = app
            .world()
            .resource::<Messages<Collision2d>>()
            .iter_current_update_messages()
            .copied()
            .collect();
        let more = app.world().resource::<PhysicsWorld2d>().touching_inserts - inserts;
        assert!(
            again.is_empty(),
            "a settled step starts and ends nothing: {again:?}"
        );
        assert_eq!(
            more, 0,
            "a settled step inserted {more} contact-set nodes (the pair set was rebuilt)"
        );
    }

    #[test]
    fn kinematic_bodies_follow_their_transform_and_despawn_releases_bodies() {
        let mut app = app();
        let platform = app
            .world_mut()
            .spawn((
                RigidBody2d {
                    kind: BodyKind::Kinematic,
                    ..Default::default()
                },
                Collider2d::cuboid(2.0, 0.2),
                Transform::default(),
            ))
            .id();
        app.update();
        if let Some(mut t) = app.world_mut().get_mut::<Transform>(platform) {
            t.translation.x = 3.0;
        }
        app.update();
        app.update();
        let pw = app.world().resource::<PhysicsWorld2d>();
        let x = app
            .world()
            .get::<Body2dHandle>(platform)
            .and_then(|h| pw.world.bodies.get(h.0))
            .map(|b| b.translation().x);
        assert_eq!(x, Some(3.0));
        app.world_mut().despawn(platform);
        app.update();
        assert_eq!(app.world().resource::<PhysicsWorld2d>().body_count(), 0);
    }

    #[test]
    fn a_removal_on_a_frame_without_a_fixed_step_still_releases_the_body() {
        let mut app = app();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_millis(1),
        ));
        let spawn = |app: &mut App, x: f32| {
            app.world_mut()
                .spawn((
                    RigidBody2d::default(),
                    Collider2d::ball(0.5),
                    Transform::from_translation(Vec3::new(x, 0.0, 0.0)),
                ))
                .id()
        };
        let (a, b) = (spawn(&mut app, 0.0), spawn(&mut app, 5.0));
        let c = app
            .world_mut()
            .spawn((
                Collider2d::ball(0.5),
                Transform::from_translation(Vec3::new(9.0, 0.0, 0.0)),
            ))
            .id();
        for _ in 0..40 {
            app.update();
        }
        let counts = |app: &App| {
            let w = app.world().resource::<PhysicsWorld2d>();
            (w.body_count(), w.world.colliders.len())
        };
        assert_eq!(counts(&app), (2, 3));
        app.world_mut().despawn(a);
        if let Ok(mut b) = app.world_mut().get_entity_mut(b) {
            b.remove::<RigidBody2d>();
        }
        if let Ok(mut c) = app.world_mut().get_entity_mut(c) {
            c.remove::<Collider2d>();
        }
        for _ in 0..40 {
            app.update();
        }
        assert_eq!(counts(&app), (0, 1));
    }

    #[test]
    fn an_origin_shift_moves_2d_bodies_and_the_write_back_keeps_the_new_frame() {
        use regia_scene::floating_origin::Rebase;
        use regia_scene::streaming::OriginShifted;
        let mut app = app();
        app.world_mut().resource_mut::<PhysicsWorld2d>().world.gravity = Vec2::ZERO;
        let ball = app
            .world_mut()
            .spawn((
                RigidBody2d::default(),
                Collider2d::ball(0.5),
                Transform::from_translation(Vec3::new(100.0, 7.0, 0.0)),
            ))
            .id();
        for _ in 0..3 {
            app.update();
        }
        let shift = [1024.0, 0.0, 0.0];
        app.world_mut()
            .get_mut::<Transform>(ball)
            .expect("transform")
            .translation
            .x -= shift[0];
        app.world_mut()
            .resource_mut::<Messages<OriginShifted>>()
            .write(OriginShifted {
                rebase: Rebase {
                    cell_delta: [1, 0, 0],
                    shift,
                },
                origin_cell: [1, 0, 0],
            });
        for _ in 0..3 {
            app.update();
        }
        let x = app
            .world()
            .get::<Transform>(ball)
            .expect("transform")
            .translation
            .x;
        assert!((x - (100.0 - 1024.0)).abs() < 1e-3, "x = {x}");
    }

    #[test]
    fn a_free_collider_offset_uses_the_deterministic_rotation() {
        let half = f32::from_bits(0x3c7e_e806);
        let (half_sin, half_cos) = half.sin_cos();
        let rotation = Quat::from_xyzw(0.0, 0.0, half_sin, half_cos);
        let recovered = angle_of(rotation);
        let (sin, cos) = regia_core::math::det_sin_cos(recovered);
        let n = (sin * sin + cos * cos).sqrt();
        let expect_x = cos / n;
        let mut world = PhysicsWorld2d::default();
        let entity = Entity::from_raw_u32(11).expect("an index");
        let mut collider = Collider2d::ball(0.1);
        collider.offset = Vec2::new(1.0, 0.0);
        let handle = world
            .add_collider(
                entity,
                &collider,
                &Transform {
                    rotation,
                    ..Transform::default()
                },
            )
            .expect("collider");
        let pos = world.world.colliders[handle].translation();
        assert_eq!(
            pos.x.to_bits(),
            expect_x.to_bits(),
            "offset x {:08x} vs det {:08x} (angle {:08x})",
            pos.x.to_bits(),
            expect_x.to_bits(),
            recovered.to_bits()
        );
    }

    #[test]
    fn angle_of_uses_the_deterministic_atan2() {
        for &turn in &[0.7f32, -1.3, 2.9, 0.1023, 0.35] {
            let q = Quat::from_rotation_z(turn);
            let expected = regia_core::math::det_atan2(
                2.0 * (q.x * q.y + q.w * q.z),
                1.0 - 2.0 * (q.y * q.y + q.z * q.z),
            );
            assert_eq!(angle_of(q).to_bits(), expected.to_bits(), "turn {turn}");
        }
        assert_eq!(angle_of(Quat::IDENTITY), 0.0);
    }

    #[test]
    fn writeback_2d_uses_the_deterministic_kernels() {
        let mut app = app();
        let body = app
            .world_mut()
            .spawn((
                RigidBody2d::default(),
                Collider2d::cuboid(0.5, 0.5),
                Transform {
                    rotation: Quat::from_rotation_z(0.7),
                    ..Transform::from_translation(Vec3::new(0.0, 3.0, 0.0))
                },
            ))
            .id();
        app.update();
        let rb_rot = {
            let handle = app.world().get::<Body2dHandle>(body).expect("the body handle").0;
            let world2d = app.world().resource::<PhysicsWorld2d>();
            let rb = world2d.world.bodies.get(handle).expect("the 2D body");
            *rb.rotation()
        };
        let angle = regia_core::math::det_atan2(rb_rot.im, rb_rot.re);
        let (sin, cos) = regia_core::math::det_sin_cos(angle * 0.5);
        let expected = Quat::from_xyzw(0.0, 0.0, sin, cos);
        let written = app
            .world()
            .get::<Transform>(body)
            .expect("the transform")
            .rotation;
        assert_eq!(
            written.to_array().map(f32::to_bits),
            expected.to_array().map(f32::to_bits),
            "write-back must use the deterministic kernels, not platform libm"
        );
    }

    #[test]
    fn a_rotated_kinematic_platform_replays_bit_identically() {
        let run = || {
            let mut app = app();
            app.world_mut().spawn((
                RigidBody2d {
                    kind: BodyKind::Kinematic,
                    ..Default::default()
                },
                Collider2d::cuboid(10.0, 0.5),
                Transform {
                    rotation: Quat::from_rotation_z(0.7),
                    ..Transform::default()
                },
            ));
            let rider = app
                .world_mut()
                .spawn((
                    RigidBody2d::default(),
                    Collider2d::cuboid(0.5, 0.5),
                    Transform::from_translation(Vec3::new(0.1, 1.0, 0.0)),
                ))
                .id();
            let mut bits = Vec::new();
            for _ in 0..120 {
                app.update();
                let t = app.world().get::<Transform>(rider).copied().unwrap_or_default();
                bits.push((
                    t.translation.x.to_bits(),
                    t.translation.y.to_bits(),
                    t.rotation.to_array().map(f32::to_bits),
                ));
            }
            bits
        };
        assert_eq!(run(), run(), "the rotated platform scene must replay exactly");
    }

    #[test]
    fn collider_shapes_are_sanitized_before_they_reach_the_solver() {
        let mut world = PhysicsWorld2d::default();
        let at = Transform::default();
        let collider = |shape: ColliderShape2d| Collider2d {
            shape,
            ..Collider2d::default()
        };
        let entity = Entity::from_raw_u32(7).expect("an index");
        let cuboid = collider(ColliderShape2d::Cuboid {
            half_extents: Vec2::new(-1.0, f32::NAN),
        });
        let handle = world.add_collider(entity, &cuboid, &at).expect("kept");
        let aabb = world.world.colliders[handle].compute_aabb();
        assert!(aabb.mins.x <= aabb.maxs.x && aabb.mins.y <= aabb.maxs.y);
        let segment = collider(ColliderShape2d::Segment {
            a: Vec2::ZERO,
            b: Vec2::new(f32::NAN, 0.0),
        });
        assert!(world.add_collider(entity, &segment, &at).is_none());
    }

    #[test]
    fn degenerate_polylines_build_no_collider() {
        let mut world = PhysicsWorld2d::default();
        let at = Transform::default();
        let collider = |shape: ColliderShape2d| Collider2d {
            shape,
            ..Collider2d::default()
        };
        let entity = Entity::from_raw_u32(9).expect("an index");
        let one_point = collider(ColliderShape2d::Polyline {
            points: vec![Vec2::ZERO],
        });
        assert!(world.add_collider(entity, &one_point, &at).is_none());
        let non_finite = collider(ColliderShape2d::Polyline {
            points: vec![Vec2::ZERO, Vec2::new(f32::INFINITY, 0.0)],
        });
        assert!(world.add_collider(entity, &non_finite, &at).is_none());
        let oversized = collider(ColliderShape2d::Polyline {
            points: vec![Vec2::ZERO; MAX_POLYLINE_POINTS + 1],
        });
        assert!(world.add_collider(entity, &oversized, &at).is_none());
        let ok = collider(ColliderShape2d::Polyline {
            points: vec![Vec2::ZERO, Vec2::X],
        });
        assert!(world.add_collider(entity, &ok, &at).is_some());
    }

    #[test]
    fn degenerate_convex_polygons_build_no_hull() {
        let v = Vec2::new;
        assert!(convex_hull_2d(&[]).is_none());
        assert!(convex_hull_2d(&[v(1.0, 1.0)]).is_none());
        assert!(convex_hull_2d(&[v(1.0, 1.0), v(1.0, 1.0), v(1.0, 1.0)]).is_none());
        assert!(convex_hull_2d(&[v(f32::NAN, 0.0), v(1.0, 0.0), v(0.0, 1.0)]).is_none());
        assert!(convex_hull_2d(&[v(0.0, 0.0), v(1.0, 0.0), v(0.0, 1.0)]).is_some());
    }

    fn collect_collisions(app: &mut App, updates: usize, out: &mut Vec<Collision2d>) {
        for _ in 0..updates {
            app.update();
            let messages = app.world().resource::<Messages<Collision2d>>();
            out.extend(messages.iter_current_update_messages().copied());
        }
    }

    #[test]
    fn despawning_a_touching_body_reports_the_contact_end() {
        for park in [false, true] {
            let mut app = app();
            let ground = app
                .world_mut()
                .spawn((
                    Collider2d::cuboid(4.0, 1.0),
                    Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)),
                ))
                .id();
            let body = app
                .world_mut()
                .spawn((
                    RigidBody2d::default(),
                    Collider2d::ball(0.5),
                    Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
                ))
                .id();
            let mut seen = Vec::new();
            collect_collisions(&mut app, 20, &mut seen);
            let involves = |c: &Collision2d| (c.a, c.b) == (ground, body) || (c.a, c.b) == (body, ground);
            assert_eq!(
                seen.iter().rev().find(|c| involves(c)).map(|c| c.started),
                Some(true),
                "the ball rests on the ground: {seen:?}"
            );
            if park {
                app.world_mut().entity_mut(body).insert(LayerParked {
                    restore: regia_scene::prelude::Visibility::default(),
                    inherited: false,
                });
            } else {
                app.world_mut().despawn(body);
            }
            seen.clear();
            collect_collisions(&mut app, 4, &mut seen);
            assert_eq!(
                seen.iter().filter(|c| involves(c) && !c.started).count(),
                1,
                "park = {park}: the end is reported once: {seen:?}"
            );
            assert_eq!(
                seen.iter().filter(|c| involves(c) && c.started).count(),
                0,
                "park = {park}: {seen:?}"
            );
        }
    }

    #[test]
    fn a_free_collider_offset_turns_with_the_entity_rotation() {
        let mut world = PhysicsWorld2d::default();
        let entity = Entity::from_raw_u32(3).expect("an index");
        let collider = Collider2d {
            offset: Vec2::new(2.0, 0.0),
            ..Collider2d::ball(0.25)
        };
        let at = Transform {
            translation: Vec3::new(1.0, 1.0, 0.0),
            rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            ..Transform::default()
        };
        let handle = world.add_collider(entity, &collider, &at).expect("kept");
        let center = world.world.colliders[handle].translation();
        assert!(
            (center - Vec2::new(1.0, 3.0)).length() < 1e-5,
            "a quarter turn moves the (2, 0) offset to (0, 2): {center}"
        );

        let mut world = PhysicsWorld2d::default();
        world.add_body(entity, &RigidBody2d::default(), &at, Velocity2d::default());
        let handle = world.add_collider(entity, &collider, &at).expect("kept");
        let c = &world.world.colliders[handle];
        let on_body = c.translation();
        assert!((on_body - Vec2::new(1.0, 3.0)).length() < 1e-5, "{on_body}");
    }

    #[test]
    fn non_finite_collider_inputs_are_substituted_and_counted() {
        let entity = Entity::from_raw_u32(5).expect("an index");
        let at = Transform::default();
        for (collider, what) in [
            (
                Collider2d {
                    friction: f32::NAN,
                    ..Collider2d::default()
                },
                "friction",
            ),
            (
                Collider2d {
                    restitution: f32::INFINITY,
                    ..Collider2d::default()
                },
                "restitution",
            ),
            (
                Collider2d {
                    density: f32::NAN,
                    ..Collider2d::default()
                },
                "density",
            ),
            (
                Collider2d {
                    offset: Vec2::new(f32::NAN, 0.0),
                    ..Collider2d::default()
                },
                "offset",
            ),
        ] {
            let mut world = PhysicsWorld2d::default();
            let handle = world.add_collider(entity, &collider, &at).expect("kept");
            let c = &world.world.colliders[handle];
            assert!(
                c.friction().is_finite()
                    && c.restitution().is_finite()
                    && c.density().is_finite()
                    && c.translation().is_finite(),
                "{what}: friction {} restitution {} density {} at {}",
                c.friction(),
                c.restitution(),
                c.density(),
                c.translation()
            );
            assert_eq!(world.non_finite_inputs(), 1, "{what} counted once");
        }

        for at in [
            Transform::from_translation(Vec3::new(f32::NAN, 0.0, 0.0)),
            Transform {
                rotation: Quat::from_xyzw(f32::NAN, 0.0, 0.0, 1.0),
                ..Transform::default()
            },
        ] {
            let mut world = PhysicsWorld2d::default();
            let handle = world
                .add_collider(entity, &Collider2d::default(), &at)
                .expect("kept");
            let c = &world.world.colliders[handle];
            assert!(
                c.translation().is_finite() && c.rotation().angle().is_finite(),
                "{at:?} -> {} {}",
                c.translation(),
                c.rotation().angle()
            );
            assert_eq!(world.non_finite_inputs(), 1);
        }

        let mut world = PhysicsWorld2d::default();
        let polyline = Collider2d {
            shape: ColliderShape2d::Polyline {
                points: vec![Vec2::ZERO, Vec2::new(f32::NAN, 0.0), Vec2::new(2.0, 0.0)],
            },
            ..Collider2d::default()
        };
        assert!(world.add_collider(entity, &polyline, &at).is_none());
        assert_eq!(world.world.colliders.len(), 0);
    }

    /// A parked layer takes its tilemap chunks out of the world, and leaving the layer brings
    /// them back even though the tilemap component itself did not change.
    #[test]
    fn a_tilemap_returns_when_its_layer_is_no_longer_parked() {
        let mut app = app();
        let map = app
            .world_mut()
            .spawn((
                TilemapCollider2d {
                    width: 4,
                    height: 1,
                    tile_size: Vec2::ONE,
                    cells: vec![TileCell2d::Solid; 4],
                    ..TilemapCollider2d::default()
                },
                Transform::default(),
            ))
            .id();
        let hit = |app: &App| {
            app.world()
                .resource::<PhysicsWorld2d>()
                .raycast(Vec2::new(1.5, 5.0), -Vec2::Y, 10.0)
                .is_some()
        };
        for _ in 0..4 {
            app.update();
        }
        assert!(hit(&app));
        app.world_mut().entity_mut(map).insert(LayerParked {
            restore: regia_scene::prelude::Visibility::default(),
            inherited: false,
        });
        for _ in 0..4 {
            app.update();
        }
        assert!(!hit(&app));
        app.world_mut().entity_mut(map).remove::<LayerParked>();
        for _ in 0..4 {
            app.update();
        }
        assert!(hit(&app), "the tiles are back");
    }

    /// Moving a mouse joint's target keeps the live joint; changing its force, spring or anchor
    /// rebuilds it, because the solver joint holds those numbers.
    #[test]
    fn editing_a_mouse_joint_beyond_its_target_reaches_the_solver() {
        let joint = |target: Vec2, max_force: f32| Joint2d {
            kind: Joint2dKind::Mouse {
                target,
                max_force,
                hertz: 5.0,
                damping_ratio: 1.0,
            },
            ..Joint2d::default()
        };
        let mut app = app();
        app.world_mut()
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO);
        let ball = app
            .world_mut()
            .spawn((
                RigidBody2d::default(),
                Collider2d::ball(0.5),
                Transform::default(),
                joint(Vec2::new(5.0, 0.0), 0.0),
            ))
            .id();
        for _ in 0..30 {
            app.update();
        }
        let x = |app: &App| {
            app.world()
                .get::<Transform>(ball)
                .expect("transform")
                .translation
                .x
        };
        let handle = |app: &App| app.world().get::<Joint2dHandle>(ball).copied();
        assert!(x(&app).abs() < 1.0e-3, "no force, no pull");
        let before = handle(&app);
        *app.world_mut().get_mut::<Joint2d>(ball).expect("joint") = joint(Vec2::new(6.0, 0.0), 0.0);
        for _ in 0..4 {
            app.update();
        }
        assert_eq!(handle(&app), before, "a new target keeps the joint");
        *app.world_mut().get_mut::<Joint2d>(ball).expect("joint") = joint(Vec2::new(6.0, 0.0), 500.0);
        for _ in 0..60 {
            app.update();
        }
        assert!(x(&app) > 3.0, "pulled to the target: {}", x(&app));
    }

    /// A restore replaces the solver world, so contacts tracked from before it are rebuilt from
    /// the restored world: a pair that touches in both reports nothing, one that touched only
    /// before the restore must not stay in the set.
    #[test]
    fn restoring_a_snapshot_rebuilds_the_tracked_contacts() {
        let mut app = app();
        app.world_mut()
            .spawn((Collider2d::cuboid(4.0, 1.0), Transform::default()));
        let ball = app
            .world_mut()
            .spawn((
                RigidBody2d::default(),
                Collider2d::ball(0.5),
                Transform::from_translation(Vec3::new(0.0, 4.0, 0.0)),
            ))
            .id();
        let touching = |app: &App| app.world().resource::<PhysicsWorld2d>().touching.len();
        for _ in 0..5 {
            app.update();
        }
        let in_air = app
            .world()
            .resource::<PhysicsWorld2d>()
            .save_snapshot()
            .expect("save");
        assert_eq!(touching(&app), 0);
        for _ in 0..180 {
            app.update();
        }
        let resting = app
            .world()
            .resource::<PhysicsWorld2d>()
            .save_snapshot()
            .expect("save");
        assert_eq!(touching(&app), 1);

        let restore = |app: &mut App, bytes: &[u8]| {
            app.world_mut()
                .resource_mut::<PhysicsWorld2d>()
                .restore_snapshot(bytes)
                .expect("restore");
        };
        // Back in the air: the old contact is gone, and landing again is a new contact.
        restore(&mut app, &in_air);
        assert_eq!(touching(&app), 0, "nothing touches in the restored world");
        let mut seen = Vec::new();
        collect_collisions(&mut app, 180, &mut seen);
        assert_eq!(
            seen.iter().map(|c| c.started).collect::<Vec<_>>(),
            vec![true],
            "{seen:?}"
        );
        // Resting to resting: the pair is tracked and stays silent.
        restore(&mut app, &in_air);
        restore(&mut app, &resting);
        assert_eq!(touching(&app), 1);
        seen.clear();
        collect_collisions(&mut app, 10, &mut seen);
        assert!(seen.is_empty(), "{seen:?}");
        app.world_mut().despawn(ball);
        collect_collisions(&mut app, 4, &mut seen);
        assert_eq!(
            seen.iter().map(|c| c.started).collect::<Vec<_>>(),
            vec![false],
            "{seen:?}"
        );
    }
}
