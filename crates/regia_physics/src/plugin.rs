// SPDX-License-Identifier: MPL-2.0
//! `PhysicsPlugin` — registers resources, components, messages, systems and the rapier
//! world (specs/15 § 1).
//!
//! | Schedule | System | Purpose |
//! |---|---|---|
//! | `FixedUpdate` | `sync_parked` → `sync_removed` → … → `flush_physics_events` | The sync chain of `specs/15` § 1 (see [`crate::step`]) |
//! | `PostUpdate/PhysicsPostUpdateWriters` | `init_debris_spawn_times` → `despawn_expired_debris` → `enforce_body_budget` | M14 debris lifecycle |
//! | `PostUpdate/PhysicsSync` | `interpolate_transforms` | Fixed-step pose interpolation |
//! | `PreUpdate` | `attach_authored_colliders` | Colliders from cooked `collision_*` proxies ([`crate::authored_collision`]) |
//! | `PreUpdate` | `attach_mesh_colliders` | Triangle-mesh colliders from mesh assets ([`crate::mesh_collider`]) |
//! | `PreUpdate` | `apply_step_policy` | [`PhysicsSettings::step_policy`] into `FixedTime` before the frame's steps |
//! | `Last` | `close_physics_event_frame` | Rolls the frame's event count into `PhysicsStats::events_last_frame` |
//!
//! Collision layers come from `config/physics.ron` when the project inserts a
//! [`PhysicsLayers`](crate::layers::PhysicsLayers) resource loaded with
//! [`LayerFile::load`](crate::layers::LayerFile::load); the default is a single
//! self-colliding "default" layer.

use regia_app::prelude::*;
use regia_ecs::spawn_order::{
    SpawnOrder, SpawnOrderRemoval, TrackSpawnOrderError, try_track_spawn_order,
    try_track_spawn_order_with_removal,
};

use crate::components::{
    ActiveEvents, BodyKind, CharacterBody, CharacterGround, Collider, ColliderShape, CollisionLayer,
    CombineRule, DebrisTag, ExternalForce, ExternalImpulse, Joint, JointKind, JointMotorConfig,
    JointNoContacts, LockedAxes, Mass, NoInterpolation, PathControlPoint, PathMotorMode, PathRotationMode,
    RigidBody, ShapeAxis, Teleport, Velocity,
};
use crate::components::{BodyHandle, ColliderHandle};
use crate::events::{
    CollisionEnded, CollisionStarted, ContactForce, JointBroken, PhysicsEvent, TriggerEnter, TriggerExit,
};
use crate::joints::{check_joint_breaks, sync_joints};
use crate::step::{
    BodyRemovalRecord, ColliderRemovalRecord, body_handle_removed, collider_handle_removed,
    flush_physics_events, record_body_handle_removal, record_body_removal, record_collider_handle_removal,
    record_collider_removal, record_force_removal, record_joint_no_contacts_removal, record_joint_removal,
    step_physics, sync_added_bodies, sync_added_colliders, sync_body_properties, sync_collider_changes,
    sync_kinematic_poses, sync_layer_table_changes, sync_parked, sync_removed, sync_velocity_and_forces,
};
use crate::sync::{
    despawn_expired_debris, enforce_body_budget, init_debris_spawn_times, interpolate_transforms,
};
use crate::world::{BodyBudget, Gravity, PhysicsSettings, PhysicsWorld};
use regia_scene::streaming::StreamSet;

/// The fixed-step physics chain (specs/15 § 1): sync → step → event flush, in `FixedUpdate`.
///
/// The chain runs after [`regia_app::FixedUpdateSet::Animation`]: property tracks have already
/// advanced and applied their kinematic `Transform`s for this tick when `sync_kinematic_poses`
/// reads them (ADR-4653).
///
/// Gameplay that moves against the stepped world — kinematic platforms driving their
/// `Transform`, the character controller pushing bodies, scripts reading velocities —
/// should order itself `.after(PhysicsStep)` so it sees the freshly stepped state and its
/// impulses survive until the next step. The same goes for systems that read
/// [`PhysicsQuery`](crate::queries::PhysicsQuery) or the collision messages
/// (`flush_physics_events` is the last system in the set): without the edge they can run
/// between the body and collider sync and see a half-synced world, or one substep late.
/// `Physics2dStep` and `PlatformerStep` are ordered after this set so one entity carrying
/// several body kinds always gets the same `Transform` writer last. The set exists even when the chain is empty
/// (plugin absent): ordering against it is then a no-op.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PhysicsStep;

/// System set in `PostUpdate` containing every `regia_physics` system that mutates
/// [`PhysicsWorld`] (the M14 debris lifecycle: [`despawn_expired_debris`] and
/// [`enforce_body_budget`], preceded by [`init_debris_spawn_times`]).
///
/// Ordered before [`PostUpdateSet::AnimationApply`] so `PostUpdate` readers that publish a
/// shared [`PhysicsWorld`] pointer for animation (ADR-8388, ADR-13676) can order
/// `.after(PhysicsPostUpdateWriters)` instead of naming individual debris systems. Any host or
/// framework `PostUpdate` system that takes `ResMut<PhysicsWorld>` should join this set so it
/// finishes before the probe window opens.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PhysicsPostUpdateWriters;

/// The physics plugin (specs/15). The step runs in `FixedUpdate` at `FixedTime::hz`; add
/// this plugin after the scene plugin so `LevelSettings` gravity is available.
pub struct PhysicsPlugin;

/// Spawn-order tracking is a hard requirement for every component whose arrival order sorts a
/// simulation feed (ADR-1347): the untracked fallback sorts by entity ids that parallel
/// `Commands::spawn` calls reserve in thread-timing order, which diverges between runs and
/// machines. Fail at plugin-build time instead of stepping a nondeterministic world.
pub(crate) fn must_track_spawn_order<C: Component>(world: &mut World) {
    if let Err(error) = try_track_spawn_order::<C>(world) {
        panic!(
            "spawn-order tracking of `{}` failed ({error:?}): insertion order would follow \
             thread-timing entity ids and break deterministic replays. Add the physics plugin \
             before anything that inserts `{}` or hooks its on_add/on_remove.",
            std::any::type_name::<C>(),
            std::any::type_name::<C>()
        );
    }
}

/// The component whose spawn-order tracking [`track_physics_spawn_order`] could not start, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicsSpawnOrderError {
    /// The component's type name.
    pub component: &'static str,
    /// Why its hooks could not be installed.
    pub error: TrackSpawnOrderError,
}

impl std::fmt::Display for PhysicsSpawnOrderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "spawn-order tracking of `{}` failed ({:?})",
            self.component, self.error
        )
    }
}

impl std::error::Error for PhysicsSpawnOrderError {}

/// Starts the spawn-order tracking [`PhysicsPlugin`] requires (ADR-1347) without the rest of
/// the plugin: rigid bodies, colliders, joints, authored collision, mesh colliders and force fields have their
/// arrivals numbered from now on. Idempotent; the plugin calls it itself.
///
/// The hooks can only be installed before the first entity holds the component. A host that
/// puts level content into a world *before* a game's `register` may add the plugin (play in
/// editor spawns the edit level first) calls this before that spawn: the level's bodies are
/// then numbered in spawn order, and the game's `PhysicsPlugin` finds tracking already on
/// instead of failing (ADR-9180).
///
/// # Errors
///
/// The first component whose tracking cannot start: an entity already holds it, or its
/// `on_add`/`on_remove` hooks belong to someone else.
pub fn track_physics_spawn_order(world: &mut World) -> Result<(), PhysicsSpawnOrderError> {
    fn one<C: Component>(world: &mut World) -> Result<(), PhysicsSpawnOrderError> {
        try_track_spawn_order::<C>(world).map_err(|error| PhysicsSpawnOrderError {
            component: std::any::type_name::<C>(),
            error,
        })
    }
    /// Tracking whose `on_remove` hook also records the removal for `sync_removed`. Tracking
    /// started earlier without the callback is accepted: the plugin then records the removal
    /// with a `Remove` observer instead.
    fn with_removal<C: Component, R: SpawnOrderRemoval>(
        world: &mut World,
    ) -> Result<(), PhysicsSpawnOrderError> {
        match try_track_spawn_order_with_removal::<C, R>(world) {
            Err(TrackSpawnOrderError::HooksTaken)
                if world
                    .get_resource::<SpawnOrder<C>>()
                    .is_some_and(SpawnOrder::is_tracking) =>
            {
                Ok(())
            }
            result => result.map_err(|error| PhysicsSpawnOrderError {
                component: std::any::type_name::<C>(),
                error,
            }),
        }
    }
    with_removal::<RigidBody, BodyRemovalRecord>(world)?;
    one::<BodyKind>(world)?;
    with_removal::<Collider, ColliderRemovalRecord>(world)?;
    one::<ColliderShape>(world)?;
    one::<Joint>(world)?;
    one::<crate::authored_collision::AuthoredCollision>(world)?;
    one::<crate::mesh_collider::MeshCollider>(world)?;
    // The force-field fold order (sums and the gravity tie-break) follows spawn order.
    one::<crate::fields::ForceField>(world)
}

/// Installs `hook` as the `on_remove` hook of `C`. False when that is no longer possible: an
/// entity already holds `C` (hooks are fixed once the component is in an archetype) or the slot
/// is taken.
fn install_removal_hook<C: Component>(
    world: &mut World,
    hook: regia_ecs::ecs::lifecycle::ComponentHook,
) -> bool {
    let in_use = world
        .component_id::<C>()
        .is_some_and(|id| world.archetypes().iter().any(|archetype| archetype.contains(id)));
    !in_use
        && world
            .register_component_hooks::<C>()
            .try_on_remove(hook)
            .is_some()
}

impl Plugin for PhysicsPlugin {
    fn build(&self, app: &mut App) {
        crate::execution::register_step_executor();
        // `init_resource`: settings a project inserted before adding the plugin are kept.
        app.init_resource::<PhysicsSettings>()
            .init_resource::<Gravity>()
            .init_resource::<PhysicsWorld>()
            .init_resource::<crate::parent_warning::ParentedBodyWarnings>()
            .init_resource::<BodyBudget>()
            .init_resource::<crate::layers::PhysicsLayers>()
            .init_resource::<crate::material::PhysicsMaterials>()
            .init_resource::<crate::debug_draw::PhysicsDebugDraw>()
            .register_type::<crate::material::PhysicsMaterialRef>()
            // Saved in levels even where the game adds no DestructionPlugin (ADR-9750).
            .register_type::<crate::destruction::DestructibleSource>()
            .init_resource::<crate::stream_hooks::FrozenChanges>()
            .init_resource::<crate::terrain_tiles::TerrainTiles>()
            .init_resource::<crate::terrain_tiles::TerrainTileStats>()
            .add_message::<regia_scene::streaming::OriginShifted>()
            .add_message::<CollisionStarted>()
            .add_message::<CollisionEnded>()
            .add_message::<TriggerEnter>()
            .add_message::<TriggerExit>()
            .add_message::<ContactForce>()
            .add_message::<JointBroken>()
            .add_message::<PhysicsEvent>()
            .add_message::<crate::events::BodySlept>()
            .add_message::<crate::events::BodyWoke>()
            .init_resource::<crate::events::SleepEventLog>()
            .register_type::<RigidBody>()
            .register_type::<BodyKind>()
            .register_type::<LockedAxes>()
            .register_type::<Mass>()
            .register_type::<Velocity>()
            .register_type::<ExternalForce>()
            .register_type::<ExternalImpulse>()
            .register_type::<Teleport>()
            .register_type::<NoInterpolation>()
            .register_type::<Collider>()
            .register_type::<ColliderShape>()
            .register_type::<crate::components::ColliderRole>()
            .register_type::<Option<ColliderShape>>()
            .register_type::<ShapeAxis>()
            .register_type::<CombineRule>()
            .register_type::<CollisionLayer>()
            .register_type::<ActiveEvents>()
            .register_type::<Joint>()
            .register_type::<JointNoContacts>()
            .register_type::<crate::components::JointBreakTorque>()
            .register_type::<JointKind>()
            .register_type::<JointMotorConfig>()
            .register_type::<PathControlPoint>()
            .register_type::<Vec<PathControlPoint>>()
            .register_type::<PathRotationMode>()
            .register_type::<PathMotorMode>()
            .register_type::<CharacterBody>()
            .register_type::<CharacterGround>()
            .register_type::<DebrisTag>()
            .register_type::<BodyHandle>()
            .register_type::<ColliderHandle>()
            .register_type::<crate::components::JointHandle>()
            .register_type::<crate::layers::LayerGroups>()
            .register_type::<crate::typed::PhysicsAabb>()
            .register_type::<crate::authored_collision::AuthoredCollision>()
            .register_type::<crate::mesh_collider::MeshCollider>();

        // Number the arrivals of the components rapier inserts, so insertion order does not
        // follow entity ids that parallel `Commands::spawn` calls reserve in thread-timing
        // order (ADR-1347). Tracking is a hard requirement: the id fallback is not
        // deterministic, so a component that cannot be tracked fails the build instead. A host
        // that started it earlier (`track_physics_spawn_order`, ADR-9180) is found on here.
        if let Err(failed) = track_physics_spawn_order(app.world_mut()) {
            panic!(
                "{failed}: insertion order would follow thread-timing entity ids and break \
                 deterministic replays. Add the physics plugin (or call \
                 `regia_physics::track_physics_spawn_order`) before anything that inserts `{}` \
                 or hooks its on_add/on_remove.",
                failed.component
            );
        }

        // Removals are recorded the moment they happen and applied by `sync_removed` before
        // the next step: removal messages are cleared every frame and would be lost when
        // several frames pass without a fixed step.
        crate::stream_hooks::register_gate(app.world_mut());
        app.add_observer(crate::stream_hooks::record_frozen)
            .add_observer(crate::stream_hooks::record_woken);
        // Bodies and colliders, which mass despawns remove by the thousand, are recorded by
        // `on_remove` hooks (one call each) rather than observers (one system run each); an
        // observer stands in where the hook slot was taken before the plugin was added.
        if !app
            .world()
            .get_resource::<SpawnOrder<RigidBody>>()
            .is_some_and(SpawnOrder::has_removal::<BodyRemovalRecord>)
        {
            app.add_observer(record_body_removal);
        }
        if !app
            .world()
            .get_resource::<SpawnOrder<Collider>>()
            .is_some_and(SpawnOrder::has_removal::<ColliderRemovalRecord>)
        {
            app.add_observer(record_collider_removal);
        }
        if !install_removal_hook::<BodyHandle>(app.world_mut(), body_handle_removed) {
            app.add_observer(record_body_handle_removal);
        }
        if !install_removal_hook::<ColliderHandle>(app.world_mut(), collider_handle_removed) {
            app.add_observer(record_collider_handle_removal);
        }
        app.add_observer(record_joint_removal)
            .add_observer(record_joint_no_contacts_removal)
            .add_observer(record_force_removal);
        // The capture hook (spec 15 "Capture hook"): its handle, and the two systems that bracket
        // `step_physics` (attach, detach and the frame boundary before; the report after).
        #[cfg(feature = "capture")]
        {
            app.init_resource::<crate::capture::PhysicsCapture>();
            app.add_systems(
                FixedUpdate,
                (
                    crate::capture::sync_capture
                        .after(sync_velocity_and_forces)
                        .before(step_physics),
                    crate::capture::report_capture
                        .after(step_physics)
                        .before(check_joint_breaks),
                )
                    .in_set(PhysicsStep),
            );
        }

        // The fixed-step sync chain (spec 15 § 1): removals first so re-created components
        // on the same frame behave, then additions, joints, inputs, the step, breaks and
        // the event flush.
        app.add_systems(
            FixedUpdate,
            (
                sync_parked,
                sync_removed,
                sync_added_bodies,
                sync_added_colliders,
                crate::stream_hooks::apply_stream_frozen,
                crate::stream_hooks::mark_physics_gate,
                crate::stream_hooks::mark_terrain_gate,
                crate::terrain_tiles::step_terrain_tiles,
                sync_layer_table_changes,
                sync_collider_changes,
                sync_joints,
                sync_body_properties,
                sync_kinematic_poses,
                sync_velocity_and_forces,
                step_physics,
                check_joint_breaks,
                flush_physics_events,
            )
                .chain()
                .in_set(PhysicsStep),
        );

        // World streaming (spec 78 § 4.3): the guard runs before the step, the sources after it, and
        // a rebase reaches rapier before anything plans on the new positions. Animation's fixed
        // set (property tracks → kinematic Transforms) runs before the step consumes them
        // (ADR-4653).
        app.configure_sets(
            FixedUpdate,
            PhysicsStep
                .after(regia_app::FixedUpdateSet::Animation)
                .after(StreamSet::Guard)
                .before(StreamSet::Sources),
        );
        app.add_systems(
            FixedUpdate,
            (
                crate::stream_hooks::mark_stream_guarded
                    .before(StreamSet::Guard)
                    .in_set(regia_app::FixedAnchor::MarkStream),
                crate::stream_hooks::apply_stream_teleports
                    .before(StreamSet::Guard)
                    .in_set(regia_app::FixedAnchor::StreamTeleports),
                crate::stream_hooks::shift_physics_origin
                    .after(StreamSet::Rebase)
                    .before(StreamSet::Plan)
                    .in_set(regia_app::FixedAnchor::ShiftPhysics),
            ),
        );

        // M14 debris lifecycle: init → despawn → budget (spawn time before despawn checks).
        // Grouped into `PhysicsPostUpdateWriters` and ordered before `AnimationApply` so
        // `PostUpdate` physics-probe publishers wait on one set (ADR-13676).
        app.configure_sets(
            PostUpdate,
            PhysicsPostUpdateWriters.before(PostUpdateSet::AnimationApply),
        );
        app.add_systems(
            PostUpdate,
            (
                init_debris_spawn_times,
                despawn_expired_debris,
                enforce_body_budget,
            )
                .chain()
                .in_set(PhysicsPostUpdateWriters),
        );

        // Authored collision proxies (ADR-2341): opt-in per entity, outside the fixed chain so the
        // fixed-step schedule (and its determinism traces) is unchanged.
        app.add_systems(
            PreUpdate,
            crate::authored_collision::attach_authored_colliders.in_set(regia_app::PreAnchor::AttachAuthored),
        );
        // Triangle-mesh colliders from mesh assets (ADR-10569): opt-in per entity, same place.
        app.add_systems(
            PreUpdate,
            crate::mesh_collider::attach_mesh_colliders.in_set(regia_app::PreAnchor::AttachMesh),
        );
        // spec 15 § 1: a body under a non-physics parent fights the world-pose writeback;
        // count it for the editor warning and the agent counter. Play worlds only: the
        // edit world has no PhysicsPlugin.
        app.add_systems(
            PostUpdate,
            crate::parent_warning::warn_parented_bodies.in_set(regia_app::PostAnchor::WarnParented),
        );
        // The frame's fixed steps have all run by `Last`: close the event count there so
        // `physics.stats` reports whole frames.
        app.add_systems(
            Last,
            crate::events::close_physics_event_frame.in_set(regia_app::LastAnchor::ClosePhysicsEvents),
        );
        // Named physics materials (ADR-2424): only colliders carrying a `PhysicsMaterialRef` are touched.
        app.add_systems(
            PreUpdate,
            crate::material::apply_physics_materials.in_set(regia_app::PreAnchor::ApplyMaterials),
        );
        // Step policy (ADR-14717): `PreUpdate` runs before the app schedules the frame's fixed steps.
        app.add_systems(
            PreUpdate,
            crate::world::apply_step_policy.in_set(regia_app::PreAnchor::ApplyStepPolicy),
        );

        // Debug draw lines (ADR-2424): outside the fixed chain, read-only on the rapier world. The
        // system returns before writing while the draw is off, so this schedule has no run condition.
        app.add_systems(
            PostUpdate,
            crate::debug_draw::collect_physics_debug.in_set(regia_app::PostAnchor::CollectDebug),
        );

        // Force fields (ADR-3348): after the velocity sync, before the step. With no `ForceField`
        // the system returns before writing a force, so this schedule has no run condition.
        app.init_resource::<crate::fields::FieldScratch>()
            .add_observer(crate::fields::clear_pad_occupancy)
            .register_type::<crate::fields::ForceField>()
            .register_type::<crate::fields::FieldKind>()
            .register_type::<crate::fields::FieldVolume>()
            .register_type::<crate::fields::FieldMode>()
            .register_type::<crate::fields::Falloff>();
        // `sync_capture` sits between this system and `step_physics` and both write `PhysicsWorld`.
        // The capture system is compiled in only with that feature.
        #[cfg(feature = "capture")]
        app.add_systems(
            FixedUpdate,
            crate::fields::apply_force_fields
                .after(sync_velocity_and_forces)
                .before(crate::capture::sync_capture)
                .before(step_physics)
                .in_set(PhysicsStep),
        );
        #[cfg(not(feature = "capture"))]
        app.add_systems(
            FixedUpdate,
            crate::fields::apply_force_fields
                .after(sync_velocity_and_forces)
                .before(step_physics)
                .in_set(PhysicsStep),
        );

        // Interpolation of dynamic bodies (spec 15 § 1) in the PhysicsSync set.
        app.add_systems(
            PostUpdate,
            interpolate_transforms.in_set(PostUpdateSet::PhysicsSync),
        );
    }

    fn finish(&self, _app: &mut App) {
        tracing::info!(target: "regia_physics", "PhysicsPlugin finished");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_registers_resources() {
        let mut app = App::new();
        app.add_plugins(PhysicsPlugin);
        app.update();

        let world = app.world();
        assert!(world.contains_resource::<PhysicsSettings>());
        assert!(world.contains_resource::<Gravity>());
        assert!(world.contains_resource::<PhysicsWorld>());
        assert!(world.contains_resource::<BodyBudget>());
        assert!(world.contains_resource::<crate::layers::PhysicsLayers>());
    }

    /// `apply_force_fields` and `collect_physics_debug` guard themselves. A run condition on
    /// either would force that whole schedule onto one thread.
    #[test]
    fn force_and_debug_systems_have_no_run_condition() {
        use regia_ecs::ecs::schedule::Schedules;
        let mut app = App::new();
        app.add_plugins(PhysicsPlugin);
        let schedules = app.world().resource::<Schedules>();
        let mut found = 0;
        // `FixedUpdate` and `PostUpdate` are different types, so each lookup is its own call.
        // `ShortName` does not compare with `&str`; `Display` is the collapsed system name.
        let count = |schedule: &Schedule, wanted: &str| -> usize {
            let mut n = 0;
            for (_, system, conditions) in schedule.graph().systems.iter() {
                let name = system.name().shortname().to_string();
                if name == wanted {
                    assert!(conditions.is_empty(), "{name} still has a run condition");
                    n += 1;
                }
            }
            n
        };
        if let Some(schedule) = schedules.get(FixedUpdate) {
            found += count(schedule, "apply_force_fields");
        }
        if let Some(schedule) = schedules.get(PostUpdate) {
            found += count(schedule, "collect_physics_debug");
        }
        assert_eq!(found, 2);
    }

    #[test]
    fn plugin_registers_messages() {
        use regia_ecs::ecs::message::Messages;
        let mut app = App::new();
        app.add_plugins(PhysicsPlugin);
        assert!(app.world().contains_resource::<Messages<CollisionStarted>>());
        assert!(app.world().contains_resource::<Messages<TriggerEnter>>());
        assert!(app.world().contains_resource::<Messages<JointBroken>>());
    }

    /// A `RigidBody` in the world before the plugin builds would turn spawn-order tracking off
    /// and leave rapier insertion order to thread-timing entity ids, so it fails loudly at build
    /// time.
    #[test]
    #[should_panic(expected = "spawn-order tracking of")]
    fn plugin_build_fails_when_a_tracked_component_is_already_in_use() {
        let mut app = App::new();
        app.world_mut().spawn(RigidBody::default());
        app.add_plugins(PhysicsPlugin);
    }

    /// The other way tracking used to fail open: another owner holding a component's `on_add`
    /// hook slot.
    #[test]
    #[should_panic(expected = "spawn-order tracking of")]
    fn plugin_build_fails_when_a_tracked_components_hooks_are_taken() {
        let mut app = App::new();
        app.world_mut()
            .register_component_hooks::<RigidBody>()
            .on_add(|_world, _context| {});
        app.add_plugins(PhysicsPlugin);
    }

    /// ADR-9180: a host that spawns level content before the game's `register` (play in editor)
    /// starts tracking first; the plugin then builds over the existing bodies, which keep the
    /// numbers they arrived with.
    #[test]
    fn tracking_started_before_the_level_lets_the_plugin_build_over_it() {
        use regia_ecs::spawn_order::SpawnOrder;
        let mut app = App::new();
        track_physics_spawn_order(app.world_mut()).expect("a fresh world tracks");
        let floor = app
            .world_mut()
            .spawn((RigidBody::default(), Collider::default()))
            .id();
        let crate_body = app
            .world_mut()
            .spawn((RigidBody::default(), Collider::default()))
            .id();
        app.add_plugins(PhysicsPlugin);
        // Idempotent: a second call with tracking on is not an error.
        assert_eq!(track_physics_spawn_order(app.world_mut()), Ok(()));
        let order = app.world().resource::<SpawnOrder<Collider>>();
        assert!(order.is_tracking());
        assert_eq!(order.get(floor), Some(0));
        assert_eq!(order.get(crate_body), Some(1));
        app.update();
        assert!(app.world().contains_resource::<PhysicsWorld>());
    }

    /// Spawns `n` entities holding a body, a collider and both handles, as `sync_added_*` leaves
    /// them.
    fn spawn_synced(app: &mut App, n: u32) -> Vec<Entity> {
        (0..n)
            .map(|i| {
                app.world_mut()
                    .spawn((
                        RigidBody::default(),
                        Collider::default(),
                        BodyHandle::from_raw(i),
                        ColliderHandle::from_raw(i),
                    ))
                    .id()
            })
            .collect()
    }

    /// The entities each removal record holds, in order.
    fn recorded(app: &App) -> [Vec<Entity>; 4] {
        let pending = &app.world().resource::<PhysicsWorld>().pending_removals;
        [
            pending.body_handles.iter().map(|(e, _)| *e).collect(),
            pending.collider_handles.iter().map(|(e, _)| *e).collect(),
            pending.bodies.clone(),
            pending.colliders.clone(),
        ]
    }

    /// The plugin records body and collider removals with hooks: tracking carries the removal
    /// callbacks, and each removal is recorded once, in removal order, with the handle it held.
    #[test]
    fn removals_are_recorded_once_by_hooks_in_removal_order() {
        use regia_ecs::spawn_order::SpawnOrder;
        let mut app = App::new();
        app.add_plugins(PhysicsPlugin);
        assert!(
            app.world()
                .resource::<SpawnOrder<RigidBody>>()
                .has_removal::<BodyRemovalRecord>()
        );
        assert!(
            app.world()
                .resource::<SpawnOrder<Collider>>()
                .has_removal::<ColliderRemovalRecord>()
        );
        let e = spawn_synced(&mut app, 4);
        app.world_mut().despawn(e[2]);
        app.world_mut().despawn(e[0]);
        app.world_mut()
            .entity_mut(e[3])
            .remove::<(RigidBody, ColliderHandle)>();
        app.world_mut().despawn(e[1]);
        let [body_handles, collider_handles, bodies, colliders] = recorded(&app);
        assert_eq!(body_handles, vec![e[2], e[0], e[1]]);
        assert_eq!(collider_handles, vec![e[2], e[0], e[3], e[1]]);
        assert_eq!(bodies, vec![e[2], e[0], e[3], e[1]]);
        assert_eq!(colliders, vec![e[2], e[0], e[1]]);
        let pending = &app.world().resource::<PhysicsWorld>().pending_removals;
        assert_eq!(pending.body_handles[0].1, BodyHandle::from_raw(2).to_handle());
        assert_eq!(
            pending.collider_handles[2].1,
            ColliderHandle::from_raw(3).to_handle()
        );
    }

    /// Where tracking started without the removal callbacks and another owner holds the handle
    /// hook slots, the observers stand in: still one record per removal, in the same order.
    #[test]
    fn taken_hook_slots_fall_back_to_observers() {
        let mut app = App::new();
        try_track_spawn_order::<RigidBody>(app.world_mut()).expect("a fresh world tracks");
        try_track_spawn_order::<Collider>(app.world_mut()).expect("a fresh world tracks");
        app.world_mut()
            .register_component_hooks::<BodyHandle>()
            .on_remove(|_world, _context| {});
        app.world_mut()
            .register_component_hooks::<ColliderHandle>()
            .on_remove(|_world, _context| {});
        app.add_plugins(PhysicsPlugin);
        let e = spawn_synced(&mut app, 3);
        app.world_mut().despawn(e[1]);
        app.world_mut()
            .entity_mut(e[2])
            .remove::<(RigidBody, ColliderHandle)>();
        app.world_mut().despawn(e[0]);
        let [body_handles, collider_handles, bodies, colliders] = recorded(&app);
        assert_eq!(body_handles, vec![e[1], e[0]]);
        assert_eq!(collider_handles, vec![e[1], e[2], e[0]]);
        assert_eq!(bodies, vec![e[1], e[2], e[0]]);
        assert_eq!(colliders, vec![e[1], e[0]]);
    }

    /// The helper reports which component failed instead of panicking; the plugin panics.
    #[test]
    fn tracking_reports_the_component_already_in_use() {
        let mut app = App::new();
        app.world_mut().spawn(Collider::default());
        let failed = track_physics_spawn_order(app.world_mut()).expect_err("in use");
        assert_eq!(failed.component, std::any::type_name::<Collider>());
        assert_eq!(failed.error, TrackSpawnOrderError::ComponentInUse);
    }
}
