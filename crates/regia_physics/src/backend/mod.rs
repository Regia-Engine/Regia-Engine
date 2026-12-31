// SPDX-License-Identifier: MPL-2.0
//! The physics backend seam (ADR-14239, spec 15 "Backends").
//!
//! The facade systems (step, sync, queries, events, core joints) reach the simulation through
//! the traits here instead of through rapier's sets and pipelines. Only Regia plain types cross
//! the seam: [`BodyId`] and [`ColliderId`] are the handle components (an index and a generation),
//! shapes are [`ColliderShape`], poses are `(Vec3, Quat)`, and results are the records below.
//!
//! Dispatch is static: the traits are implemented for [`PhysicsWorld`](crate::PhysicsWorld), the
//! world resource, and every call site names that type. A second backend supplies its own state
//! type with these traits; nothing here is a trait object per body or per contact.
//!
//! `backend::rapier` is the one implementation. The rapier-specific parts of the public API
//! (the world's public rapier sets, `query_pipeline`, rapier handle conversions, the solver
//! hooks of the vehicle and destruction systems) are listed in spec 15 "Backends" with the
//! capability names a second backend reports as unsupported.

pub(crate) mod phys_v2;
pub(crate) mod phys_v2_character;
pub(crate) mod phys_v2_contacts;
pub(crate) mod phys_v2_query;
pub(crate) mod phys_v2_store;
pub(crate) mod rapier;
pub(crate) mod rapier_joints;

#[cfg(test)]
mod multibody_tests;
#[cfg(test)]
mod query_index_fast_path_tests;

use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;

use crate::components::{BodyKind, Collider, ColliderShape, CollisionLayer, Joint, Mass, RigidBody};
use crate::layers::PhysicsLayers;
/// A body in the backend: the `BodyHandle` component's index and generation.
pub(crate) type BodyId = crate::components::BodyHandle;
/// A collider in the backend: the `ColliderHandle` component's index and generation.
pub(crate) type ColliderId = crate::components::ColliderHandle;
/// A joint in the backend: the `JointHandle` component's index and generation.
pub(crate) type JointId = crate::components::JointHandle;
/// The time-step numbers of one step.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StepParams {
    /// Step length in seconds.
    pub dt: f32,
    /// Solver iterations, already clamped to `1..=MAX_SOLVER_ITERATIONS`.
    pub solver_iterations: usize,
    /// CCD substeps, already clamped to `1..=MAX_CCD_SUBSTEPS`.
    pub ccd_substeps: usize,
}
/// What one step reports back.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StepOutcome {
    /// Wall time the backend's step took, seconds.
    pub elapsed_secs: f64,
    /// Contact prediction distance of the step, meters (the swept-CCD clamp uses it).
    pub prediction_distance: f32,
    /// Where the step spent its time; the write-back is the caller's to fill.
    pub times: crate::execution::PhysicsStepTimes,
}
/// World stepping.
pub(crate) trait WorldBackend {
    /// Wakes every sleeping dynamic body (a gravity change does not wake them by itself).
    fn wake_sleeping_dynamic_bodies(&mut self);
    /// Advances the simulation by one step under `gravity`, buffering the step's events.
    fn step_world(&mut self, gravity: Vec3, params: StepParams) -> StepOutcome;
    /// Attaches a capture observer (spec 15 "Capture hook"), or detaches with `None`; returns
    /// the previous one. The observer is called after every step reported through
    /// [`WorldBackend::capture_after_step`] and never changes the simulation.
    #[cfg(feature = "capture")]
    fn set_step_observer(
        &mut self,
        observer: Option<Box<dyn crate::capture::StepObserver>>,
    ) -> Option<Box<dyn crate::capture::StepObserver>>;
    /// Starts a new frame: the next captured step reports `frame_step` `0`.
    #[cfg(feature = "capture")]
    fn capture_begin_frame(&mut self);
    /// Reports finished step `step` of length `dt` to the attached observer; one branch when
    /// none is attached.
    #[cfg(feature = "capture")]
    fn capture_after_step(&mut self, step: u64, dt: f32);
}
/// What a body is built from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum BodyDesc<'a> {
    /// A `RigidBody` component with its optional `Mass`.
    Full {
        /// The component.
        body: &'a RigidBody,
        /// Its explicit mass, if any.
        mass: Option<&'a Mass>,
    },
    /// A legacy `BodyKind` alone: default material, may sleep, starts awake.
    Legacy(BodyKind),
}
/// A body's simulated state.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BodyState {
    /// Dynamic body.
    pub is_dynamic: bool,
    /// Kinematic body.
    pub is_kinematic: bool,
    /// World translation.
    pub translation: Vec3,
    /// World rotation.
    pub rotation: Quat,
    /// Linear velocity, m/s.
    pub linear: Vec3,
    /// Angular velocity, rad/s.
    pub angular: Vec3,
}
/// What applying an impulse did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImpulseOutcome {
    /// No such body.
    NoBody,
    /// The body is not dynamic; the impulse waits.
    NotDynamic,
    /// Applied.
    Applied,
}
/// Rigid bodies.
pub(crate) trait BodyOps {
    /// Inserts a body for `entity` at `pose` and records the entity maps. The second value
    /// counts body fields substituted with defaults (non-finite input).
    fn insert_body(&mut self, entity: Entity, desc: BodyDesc<'_>, pose: (Vec3, Quat)) -> (BodyId, u32);
    /// Removes a body, its colliders and joints.
    fn remove_body_id(&mut self, body: BodyId);
    /// Whether the body exists and is dynamic.
    fn body_is_dynamic(&self, body: BodyId) -> bool;
    /// The body's state, `None` when it does not exist.
    fn body_state(&self, body: BodyId) -> Option<BodyState>;
    /// Sets the next pose of a kinematic body.
    fn set_next_kinematic_pose(&mut self, body: BodyId, translation: Vec3, rotation: Quat);
    /// Sets linear and angular velocity, waking the body.
    fn set_body_velocity(&mut self, body: BodyId, linear: Vec3, angular: Vec3);
    /// Replaces the body's user force and torque, waking it.
    fn set_body_force(&mut self, body: BodyId, force: Vec3, torque: Vec3);
    /// Applies a linear and an angular impulse to a dynamic body.
    fn apply_body_impulse(&mut self, body: BodyId, impulse: Vec3, torque_impulse: Vec3) -> ImpulseOutcome;
}
/// Colliders and shapes.
pub(crate) trait ShapeOps {
    /// Builds and inserts `collider` (its offset already composed) against `body` for `entity`.
    /// `None` for an invalid shape; the count is material numbers substituted with defaults.
    fn insert_collider_for(
        &mut self,
        entity: Entity,
        body: BodyId,
        collider: &Collider,
        layers: &PhysicsLayers,
    ) -> Option<(ColliderId, u32)>;
    /// Inserts a legacy bare-shape collider with default material. `None` for an invalid shape.
    fn insert_shape_collider(
        &mut self,
        entity: Entity,
        body: BodyId,
        shape: &ColliderShape,
    ) -> Option<ColliderId>;
    /// Removes a collider.
    fn remove_collider_id(&mut self, collider: ColliderId);
    /// The body a collider is attached to.
    fn collider_parent(&self, collider: ColliderId) -> Option<BodyId>;
}
/// A query's collider filter, in Regia terms.
pub(crate) struct QueryScope<'a> {
    /// The layer table; `None` lets every layer through.
    pub layers: Option<&'a PhysicsLayers>,
    /// The layer the query belongs to (selects a query-matrix row).
    pub from_layer: Option<&'a CollisionLayer>,
    /// Target layer mask.
    pub layer_mask: Option<u32>,
    /// Skip sensors.
    pub exclude_sensors: bool,
    /// Test colliders' complex query shapes where they have one (`QueryGeometry::Complex`).
    pub complex: bool,
    /// Whether a collider's entity may be hit. A collider without an entity never is.
    pub allow: &'a dyn Fn(Entity) -> bool,
}
/// A ray hit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RayHitRecord {
    /// The collider.
    pub collider: ColliderId,
    /// Its entity.
    pub entity: Entity,
    /// Distance along the normalized ray.
    pub toi: f32,
    /// World normal, turned outward along the ray when the ray leaves the shape.
    pub normal: Vec3,
}
/// A shape-cast hit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShapeHitRecord {
    /// Its entity.
    pub entity: Entity,
    /// World witness point on the hit collider.
    pub point: Vec3,
    /// World normal on the hit collider.
    pub normal: Vec3,
    /// Time of impact (meters: the direction is normalized).
    pub toi: f32,
}
/// A closest-point result.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PointHitRecord {
    /// Its entity.
    pub entity: Entity,
    /// The projection of the query point.
    pub point: Vec3,
    /// The query point is inside.
    pub is_inside: bool,
    /// Outward surface normal.
    pub normal: Vec3,
    /// Signed surface distance.
    pub distance: f32,
}
/// A query that may be refused for an unbuildable shape.
pub(crate) enum ShapeQuery<T> {
    /// The query shape could not be built.
    InvalidShape,
    /// The answer.
    Done(T),
}
/// Spatial queries. Inputs are validated by the caller (finite origins and poses, a unit
/// direction, a non-negative distance).
pub(crate) trait QueryOps {
    /// The nearest ray hit; a ray starting inside a shape reports where it leaves it.
    fn ray_closest(&self, scope: &QueryScope<'_>, origin: Vec3, dir: Vec3, max: f32) -> Option<RayHitRecord>;
    /// Whether any allowed collider hits the ray within `max`, matching
    /// `self.ray_closest(scope, origin, dir, max).is_some()` bit for bit (ADR-17294).
    fn ray_any(&self, scope: &QueryScope<'_>, origin: Vec3, dir: Vec3, max: f32) -> bool {
        self.ray_closest(scope, origin, dir, max).is_some()
    }
    /// Every ray hit with a finite distance, normal and point, unsorted.
    fn ray_all(&self, scope: &QueryScope<'_>, origin: Vec3, dir: Vec3, max: f32) -> Vec<RayHitRecord>;
    /// The first hit of `shape` swept from `pose` along unit `dir`.
    fn shape_cast(
        &self,
        scope: &QueryScope<'_>,
        shape: &ColliderShape,
        pose: (Vec3, Quat),
        dir: Vec3,
        max: f32,
    ) -> ShapeQuery<Option<ShapeHitRecord>>;
    /// Colliders intersecting `shape` at `pose`, unsorted.
    fn overlap_shape(
        &self,
        scope: &QueryScope<'_>,
        shape: &ColliderShape,
        pose: (Vec3, Quat),
    ) -> ShapeQuery<Vec<(ColliderId, Entity)>>;
    /// Colliders whose bounds touch the box, unsorted.
    fn overlap_box(&self, scope: &QueryScope<'_>, min: Vec3, max: Vec3) -> Vec<(ColliderId, Entity)>;
    /// The closest collider point within `max` of `point`.
    fn closest_point(&self, scope: &QueryScope<'_>, point: Vec3, max: f32) -> Option<PointHitRecord>;
}

/// Runs `f` with queries that many threads may call at the same time, passing the batch's
/// interaction groups so the index only refreshes moving colliders when the batch's layers can
/// hit them (ADR-17294).
///
/// `f` holds no lock a query takes, so it may wait for a task pool.
pub(crate) fn with_shared_queries_masked<R>(
    world: &crate::world::PhysicsWorld,
    groups: rapier3d::geometry::InteractionGroups,
    f: impl FnOnce(&(dyn QueryOps + Sync)) -> R,
) -> R {
    f(&phys_v2_query::SharedIndex::new_for_groups(world, groups))
}

/// Step events, read after a step.
pub(crate) trait EventSource {
    /// Takes the buffered events.
    fn drain_step_events(&self) -> Vec<crate::events::RawEvent>;
    /// A pair participant's entity and whether it is a sensor; removed colliders resolve until
    /// the flush after the step that reported them.
    fn pair_participant(&self, collider: ColliderId) -> Option<(Entity, bool)>;
    /// A live collider's entity.
    fn collider_entity(&self, collider: ColliderId) -> Option<Entity>;
}

/// Core-only joint description for joint kinds that rapier's `GenericJoint` cannot encode
/// (`Gear`, `RackAndPinion`, `Pulley`, `Path`). Stored beside the placeholder handle in
/// [`PhysicsWorld`](crate::PhysicsWorld) and materialized directly onto `regia_phys_core::World`
/// under the `phys_v2` backend.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ExtendedJointSpec {
    /// Gear joint (`w_a · axis_a + ratio * (w_b · axis_b) = 0`).
    Gear {
        /// Normalized hinge axis on body A (local space).
        axis_a: Vec3,
        /// Normalized hinge axis on body B (local space).
        axis_b: Vec3,
        /// Non-zero gear ratio.
        ratio: f32,
    },
    /// Rack-and-pinion joint (`w_a · hinge_axis - ratio * (v_b · slider_axis) = 0`).
    RackAndPinion {
        /// Normalized pinion hinge axis on body A (local space).
        hinge_axis: Vec3,
        /// Normalized rack slider axis on body B (local space).
        slider_axis: Vec3,
        /// Non-zero ratio (rad/m).
        ratio: f32,
    },
    /// Pulley joint over two fixed world-space points.
    Pulley {
        /// Local anchor on body A.
        anchor_a: Vec3,
        /// Local anchor on body B.
        anchor_b: Vec3,
        /// Fixed world-space pulley point on side A.
        fixed_point_a: Vec3,
        /// Fixed world-space pulley point on side B.
        fixed_point_b: Vec3,
        /// Positive mechanical advantage ratio (`L = len_a + ratio * len_b`).
        ratio: f32,
        /// Minimum effective length (`< 0` auto-measured).
        min_length: f32,
        /// Maximum effective length (`< 0` auto-measured).
        max_length: f32,
    },
    /// Hermite spline path joint attached to body A.
    Path {
        /// Local origin of the path frame on body A.
        anchor_a: Vec3,
        /// Local follower anchor on body B.
        anchor_b: Vec3,
        /// Validated Hermite control points (`>= 2`).
        points: Vec<crate::components::PathControlPoint>,
        /// Whether the spline closes into a loop.
        looped: bool,
        /// Orientation constraint mode along the path.
        rotation_mode: crate::components::PathRotationMode,
        /// Motor operating mode along the path tangent.
        motor_mode: crate::components::PathMotorMode,
        /// Target velocity (m/s) or target path fraction.
        motor_target: f32,
        /// Position motor spring frequency (Hz).
        motor_stiffness: f32,
        /// Position motor damping ratio.
        motor_damping: f32,
        /// Maximum motor force (N; `0` = unlimited).
        max_force: f32,
        /// Passive friction force when motor is `Off` (N).
        max_friction: f32,
    },
}

/// Core joints between two bodies (spec 15 § 2 `Joint`). The backend keeps the joint of each
/// joint entity; loads are read back after a step for `break_force` checks.
pub(crate) trait JointOps {
    /// Builds `joint` between bodies `a` and `b` for `entity` and inserts it, contacts between
    /// the two bodies off when `no_contacts`. Returns the joint and the count of non-finite
    /// joint fields dropped, or `None` when either body is gone.
    fn insert_joint(
        &mut self,
        entity: Entity,
        a: BodyId,
        b: BodyId,
        joint: &Joint,
        no_contacts: bool,
    ) -> Option<(JointId, u64)>;
    /// True when `entity`'s joint exists in the backend.
    fn joint_is_live(&self, entity: Entity) -> bool;
    /// Forgets `entity`'s joint record (the joint itself went with a body).
    fn forget_joint(&mut self, entity: Entity);
    /// Enables or disables contacts between the two bodies of an existing joint.
    fn set_joint_contacts_enabled(&mut self, joint: JointId, enabled: bool);
    /// The linear constraint force (N) `entity`'s joint applied on the last substep of
    /// `substep_dt` seconds, or `None` without a live joint.
    fn joint_linear_force(&self, entity: Entity, substep_dt: f32) -> Option<f32>;
    /// The torque (N·m) `entity`'s joint carried on the last substep of `substep_dt` seconds,
    /// or `None` without a live joint.
    fn joint_torque(&self, entity: Entity, substep_dt: f32) -> Option<f32>;
    /// A key that orders joints by insertion (index, generation), or `None` without a record.
    fn joint_order(&self, entity: Entity) -> Option<(u32, u32)>;
}
/// Shared handle to the authoritative `phys_v2` core state, allowing the tracked compatibility
/// sets to materialize on demand from committed core state without eager per-step copies.
#[derive(Clone)]
pub(crate) struct V2Handle {
    inner: std::sync::Arc<std::sync::RwLock<phys_v2::V2State>>,
}

impl Default for V2Handle {
    fn default() -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::RwLock::new(phys_v2::V2State::default())),
        }
    }
}

impl V2Handle {
    /// Shared read lock on the authoritative core state.
    #[inline]
    pub(crate) fn read(&self) -> std::sync::RwLockReadGuard<'_, phys_v2::V2State> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }
    /// Exclusive write lock on the authoritative core state.
    #[inline]
    pub(crate) fn write(&self) -> std::sync::RwLockWriteGuard<'_, phys_v2::V2State> {
        self.inner.write().unwrap_or_else(|e| e.into_inner())
    }
    /// Drive torque (N·m) of the joint `key` after the last step.
    pub(crate) fn drive_torque(&self, key: (u32, u32)) -> f32 {
        self.read().drive_torque(key)
    }
}
/// The Regia solver's state inside [`PhysicsWorld`](crate::PhysicsWorld): the authoritative
/// core state handle (ADR-15468, ADR-15726).
#[derive(Default)]
pub(crate) struct BackendState {
    /// The authoritative phys_v2 core world, bindings and ordered mutation queue.
    pub(crate) v2: V2Handle,
}

impl std::fmt::Debug for BackendState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackendState")
            .field("name", &BACKEND_NAME)
            .finish()
    }
}
/// The name of the backend this build steps with.
pub(crate) const BACKEND_NAME: &str = "phys_v2";

impl BackendState {
    /// The (force N, torque N·m) a joint carried on the last step, from the core solver.
    pub(crate) fn joint_load(&self, handle: rapier3d::dynamics::ImpulseJointHandle) -> Option<(f32, f32)> {
        {
            self.v2
                .read()
                .joint_loads
                .get(&phys_v2::joint_key(handle))
                .copied()
        }
    }
    /// The world-space (linear N·s, angular N·m·s) impulses a joint applied on the last substep.
    pub(crate) fn joint_impulses(
        &self,
        handle: rapier3d::dynamics::ImpulseJointHandle,
    ) -> Option<(Vec3, Vec3)> {
        phys_v2::joint_impulses(&self.v2.read(), handle)
    }
    /// What the agent method `physics.backend` and [`PhysicsWorld::backend_info`](crate::PhysicsWorld::backend_info) report.
    pub(crate) fn info(&self) -> BackendInfo {
        {
            let v2 = self.v2.read();
            BackendInfo {
                name: BACKEND_NAME,
                mode: v2.mode_name(),
                core_version: env!("CARGO_PKG_VERSION"),
                unsupported: phys_v2::UNSUPPORTED.to_vec(),
                unsupported_hits: v2.gaps.iter().map(|(name, count)| (*name, *count)).collect(),
            }
        }
    }
}
/// Which physics backend steps the world, and what it cannot do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendInfo {
    /// `"phys_v2"` (ADR-15623, ADR-15726). The rapier stepping feature is gone.
    pub name: &'static str,
    /// The determinism mode: `"Strict"` or `"Fast"`.
    pub mode: &'static str,
    /// The `regia_phys_core` version (the workspace version).
    pub core_version: &'static str,
    /// Capability names the backend does not support (spec 15 § 8 names). A facade call that
    /// needs one keeps its description but the step ignores it, warns once and counts the hit.
    pub unsupported: Vec<&'static str>,
    /// Unsupported capabilities hit so far, with their counts.
    pub unsupported_hits: Vec<(&'static str, u64)>,
}
/// A saved backend state for [`PhysicsWorld::save_backend_state`](crate::PhysicsWorld::save_backend_state).
#[derive(Debug, Clone)]
pub struct BackendSnapshot {
    inner: phys_v2::V2Snapshot,
    /// Keeps the type unconstructible outside the crate.
    _sealed: (),
}
/// Why a backend snapshot could not be taken or restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendSnapshotError {
    /// Kept so existing matches still compile. The Regia solver does not return this variant
    /// (ADR-15726).
    Unsupported,
    /// The backend refused the bytes or could not serialize its state.
    Failed(String),
}

impl std::fmt::Display for BackendSnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("not supported by this backend"),
            Self::Failed(why) => write!(f, "backend snapshot failed: {why}"),
        }
    }
}

impl std::error::Error for BackendSnapshotError {}

impl crate::PhysicsWorld {
    /// Which backend steps this world, its mode and version, and its unsupported capabilities.
    pub fn backend_info(&self) -> BackendInfo {
        self.backend.info()
    }
    /// The backend's own state hash: the core world's `StateHash`.
    pub fn backend_state_hash(&self) -> Option<u64> {
        Some(self.backend.v2.read().state_hash())
    }
    /// Saves the backend's simulation state (bodies, contacts, joints, warm-start data) for
    /// [`restore_backend_state`](crate::PhysicsWorld::restore_backend_state). The facade's
    /// own sets are not part of it: restore into the same world with the same bodies.
    ///
    /// # Errors
    /// `Failed` when the core cannot serialize. The Regia solver does not return
    /// [`BackendSnapshotError::Unsupported`]; that variant stays so existing matches compile.
    pub fn save_backend_state(&self) -> Result<BackendSnapshot, BackendSnapshotError> {
        {
            self.backend
                .v2
                .read()
                .save()
                .map(|inner| BackendSnapshot { inner, _sealed: () })
                .map_err(BackendSnapshotError::Failed)
        }
    }
    /// Restores a state saved by [`save_backend_state`](crate::PhysicsWorld::save_backend_state)
    /// and writes the restored poses and velocities back into the facade's bodies.
    ///
    /// # Errors
    /// `Failed` when the core refuses the bytes. The Regia solver does not return
    /// [`BackendSnapshotError::Unsupported`]; that variant stays so existing matches compile.
    pub fn restore_backend_state(&mut self, snapshot: &BackendSnapshot) -> Result<(), BackendSnapshotError> {
        phys_v2::restore(self, &snapshot.inner).map_err(BackendSnapshotError::Failed)
    }
}
#[cfg(test)]
mod tests {
    use crate::world::PhysicsWorld;
    use crate::{Collider, RigidBody};
    /// A kinematic body switched to the velocity-based type moves at the velocity set on it,
    /// step after step.
    #[test]
    fn a_velocity_based_kinematic_body_keeps_its_velocity() {
        let mut app = regia_app::App::new();
        app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs_f64(1.0 / 60.0),
        ));
        let mut fixed = regia_app::FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed).add_plugins(crate::PhysicsPlugin);
        let platform = app
            .world_mut()
            .spawn((
                regia_scene::Transform::IDENTITY,
                RigidBody::kinematic(),
                Collider::default(),
            ))
            .id();
        app.update();
        {
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            let handle = physics.body_handles[&platform];
            let Some(body) = physics.bodies.get_mut(handle) else {
                panic!("the platform has a body");
            };
            body.set_body_type(rapier3d::dynamics::RigidBodyType::KinematicVelocityBased, true);
            body.set_linvel(rapier3d::math::Vector::new(0.5, 0.0, 0.0), true);
        }
        let start = {
            let physics = app.world().resource::<PhysicsWorld>();
            physics.bodies[physics.body_handles[&platform]].translation().x
        };
        for _ in 0..60 {
            app.update();
        }
        let physics = app.world().resource::<PhysicsWorld>();
        let body = &physics.bodies[physics.body_handles[&platform]];
        let moved = body.translation().x - start;
        assert!((moved - 0.5).abs() < 0.02, "moved {moved} m in 1 s at 0.5 m/s");
        assert!(
            (body.linvel().x - 0.5).abs() < 1e-4,
            "velocity kept: {:?}",
            body.linvel()
        );
    }
    #[test]
    fn backend_info_matches_compiled_feature() {
        let info = PhysicsWorld::default().backend_info();

        {
            assert_eq!(info.name, "phys_v2");
            assert!(matches!(info.mode, "Strict" | "Fast"), "{info:?}");
        }
    }
}
