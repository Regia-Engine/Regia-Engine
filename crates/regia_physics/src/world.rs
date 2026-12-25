// SPDX-License-Identifier: MPL-2.0
//! Physics world resource and settings.
//!
//! Holds rapier's sets, the physics pipeline, integration parameters, gravity, the body budget,
//! debris-despawn tracking, the collider↔entity maps used by events and queries, and the
//! step's event buffer (specs/15 § 1, § 3).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use rapier3d::dynamics::{
    CCDSolver, ImpulseJointHandle, ImpulseJointSet, MultibodyJointSet, RigidBodyHandle, SoftBodySet,
};
use rapier3d::geometry::{ColliderHandle, NarrowPhase};
use rapier3d::math::Vector;
use rapier3d::pipeline::{PhysicsPipeline, QueryFilter, QueryPipeline, QueryPipelineMut};
use regia_app::{FixedTime, StepPolicy};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;

use crate::backend::{StepParams, WorldBackend};
use crate::events::EventBuffer;
use crate::execution::{PhysicsExecution, PhysicsStepTimes};
use crate::tracked_sets::{TrackedBodySet, TrackedBroadPhase, TrackedColliderSet, TrackedIslandManager};

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// Largest constraint-solver iteration count one step uses; larger settings are clamped.
pub const MAX_SOLVER_ITERATIONS: usize = 64;

/// Largest CCD substep count one step uses; larger settings are clamped.
pub const MAX_CCD_SUBSTEPS: usize = 16;

/// Gravity and other physics parameters, set at startup.
///
/// Gravity here is the fallback used when no `LevelSettings` resource exists; the level's
/// gravity wins while a level is loaded (specs/15 § 1). The fixed-step rate is
/// [`FixedTime::hz`](regia_app::FixedTime::hz) (the schedule that runs the step);
/// `fixed_hz` is kept for the M14 debris API and ignored by the scheduled step.
#[derive(Resource, Debug, Clone)]
pub struct PhysicsSettings {
    /// Gravity vector in world space (m/s²). Default: (0, -9.81, 0).
    pub gravity: Vec3,
    /// Maximum number of cosmetic debris bodies. When exceeded, oldest debris
    /// is despawned first. Use 0 for unlimited.
    pub max_debris_bodies: u32,
    /// Fixed-step rate in Hz. Default 60. (M14 debris API; the scheduled step uses
    /// `FixedTime::hz`.)
    pub fixed_hz: f64,
    /// Constraint-solver iterations per step (rapier `num_solver_iterations`). Default 4.
    /// Raise it for tall stacks, long joint chains and large mass ratios; each iteration
    /// costs solver time. Values below 1 are treated as 1, values above
    /// [`MAX_SOLVER_ITERATIONS`] are clamped.
    pub solver_iterations: usize,
    /// Maximum CCD substeps per step (rapier `max_ccd_substeps`). Default 1. More substeps
    /// let a fast CCD body keep moving after its first impact within the same step instead
    /// of losing the rest of that step's motion. Values below 1 are treated as 1, values above
    /// [`MAX_CCD_SUBSTEPS`] are clamped.
    pub ccd_substeps: usize,
    /// How a frame's simulation time becomes fixed steps (ADR-14717). `None` (the default) leaves
    /// [`FixedTime::policy`](regia_app::FixedTime::policy) as the app set it; `Some` is copied into
    /// it every `PreUpdate`, before the frame's steps are scheduled.
    ///
    /// [`StepPolicy::EvenSplit`] is for Fast-mode physics and presentation: it bounds the number
    /// of hidden steps a slow frame runs and splits the frame evenly between them, so step lengths
    /// follow the frame rate. Lockstep builds (the `physics-cross-platform-determinism` feature)
    /// refuse it: the policy is forced back to [`StepPolicy::Fixed`] and an error is logged.
    pub step_policy: Option<StepPolicy>,
    /// Mode, worker threads and parallel thresholds of the step (ADR-16071). Default: strict mode on
    /// one thread. Copied into the [`PhysicsWorld`] before every scheduled step.
    pub execution: PhysicsExecution,
}

impl Default for PhysicsSettings {
    fn default() -> Self {
        Self {
            gravity: Vec3::new(0.0, -9.81, 0.0),
            max_debris_bodies: 512,
            fixed_hz: 60.0,
            solver_iterations: 4,
            ccd_substeps: 1,
            step_policy: None,
            execution: PhysicsExecution::default(),
        }
    }
}

/// Whether this build refuses [`StepPolicy::EvenSplit`]: lockstep peers must cut every frame into
/// the same fixed steps, so step lengths can never depend on a frame's delta.
pub const LOCKSTEP_REFUSES_EVEN_SPLIT: bool = cfg!(feature = "physics-cross-platform-determinism");

/// The policy `requested` resolves to in this build: `EvenSplit` becomes `Fixed` when
/// [`LOCKSTEP_REFUSES_EVEN_SPLIT`] is set. Returns the policy and whether it was refused.
pub fn resolve_step_policy(requested: StepPolicy) -> (StepPolicy, bool) {
    match requested {
        StepPolicy::EvenSplit { .. } if LOCKSTEP_REFUSES_EVEN_SPLIT => (StepPolicy::Fixed, true),
        policy => (policy, false),
    }
}

/// `PreUpdate`: copies [`PhysicsSettings::step_policy`] into [`FixedTime`] before the frame's
/// steps are scheduled, and holds lockstep builds on [`StepPolicy::Fixed`] whichever way the
/// policy was set. Writes only on a change, so `FixedTime` change detection stays quiet; the
/// refusal is logged once per run of refused frames.
pub(crate) fn apply_step_policy(
    settings: Option<Res<PhysicsSettings>>,
    fixed: Option<ResMut<FixedTime>>,
    mut refusal_logged: Local<bool>,
) {
    let Some(mut fixed) = fixed else {
        return;
    };
    let requested = settings
        .and_then(|settings| settings.step_policy)
        .unwrap_or(fixed.policy);
    let (policy, refused) = resolve_step_policy(requested);
    if refused && !*refusal_logged {
        tracing::error!(
            target: "regia_physics",
            "StepPolicy::EvenSplit refused: lockstep builds step on StepPolicy::Fixed (ADR-14717)"
        );
    }
    *refusal_logged = refused;
    if fixed.policy != policy {
        fixed.policy = policy;
    }
}

/// Gravity extracted from [`PhysicsSettings`] for convenience.
#[derive(Resource, Debug, Clone)]
pub struct Gravity(pub Vector);

impl Default for Gravity {
    fn default() -> Self {
        Self(Vector::new(0.0, -9.81, 0.0))
    }
}

// ---------------------------------------------------------------------------
// Body budget
// ---------------------------------------------------------------------------

/// Tracks debris body count and spawn order for budget enforcement.
///
/// When the debris count exceeds [`PhysicsSettings::max_debris_bodies`], the oldest
/// debris entities are despawned (first-in-first-out).
#[derive(Resource, Debug, Default)]
pub struct BodyBudget {
    /// Debris entities in spawn order (oldest first).
    debris_order: VecDeque<Entity>,
}

impl BodyBudget {
    /// Records a new debris entity in the budget.
    pub fn push(&mut self, entity: Entity) {
        self.debris_order.push_back(entity);
    }

    /// Removes and returns the oldest debris entities exceeding `max_count`.
    /// Returns entities that should be despawned.
    pub fn enforce(&mut self, max_count: u32) -> Vec<Entity> {
        let max = max_count as usize;
        let mut overflow = Vec::new();
        while self.debris_order.len() > max {
            if let Some(oldest) = self.debris_order.pop_front() {
                overflow.push(oldest);
            }
        }
        overflow
    }

    /// Removes a specific entity from tracking (e.g., on despawn or lifetime expiry).
    pub fn remove(&mut self, entity: Entity) {
        self.debris_order.retain(|e| *e != entity);
    }

    /// Current number of tracked debris entities.
    pub fn len(&self) -> usize {
        self.debris_order.len()
    }

    /// Returns true if there are no debris entities.
    pub fn is_empty(&self) -> bool {
        self.debris_order.is_empty()
    }
}

/// Scratch for a run of body removals ([`PhysicsWorld::remove_body_batched`]): the `phys_v2`
/// removal records waiting for one submission, and the entities whose colliders went with the
/// removed bodies.
#[derive(Default)]
pub(crate) struct BodyRemovalBatch {
    /// Removed bodies whose `phys_v2` record is not submitted yet, in removal order, each with
    /// the range of `colliders` that went with it.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    queued: Vec<(RigidBodyHandle, std::ops::Range<usize>)>,
    /// The colliders of the removed bodies.
    colliders: Vec<ColliderHandle>,
    /// One body's colliders with their sensor flags, read before the colliders go.
    flags: Vec<(ColliderHandle, Option<bool>)>,
    /// Entities whose colliders went with a removed body, in removal order.
    pub(crate) owners: Vec<Entity>,
}

// ---------------------------------------------------------------------------
// PhysicsWorld
// ---------------------------------------------------------------------------

/// The rapier physics world, stepped in `FixedUpdate`.
#[derive(Resource)]
pub struct PhysicsWorld {
    /// Rapier's rigid body set. Reads dereference to the
    /// [`RigidBodySet`](rapier3d::dynamics::RigidBodySet); every mutable path
    /// records the bodies it touches for the `phys_v2` mirror ([`TrackedBodySet`]).
    pub bodies: TrackedBodySet,
    /// Rapier's collider set. Reads dereference to the
    /// [`ColliderSet`](rapier3d::geometry::ColliderSet); every mutable path
    /// records the parent bodies it touches for the `phys_v2` mirror ([`TrackedColliderSet`]).
    pub colliders: TrackedColliderSet,
    /// Joints (empty for M14 debris).
    pub impulse_joints: ImpulseJointSet,
    /// Multibody joints (empty for M14 debris).
    pub multibody_joints: MultibodyJointSet,
    /// Soft body set (empty for M14 debris).
    pub soft_bodies: SoftBodySet,
    /// Island manager for sleeping/active set management (lazily backed by the core world under
    /// `phys_v2`, dereferencing to [`IslandManager`](rapier3d::dynamics::IslandManager)).
    pub islands: TrackedIslandManager,
    /// Broad-phase for collision detection (lazily materialized on demand under `phys_v2`,
    /// dereferencing to [`BroadPhaseBvh`](rapier3d::geometry::BroadPhaseBvh)).
    pub broad_phase: TrackedBroadPhase,
    /// Narrow-phase for contact generation.
    pub narrow_phase: NarrowPhase,
    /// CCD solver.
    pub ccd_solver: CCDSolver,
    /// The physics pipeline.
    pub pipeline: PhysicsPipeline,
    /// Accumulated time since last step, in seconds (used by manual stepping; the
    /// scheduled step runs once per `FixedUpdate`).
    pub accumulator: f64,
    /// Collider handle → owning ECS entity (events, queries).
    pub(crate) collider_entities: HashMap<ColliderHandle, Entity>,
    /// Rigid-body handle → owning ECS entity (removal, joints).
    pub(crate) body_entities: HashMap<RigidBodyHandle, Entity>,
    /// ECS entity → rigid-body handle (removal bookkeeping).
    pub(crate) body_handles: HashMap<Entity, RigidBodyHandle>,
    /// ECS entity → collider handle (removal bookkeeping).
    pub(crate) collider_handles: HashMap<Entity, ColliderHandle>,
    /// Joint-carrying entity → joint handle (removal, break-force bookkeeping).
    pub(crate) joint_handles: HashMap<Entity, ImpulseJointHandle>,
    /// Collision events buffered during the last step, drained into ECS messages.
    pub(crate) event_buffer: EventBuffer,
    /// Colliders removed since the last step: handle → (owning entity, was a sensor). The
    /// next step reports their `Stopped` pairs, and the event flush still needs the entity.
    pub(crate) removed_awaiting_step: HashMap<ColliderHandle, (Entity, bool)>,
    /// Colliders removed before the step that just ran; cleared by the event flush.
    pub(crate) removed_stepped: HashMap<ColliderHandle, (Entity, bool)>,
    /// Joint entities whose joint broke (`break_force`): not re-created until the `Joint`
    /// component changes.
    pub(crate) broken_joints: HashSet<Entity>,
    /// Steps run by [`crate::step_physics`] since the world was created.
    pub(crate) step_count: u64,
    /// Sum of the fixed step lengths of those steps: the clock debris lifetimes run on, so a
    /// chunk leaves the solver on the same step at any frame rate (ADR-1660).
    pub(crate) fixed_elapsed: std::time::Duration,
    /// Wall time of the last `PhysicsPipeline::step` call, in seconds (diagnostics only).
    pub(crate) last_step_secs: f64,
    /// Split of the last step (diagnostics only).
    pub(crate) last_step_times: PhysicsStepTimes,
    /// Mode, worker count and thresholds of the next step.
    pub(crate) execution: PhysicsExecution,
    /// Non-finite body poses, body fields, velocities, forces and impulses dropped at the
    /// rapier seam since the world was created (ADR-1507): each would otherwise spread NaN
    /// through the solver. Surfaced as [`PhysicsStats::non_finite_inputs`].
    pub(crate) non_finite_inputs: u64,
    /// Removals recorded by the plugin's hooks and observers, drained by [`crate::sync_removed`].
    pub(crate) pending_removals: PendingRemovals,
    /// Set by `RigidBodyHandle` and `Collider` removal hooks/observers so `apply_force_fields`
    /// rebuilds its body-membership table without attaching a per-entity `Remove` observer to
    /// those high-churn components.
    pub(crate) field_body_membership_dirty: bool,
    /// Query-only colliders (`ColliderRole::QueryOnly`) → their layer's membership bits. Their
    /// rapier collision groups are empty, so the simulation and every pipeline that filters by
    /// groups never sees them; the facade queries test these bits against the query mask.
    pub(crate) query_only: HashMap<ColliderHandle, u32>,
    /// Complex query twin → the collider whose `query_shape` it carries. A twin has empty
    /// collision groups and no entity of its own; only `QueryGeometry::Complex` queries test it.
    pub(crate) query_twins: HashMap<ColliderHandle, ColliderHandle>,
    /// Collider → its complex query twin.
    pub(crate) twin_of: HashMap<ColliderHandle, ColliderHandle>,
    /// The most recent delivered events and the per-frame count (agent `physics.events`).
    pub(crate) event_log: crate::events::EventLog,
    /// Scene queries of this frame and their cost; not part of [`PhysicsWorld::state_digest`].
    pub(crate) query_log: crate::query_batch::QueryLog,
    /// The capture observer and its bookkeeping (spec 15 "Capture hook"); not part of
    /// [`PhysicsWorld::state_digest`].
    #[cfg(feature = "capture")]
    pub(crate) capture: crate::capture::RapierCapture,
    /// Dynamic bodies that were asleep at the last sleep scan; the next scan reports the
    /// difference as [`BodySlept`](crate::BodySlept) and [`BodyWoke`](crate::BodyWoke).
    pub(crate) asleep_bodies: HashSet<RigidBodyHandle>,
    /// Bodies created asleep since the last step, in creation order. The next step runs them
    /// awake ([`Self::wake_start_asleep`]) and [`Self::settle_start_asleep`] puts the
    /// undisturbed ones back to sleep where that step left them.
    pub(crate) pending_start_asleep: Vec<RigidBodyHandle>,
    /// The start-asleep bodies the current step runs awake, in creation order.
    pub(crate) start_asleep_running: Vec<RigidBodyHandle>,
    /// The selected backend's own state: empty for rapier, the core world and its mirror maps
    /// under the `phys_v2` feature (ADR-14796).
    pub(crate) backend: crate::backend::BackendState,
    /// Contact pair filter hook (spec 15 "solver-hooks"): called during the step, in body-index
    /// order, for each pair of bodies about to collide; `false` prevents the collision.
    pub(crate) contact_filter: Option<ContactFilterHook>,
    /// Pre-solve contact hook (spec 15 "solver-hooks"): called during the step for each contact
    /// point with its world-space position and unit normal; `false` drops the contact.
    pub(crate) contact_pre_solve: Option<ContactPreSolveHook>,
    /// Report-only contact rules (ADR-16082).
    pub(crate) report_only: crate::contact_manifold::ReportOnlyRules,
    /// Bumped on every rule change so the backend rebuilds its contact pairs.
    pub(crate) report_only_generation: u64,
    /// The report-only contacts of the last step.
    pub(crate) reported_contacts: Vec<crate::contact_manifold::ReportedContact>,
}

/// A contact pair filter: `Fn(RigidBodyHandle, RigidBodyHandle) -> bool`.
pub(crate) type ContactFilterHook = Arc<dyn Fn(RigidBodyHandle, RigidBodyHandle) -> bool + Send + Sync>;

/// A pre-solve contact veto: `Fn(RigidBodyHandle, RigidBodyHandle, Vec3, Vec3) -> bool`.
pub(crate) type ContactPreSolveHook =
    Arc<dyn Fn(RigidBodyHandle, RigidBodyHandle, Vec3, Vec3) -> bool + Send + Sync>;

/// A body's solver mass properties ([`PhysicsWorld::body_mass_info`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BodyMassInfo {
    /// Total mass in kilograms.
    pub mass: f32,
    /// Center of mass in the body's local space.
    pub center_of_mass: Vec3,
    /// Principal moments of inertia in the body's local principal frame.
    pub principal_inertia: Vec3,
}

/// Component removals and despawns recorded the moment they happen (by the `on_remove` hooks
/// [`crate::PhysicsPlugin`] installs on the body and collider components and their handles, and
/// by `Remove` observers for joints, forces and any component whose hook slot was taken) and
/// applied by [`crate::sync_removed`] before the next step.
///
/// `RemovedComponents` would lose them: the app clears removal messages every frame, and
/// when the render rate is more than twice the fixed rate (144 Hz display, 60 Hz physics)
/// two frames can pass without a fixed step, so a despawned body would stay in the rapier
/// world as a ghost. Handle removals carry the handle, so a body that was removed and
/// re-created in between is never taken down by a stale record.
#[derive(Debug, Default)]
pub(crate) struct PendingRemovals {
    /// `RigidBodyHandle` left an entity (despawn, or physics removed it), with the handle.
    pub(crate) body_handles: Vec<(Entity, RigidBodyHandle)>,
    /// `ColliderHandle` left an entity, with the handle.
    pub(crate) collider_handles: Vec<(Entity, ColliderHandle)>,
    /// The user removed `RigidBody` (also fires on despawn).
    pub(crate) bodies: Vec<Entity>,
    /// The user removed `Collider` (also fires on despawn).
    pub(crate) colliders: Vec<Entity>,
    /// The user removed `Joint` (also fires on despawn).
    pub(crate) joints: Vec<Entity>,
    /// The user removed `ExternalForce`: its rapier force must be reset.
    pub(crate) forces: Vec<Entity>,
    /// The user removed `JointNoContacts` (also fires on despawn): the joint's contacts are
    /// enabled again. Drained by `sync_joints`, not by `sync_removed` (ADR-2396).
    pub(crate) joint_no_contacts: Vec<Entity>,
}

/// Counts that describe a [`PhysicsWorld`] (agent `physics.stats`, perf triage).
///
/// "Awake" and "sleeping" count dynamic bodies only: rapier puts fixed bodies and idle
/// kinematic bodies to sleep too, which says nothing about simulation load.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PhysicsStats {
    /// Rigid bodies of every kind.
    pub bodies: usize,
    /// Dynamic bodies.
    pub dynamic: usize,
    /// Kinematic bodies (position- or velocity-based).
    pub kinematic: usize,
    /// Static (fixed) bodies.
    pub fixed: usize,
    /// Dynamic bodies that are simulated this step.
    pub awake_dynamic: usize,
    /// Dynamic bodies asleep (no solver cost until something wakes them).
    pub sleeping_dynamic: usize,
    /// Dynamic bodies with continuous collision detection enabled.
    pub ccd_bodies: usize,
    /// Colliders, sensors included.
    pub colliders: usize,
    /// Sensor colliders.
    pub sensors: usize,
    /// Impulse joints.
    pub joints: usize,
    /// Collider pairs with at least one active contact.
    pub contact_pairs: usize,
    /// Steps run since the world was created.
    pub steps: u64,
    /// Wall time of the last rapier step in milliseconds (0 before the first step).
    pub last_step_ms: f64,
    /// Where that step spent its time, and the copy of its poses to the components.
    pub step_times: PhysicsStepTimes,
    /// Non-finite body poses, body fields, velocities, forces and impulses dropped at the
    /// rapier seam since the world was created (ADR-1507). Zero in a healthy app; a growing
    /// count means a host script, a deserialized scene or a networked value is writing NaN
    /// or infinity into a `Transform`, `Velocity`, force or body field.
    pub non_finite_inputs: u64,
    /// Query-only colliders (`ColliderRole::QueryOnly`), counted in `colliders`.
    pub query_only_shapes: usize,
    /// Colliders with a complex query shape in use (`Collider::query_shape`). The extra
    /// query shapes are not counted in `colliders`.
    pub complex_query_shapes: usize,
    /// Physics messages the fixed steps of the last completed frame delivered, all kinds
    /// counted (a frame without a fixed step reports 0).
    pub events_last_frame: u64,
}

impl Default for PhysicsWorld {
    fn default() -> Self {
        let backend = crate::backend::BackendState::default();
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        let (bodies, colliders, islands) = {
            let mut bodies = TrackedBodySet::new();
            let mut colliders = TrackedColliderSet::new();
            let mut islands = TrackedIslandManager::new();
            bodies.attach_core(backend.v2.clone());
            colliders.attach_core(backend.v2.clone());
            islands.attach_core(backend.v2.clone());
            (bodies, colliders, islands)
        };
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        let (bodies, colliders, islands) = (
            TrackedBodySet::new(),
            TrackedColliderSet::new(),
            TrackedIslandManager::new(),
        );
        Self {
            bodies,
            colliders,
            impulse_joints: ImpulseJointSet::new(),
            multibody_joints: MultibodyJointSet::new(),
            soft_bodies: SoftBodySet::new(),
            islands,
            broad_phase: TrackedBroadPhase::new(),
            narrow_phase: NarrowPhase::new(),
            ccd_solver: CCDSolver::new(),
            pipeline: PhysicsPipeline::new(),
            accumulator: 0.0,
            collider_entities: HashMap::new(),
            body_entities: HashMap::new(),
            body_handles: HashMap::new(),
            collider_handles: HashMap::new(),
            joint_handles: HashMap::new(),
            event_buffer: EventBuffer::default(),
            removed_awaiting_step: HashMap::new(),
            removed_stepped: HashMap::new(),
            broken_joints: HashSet::new(),
            asleep_bodies: HashSet::new(),
            pending_start_asleep: Vec::new(),
            start_asleep_running: Vec::new(),
            step_count: 0,
            fixed_elapsed: std::time::Duration::ZERO,
            last_step_secs: 0.0,
            last_step_times: PhysicsStepTimes::default(),
            execution: PhysicsExecution::default(),
            non_finite_inputs: 0,
            pending_removals: PendingRemovals::default(),
            field_body_membership_dirty: false,
            query_only: HashMap::new(),
            query_twins: HashMap::new(),
            twin_of: HashMap::new(),
            event_log: crate::events::EventLog::default(),
            query_log: crate::query_batch::QueryLog::default(),
            #[cfg(feature = "capture")]
            capture: crate::capture::RapierCapture::default(),
            backend,
            contact_filter: None,
            contact_pre_solve: None,
            report_only: crate::contact_manifold::ReportOnlyRules::default(),
            report_only_generation: 0,
            reported_contacts: Vec::new(),
        }
    }
}

impl PhysicsWorld {
    /// How the next step executes. The scheduled step overwrites it with
    /// [`PhysicsSettings::execution`]; set it here only for a world stepped by hand
    /// ([`PhysicsWorld::step_simulation`]).
    pub fn set_execution(&mut self, execution: PhysicsExecution) {
        self.execution = execution;
    }

    /// The execution settings the next step uses (see [`PhysicsExecution::resolved`]).
    pub fn execution(&self) -> PhysicsExecution {
        self.execution
    }

    /// The ECS entity that owns a collider, if any (specs/15 § 3 events/queries).
    pub fn entity_of_collider(&self, handle: ColliderHandle) -> Option<Entity> {
        self.collider_entities.get(&handle).copied()
    }

    /// The ECS entity that owns a rigid body, if any.
    pub fn entity_of_body(&self, handle: RigidBodyHandle) -> Option<Entity> {
        self.body_entities.get(&handle).copied()
    }

    /// Installs or clears the contact pair filter (spec 15 "solver-hooks").
    ///
    /// The filter is called during the step, in body-index order, for each pair of bodies the
    /// broad phase could collide; returning `false` prevents that pair from producing any
    /// contact. It runs after the colliders' collision groups and replaces nothing else. On the
    /// `phys_v2` backend it is the core world's custom pair-filter callback (Box3D's
    /// `b3World_SetCustomFilterCallback`), run deterministically in body order with no per-contact
    /// allocation; on rapier it is the `filter_contact_pair` hook.
    ///
    /// Passing `None` clears the filter and the step pays only a branch.
    pub fn set_contact_filter<F>(&mut self, filter: Option<F>)
    where
        F: Fn(RigidBodyHandle, RigidBodyHandle) -> bool + Send + Sync + 'static,
    {
        self.contact_filter = filter.map(|f| Arc::new(f) as ContactFilterHook);
        self.sync_collider_hooks();
    }

    /// Installs or clears the pre-solve contact hook (spec 15 "solver-hooks").
    ///
    /// The hook is called during the step, in contact order, for each contact point of an active
    /// manifold, with the world-space point and the unit contact normal (from the first body
    /// toward the second); returning `false` drops the whole contact for this step. On the
    /// `phys_v2` backend it is the core world's pre-solve callback (Box3D's
    /// `b3World_SetPreSolveCallback`), run deterministically in contact order with no per-contact
    /// allocation; on rapier it is the `modify_solver_contacts` hook.
    ///
    /// Passing `None` clears the hook and the step pays only a branch.
    pub fn set_pre_solve<F>(&mut self, pre_solve: Option<F>)
    where
        F: Fn(RigidBodyHandle, RigidBodyHandle, Vec3, Vec3) -> bool + Send + Sync + 'static,
    {
        self.contact_pre_solve = pre_solve.map(|f| Arc::new(f) as ContactPreSolveHook);
        self.sync_collider_hooks();
    }

    /// Whether `entity`'s collider has a complex query shape in use: a hit on `entity` from a
    /// `QueryGeometry::Complex` query was answered by that shape exactly when this is `true`.
    pub fn has_query_shape(&self, entity: Entity) -> bool {
        self.collider_handle_of(entity)
            .is_some_and(|handle| self.twin_of.contains_key(&handle))
    }

    /// Whether `entity`'s collider is query-only (`ColliderRole::QueryOnly`).
    pub fn is_query_only(&self, entity: Entity) -> bool {
        self.collider_handle_of(entity)
            .is_some_and(|handle| self.query_only.contains_key(&handle))
    }

    /// The collider a query hit reports: a complex twin answers for the collider it belongs to.
    #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
    pub(crate) fn query_owner(&self, handle: ColliderHandle) -> ColliderHandle {
        self.query_twins.get(&handle).copied().unwrap_or(handle)
    }

    /// Drops the query-role records of `handle` and removes its complex twin, if any.
    fn forget_query_roles(&mut self, handle: ColliderHandle) {
        // Most worlds have no query-only colliders or twins: skip the three hashes per collider
        // a mass removal would otherwise pay.
        if self.query_only.is_empty() && self.query_twins.is_empty() && self.twin_of.is_empty() {
            return;
        }
        self.query_only.remove(&handle);
        self.query_twins.remove(&handle);
        if let Some(twin) = self.twin_of.remove(&handle) {
            self.query_twins.remove(&twin);
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            {
                let parent = self
                    .colliders
                    .with_untracked(|c| c.get(twin).and_then(|co| co.parent()));
                let has_twin = self.colliders.with_untracked(|c| c.contains(twin));
                if has_twin {
                    let PhysicsWorld {
                        bodies,
                        islands,
                        colliders,
                        soft_bodies,
                        ..
                    } = self;
                    colliders.remove_for_facade(twin, islands, bodies, soft_bodies, false);
                    crate::backend::phys_v2::enqueue_remove_collider(self, parent, twin);
                }
            }
            #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
            {
                if self.colliders.contains(twin) {
                    let PhysicsWorld {
                        bodies,
                        islands,
                        colliders,
                        soft_bodies,
                        ..
                    } = self;
                    colliders.remove(twin, islands, bodies, soft_bodies, false);
                }
            }
        }
    }

    /// The rapier body of an ECS entity, if any (removal bookkeeping).
    pub(crate) fn body_handle_of(&self, entity: Entity) -> Option<RigidBodyHandle> {
        self.body_handles.get(&entity).copied()
    }

    /// The rapier collider of an ECS entity, if any (removal bookkeeping).
    pub(crate) fn collider_handle_of(&self, entity: Entity) -> Option<ColliderHandle> {
        self.collider_handles.get(&entity).copied()
    }

    /// Records that `entity` owns `body` (called by the sync and the debris spawner).
    pub(crate) fn register_body(&mut self, handle: RigidBodyHandle, entity: Entity) {
        self.body_entities.insert(handle, entity);
        self.body_handles.insert(entity, handle);
        // A body created asleep (`RigidBody::start_asleep`) starts in the asleep set, so its
        // first scan reports nothing.
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        let starts_asleep = self.bodies.with_untracked(|store| {
            store
                .set
                .get(handle)
                .is_some_and(|b| b.is_dynamic() && b.is_sleeping())
        });
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        let starts_asleep = self
            .bodies
            .get(handle)
            .is_some_and(|b| b.is_dynamic() && b.is_sleeping());
        if starts_asleep {
            self.asleep_bodies.insert(handle);
            self.pending_start_asleep.push(handle);
        }
    }

    /// Records that `entity` owns `collider` (called by the sync and the debris spawner).
    pub(crate) fn register_collider(&mut self, handle: ColliderHandle, entity: Entity) {
        self.collider_entities.insert(handle, entity);
        self.collider_handles.insert(entity, handle);
    }

    /// A query-pipeline view over this world with the given filter (specs/15 § 3).
    ///
    /// The view borrows the sets; build one per query (cheap — it is just references).
    pub fn query_pipeline<'a>(&'a self, filter: QueryFilter<'a>) -> QueryPipeline<'a> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let bodies: &rapier3d::dynamics::RigidBodySet = &self.bodies;
            let bp = self.broad_phase.ensure_materialized(bodies, &self.colliders);
            let colliders: &rapier3d::geometry::ColliderSet = &self.colliders;
            bp.as_query_pipeline(self.narrow_phase.query_dispatcher(), bodies, colliders, filter)
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.broad_phase.as_query_pipeline(
                self.narrow_phase.query_dispatcher(),
                &self.bodies,
                &self.colliders,
                filter,
            )
        }
    }

    /// A mutable query-pipeline view (character-controller pushes need it).
    pub fn query_pipeline_mut<'a>(&'a mut self, filter: QueryFilter<'a>) -> QueryPipelineMut<'a> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let PhysicsWorld {
                bodies,
                colliders,
                broad_phase,
                narrow_phase,
                ..
            } = self;
            let bodies_ref: &mut rapier3d::dynamics::RigidBodySet = &mut *bodies;
            let bp = broad_phase.ensure_materialized_mut(bodies_ref, colliders);
            let colliders_ref: &mut rapier3d::geometry::ColliderSet = &mut *colliders;
            bp.as_query_pipeline_mut(narrow_phase.query_dispatcher(), bodies_ref, colliders_ref, filter)
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.broad_phase.as_query_pipeline_mut(
                self.narrow_phase.query_dispatcher(),
                &mut self.bodies,
                &mut self.colliders,
                filter,
            )
        }
    }

    /// Removes a body and its colliders from the rapier world, cleaning the entity maps.
    pub fn remove_body(&mut self, handle: RigidBodyHandle) {
        self.remove_body_listing_colliders(handle);
    }

    /// [`Self::remove_body`], returning the entities whose colliders went with the body (so
    /// the removal sync can strip their stale `ColliderHandle` components).
    pub(crate) fn remove_body_listing_colliders(&mut self, handle: RigidBodyHandle) -> Vec<Entity> {
        let mut batch = BodyRemovalBatch::default();
        self.remove_body_batched(handle, &mut batch);
        self.finish_body_removals(&mut batch);
        batch.owners
    }

    /// Removes a body and its colliders as [`Self::remove_body`] does, appending the entities whose
    /// colliders went with it to `batch.owners`. The `phys_v2` removal record is queued in `batch`
    /// and submitted by [`Self::finish_body_removals`], so a mass removal takes the backend state
    /// lock and invalidates the compatibility views once instead of once per body. Every other
    /// effect (entity maps, sensor bookkeeping, joints) happens here, so a caller that checks the
    /// maps between removals sees the same state as with one removal at a time.
    pub(crate) fn remove_body_batched(&mut self, handle: RigidBodyHandle, batch: &mut BodyRemovalBatch) {
        // The collider list is reused across the batch; it is cleared once every queued record
        // that indexes into it has been submitted.
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        if batch.queued.is_empty() {
            batch.colliders.clear();
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        batch.colliders.clear();
        let start = batch.colliders.len();
        // The colliders attached to this body (removed with it), from the body's own list:
        // O(colliders on the body), so despawning thousands of bodies stays linear.
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        if let Some(rb) = self.bodies.store_mut_untracked().set.get(handle) {
            batch.colliders.extend_from_slice(rb.colliders());
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        if let Some(rb) = self.bodies.get(handle) {
            batch.colliders.extend_from_slice(rb.colliders());
        }
        let end = batch.colliders.len();
        // Joints on this body go too — snapshot them first: rapier's removal already
        // drops the joints, so looking them up afterwards would come up empty. Most bodies
        // have none; skip the joint-map walk for them.
        let has_joints = self.impulse_joints.attached_joints(handle).next().is_some();
        let broken: Vec<(Entity, ImpulseJointHandle)> = if has_joints {
            self.joint_handles
                .iter()
                .filter(|(_, jh)| {
                    self.impulse_joints
                        .get(**jh)
                        .is_some_and(|j| j.body1() == handle || j.body2() == handle)
                })
                .map(|(e, jh)| (*e, *jh))
                .collect()
        } else {
            Vec::new()
        };
        let PhysicsWorld {
            bodies,
            islands,
            colliders,
            impulse_joints,
            multibody_joints,
            soft_bodies,
            body_entities,
            body_handles,
            collider_entities,
            collider_handles,
            joint_handles,
            removed_awaiting_step,
            asleep_bodies,
            ..
        } = self;
        if !asleep_bodies.is_empty() {
            asleep_bodies.remove(&handle);
        }
        // Sensor flags must be read before the colliders go.
        let attached = &batch.colliders[start..end];
        let flags = &mut batch.flags;
        flags.clear();
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let set = colliders.untracked_mut();
            flags.extend(
                attached
                    .iter()
                    .map(|&ch| (ch, sensor_flag_before_removal(set.get(ch)))),
            );
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        flags.extend(
            attached
                .iter()
                .map(|&ch| (ch, sensor_flag_before_removal(colliders.get(ch)))),
        );
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        bodies.remove_for_facade(
            handle,
            islands,
            colliders,
            impulse_joints,
            multibody_joints,
            soft_bodies,
            true,
        );
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        bodies.remove(
            handle,
            islands,
            colliders,
            impulse_joints,
            multibody_joints,
            soft_bodies,
            true,
        );
        if let Some(entity) = body_entities.remove(&handle) {
            body_handles.remove(&entity);
        }
        for &(ch, sensor_flag) in flags.iter() {
            if let Some(entity) = collider_entities.remove(&ch) {
                batch.owners.push(entity);
                // Only drop the reverse entry if it still points at this collider (a rebuilt
                // collider may already own the entity's slot).
                if let std::collections::hash_map::Entry::Occupied(entry) = collider_handles.entry(entity)
                    && *entry.get() == ch
                {
                    entry.remove();
                }
                if let Some(sensor) = sensor_flag {
                    removed_awaiting_step.insert(ch, (entity, sensor));
                }
            }
        }
        // The joint entities keep their `Joint` component; `sync_joints` re-creates the
        // rapier joint once both bodies exist again.
        for (entity, jh) in broken {
            if impulse_joints.contains(jh) {
                impulse_joints.remove(jh, false);
            }
            joint_handles.remove(&entity);
        }
        // A twin's removal is queued as it is forgotten, so the records queued before it are
        // submitted first: the backend sees the removals in the same order as one at a time.
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        let twinned = !self.twin_of.is_empty()
            && batch.colliders[start..end]
                .iter()
                .any(|ch| self.twin_of.contains_key(ch));
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        if twinned {
            self.finish_body_removals(batch);
        }
        // Twins were attached to the same body and went with it.
        for &ch in &batch.colliders[start..end] {
            self.forget_query_roles(ch);
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            batch.queued.push((handle, start..end));
            if twinned {
                self.finish_body_removals(batch);
            }
        }
    }

    /// Submits the removal records [`Self::remove_body_batched`] queued, in removal order.
    pub(crate) fn finish_body_removals(&mut self, batch: &mut BodyRemovalBatch) {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        if !batch.queued.is_empty() {
            crate::backend::phys_v2::enqueue_remove_bodies(self, &batch.queued, &batch.colliders);
            batch.queued.clear();
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        let _ = (self, batch);
    }

    /// Removes one collider from the rapier world and the entity map.
    pub fn remove_collider(&mut self, handle: ColliderHandle) {
        self.forget_query_roles(handle);
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        let (sensor_flag, parent) = self.colliders.with_untracked(|c| {
            let co = c.get(handle);
            (sensor_flag_before_removal(co), co.and_then(|co| co.parent()))
        });
        let PhysicsWorld {
            bodies,
            islands,
            colliders,
            soft_bodies,
            collider_entities,
            collider_handles,
            removed_awaiting_step,
            ..
        } = self;
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        let sensor_flag = sensor_flag_before_removal(colliders.get(handle));
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let has_col = colliders.with_untracked(|c| c.contains(handle));
            if has_col {
                colliders.remove_for_facade(handle, islands, bodies, soft_bodies, false);
            }
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        if colliders.contains(handle) {
            colliders.remove(handle, islands, bodies, soft_bodies, false);
        }
        if let Some(entity) = collider_entities.remove(&handle) {
            if collider_handles.get(&entity) == Some(&handle) {
                collider_handles.remove(&entity);
            }
            // The next step reports this collider's `Stopped` pairs (rapier wakes the bodies
            // it touched); the flush maps them back to `entity` through this record.
            if let Some(sensor) = sensor_flag {
                removed_awaiting_step.insert(handle, (entity, sensor));
            }
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        crate::backend::phys_v2::enqueue_remove_collider(self, parent, handle);
    }

    /// Removes a joint created for `entity` (joint component removed or entity despawned).
    pub(crate) fn remove_joint_of(&mut self, entity: Entity) {
        if let Some(handle) = self.joint_handles.remove(&entity)
            && self.impulse_joints.contains(handle)
        {
            self.impulse_joints.remove(handle, true);
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            crate::backend::phys_v2::enqueue_remove_joint(self, handle);
        }
    }

    /// The entity and sensor flag of a collider named by a step event: live colliders
    /// first, then colliders removed before that step.
    pub(crate) fn event_participant(&self, handle: ColliderHandle) -> Option<(Entity, bool)> {
        if let Some(entity) = self.collider_entities.get(&handle) {
            #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
            let sensor = self
                .colliders
                .with_untracked(|c| c.get(handle).is_some_and(|c| c.is_sensor()));
            #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
            let sensor = self.colliders.get(handle).is_some_and(|c| c.is_sensor());
            return Some((*entity, sensor));
        }
        self.removed_stepped.get(&handle).copied()
    }

    /// Simulated time in seconds: the sum of the fixed step lengths [`crate::step_physics`] has
    /// run. Debris lifetimes ([`crate::DebrisTag`]) are measured on this clock.
    #[must_use]
    pub fn fixed_elapsed_secs(&self) -> f64 {
        self.fixed_elapsed.as_secs_f64()
    }

    /// Steps run by [`crate::step_physics`] since the world was created (the first step is 1):
    /// the `step` the latest event flush stamped on its messages, since the flush runs right
    /// after the step that counts it. Cheaper than [`PhysicsWorld::stats`].
    pub fn step_count(&self) -> u64 {
        self.step_count
    }

    /// The most recent delivered physics events, oldest first, in `(step, seq)` order
    /// (agent `physics.events`).
    pub fn event_log(&self) -> &crate::events::EventLog {
        &self.event_log
    }

    /// Wakes the bodies created asleep since the last step, so each of them runs the coming
    /// step on rapier's normal awake path, whether or not a contact start would wake it (rapier
    /// wakes both sides of every contact that starts, a fixed floor included), and
    /// [`Self::settle_start_asleep`] finds them all in one known state. Runs before the step.
    pub(crate) fn wake_start_asleep(&mut self) {
        if self.pending_start_asleep.is_empty() {
            return;
        }
        let _span = tracing::debug_span!("wake_start_asleep").entered();
        self.start_asleep_running.clear();
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let pending = std::mem::take(&mut self.pending_start_asleep);
            let PhysicsWorld {
                bodies,
                start_asleep_running,
                ..
            } = self;
            bodies.with_untracked(|store| {
                for handle in pending {
                    if let Some(body) = store.set.get(handle)
                        && body.is_dynamic()
                        && body.is_sleeping()
                    {
                        start_asleep_running.push(handle);
                    }
                }
            });
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            for &handle in &self.pending_start_asleep {
                if let Some(body) = self.bodies.get_mut(handle)
                    && body.is_dynamic()
                    && body.is_sleeping()
                {
                    self.start_asleep_running.push(handle);
                    body.wake_up(true);
                }
            }
            self.pending_start_asleep.clear();
        }
    }

    /// Puts back to sleep the start-asleep bodies [`Self::wake_start_asleep`] ran awake through
    /// this step, unless something disturbed them: a start-asleep body touching an awake body
    /// that is neither fixed nor another start-asleep body of this step stays awake, and the
    /// disturbance spreads through touching start-asleep bodies. A body sleeps at the pose the
    /// step left it, with zero velocity: a body resting on its support moves by the contact
    /// solver's settling only, a free body by one step of gravity. Its pose is not reset,
    /// because rapier strong-wakes the parent of every collider whose pose the user changed in
    /// the next step's narrow phase, which would wake the body at once. Rapier's manual sleep
    /// pins the body's sleep eligibility, so its island pass commits it in the next step. Runs
    /// after the step and before [`Self::push_sleep_transitions`].
    pub(crate) fn settle_start_asleep(&mut self) {
        if self.start_asleep_running.is_empty() {
            return;
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            // The core enforces `BodyDef::start_asleep` natively during `step_world`.
            self.start_asleep_running.clear();
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let _span = tracing::debug_span!("settle_start_asleep").entered();
            let running = std::mem::take(&mut self.start_asleep_running);
            let candidates: HashSet<RigidBodyHandle> = running
                .iter()
                .copied()
                .filter(|h| self.bodies.get(*h).is_some_and(|b| b.is_dynamic()))
                .collect();
            // Touching partners of each candidate, split into other candidates and awake bodies.
            let mut links: HashMap<RigidBodyHandle, Vec<RigidBodyHandle>> = HashMap::new();
            let mut disturbed: Vec<RigidBodyHandle> = Vec::new();
            for &handle in &running {
                if !candidates.contains(&handle) {
                    continue;
                }
                let Some(body) = self.bodies.get(handle) else {
                    continue;
                };
                let mut touched_awake = false;
                for &collider in body.colliders() {
                    for pair in self.narrow_phase.contact_pairs_with(collider) {
                        if !pair.has_any_active_contact() {
                            continue;
                        }
                        let far = if pair.collider1 == collider {
                            pair.collider2
                        } else {
                            pair.collider1
                        };
                        let Some(other) = self.colliders.get(far).and_then(|c| c.parent()) else {
                            continue;
                        };
                        if other == handle {
                            continue;
                        }
                        if candidates.contains(&other) {
                            links.entry(handle).or_default().push(other);
                        } else if self
                            .bodies
                            .get(other)
                            .is_some_and(|b| !b.is_fixed() && !b.is_sleeping())
                        {
                            touched_awake = true;
                        }
                    }
                }
                if touched_awake {
                    disturbed.push(handle);
                }
            }
            // A disturbance spreads through touching candidates.
            let mut awake: HashSet<RigidBodyHandle> = disturbed.iter().copied().collect();
            while let Some(handle) = disturbed.pop() {
                for &next in links.get(&handle).into_iter().flatten() {
                    if awake.insert(next) {
                        disturbed.push(next);
                    }
                }
            }
            for handle in running {
                if !candidates.contains(&handle) || awake.contains(&handle) {
                    continue;
                }
                if let Some(body) = self.bodies.get_mut(handle) {
                    body.sleep();
                }
            }
        }
    }

    /// Drops `handle` from the start-asleep bodies waiting for their first step: a velocity,
    /// force or impulse written before that step launches the body, so it runs awake.
    pub(crate) fn launch_start_asleep(&mut self, handle: RigidBodyHandle) {
        self.pending_start_asleep.retain(|h| *h != handle);
    }

    /// Compares every dynamic body's sleep state with the last scan and buffers one
    /// [`BodySlept`](crate::BodySlept) or [`BodyWoke`](crate::BodyWoke) per change, in body
    /// handle order, stamped with the current step count. A body without an ECS entity updates
    /// the asleep set but reports nothing. Kinematic and static bodies count as awake.
    pub(crate) fn push_sleep_transitions(&mut self) {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            crate::backend::phys_v2::push_sleep_transitions(self);
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let _span = tracing::debug_span!("push_sleep_transitions").entered();
            let step = self.step_count;
            let PhysicsWorld {
                bodies,
                body_entities,
                asleep_bodies,
                event_buffer,
                ..
            } = self;
            for (handle, body) in bodies.iter() {
                let asleep = body.is_dynamic() && body.is_sleeping();
                if asleep == asleep_bodies.contains(&handle) {
                    continue;
                }
                if asleep {
                    asleep_bodies.insert(handle);
                } else {
                    asleep_bodies.remove(&handle);
                }
                if let Some(&entity) = body_entities.get(&handle) {
                    event_buffer.push(crate::events::RawEvent::Sleep {
                        entity,
                        step,
                        slept: asleep,
                    });
                }
            }
        }
    }

    /// The solver's mass properties of `entity`'s body: total mass (kg), local center of mass
    /// and local principal inertia, as rapier holds them after combining collider and explicit
    /// mass. `None` when the entity has no body.
    #[must_use]
    pub fn body_mass_info(&self, entity: Entity) -> Option<BodyMassInfo> {
        let handle = *self.body_handles.get(&entity)?;
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            if !self.bodies.has_pending_change_for(handle) {
                let v2 = self.backend.v2.read();
                if let Some(info) = v2.body_mass_info(handle) {
                    return Some(info);
                }
            }
            self.bodies.with_untracked(|store| {
                let body = store.set.get(handle)?;
                let local = &body.mass_properties().local_mprops;
                Some(BodyMassInfo {
                    mass: body.mass(),
                    center_of_mass: crate::convert::from_rapier_vec3(body.local_center_of_mass()),
                    principal_inertia: crate::convert::from_rapier_vec3(local.principal_inertia()),
                })
            })
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let body = self.bodies.get(handle)?;
            let local = &body.mass_properties().local_mprops;
            Some(BodyMassInfo {
                mass: body.mass(),
                center_of_mass: crate::convert::from_rapier_vec3(body.local_center_of_mass()),
                principal_inertia: crate::convert::from_rapier_vec3(local.principal_inertia()),
            })
        }
    }

    /// Scene queries ([`WorldQueries`](crate::WorldQueries), [`PhysicsQuery`](crate::PhysicsQuery))
    /// of the last completed frame: single calls, batches and their cost.
    pub fn query_stats(&self) -> crate::query_batch::QueryFrameStats {
        self.query_log.last_frame()
    }

    /// Wall time of each part of the last step ([`PhysicsStats::step_times`] without the walk over
    /// the world that [`Self::stats`] makes), cheap enough to read every frame.
    pub fn last_step_times(&self) -> PhysicsStepTimes {
        self.last_step_times
    }

    /// Counts of bodies, colliders, joints and contacts, plus the last step's cost.
    ///
    /// Walks every body, collider and contact pair: meant for diagnostics and the agent
    /// protocol, not for per-frame gameplay.
    pub fn stats(&self) -> PhysicsStats {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            crate::backend::phys_v2::stats(self)
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let mut stats = PhysicsStats {
                bodies: self.bodies.len(),
                colliders: self.colliders.len().saturating_sub(self.query_twins.len()),
                query_only_shapes: self.query_only.len(),
                complex_query_shapes: self.twin_of.len(),
                joints: self.impulse_joints.len(),
                steps: self.step_count,
                last_step_ms: self.last_step_secs * 1000.0,
                step_times: self.last_step_times,
                non_finite_inputs: self.non_finite_inputs,
                events_last_frame: self.event_log.events_last_frame(),
                ..PhysicsStats::default()
            };
            for (_, body) in self.bodies.iter() {
                if body.is_dynamic() {
                    stats.dynamic += 1;
                    if body.is_sleeping() {
                        stats.sleeping_dynamic += 1;
                    } else {
                        stats.awake_dynamic += 1;
                    }
                    if body.is_ccd_enabled() {
                        stats.ccd_bodies += 1;
                    }
                } else if body.is_kinematic() {
                    stats.kinematic += 1;
                } else {
                    stats.fixed += 1;
                }
            }
            stats.sensors = self
                .colliders
                .iter()
                .filter(|(h, c)| {
                    c.is_sensor() && !self.query_twins.contains_key(h) && !self.query_only.contains_key(h)
                })
                .count();
            stats.contact_pairs = self
                .narrow_phase
                .contact_pairs()
                .filter(|pair| pair.has_any_active_contact())
                .count();
            stats
        }
    }

    /// A 64-bit digest of the simulation state: every body's handle, pose, velocities and
    /// sleep flag, in rapier handle order, hashed bit-exactly (FNV-1a).
    ///
    /// Two runs with the same build, platform and inputs produce the same digest at the same
    /// step (specs/15 § 5); comparing digests is how the determinism tests and the agent's
    /// `physics.stats` detect divergence without shipping every pose. Equal digests do not
    /// prove equal states (it is a hash), but any bit of drift changes it with overwhelming
    /// probability.
    pub fn state_digest(&self) -> u64 {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            crate::backend::phys_v2::state_digest(self)
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let mut hash = Fnv1a::default();
            for (handle, body) in self.bodies.iter() {
                let (index, generation) = handle.into_raw_parts();
                hash.write_u32(index);
                hash.write_u32(generation);
                let pose = body.position();
                let t = pose.translation;
                let r = pose.rotation;
                let lin = body.linvel();
                let ang = body.angvel();
                for value in [
                    t.x, t.y, t.z, r.x, r.y, r.z, r.w, lin.x, lin.y, lin.z, ang.x, ang.y, ang.z,
                ] {
                    hash.write_u32(value.to_bits());
                }
                hash.write_u32(u32::from(body.is_sleeping()));
            }
            hash.finish()
        }
    }

    /// Advances the selected backend by one step.
    ///
    /// Headless callers (a scripted vehicle or hover replay) use this instead of reaching into
    /// the rapier pipeline. [`crate::step_physics`] does not call it: that path also counts the
    /// step, settles start-asleep bodies and writes poses back to the ECS.
    ///
    /// Solver iterations and CCD substeps are the [`PhysicsSettings`] defaults (4 and 1), the
    /// same numbers rapier's `IntegrationParameters` starts from. The step counter is left
    /// unchanged. On the `phys_v2` feature the core integrates the velocities the facade wrote,
    /// including ray-cast wheel and hover impulses, and the next query reads the core pose
    /// (ADR-15624). On the rapier backend this is one pipeline step with the facade contact hooks.
    pub fn step_simulation(&mut self, gravity: Vec3, dt: f32) {
        let settings = PhysicsSettings::default();
        let params = StepParams {
            dt,
            solver_iterations: settings.solver_iterations.clamp(1, MAX_SOLVER_ITERATIONS),
            ccd_substeps: settings.ccd_substeps.clamp(1, MAX_CCD_SUBSTEPS),
        };
        let _outcome = WorldBackend::step_world(self, gravity, params);
    }
}

/// `Some(is_sensor)` for an existing collider, read before it is removed: its `Stopped` pairs
/// (reported when either side of a pair has collision events) still need its entity.
fn sensor_flag_before_removal(collider: Option<&rapier3d::geometry::Collider>) -> Option<bool> {
    collider.map(|c| c.is_sensor())
}

/// FNV-1a, 64-bit (Fowler–Noll–Vo, public domain): a small, stable, platform-independent
/// hash for [`PhysicsWorld::state_digest`]. `std`'s `DefaultHasher` is not guaranteed stable
/// across Rust releases, and digests are compared across processes and builds.
#[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
struct Fnv1a(u64);

#[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
impl Default for Fnv1a {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

#[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
impl Fnv1a {
    fn write_u32(&mut self, value: u32) {
        for byte in value.to_le_bytes() {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_ecs::prelude::Entity;

    /// Creates placeholder entities for budget testing.
    fn placeholder_entity(index: u32) -> Entity {
        Entity::from_raw_u32(index).expect("valid raw entity")
    }

    #[test]
    fn budget_enforces_cap() {
        let mut budget = BodyBudget::default();
        for i in 0u32..10 {
            budget.push(placeholder_entity(i));
        }
        assert_eq!(budget.len(), 10);
        let overflow = budget.enforce(5);
        assert_eq!(overflow.len(), 5);
        assert_eq!(budget.len(), 5);
        assert_eq!(overflow[0], placeholder_entity(0));
    }

    #[test]
    fn budget_remove_specific() {
        let mut budget = BodyBudget::default();
        let a = placeholder_entity(1);
        let b = placeholder_entity(2);
        let c = placeholder_entity(3);
        budget.push(a);
        budget.push(b);
        budget.push(c);
        budget.remove(b);
        assert_eq!(budget.len(), 2);
    }

    #[test]
    fn budget_empty() {
        let budget = BodyBudget::default();
        assert!(budget.is_empty());
        assert_eq!(budget.len(), 0);
    }

    #[test]
    fn step_simulation_does_not_count_an_ecs_step() {
        let mut physics = PhysicsWorld::default();
        let before = physics.step_count;
        physics.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
        assert_eq!(physics.step_count, before);
    }

    #[test]
    fn physics_settings_defaults() {
        let s = PhysicsSettings::default();
        assert!((s.gravity - Vec3::new(0.0, -9.81, 0.0)).length() < 1e-6);
        assert_eq!(s.max_debris_bodies, 512);
        assert_eq!(s.fixed_hz, 60.0);
        // specs/15 § 5 (ADR-870): the solver defaults.
        assert_eq!(s.solver_iterations, 4);
        assert_eq!(s.ccd_substeps, 1);
        assert_eq!(s.execution, PhysicsExecution::default());
    }

    #[test]
    fn remove_body_cleans_maps() {
        use rapier3d::dynamics::RigidBodyBuilder;
        let mut pw = PhysicsWorld::default();
        let bh = pw.bodies.insert(RigidBodyBuilder::dynamic().build());
        let ch = {
            let PhysicsWorld {
                ref mut bodies,
                ref mut colliders,
                ..
            } = pw;
            colliders.insert_with_parent(
                rapier3d::geometry::ColliderBuilder::cuboid(1.0, 1.0, 1.0).build(),
                bh,
                bodies,
            )
        };
        let e = placeholder_entity(9);
        pw.register_body(bh, e);
        pw.register_collider(ch, e);
        assert_eq!(pw.entity_of_body(bh), Some(e));
        assert_eq!(pw.entity_of_collider(ch), Some(e));

        pw.remove_body(bh);
        assert_eq!(pw.entity_of_body(bh), None);
        assert_eq!(pw.entity_of_collider(ch), None);
        assert_eq!(pw.bodies.len(), 0);
        assert_eq!(pw.colliders.len(), 0);
    }

    #[test]
    fn remove_body_also_removes_its_joints() {
        use rapier3d::dynamics::{RevoluteJoint, RigidBodyBuilder};
        let mut pw = PhysicsWorld::default();
        let b1 = pw.bodies.insert(RigidBodyBuilder::dynamic().build());
        let b2 = pw.bodies.insert(RigidBodyBuilder::dynamic().build());
        let jh = pw.impulse_joints.insert(
            b1,
            b2,
            RevoluteJoint::new(rapier3d::math::Vector::new(0.0, 1.0, 0.0)),
            true,
        );
        let joint_entity = placeholder_entity(42);
        pw.joint_handles.insert(joint_entity, jh);
        assert_eq!(pw.impulse_joints.len(), 1);

        pw.remove_body(b1);
        assert_eq!(pw.impulse_joints.len(), 0, "the joint went with the body");
        assert!(!pw.joint_handles.contains_key(&joint_entity));
    }

    /// A world of dynamic boxes on a static floor and static sensor spheres, each body owned by
    /// its own entity; returns the world and the sensor bodies.
    fn world_with_sensor_items(items: u32) -> (PhysicsWorld, Vec<RigidBodyHandle>) {
        use rapier3d::dynamics::RigidBodyBuilder;
        use rapier3d::geometry::ColliderBuilder;
        let mut pw = PhysicsWorld::default();
        fn add(
            pw: &mut PhysicsWorld,
            body: rapier3d::dynamics::RigidBody,
            collider: rapier3d::geometry::Collider,
            index: u32,
        ) -> RigidBodyHandle {
            let bh = pw.bodies.insert(body);
            let ch = {
                let PhysicsWorld {
                    ref mut bodies,
                    ref mut colliders,
                    ..
                } = *pw;
                colliders.insert_with_parent(collider, bh, bodies)
            };
            let e = placeholder_entity(index);
            pw.register_body(bh, e);
            pw.register_collider(ch, e);
            bh
        }
        add(
            &mut pw,
            RigidBodyBuilder::fixed().build(),
            ColliderBuilder::cuboid(50.0, 0.5, 50.0).build(),
            1,
        );
        for i in 0..4u32 {
            add(
                &mut pw,
                RigidBodyBuilder::dynamic()
                    .translation(Vector::new(i as f32 * 2.0, 1.0, 0.0))
                    .build(),
                ColliderBuilder::cuboid(0.5, 0.5, 0.5).build(),
                10 + i,
            );
        }
        let mut sensors = Vec::new();
        for i in 0..items {
            sensors.push(add(
                &mut pw,
                RigidBodyBuilder::fixed()
                    .translation(Vector::new(i as f32 * 1.5, 0.3, 4.0))
                    .build(),
                ColliderBuilder::ball(0.3).sensor(true).build(),
                100 + i,
            ));
        }
        pw.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
        (pw, sensors)
    }

    #[test]
    fn batched_body_removal_matches_one_at_a_time() {
        let (mut single, sensors) = world_with_sensor_items(24);
        let (mut batched, same) = world_with_sensor_items(24);
        assert_eq!(sensors, same);
        let gone: Vec<RigidBodyHandle> = sensors.iter().copied().step_by(3).collect();

        let mut owners_single = Vec::new();
        for &h in &gone {
            owners_single.extend(single.remove_body_listing_colliders(h));
        }
        let mut batch = BodyRemovalBatch::default();
        for &h in &gone {
            batched.remove_body_batched(h, &mut batch);
        }
        batched.finish_body_removals(&mut batch);
        assert_eq!(batch.owners, owners_single, "same collider owners, same order");
        assert_eq!(batch.owners.len(), gone.len());

        for pw in [&mut single, &mut batched] {
            pw.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
        }
        assert_eq!(single.bodies.len(), batched.bodies.len());
        assert_eq!(single.colliders.len(), batched.colliders.len());
        assert_eq!(single.body_handles.len(), batched.body_handles.len());
        assert_eq!(single.collider_handles.len(), batched.collider_handles.len());
        assert_eq!(
            single.removed_awaiting_step.len(),
            batched.removed_awaiting_step.len()
        );
        assert_eq!(single.state_digest(), batched.state_digest());
        // The freed slots are reused in the same order.
        let next_single = single
            .bodies
            .insert(rapier3d::dynamics::RigidBodyBuilder::fixed().build());
        let next_batched = batched
            .bodies
            .insert(rapier3d::dynamics::RigidBodyBuilder::fixed().build());
        assert_eq!(next_single, next_batched);
        for _ in 0..3 {
            for pw in [&mut single, &mut batched] {
                pw.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
            }
            assert_eq!(single.state_digest(), batched.state_digest());
        }
    }
}
