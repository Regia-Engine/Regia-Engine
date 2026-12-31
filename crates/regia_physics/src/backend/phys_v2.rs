// SPDX-License-Identifier: MPL-2.0
//! The `phys_v2` backend (ADR-14796, ADR-15468): the `regia_phys_core` world is the authoritative
//! simulation store behind the physics facade.
//!
//! Facade mutations (`BodyOps`, `ShapeOps`, `JointOps`) enter an ordered mutation queue drained
//! before solving in submission order. Engine systems (ECS pose/velocity write-back, sleep
//! transitions, spatial queries, events, stats, state digests) read committed core state plus any
//! pending facade overlay directly. Raw rapier sets (`bodies`, `colliders`, `islands`,
//! `broad_phase`) remain lazy compatibility views materialized on demand; an ordinary `phys_v2`
//! step performs no eager rapier write-back and maintains no rapier query tree.
//!
//! Each step:
//! 1. drains the ordered facade mutation stream and any raw compatibility barriers into the core
//!    world (removing dependent joints before bodies and preserving deterministic handle order);
//! 2. applies persistent user forces and position-based kinematic targets (writing zero velocity
//!    to position-based kinematic bodies without a new target);
//! 3. synchronizes any live impulse or multibody joints and installs contact hooks when present;
//! 4. steps the core world (`solver_iterations` substeps);
//! 5. closes translation-locked anchors and six-dof rotation limits when joints are present, and
//!    restores any fully axis-locked bodies;
//! 6. emits contact, sensor and joint events directly from core state (skipping contact scans
//!    when no collider subscribes to events and no sensors or joints exist);
//! 7. invalidates lazy compatibility views in O(1) without copying.
//!
//! Facade ray-cast vehicles and hover craft apply their impulses through the raw compatibility
//! body view before this step. The drain pushes the resulting linear and angular velocity into
//! the core body, the core integrates it and resolves the chassis contact, and the next ray reads
//! the core pose (ADR-15624). Parentless static colliders inserted straight into the collider set
//! mirror as static core bodies, so they support bodies and report contacts (ADR-15671).
//!
//! Positions are `f32` (the `Pos` alias of the core): precision degrades past about 16 km from
//! the origin.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rapier3d::dynamics::{
    GenericJoint, ImpulseJointHandle, JointAxesMask, LockedAxes, MotorModel, RigidBody, RigidBodyHandle,
    RigidBodyType,
};
use rapier3d::geometry::{ColliderHandle, InteractionGroups, TypedShape};
use rapier3d::math::Pose;
use rapier3d::pipeline::ActiveEvents;
use regia_core::math::det::{quat_mul, quat_rotate};
use regia_core::math::{Quat, Vec3};
use regia_phys_core::constants::SPECULATIVE_DISTANCE;
use regia_phys_core::det_math::{DetMath, PinnedLibm};
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::hash::StateHash;
use regia_phys_core::joint::{
    DistanceJointDef, GearJointDef, HermitePath, JointId as CoreJointId, MotorSettings, MotorState,
    PathJointDef, PathPoint, PathRotationConstraintType, PulleyJointDef, RackAndPinionJointDef, SixDofAxis,
    SixDofJointDef, SpringMode, SpringSettings, SwingType,
};
use regia_phys_core::linalg::Transform;
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::{
    BodyDef, BodyId as CoreBodyId, BodyType, Filter, Quaternion, Shape, ShapeDef, World, WorldDef,
};

use super::phys_v2_query::CoreQueryIndex;
use super::phys_v2_store::{
    OwnAdditionalMass, OwnBodyRecord, OwnBodyType, OwnColliderMass, OwnColliderRecord, OwnStore,
    ROUND_SUBDIVISIONS, TopoOp, combine_core_shapes, compose_pose, probe_next_keys, replay_topo_into_bodies,
    replay_topo_into_colliders, sync_meta_into_compat_bodies, sync_meta_into_compat_colliders,
};
use super::{BodyId, BodyState, ExtendedJointSpec, ImpulseOutcome, StepOutcome, StepParams};
use crate::components::{
    ColliderHandle as Cid, Mass, PathMotorMode, PathRotationMode, RigidBody as BodyComp,
};
use crate::contact_view::{CoreManifolds, CorePair, ManifoldView, PairRef, PairView, PointView};
use crate::convert::{
    from_rapier_pose, from_rapier_rotation, from_rapier_vec3, to_rapier_pose, to_rapier_vec3,
};
use crate::events::RawEvent;
use crate::execution::PhysicsStepTimes;
use crate::tracked_sets::{CompatBodyStore, CompatColliderStore, CompatIslandView};
use crate::world::{BodyMassInfo, PhysicsStats, PhysicsWorld};

/// Radius of the placeholder sphere a body without solid colliders carries (the core needs a
/// shape per body; the placeholder is a sensor with an empty mask, so nothing touches it).
const PLACEHOLDER_RADIUS: f32 = 0.01;

/// Near-contact depth the swept-CCD clamp treats as already owned by the step.
const PREDICTION_DISTANCE: f32 = regia_phys_core::constants::SPECULATIVE_DISTANCE;

/// Capability names the phys_v2 backend reports as unsupported (spec 15 § 8 names where one
/// exists). A facade path that needs one keeps rapier's description but the core step ignores it.
/// Ray-cast vehicles and hover craft are not listed: their impulses are velocity writes the core
/// integrates (ADR-15624).
pub(crate) const UNSUPPORTED: &[&str] = &[
    "locked-axes",
    "combine-rules",
    "dynamic-mesh",
    "joint-friction",
    "compound-children",
    "soft-bodies",
];

/// Generation-checked binding from a facade body slot to its authoritative core body, plus static
/// metadata needed by facade reads without touching rapier's compatibility body set.
#[derive(Debug, Clone)]
pub(crate) struct BodyMirror {
    /// Facade handle generation at this slot index.
    pub(crate) generation: u32,
    /// Authoritative core body id.
    pub(crate) id: CoreBodyId,
    /// Structural definition fingerprint; a change rebuilds the core body.
    signature: Vec<u32>,
    /// Facade collider handle for each core compound child, in child order.
    children: Vec<ColliderHandle>,
    /// Mass-input fingerprint; a change recomputes and copies mass properties.
    mass: Vec<u32>,
    /// Authored rapier body kind (preserves `KinematicPositionBased` vs `KinematicVelocityBased`).
    body_type: RigidBodyType,
    /// Whether continuous collision detection is enabled on this body.
    is_ccd: bool,
    /// Axis lock flags.
    locked_axes: LockedAxes,
    /// Gravity scale factor.
    gravity_scale: f32,
    /// Dominance group.
    dominance: i8,
    /// Inverse mass (0 for non-dynamic or massless bodies).
    inv_mass: f32,
    /// Local center of mass.
    local_com: Vec3,
    /// Local principal moments of inertia.
    principal_inertia: Vec3,
    /// Inverse principal moments of inertia.
    inv_principal_inertia: Vec3,
    /// Local principal inertia frame.
    principal_frame: Quat,
}

impl BodyMirror {
    fn capture_meta_own(&mut self, rec: &OwnBodyRecord) {
        self.body_type = rec.body_type.to_rapier();
        self.is_ccd = rec.ccd_enabled;
        self.locked_axes = rec.locked_axes;
        self.gravity_scale = rec.gravity_scale;
        self.dominance = rec.dominance_group;
        self.capture_mass_own(rec);
    }

    fn capture_mass_own(&mut self, rec: &OwnBodyRecord) {
        let local = &rec.local_mprops;
        self.inv_mass = if rec.body_type.is_dynamic() {
            local.inv_mass
        } else {
            0.0
        };
        self.local_com = local.local_com;
        self.principal_inertia = local.principal_inertia();
        self.inv_principal_inertia = if rec.body_type.is_dynamic() {
            local.inv_principal_inertia
        } else {
            Vec3::ZERO
        };
        self.principal_frame = local.principal_frame;
    }

    /// Computes linear and angular velocity deltas for `(impulse, torque_impulse)` matching
    /// rapier's mass and locked-axis conventions.
    fn impulse_delta(&self, world_rot: Quat, impulse: Vec3, torque_impulse: Vec3) -> (Vec3, Vec3) {
        let mut dv = impulse * self.inv_mass;
        if self.locked_axes.contains(LockedAxes::TRANSLATION_LOCKED_X) {
            dv.x = 0.0;
        }
        if self.locked_axes.contains(LockedAxes::TRANSLATION_LOCKED_Y) {
            dv.y = 0.0;
        }
        if self.locked_axes.contains(LockedAxes::TRANSLATION_LOCKED_Z) {
            dv.z = 0.0;
        }
        let frame = quat_mul(world_rot, self.principal_frame);
        let local_t = quat_rotate(frame.inverse(), torque_impulse);
        let local_dw = Vec3::new(
            local_t.x * self.inv_principal_inertia.x,
            local_t.y * self.inv_principal_inertia.y,
            local_t.z * self.inv_principal_inertia.z,
        );
        let mut dw = quat_rotate(frame, local_dw);
        if self.locked_axes.contains(LockedAxes::ROTATION_LOCKED_X) {
            dw.x = 0.0;
        }
        if self.locked_axes.contains(LockedAxes::ROTATION_LOCKED_Y) {
            dw.y = 0.0;
        }
        if self.locked_axes.contains(LockedAxes::ROTATION_LOCKED_Z) {
            dw.z = 0.0;
        }
        (dv, dw)
    }
}

/// One mirrored parentless (static) collider (ADR-15671).
#[derive(Debug, Clone)]
struct OrphanMirror {
    /// The rapier handle generation of the collider at its slot index.
    generation: u32,
    /// The static core body carrying this collider's shape.
    id: CoreBodyId,
    /// What the core body was built from; a change rebuilds it.
    signature: Vec<u32>,
}

/// A body's rapier compatibility state as last synchronized by `phys_v2`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Written {
    pub(crate) pose: [u32; 7],
    /// Kinematic target pose (`next_position`); equal to `pose` for dynamic and static bodies.
    pub(crate) next: [u32; 7],
    pub(crate) linear: [u32; 3],
    pub(crate) angular: [u32; 3],
    pub(crate) sleeping: bool,
    pub(crate) gravity_scale: u32,
    pub(crate) dominance: i8,
}

impl Written {
    /// Captures the exact bit fingerprint of `rb`.
    pub(crate) fn of(rb: &RigidBody) -> Self {
        Self {
            pose: pose_bits(rb.position()),
            next: pose_bits(rb.next_position()),
            linear: vec_bits(rb.linvel()),
            angular: vec_bits(rb.angvel()),
            sleeping: rb.is_sleeping(),
            gravity_scale: rb.gravity_scale().to_bits(),
            dominance: rb.dominance_group(),
        }
    }
}

/// A pose's translation and rotation bits, for exact comparison.
fn pose_bits(p: &Pose) -> [u32; 7] {
    let (t, r) = (p.translation, p.rotation);
    [t.x, t.y, t.z, r.x, r.y, r.z, r.w].map(f32::to_bits)
}

/// A vector's component bits, for exact comparison.
fn vec_bits(v: rapier3d::math::Vector) -> [u32; 3] {
    [v.x, v.y, v.z].map(f32::to_bits)
}

/// One mirrored joint.
#[derive(Debug, Clone)]
struct JointMirror {
    id: CoreJointId,
    signature: Vec<u32>,
    /// Length of the structural prefix of `signature` (bodies, masks, frames, limit range).
    structure_len: usize,
    /// Rope length of a pulley when its joint was first created: what its measured limits hold.
    rope_length: Option<f32>,
}

/// The measured rope of a pulley whose core joint was destroyed to be created again.
#[derive(Debug, Clone)]
struct CarriedRope {
    /// The joint's own part of the structural signature. The length is only good for the same joint.
    structure: Vec<u32>,
    length: f32,
}

/// Words of an extended joint's signature ahead of its own structure: tag, two bodies, contacts.
const EXTENDED_SIGNATURE_HEAD: usize = 4;

/// One entry in the transient ordered facade mutation stream (ADR-15468).
#[derive(Debug, Clone)]
pub(crate) enum FacadeMutation {
    /// A body was inserted through `BodyOps::insert_body`.
    InsertBody { handle: RigidBodyHandle },
    /// A body was removed through `BodyOps::remove_body_id` / `PhysicsWorld::remove_body`.
    RemoveBody { handle: RigidBodyHandle },
    /// A collider was attached to `body` through `ShapeOps`.
    AttachCollider { body: RigidBodyHandle },
    /// A collider was removed through `ShapeOps` / `PhysicsWorld::remove_collider`.
    RemoveCollider { body: Option<RigidBodyHandle> },
    /// Next target pose of a position-based kinematic body.
    SetKinematicTarget {
        handle: RigidBodyHandle,
        translation: Vec3,
        rotation: Quat,
    },
    /// Linear and angular velocity write, waking the body.
    SetVelocity {
        handle: RigidBodyHandle,
        linear: Vec3,
        angular: Vec3,
    },
    /// Persistent user force and torque replacement, waking the body.
    SetForce {
        handle: RigidBodyHandle,
        force: Vec3,
        torque: Vec3,
    },
    /// Linear and angular impulse on a dynamic body, waking the body.
    ApplyImpulse {
        handle: RigidBodyHandle,
        impulse: Vec3,
        torque_impulse: Vec3,
    },
    /// Direct pose teleport (`Teleport` component or origin shift) without touching compat storage.
    SetPose {
        handle: RigidBodyHandle,
        translation: Vec3,
        rotation: Quat,
        wake: bool,
    },
    /// Body properties or collider metadata updated directly on [`OwnStore`].
    SyncBodyMeta { handle: RigidBodyHandle, wake: bool },
    /// Wakes every sleeping dynamic body (e.g. gravity change).
    WakeSleepingDynamic,
    /// A joint was inserted, toggled or removed through `JointOps`.
    SyncJoints,
    /// Compatibility barrier recorded when raw mutable access touched `bodies` or `colliders`.
    RawBarrier { body: Option<u32> },
}

impl FacadeMutation {
    /// The body slot of an edit that touches one existing body and nothing else; `None` for a
    /// structural change, a world-wide edit or a raw barrier.
    fn edited_body(&self) -> Option<u32> {
        match self {
            Self::SetKinematicTarget { handle, .. }
            | Self::SetVelocity { handle, .. }
            | Self::SetForce { handle, .. }
            | Self::ApplyImpulse { handle, .. }
            | Self::SetPose { handle, .. }
            | Self::SyncBodyMeta { handle, .. } => Some(key(*handle).0),
            Self::InsertBody { .. }
            | Self::RemoveBody { .. }
            | Self::AttachCollider { .. }
            | Self::RemoveCollider { .. }
            | Self::WakeSleepingDynamic
            | Self::SyncJoints
            | Self::RawBarrier { .. } => None,
        }
    }
}

/// Writes the order in which `mutations` are applied into `order`, as `(run, body slot, position)`.
///
/// Edits of single bodies arrive in ECS query order, which changes when an unrelated component
/// moves an entity to another archetype. An edit can wake a sleeping island or rebuild a body in
/// the core, and the order of those decides the solver order. Each unbroken run of single-body
/// edits is therefore applied by body slot; edits of one body keep their order, and nothing moves
/// across a structural change or a raw barrier.
fn mutation_order(mutations: &[FacadeMutation], order: &mut Vec<(u32, u32, u32)>) {
    order.clear();
    let mut run = 0;
    for (position, mutation) in (0_u32..).zip(mutations) {
        if let Some(slot) = mutation.edited_body() {
            order.push((run, slot, position));
        } else {
            order.push((run + 1, 0, position));
            run += 2;
        }
    }
    order.sort_unstable();
}

/// Pending facade-side edits for one body slot that have been queued in [`V2State::mutations`]
/// and must be visible to reads before the next step commits them into the core world.
#[derive(Debug, Clone, Default)]
pub(crate) struct PendingBodyOverlay {
    pub(crate) pose: Option<(Vec3, Quat)>,
    pub(crate) linear: Option<Vec3>,
    pub(crate) angular: Option<Vec3>,
    pub(crate) kinematic_target: Option<(Vec3, Quat)>,
    pub(crate) force: Option<(Vec3, Vec3)>,
    pub(crate) wake: bool,
    /// Impulses queued while the body is still staged (mass properties not yet computed).
    pub(crate) staged_impulses: Vec<(Vec3, Vec3)>,
}

/// An ordered collider pair key (raw index and generation of each side).
pub(crate) type PairKey = ((u32, u32), (u32, u32));

/// Incremental changes queued for [`CoreQueryIndex`] since its last sync.
#[derive(Clone, Default)]
pub(crate) struct QueryIndexDelta {
    /// Full rescan needed (initial state, rollback restore, raw compatibility mutation, or orphan
    /// collider change).
    pub(crate) full_sync: bool,
    /// A physics step ran since the last sync, so dynamic and kinematic colliders need pose
    /// refresh.
    pub(crate) stepped: bool,
    /// Colliders attached via the facade since the last sync.
    pub(crate) added: Vec<ColliderHandle>,
    /// Colliders removed via the facade since the last sync.
    pub(crate) removed: Vec<ColliderHandle>,
}

/// The authoritative `phys_v2` backend state inside [`PhysicsWorld`].
pub(crate) struct V2State {
    /// The authoritative core simulation world.
    pub(crate) world: World,
    /// Authoritative Regia-owned handle, body, and collider description store (ADR-15736).
    pub(crate) store: OwnStore,
    /// Facade body index → its generation-checked core binding.
    pub(crate) bodies: Vec<Option<BodyMirror>>,
    /// Core body index → facade body `(index, generation)` for O(1) sleep/contact reverse lookups.
    core_to_body: Vec<Option<(u32, u32)>>,
    /// Parentless rapier collider index → its static core mirror (ADR-15671).
    orphans: Vec<Option<OrphanMirror>>,
    /// Rapier joint (index, generation) → its core binding.
    joints: BTreeMap<(u32, u32), JointMirror>,
    /// Ropes of pulleys between the destruction of their core joint and its rebuild.
    carried_ropes: BTreeMap<(u32, u32), CarriedRope>,
    /// Solid collider pairs touching after the last step (only populated when collision events are
    /// active).
    touching: BTreeSet<PairKey>,
    /// Sensor overlaps after the last step.
    sensing: BTreeSet<PairKey>,
    /// Joint (force N, torque N·m) after the last step.
    pub(crate) joint_loads: BTreeMap<(u32, u32), (f32, f32)>,
    /// Multibody (articulated) joint → its core binding, keyed by the joint handle.
    multibody_joints: BTreeMap<(u32, u32), JointMirror>,
    /// Step length (s) of the last step, used to scale motor impulses into N·m.
    step_dt: f32,
    /// Gap capability → times hit.
    pub(crate) gaps: BTreeMap<&'static str, u64>,
    /// Ordered transient facade mutation queue drained before solving.
    mutations: Vec<FacadeMutation>,
    /// Reusable swap buffer for draining `mutations` without reallocating in steady state.
    mutations_scratch: Vec<FacadeMutation>,
    /// Reused buffer of [`mutation_order`].
    mutation_order_scratch: Vec<(u32, u32, u32)>,
    /// Pending facade overlays keyed by `(index, generation)`, cleared when `mutations` drain.
    pending_overlays: BTreeMap<(u32, u32), PendingBodyOverlay>,
    /// Whether `WakeSleepingDynamic` is pending before the next step.
    pending_wake_all_dynamic: bool,
    /// Explicit live list of bodies carrying a non-zero persistent user force or torque.
    persistent_forces: BTreeMap<(u32, u32), (Vec3, Vec3)>,
    /// Explicit live list of position-based kinematic bodies (bodies without a new target receive
    /// zero velocity each step).
    kinematic_position_bodies: BTreeSet<(u32, u32)>,
    /// Explicit live list of bodies with `LockedAxes::all()`.
    full_lock_bodies: BTreeSet<(u32, u32)>,
    /// Live moving bodies whose local center of mass is non-zero (for O(1) center canonicalization).
    non_zero_com_bodies: BTreeSet<(u32, u32)>,
    /// Set when a spawn, rebuild, raw edit, or restore requires a full sleep-state scan.
    sleep_full_rescan_needed: bool,
    /// Body indices whose core creation failed and must be retried each step.
    retry_bodies: BTreeSet<u32>,
    /// Parentless collider indices the core refused to create, retried on the next step.
    resync_orphans: BTreeSet<u32>,
    /// Live colliders subscribed to `ActiveEvents::COLLISION_EVENTS`, keyed by `(index, gen)`.
    collision_event_colliders: BTreeSet<(u32, u32)>,
    /// Live colliders subscribed to `ActiveEvents::CONTACT_FORCE_EVENTS`, keyed by `(index, gen)`.
    force_event_colliders: BTreeSet<(u32, u32)>,
    /// Live enabled sensor colliders (excluding query-only and query twins), keyed by `(index, gen)`.
    active_sensors: BTreeSet<(u32, u32)>,
    /// Set when a raw collider mutation may have changed event or sensor flags.
    colliders_meta_dirty: bool,
    /// Lazy core `AabbTree` query index, synchronized only when a query or sensor pass runs.
    query_index: Mutex<Arc<CoreQueryIndex>>,
    /// Whether `query_index` needs synchronization before the next query.
    query_index_dirty: AtomicBool,
    /// Whether moving colliders in `query_index` need a pose refresh before any query that touches
    /// a layer in `query_index_moving_mask` (ADR-17294).
    query_index_moving_dirty: AtomicBool,
    /// Bitwise OR of `category_bits` across all moving colliders currently in `query_index`.
    query_index_moving_mask: AtomicU64,
    /// Incremental collider/step delta for `query_index`.
    query_index_delta: Mutex<QueryIndexDelta>,
    /// Reusable per-step index scratch for raw barrier draining.
    sync_scratch: Vec<u32>,
    /// Reused list of persistent forces copied out before they are re-applied.
    per_step_forces: Vec<((u32, u32), (Vec3, Vec3))>,
    /// Reused list of position-based kinematic bodies that may need a zero velocity.
    per_step_kinematics: Vec<(u32, u32)>,
    /// Reusable core-body-index → facade-body-index lookup table.
    by_core_scratch: Vec<Option<u32>>,
    /// The step's list of parentless collider indices to sync, reused across steps.
    orphan_scratch: Vec<u32>,
    /// Debug builds only, on by default: verifies that no body changed outside the tracked sets
    /// and ordered mutation queue and that every generation binding matches.
    #[cfg(debug_assertions)]
    pub(crate) verify_dirty_set: bool,
    /// Last hook-presence flags seen by `step_world`; a change rebuilds bodies so core shapes
    /// carry the updated `enable_custom_filtering` / `enable_pre_solve_events` bits.
    last_has_filter: bool,
    last_has_pre_solve: bool,
    /// Report-only rule generation last installed; a change drops the existing contacts of the
    /// bodies the rules now cover so they are re-created through the filter (ADR-16082).
    last_report_only_generation: u64,
    /// Core bodies the installed report-only rules cover; a rule change refreshes these and the
    /// newly covered ones so pairs re-filter in both directions.
    last_report_only_bodies: BTreeSet<CoreBodyId>,
}

impl Default for V2State {
    fn default() -> Self {
        Self {
            world: {
                crate::execution::register_step_executor();
                let mut world = World::new(WorldDef::default());
                world.set_stage_clock(Some(crate::execution::stage_clock));
                world
            },
            store: OwnStore::new(),
            bodies: Vec::new(),
            core_to_body: Vec::new(),
            orphans: Vec::new(),
            joints: BTreeMap::new(),
            carried_ropes: BTreeMap::new(),
            touching: BTreeSet::new(),
            sensing: BTreeSet::new(),
            joint_loads: BTreeMap::new(),
            multibody_joints: BTreeMap::new(),
            step_dt: 0.0,
            gaps: BTreeMap::new(),
            mutations: Vec::new(),
            mutations_scratch: Vec::new(),
            mutation_order_scratch: Vec::new(),
            pending_overlays: BTreeMap::new(),
            pending_wake_all_dynamic: false,
            persistent_forces: BTreeMap::new(),
            kinematic_position_bodies: BTreeSet::new(),
            full_lock_bodies: BTreeSet::new(),
            non_zero_com_bodies: BTreeSet::new(),
            sleep_full_rescan_needed: false,
            retry_bodies: BTreeSet::new(),
            resync_orphans: BTreeSet::new(),
            collision_event_colliders: BTreeSet::new(),
            force_event_colliders: BTreeSet::new(),
            active_sensors: BTreeSet::new(),
            colliders_meta_dirty: false,
            query_index: Mutex::new(Arc::new(CoreQueryIndex::default())),
            query_index_dirty: AtomicBool::new(true),
            query_index_moving_dirty: AtomicBool::new(false),
            query_index_moving_mask: AtomicU64::new(0),
            query_index_delta: Mutex::new(QueryIndexDelta {
                full_sync: true,
                stepped: false,
                added: Vec::new(),
                removed: Vec::new(),
            }),
            sync_scratch: Vec::new(),
            per_step_forces: Vec::new(),
            per_step_kinematics: Vec::new(),
            by_core_scratch: Vec::new(),
            orphan_scratch: Vec::new(),
            #[cfg(debug_assertions)]
            verify_dirty_set: true,
            last_has_filter: false,
            last_has_pre_solve: false,
            last_report_only_generation: 0,
            last_report_only_bodies: BTreeSet::new(),
        }
    }
}

impl V2State {
    /// Whether `phys_v2` has never committed a body or orphan collider to the core world yet.
    #[inline]
    pub(crate) fn is_unstepped(&self) -> bool {
        self.bodies.is_empty() && self.orphans.is_empty()
    }

    /// Marks collider event/sensor metadata dirty so the next step rebuilds the active lists.
    #[inline]
    pub(crate) fn mark_colliders_meta_dirty(&mut self) {
        self.colliders_meta_dirty = true;
    }

    /// Pending facade overlay for `handle`, if any.
    #[inline]
    pub(crate) fn pending_overlay(&self, handle: RigidBodyHandle) -> Option<&PendingBodyOverlay> {
        self.pending_overlays.get(&key(handle))
    }

    /// Wakes `handle` after a raw collider removal that asked to wake the parent.
    ///
    /// Rapier's `ColliderSet::remove` wakes the parent immediately when `wake_up` is set. The
    /// authoritative copy is `OwnBodyRecord::sleeping`, the pending overlay (reads before the
    /// next step), and `World::wake_body` once the body is committed.
    pub(crate) fn wake_for_collider_removal(&mut self, handle: RigidBodyHandle) {
        if let Some(rec) = self.store.body_mut(handle) {
            rec.sleeping = false;
        }
        self.pending_overlays.entry(key(handle)).or_default().wake = true;
        if let Some(mirror) = body_get(&self.bodies, key(handle)) {
            let id = mirror.id;
            self.world.wake_body(id);
        }
        self.sleep_full_rescan_needed = true;
    }

    /// Marks the lazy core query index dirty for a full rescan on the next query.
    #[inline]
    pub(crate) fn mark_query_index_dirty(&self) {
        let mut delta = self.query_index_delta.lock().unwrap_or_else(|e| e.into_inner());
        delta.full_sync = true;
        delta.added.clear();
        delta.removed.clear();
        self.query_index_dirty.store(true, Ordering::Release);
    }

    /// Marks the lazy core query index as needing a moving-body pose refresh after a step.
    #[inline]
    pub(crate) fn mark_query_index_stepped(&self) {
        let mut delta = self.query_index_delta.lock().unwrap_or_else(|e| e.into_inner());
        delta.stepped = true;
        self.query_index_dirty.store(true, Ordering::Release);
    }

    /// Records one collider attached through the facade for incremental query-index sync.
    #[inline]
    pub(crate) fn mark_query_index_added(&self, collider: ColliderHandle) {
        let mut delta = self.query_index_delta.lock().unwrap_or_else(|e| e.into_inner());
        if !delta.full_sync {
            delta.added.push(collider);
        }
        self.query_index_dirty.store(true, Ordering::Release);
    }

    /// Records colliders removed through the facade for incremental query-index sync.
    #[inline]
    pub(crate) fn mark_query_index_removed(&self, colliders: &[ColliderHandle]) {
        if colliders.is_empty() {
            return;
        }
        let mut delta = self.query_index_delta.lock().unwrap_or_else(|e| e.into_inner());
        if !delta.full_sync {
            delta.removed.extend_from_slice(colliders);
        }
        self.query_index_dirty.store(true, Ordering::Release);
    }

    /// Clones the accumulated incremental delta without clearing the dirty flag.
    #[inline]
    pub(crate) fn peek_query_index_delta(&self) -> QueryIndexDelta {
        self.query_index_delta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Takes the accumulated incremental delta for `query_index` and clears the dirty flag.
    #[inline]
    pub(crate) fn take_query_index_delta(&self) -> QueryIndexDelta {
        let mut guard = self.query_index_delta.lock().unwrap_or_else(|e| e.into_inner());
        let delta = std::mem::take(&mut *guard);
        self.query_index_dirty.store(false, Ordering::Release);
        delta
    }

    #[inline]
    pub(crate) fn query_index_is_dirty(&self) -> bool {
        self.query_index_dirty.load(Ordering::Acquire)
    }

    /// Whether `handle` is committed in the core simulation store.
    #[inline]
    pub(crate) fn has_committed_body(&self, handle: RigidBodyHandle) -> bool {
        body_get(&self.bodies, key(handle)).is_some_and(|binding| self.world.is_alive(binding.id))
    }

    #[inline]
    pub(crate) fn query_index_moving_dirty(&self) -> bool {
        self.query_index_moving_dirty.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn set_query_index_moving_dirty(&self, dirty: bool) {
        self.query_index_moving_dirty.store(dirty, Ordering::Release);
    }

    #[inline]
    pub(crate) fn query_index_moving_mask(&self) -> u64 {
        self.query_index_moving_mask.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn set_query_index_moving_mask(&self, mask: u64) {
        self.query_index_moving_mask.store(mask, Ordering::Release);
    }

    #[inline]
    pub(crate) fn lock_query_index(&self) -> MutexGuard<'_, Arc<CoreQueryIndex>> {
        self.query_index.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Appends a raw compatibility barrier into the ordered mutation stream.
    ///
    /// Consecutive raw barriers without an intervening facade mutation coalesce into a single
    /// `RawBarrier { body: None }` (which drains the bounded dirty index sets in `bodies.changes`
    /// and `colliders.changes`), so repeated raw `get_mut` loops allocate nothing in steady state.
    pub(crate) fn record_raw_barrier(&mut self, body: Option<u32>) {
        match self.mutations.last_mut() {
            Some(FacadeMutation::RawBarrier { body: prev }) => {
                if *prev != body {
                    *prev = None;
                }
            }
            _ => self.mutations.push(FacadeMutation::RawBarrier { body }),
        }
        if body.is_none() {
            self.colliders_meta_dirty = true;
        }
        self.mark_query_index_dirty();
    }

    /// Reads committed simulation state (with any pending facade overlay) through a
    /// generation-checked binding. Returns `None` if `pending_raw` shows a raw compatibility edit
    /// that supersedes the committed core state, or if the body is not yet committed.
    pub(crate) fn body_state_with_raw(
        &self,
        body: BodyId,
        pending_raw: Option<(&RigidBody, Option<Written>)>,
    ) -> Option<BodyState> {
        let k = body.to_handle().into_raw_parts();
        let binding = body_get(&self.bodies, k)?;
        let (kind, xf, lin, ang) = self.world.body_kinematics(binding.id)?;
        if let Some((rb, last_written)) = pending_raw {
            let written_changed = last_written.is_none_or(|w| Written::of(rb) != w);
            if written_changed
                || rb.is_dynamic() != (kind == BodyType::Dynamic)
                || rb.is_kinematic() != (kind == BodyType::Kinematic)
            {
                return None;
            }
        }
        let overlay = if self.pending_overlays.is_empty() {
            None
        } else {
            self.pending_overlays.get(&k)
        };
        let (translation, rotation) = if let Some((t, r)) = overlay.and_then(|o| o.pose) {
            (t, r)
        } else {
            (
                Vec3::new(xf.p.x, xf.p.y, xf.p.z),
                Quat::from_xyzw(xf.q.v.x, xf.q.v.y, xf.q.v.z, xf.q.s),
            )
        };
        let linear = overlay
            .and_then(|o| o.linear)
            .unwrap_or_else(|| Vec3::new(lin.x, lin.y, lin.z));
        let angular = overlay
            .and_then(|o| o.angular)
            .unwrap_or_else(|| Vec3::new(ang.x, ang.y, ang.z));
        Some(BodyState {
            is_dynamic: kind == BodyType::Dynamic,
            is_kinematic: kind == BodyType::Kinematic,
            translation,
            rotation,
            linear,
            angular,
        })
    }

    /// Authoritative world pose of a committed body (including any pending facade pose overlay).
    pub(crate) fn authoritative_body_pose(&self, handle: RigidBodyHandle) -> Option<Pose> {
        let k = key(handle);
        if let Some((t, r)) = self.pending_overlays.get(&k).and_then(|o| o.pose) {
            return Some(to_rapier_pose(t, r));
        }
        let binding = body_get(&self.bodies, k)?;
        if !self.world.is_alive(binding.id) {
            return None;
        }
        Some(Pose::from_parts(
            rv(self.world.position(binding.id)),
            rq(self.world.rotation(binding.id)),
        ))
    }

    /// Reads a staged (not-yet-committed) body's state directly from [`OwnStore`] + pending
    /// overlays without touching compatibility storage.
    pub(crate) fn body_state_own(&self, body: BodyId) -> Option<BodyState> {
        if let Some(state) = self.body_state_with_raw(body, None) {
            return Some(state);
        }
        let handle = body.to_handle();
        let rec = self.store.body(handle)?;
        let ov = self.pending_overlays.get(&key(handle));
        let (translation, rotation) = ov.and_then(|o| o.pose).unwrap_or((rec.translation, rec.rotation));
        let linear = ov.and_then(|o| o.linear).unwrap_or(rec.linear_velocity);
        let angular = ov.and_then(|o| o.angular).unwrap_or(rec.angular_velocity);
        Some(BodyState {
            is_dynamic: rec.body_type.is_dynamic(),
            is_kinematic: rec.body_type.is_kinematic(),
            translation,
            rotation,
            linear,
            angular,
        })
    }

    /// Authoritative world pose of a body (checking committed core + pending overlay, then
    /// staged [`OwnStore`]).
    pub(crate) fn body_pose_own(&self, handle: RigidBodyHandle) -> Option<(Vec3, Quat)> {
        let k = key(handle);
        if let Some(pose) = self.pending_overlays.get(&k).and_then(|o| o.pose) {
            return Some(pose);
        }
        if let Some(binding) = body_get(&self.bodies, k)
            && self.world.is_alive(binding.id)
        {
            return Some(from_rapier_pose(&Pose::from_parts(
                rv(self.world.position(binding.id)),
                rq(self.world.rotation(binding.id)),
            )));
        }
        self.store.body(handle).map(|rec| (rec.translation, rec.rotation))
    }

    /// Authoritative world pose of a collider from [`OwnStore`] + core world without
    /// materializing compatibility storage.
    pub(crate) fn collider_world_pose_own(
        &self,
        physics: &PhysicsWorld,
        handle: ColliderHandle,
    ) -> Option<(Vec3, Quat)> {
        if (physics.colliders.has_pending_changes() || physics.colliders.has_pending_orphan_changes())
            && let Some(Some(pose)) = physics.colliders.with_existing_compat(|compat| {
                compat.set.get(handle).map(|co| {
                    if let Some(parent) = co.parent() {
                        let local = from_rapier_pose(co.position_wrt_parent().unwrap_or(&Pose::IDENTITY));
                        if let Some(bp) = super::phys_v2_query::body_pose_for_query(physics, self, parent) {
                            return compose_pose(from_rapier_pose(&bp), local);
                        }
                    }
                    from_rapier_pose(co.position())
                })
            })
        {
            return Some(pose);
        }
        let co = self.store.collider(handle)?;
        let local = co.local_pose();
        let Some(parent) = co.parent else {
            return Some(local);
        };
        let parent_pose = super::phys_v2_query::body_pose_for_query(physics, self, parent)
            .map(|p| from_rapier_pose(&p))
            .or_else(|| self.body_pose_own(parent))?;
        Some(compose_pose(parent_pose, local))
    }

    /// Whether a body is dynamic (checking raw compat if pending, then committed bindings, then
    /// staged [`OwnStore`]).
    pub(crate) fn is_body_dynamic_or_untracked(
        &self,
        physics: &PhysicsWorld,
        handle: RigidBodyHandle,
    ) -> bool {
        if physics.bodies.has_pending_change_for(handle)
            && let Some(is_dyn) = physics
                .bodies
                .with_existing_compat(|store| store.set.get(handle).is_some_and(RigidBody::is_dynamic))
        {
            return is_dyn;
        }
        if let Some(binding) = body_get(&self.bodies, key(handle))
            && self.world.is_alive(binding.id)
        {
            return self.world.body_type(binding.id) == BodyType::Dynamic;
        }
        self.store.body(handle).is_some_and(|b| b.body_type.is_dynamic())
    }

    /// Whether a body is static/fixed (checking raw compat if pending, then committed bindings,
    /// then staged [`OwnStore`]).
    pub(crate) fn is_body_static_or_untracked(
        &self,
        physics: &PhysicsWorld,
        handle: RigidBodyHandle,
    ) -> bool {
        if physics.bodies.has_pending_change_for(handle)
            && let Some(is_fix) = physics
                .bodies
                .with_existing_compat(|store| store.set.get(handle).is_some_and(RigidBody::is_fixed))
        {
            return is_fix;
        }
        if let Some(binding) = body_get(&self.bodies, key(handle))
            && self.world.is_alive(binding.id)
        {
            return self.world.body_type(binding.id) == BodyType::Static;
        }
        self.store.body(handle).is_some_and(|b| b.body_type.is_fixed())
    }

    /// Reads a dynamic body's push-impulse mass properties directly from committed state or
    /// [`OwnStore`] without materializing `PhysicsWorld::bodies`:
    /// `(inv_mass, world_com, world_rot, inv_principal_inertia, principal_frame, locked_axes)`.
    pub(crate) fn dynamic_body_push_props(
        &self,
        physics: &PhysicsWorld,
        handle: RigidBodyHandle,
    ) -> Option<(f32, Vec3, Quat, Vec3, Quat, LockedAxes)> {
        let k = key(handle);
        if physics.bodies.has_pending_change_for(handle)
            && let Some(res) = physics.bodies.with_existing_compat(|store| {
                let rb = store.set.get(handle)?;
                if !rb.is_dynamic() {
                    return None;
                }
                let local = &rb.mass_properties().local_mprops;
                Some((
                    local.inv_mass,
                    from_rapier_vec3(rb.center_of_mass()),
                    from_rapier_rotation(*rb.rotation()),
                    from_rapier_vec3(local.inv_principal_inertia),
                    from_rapier_rotation(local.principal_inertia_local_frame),
                    rb.locked_axes(),
                ))
            })
        {
            return res;
        }
        if let Some(binding) = body_get(&self.bodies, k)
            && self.world.is_alive(binding.id)
        {
            if self.world.body_type(binding.id) != BodyType::Dynamic {
                return None;
            }
            let overlay = self.pending_overlays.get(&k);
            let (world_com, world_rot) = if let Some((t, r)) = overlay.and_then(|o| o.pose) {
                (t + quat_rotate(r, binding.local_com), r)
            } else {
                (
                    from_rapier_vec3(rv(self.world.center_of_mass(binding.id))),
                    from_rapier_rotation(rq(self.world.rotation(binding.id))),
                )
            };
            return Some((
                binding.inv_mass,
                world_com,
                world_rot,
                binding.inv_principal_inertia,
                binding.principal_frame,
                binding.locked_axes,
            ));
        }
        let rec = self.store.body(handle)?;
        if !rec.body_type.is_dynamic() {
            return None;
        }
        let overlay = self.pending_overlays.get(&k);
        let (t, r) = overlay
            .and_then(|o| o.pose)
            .unwrap_or((rec.translation, rec.rotation));
        Some((
            rec.local_mprops.inv_mass,
            rec.world_com(t, r),
            r,
            rec.local_mprops.inv_principal_inertia,
            rec.local_mprops.principal_frame,
            rec.locked_axes,
        ))
    }

    /// Whether a body is kinematic.
    pub(crate) fn is_body_kinematic_or_untracked(
        &self,
        physics: &PhysicsWorld,
        handle: RigidBodyHandle,
    ) -> bool {
        if physics.bodies.has_pending_change_for(handle)
            && let Some(is_kin) = physics
                .bodies
                .with_existing_compat(|store| store.set.get(handle).is_some_and(RigidBody::is_kinematic))
        {
            return is_kin;
        }
        if let Some(binding) = body_get(&self.bodies, key(handle))
            && self.world.is_alive(binding.id)
        {
            return self.world.body_type(binding.id) == BodyType::Kinematic;
        }
        self.store
            .body(handle)
            .is_some_and(|b| b.body_type.is_kinematic())
    }

    /// Inverse linear mass of `handle` (0 for fixed, kinematic, or massless bodies), reading
    /// committed bindings or staged [`OwnStore`] without touching compatibility storage.
    pub(crate) fn body_inv_mass(&self, handle: RigidBodyHandle) -> Option<f32> {
        if let Some(binding) = body_get(&self.bodies, key(handle)) {
            return Some(if binding.inv_mass.is_finite() {
                binding.inv_mass
            } else {
                0.0
            });
        }
        let rec = self.store.body(handle)?;
        if rec.body_type.is_dynamic() && rec.local_mprops.inv_mass.is_finite() {
            Some(rec.local_mprops.inv_mass)
        } else {
            Some(0.0)
        }
    }

    /// World-space centers of mass of all dynamic bodies in deterministic handle order, read
    /// directly from core state and [`OwnStore`] without materializing compatibility storage.
    pub(crate) fn dynamic_body_coms(&self, out: &mut Vec<Vec3>) {
        for (handle, rec) in self.store.bodies_iter() {
            if !rec.body_type.is_dynamic() {
                continue;
            }
            let k = key(handle);
            let com = if let Some(binding) = body_get(&self.bodies, k)
                && self.world.is_alive(binding.id)
            {
                if let Some((t, r)) = self.pending_overlays.get(&k).and_then(|o| o.pose) {
                    t + r * binding.local_com
                } else {
                    from_rapier_vec3(rv(self.world.center_of_mass(binding.id)))
                }
            } else {
                let (t, r) = self
                    .pending_overlays
                    .get(&k)
                    .and_then(|o| o.pose)
                    .unwrap_or((rec.translation, rec.rotation));
                rec.world_com(t, r)
            };
            out.push(com);
        }
    }

    /// Reads mass properties from committed bindings or staged [`OwnStore`] without touching
    /// compatibility storage.
    pub(crate) fn body_mass_info(&self, handle: RigidBodyHandle) -> Option<BodyMassInfo> {
        if let Some(binding) = body_get(&self.bodies, key(handle)) {
            let mass = if binding.inv_mass > 0.0 {
                1.0 / binding.inv_mass
            } else {
                0.0
            };
            return Some(BodyMassInfo {
                mass,
                center_of_mass: binding.local_com,
                principal_inertia: binding.principal_inertia,
            });
        }
        let rec = self.store.body(handle)?;
        let local = &rec.local_mprops;
        Some(BodyMassInfo {
            mass: if rec.body_type.is_dynamic() {
                local.mass()
            } else {
                0.0
            },
            center_of_mass: local.local_com,
            principal_inertia: local.principal_inertia(),
        })
    }

    /// Reads body velocity and world center of mass directly from core state or [`OwnStore`].
    pub(crate) fn body_point_velocity(&self, handle: RigidBodyHandle, point: Vec3) -> Option<Vec3> {
        let k = key(handle);
        if let Some(binding) = body_get(&self.bodies, k)
            && self.world.is_alive(binding.id)
        {
            let overlay = self.pending_overlays.get(&k);
            let linvel = overlay
                .and_then(|o| o.linear)
                .unwrap_or_else(|| from_rapier_vec3(rv(self.world.linear_velocity(binding.id))));
            let angvel = overlay
                .and_then(|o| o.angular)
                .unwrap_or_else(|| from_rapier_vec3(rv(self.world.angular_velocity(binding.id))));
            let com = if let Some((t, r)) = overlay.and_then(|o| o.pose) {
                t + r * binding.local_com
            } else {
                from_rapier_vec3(rv(self.world.center_of_mass(binding.id)))
            };
            return Some(linvel + angvel.cross(point - com));
        }
        let rec = self.store.body(handle)?;
        let overlay = self.pending_overlays.get(&k);
        let linvel = overlay.and_then(|o| o.linear).unwrap_or(rec.linear_velocity);
        let angvel = overlay.and_then(|o| o.angular).unwrap_or(rec.angular_velocity);
        let (t, r) = overlay
            .and_then(|o| o.pose)
            .unwrap_or((rec.translation, rec.rotation));
        let com = rec.world_com(t, r);
        Some(linvel + angvel.cross(point - com))
    }

    /// Reads angular velocity Y directly from core state or [`OwnStore`] for `ground_yaw`.
    pub(crate) fn body_yaw_rate(&self, handle: RigidBodyHandle) -> Option<f32> {
        let k = key(handle);
        if let Some(ang) = self.pending_overlays.get(&k).and_then(|o| o.angular) {
            return Some(ang.y);
        }
        if let Some(binding) = body_get(&self.bodies, k)
            && self.world.is_alive(binding.id)
        {
            return Some(self.world.angular_velocity(binding.id).y);
        }
        self.store.body(handle).map(|rec| rec.angular_velocity.y)
    }

    /// Reads body motion (`linear`, `angular`, `center_of_mass`, `dynamic`, `inverse_mass`)
    /// directly from core state or [`OwnStore`] without materializing compatibility storage.
    pub(crate) fn body_motion_own(
        &self,
        physics: &PhysicsWorld,
        handle: RigidBodyHandle,
    ) -> Option<crate::contact_query::BodyMotion> {
        if physics.bodies.has_pending_change_for(handle)
            && let Some(motion) = physics.bodies.with_existing_compat(|compat| {
                let body = compat.set.get(handle)?;
                let inverse_mass = body.mass_properties().local_mprops.inv_mass;
                Some(crate::contact_query::BodyMotion {
                    body: physics.entity_of_body_raw(handle),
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
            })
        {
            return motion;
        }
        let k = key(handle);
        if let Some(binding) = body_get(&self.bodies, k)
            && self.world.is_alive(binding.id)
        {
            let ov = self.pending_overlays.get(&k);
            let is_dynamic = self.world.body_type(binding.id) == BodyType::Dynamic;
            let linear = ov
                .and_then(|o| o.linear)
                .unwrap_or_else(|| from_rapier_vec3(rv(self.world.linear_velocity(binding.id))));
            let angular = ov
                .and_then(|o| o.angular)
                .unwrap_or_else(|| from_rapier_vec3(rv(self.world.angular_velocity(binding.id))));
            let center_of_mass = if let Some((t, r)) = ov.and_then(|o| o.pose) {
                t + r * binding.local_com
            } else {
                from_rapier_vec3(rv(self.world.center_of_mass(binding.id)))
            };
            let inv = if is_dynamic && binding.inv_mass.is_finite() {
                binding.inv_mass
            } else {
                0.0
            };
            return Some(crate::contact_query::BodyMotion {
                body: physics.entity_of_body_raw(handle),
                linear,
                angular,
                center_of_mass,
                dynamic: is_dynamic,
                inverse_mass: inv,
            });
        }
        let rec = self.store.body(handle)?;
        let ov = self.pending_overlays.get(&k);
        let (t, r) = ov.and_then(|o| o.pose).unwrap_or((rec.translation, rec.rotation));
        let is_dynamic = rec.body_type.is_dynamic();
        let inv = if is_dynamic && rec.local_mprops.inv_mass.is_finite() {
            rec.local_mprops.inv_mass
        } else {
            0.0
        };
        Some(crate::contact_query::BodyMotion {
            body: physics.entity_of_body_raw(handle),
            linear: ov.and_then(|o| o.linear).unwrap_or(rec.linear_velocity),
            angular: ov.and_then(|o| o.angular).unwrap_or(rec.angular_velocity),
            center_of_mass: rec.world_com(t, r),
            dynamic: is_dynamic,
            inverse_mass: inv,
        })
    }

    /// Number of distinct persistent islands containing at least one dynamic body, without
    /// materializing compatibility storage.
    pub(crate) fn dynamic_island_count(&self) -> usize {
        let mut islands = std::collections::HashSet::new();
        for (_, mirror) in body_entries(&self.bodies) {
            if self.world.is_alive(mirror.id)
                && self.world.body_type(mirror.id) == BodyType::Dynamic
                && let Some(island_id) = self.world.body_island_id(mirror.id)
            {
                islands.insert(island_id);
            }
        }
        islands.len()
    }

    /// Counts a gap and warns the first time it is hit.
    fn gap(&mut self, capability: &'static str) {
        let count = self.gaps.entry(capability).or_insert(0);
        if *count == 0 {
            tracing::warn!(
                capability,
                "phys_v2: not supported by this backend; the step ignores it"
            );
        }
        *count += 1;
    }

    /// The core world's mode name.
    pub(crate) fn mode_name(&self) -> &'static str {
        match self.world.def().mode {
            regia_phys_core::Mode::Strict => "Strict",
            regia_phys_core::Mode::Fast => "Fast",
        }
    }

    /// The core world's state hash.
    pub(crate) fn state_hash(&self) -> u64 {
        self.world.state_hash()
    }

    /// Drive torque (N·m) of the joint `key` after the last step, or `0` when it has no motor load.
    pub(crate) fn drive_torque(&self, key: (u32, u32)) -> f32 {
        let Some(mirror) = self.joints.get(&key) else {
            return 0.0;
        };
        if !(self.step_dt.is_finite() && self.step_dt > 0.0) {
            return 0.0;
        }
        self.world
            .joint_motor_torque(mirror.id, self.step_dt)
            .unwrap_or(0.0)
    }

    /// Live path fraction of the core path joint mirrored at `key`, if any.
    pub(crate) fn path_joint_fraction(&self, key: (u32, u32)) -> Option<f32> {
        let mirror = self.joints.get(&key)?;
        self.world.path_joint_fraction(mirror.id).ok()
    }

    /// Saves the core world, the parentless-collider mirror table and the pair sets the next step diffs against.
    pub(crate) fn save(&self) -> Result<V2Snapshot, String> {
        let core = self.world.save_snapshot().map_err(|e| format!("{e:?}"))?;
        Ok(V2Snapshot {
            core,
            orphans: self.orphans.clone(),
            resync_orphans: self.resync_orphans.clone(),
            touching: self.touching.clone(),
            sensing: self.sensing.clone(),
        })
    }
}

// Free accessors over the slot store, so a caller borrows only the `bodies` field and keeps
// `state.world` separately borrowable.

/// The mirror of the rapier body `key`, when its index slot holds that generation.
pub(crate) fn body_get(bodies: &[Option<BodyMirror>], key: (u32, u32)) -> Option<&BodyMirror> {
    let slot = bodies.get(key.0 as usize)?.as_ref()?;
    (slot.generation == key.1).then_some(slot)
}

/// Mutable mirror of the rapier body `key`, when its index slot holds that generation.
fn body_get_mut(bodies: &mut [Option<BodyMirror>], key: (u32, u32)) -> Option<&mut BodyMirror> {
    let slot = bodies.get_mut(key.0 as usize)?.as_mut()?;
    (slot.generation == key.1).then_some(slot)
}

/// Removes and returns the mirror of the rapier body `key`, when its generation matches, clearing
/// its reverse lookup entry in `core_to_body`.
fn body_remove(
    bodies: &mut [Option<BodyMirror>],
    core_to_body: &mut [Option<(u32, u32)>],
    key: (u32, u32),
) -> Option<BodyMirror> {
    let slot = bodies.get_mut(key.0 as usize)?;
    if slot.as_ref().is_some_and(|m| m.generation == key.1) {
        let removed = slot.take()?;
        if let Some(rev) = core_to_body.get_mut(removed.id.index())
            && *rev == Some(key)
        {
            *rev = None;
        }
        Some(removed)
    } else {
        None
    }
}

/// Stores `mirror` at its index slot, growing the store to cover it, records its generation and
/// updates `core_to_body`.
fn body_insert<'a>(
    bodies: &'a mut Vec<Option<BodyMirror>>,
    core_to_body: &mut Vec<Option<(u32, u32)>>,
    key: (u32, u32),
    mut mirror: BodyMirror,
) -> &'a mut BodyMirror {
    mirror.generation = key.1;
    let core_idx = mirror.id.index();
    if core_idx >= core_to_body.len() {
        core_to_body.resize(core_idx + 1, None);
    }
    core_to_body[core_idx] = Some(key);
    let index = key.0 as usize;
    if index >= bodies.len() {
        bodies.resize_with(index + 1, || None);
    }
    bodies[index].insert(mirror)
}

/// Every mirror with its rapier key, in ascending index order (the slot order).
fn body_entries(bodies: &[Option<BodyMirror>]) -> impl Iterator<Item = ((u32, u32), &BodyMirror)> {
    bodies.iter().enumerate().filter_map(|(index, slot)| {
        slot.as_ref()
            .map(|mirror| ((index as u32, mirror.generation), mirror))
    })
}

/// The mirror of the parentless collider `key`, when its index slot holds that generation.
fn orphan_get(orphans: &[Option<OrphanMirror>], key: (u32, u32)) -> Option<&OrphanMirror> {
    let slot = orphans.get(key.0 as usize)?.as_ref()?;
    (slot.generation == key.1).then_some(slot)
}

/// Removes and returns the mirror of the parentless collider `key`, when its generation matches.
fn orphan_remove(orphans: &mut [Option<OrphanMirror>], key: (u32, u32)) -> Option<OrphanMirror> {
    let slot = orphans.get_mut(key.0 as usize)?;
    if slot.as_ref().is_some_and(|m| m.generation == key.1) {
        slot.take()
    } else {
        None
    }
}

/// Stores `mirror` at its collider index slot, growing the store to cover it.
fn orphan_insert(orphans: &mut Vec<Option<OrphanMirror>>, key: (u32, u32), mut mirror: OrphanMirror) {
    mirror.generation = key.1;
    let index = key.0 as usize;
    if index >= orphans.len() {
        orphans.resize_with(index + 1, || None);
    }
    orphans[index] = Some(mirror);
}

/// Every parentless-collider mirror with its rapier key, in ascending index order.
fn orphan_entries(orphans: &[Option<OrphanMirror>]) -> impl Iterator<Item = ((u32, u32), &OrphanMirror)> {
    orphans.iter().enumerate().filter_map(|(index, slot)| {
        slot.as_ref()
            .map(|mirror| ((index as u32, mirror.generation), mirror))
    })
}

/// A saved phys_v2 state: the core world bytes, the parentless-collider mirror table and the event pair sets.
#[derive(Debug, Clone)]
pub(crate) struct V2Snapshot {
    core: Vec<u8>,
    orphans: Vec<Option<OrphanMirror>>,
    resync_orphans: BTreeSet<u32>,
    touching: BTreeSet<PairKey>,
    sensing: BTreeSet<PairKey>,
}

// ---------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------

fn cv(v: rapier3d::math::Vector) -> regia_phys_core::Vec3 {
    regia_phys_core::Vec3::new(v.x, v.y, v.z)
}

fn cv_glam(v: Vec3) -> regia_phys_core::Vec3 {
    regia_phys_core::Vec3::new(v.x, v.y, v.z)
}

fn rv(v: regia_phys_core::Vec3) -> rapier3d::math::Vector {
    rapier3d::math::Vector::new(v.x, v.y, v.z)
}

fn cq(r: rapier3d::math::Rotation) -> Quaternion {
    Quaternion::new(regia_phys_core::Vec3::new(r.x, r.y, r.z), r.w)
}

fn cq_glam(r: Quat) -> Quaternion {
    Quaternion::new(regia_phys_core::Vec3::new(r.x, r.y, r.z), r.w)
}

fn rq(q: Quaternion) -> rapier3d::math::Rotation {
    rapier3d::math::Rotation::from(rapier3d::math::glamx::Quat::from_xyzw(q.v.x, q.v.y, q.v.z, q.s))
}

pub(crate) fn ct(p: &Pose) -> Transform {
    Transform::new(cv(p.translation), cq(p.rotation))
}

/// `pose.transform_point(p)` through [`quat_rotate`]: glam's `Quat * Vec3` fuses multiply-adds on
/// aarch64 and not on x86_64, so the operator's bits differ between targets and this does not.
pub(crate) fn pose_point(pose: &Pose, p: rapier3d::math::Vector) -> rapier3d::math::Vector {
    quat_rotate(pose.rotation, p) + pose.translation
}

/// `a * b` for poses (apply `b`, then `a`) through [`quat_mul`] and [`quat_rotate`], the same
/// grouping as glamx's `Pose3 * Pose3` with every-target bits; see [`pose_point`].
pub(crate) fn pose_compose(a: &Pose, b: &Pose) -> Pose {
    Pose::from_parts(
        a.translation + quat_rotate(a.rotation, b.translation),
        quat_mul(a.rotation, b.rotation),
    )
}

fn key(handle: RigidBodyHandle) -> (u32, u32) {
    handle.into_raw_parts()
}

pub(crate) fn ckey(handle: ColliderHandle) -> (u32, u32) {
    handle.into_raw_parts()
}

pub(crate) fn pair(a: ColliderHandle, b: ColliderHandle) -> PairKey {
    let (ka, kb) = (ckey(a), ckey(b));
    if ka <= kb { (ka, kb) } else { (kb, ka) }
}

fn collider_from_key(k: (u32, u32)) -> ColliderHandle {
    ColliderHandle::from_raw_parts(k.0, k.1)
}

// ---------------------------------------------------------------------------
// Shapes and body definitions from OwnStore
// ---------------------------------------------------------------------------

/// Triangulates face boundaries using only the corners of the solid. A point shared by just two
/// faces subdivides their common ridge. Keeping it can put a fan diagonal along the ridge twice
/// or give the solver a vertex with only two incident half-edges.
fn convex_triangles(
    poly: &rapier3d::parry::shape::ConvexPolyhedron,
) -> (Vec<rapier3d::math::Vector>, Vec<[u32; 3]>) {
    let vertices = poly.vertices();
    if vertices.iter().all(|vertex| vertex.num_adj_faces_or_edge >= 3) {
        return poly.to_trimesh();
    }
    let mut triangles = Vec::new();
    for face in poly.faces() {
        let start = face.first_vertex_or_edge as usize;
        let end = start + face.num_vertices_or_edges as usize;
        let mut corners = poly.vertices_adj_to_face()[start..end]
            .iter()
            .copied()
            .filter(|&index| vertices[index as usize].num_adj_faces_or_edge >= 3);
        if let (Some(first), Some(mut previous)) = (corners.next(), corners.next()) {
            for next in corners {
                triangles.push([first, previous, next]);
                previous = next;
            }
        }
    }
    (poly.points().to_vec(), triangles)
}

/// One collider's geometry in the body frame, as core shapes (a parry compound gives several).
pub(crate) fn collider_geometry(
    shape: &dyn rapier3d::parry::shape::Shape,
    pose: &Pose,
    out: &mut Vec<Shape>,
) -> bool {
    let hull = |(points, tris): (Vec<rapier3d::math::Vector>, Vec<[u32; 3]>)| -> Option<Shape> {
        let points: Vec<_> = points.into_iter().map(|p| cv(pose_point(pose, p))).collect();
        Hull::from_triangles(&points, &tris).ok().map(Shape::Hull)
    };
    let mesh = |(points, tris): (Vec<rapier3d::math::Vector>, Vec<[u32; 3]>)| -> Option<Shape> {
        let vertices: Vec<_> = points.into_iter().map(|p| cv(pose_point(pose, p))).collect();
        let indices: Vec<u32> = tris.iter().flatten().copied().collect();
        Mesh::build(&MeshDef::new(&vertices, &indices)).map(Shape::mesh)
    };
    let built = match shape.as_typed_shape() {
        TypedShape::Ball(ball) => Some(Shape::sphere(cv(pose.translation), ball.radius)),
        TypedShape::Capsule(capsule) => Some(Shape::capsule(
            cv(pose_point(pose, capsule.segment.a)),
            cv(pose_point(pose, capsule.segment.b)),
            capsule.radius,
        )),
        TypedShape::Cuboid(cuboid) => hull(cuboid.to_trimesh()),
        TypedShape::RoundCuboid(round) => hull(round.inner_shape.to_trimesh()),
        TypedShape::ConvexPolyhedron(poly) => hull(convex_triangles(poly)),
        TypedShape::RoundConvexPolyhedron(round) => hull(convex_triangles(&round.inner_shape)),
        TypedShape::Cylinder(cylinder) => hull(cylinder.to_trimesh(ROUND_SUBDIVISIONS)),
        TypedShape::RoundCylinder(round) => hull(round.inner_shape.to_trimesh(ROUND_SUBDIVISIONS)),
        TypedShape::Cone(cone) => hull(cone.to_trimesh(ROUND_SUBDIVISIONS)),
        TypedShape::RoundCone(round) => hull(round.inner_shape.to_trimesh(ROUND_SUBDIVISIONS)),
        TypedShape::TriMesh(trimesh) => mesh((trimesh.vertices().to_vec(), trimesh.indices().to_vec())),
        TypedShape::HeightField(field) => mesh(field.to_trimesh()),
        TypedShape::HalfSpace(half) => {
            let normal = quat_rotate(pose.rotation, half.normal);
            Some(Shape::half_space(cv(normal), normal.dot(pose.translation)))
        }
        TypedShape::Compound(compound) => {
            let mut all = true;
            for (child_pose, child) in compound.shapes() {
                all &= collider_geometry(child.as_ref(), &pose_compose(pose, child_pose), out);
            }
            return all;
        }
        _ => None,
    };
    match built {
        Some(shape) => {
            out.push(shape);
            true
        }
        None => false,
    }
}

/// Builds the core body definition directly from [`OwnStore`] without touching rapier sets.
fn body_def_own(
    store: &OwnStore,
    has_filter: bool,
    has_pre_solve: bool,
    rec: &OwnBodyRecord,
    gaps: &mut Vec<&'static str>,
) -> (BodyDef, Vec<ColliderHandle>) {
    let body_type = match rec.body_type {
        OwnBodyType::Dynamic => BodyType::Dynamic,
        OwnBodyType::Fixed => BodyType::Static,
        OwnBodyType::KinematicPositionBased | OwnBodyType::KinematicVelocityBased => BodyType::Kinematic,
        OwnBodyType::SoftFrame => {
            gaps.push("soft-bodies");
            BodyType::Kinematic
        }
    };
    let mut shapes: Vec<Shape> = Vec::new();
    let mut children: Vec<ColliderHandle> = Vec::new();
    let mut first_solid = None;
    for &handle in &rec.colliders {
        let Some(co) = store.collider(handle) else {
            continue;
        };
        if co.sensor || !co.enabled {
            continue;
        }
        let before = shapes.len();
        if !co.shape.to_core_shapes(co.local_pose(), &mut shapes) {
            gaps.push("dynamic-mesh");
        }
        for _ in before..shapes.len() {
            children.push(handle);
        }
        if first_solid.is_none() && shapes.len() > before {
            first_solid = Some(handle);
        }
    }
    if body_type == BodyType::Dynamic && shapes.iter().any(|s| matches!(s, Shape::Mesh(_))) {
        gaps.push("dynamic-mesh");
        let mut kept_shapes = Vec::new();
        let mut kept_children = Vec::new();
        for (shape, child) in shapes.into_iter().zip(children) {
            if !matches!(shape, Shape::Mesh(_)) {
                kept_shapes.push(shape);
                kept_children.push(child);
            }
        }
        shapes = kept_shapes;
        children = kept_children;
    }
    let geometry = combine_core_shapes(shapes, &mut children, gaps);
    let solid = geometry.is_some();
    let mut shape_def = ShapeDef::new(
        geometry.unwrap_or_else(|| Shape::sphere(regia_phys_core::Vec3::ZERO, PLACEHOLDER_RADIUS)),
    );
    shape_def.enable_custom_filtering = has_filter;
    shape_def.enable_pre_solve_events = has_pre_solve;
    if solid {
        if let Some(co) = first_solid.and_then(|h| store.collider(h)) {
            let groups = co.collision_groups;
            shape_def.filter = Filter {
                category_bits: u64::from(groups.memberships.bits()),
                mask_bits: u64::from(groups.filter.bits()),
                group_index: 0,
            };
            shape_def.material.friction = co.friction;
            shape_def.material.restitution = co.restitution;
        }
        shape_def.enable_hit_events = children
            .iter()
            .any(|&h| has_in_own(store, h, ActiveEvents::COLLISION_EVENTS));
    } else {
        children.clear();
        shape_def.is_sensor = true;
        shape_def.filter = Filter {
            category_bits: 0,
            mask_bits: 0,
            group_index: 0,
        };
    }
    let mut def = BodyDef::new(body_type, cv_glam(rec.translation), shape_def);
    def.rotation = cq_glam(rec.rotation);
    def.linear_velocity = cv_glam(rec.linear_velocity);
    def.angular_velocity = cv_glam(rec.angular_velocity);
    def.linear_damping = rec.linear_damping;
    def.angular_damping = rec.angular_damping;
    def.gravity_scale = rec.gravity_scale;
    def.is_bullet = rec.ccd_enabled;
    if def.is_bullet && body_type == BodyType::Dynamic {
        def.safety_factor = ccd_safety_factor(&def.shape.geometry, def.safety_factor);
    }
    def.enable_sleep = rec.can_sleep;
    if rec.locked_axes.bits() != 0 && rec.locked_axes != LockedAxes::all() {
        gaps.push("locked-axes");
    }
    (def, children)
}

/// Continuous-collision safety factor of a CCD (`RigidBody::ccd`) body: it is swept as soon as its
/// step motion passes the core's speculative contact margin.
fn ccd_safety_factor(shape: &Shape, default: f32) -> f32 {
    let (min_extent, _) = shape.extent(regia_phys_core::Vec3::ZERO);
    if min_extent.is_finite() && min_extent > 0.0 {
        (SPECULATIVE_DISTANCE / min_extent).min(default)
    } else {
        default
    }
}

/// Writes a body's rebuild signature into `sig` directly from [`OwnStore`].
fn body_signature_own_into(
    store: &OwnStore,
    has_filter: bool,
    has_pre_solve: bool,
    handle: RigidBodyHandle,
    sig: &mut Vec<u32>,
) -> bool {
    sig.clear();
    let Some(rec) = store.body(handle) else {
        return false;
    };
    sig.extend_from_slice(&[
        rec.body_type.to_rapier() as u32,
        u32::from(rec.enabled),
        rec.linear_damping.to_bits(),
        rec.angular_damping.to_bits(),
        u32::from(rec.ccd_enabled),
        u32::from(rec.can_sleep),
        u32::from(has_filter),
        u32::from(has_pre_solve),
    ]);
    for &ch in &rec.colliders {
        let (index, generation) = ckey(ch);
        sig.extend_from_slice(&[index, generation]);
        if let Some(co) = store.collider(ch) {
            sig.push(
                u32::from(co.sensor)
                    | (u32::from(co.enabled) << 1)
                    | (u32::from(co.active_events.contains(ActiveEvents::COLLISION_EVENTS)) << 2),
            );
            let groups = co.collision_groups;
            sig.extend_from_slice(&[groups.memberships.bits(), groups.filter.bits()]);
            sig.extend_from_slice(&[co.friction.to_bits(), co.restitution.to_bits()]);
            let id = co.shape.identity();
            sig.extend_from_slice(&[id as u32, (id >> 32) as u32]);
            let aabb = co.local_aabb_in_parent();
            for v in [aabb.lower, aabb.upper] {
                sig.extend_from_slice(&[v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]);
            }
        }
    }
    true
}

/// Writes a body's mass-input key into `key` directly from [`OwnStore`].
fn mass_key_own_into(store: &OwnStore, handle: RigidBodyHandle, key: &mut Vec<u32>) -> bool {
    key.clear();
    let Some(rec) = store.body(handle) else {
        return false;
    };
    match rec.additional_mass {
        OwnAdditionalMass::None => key.push(0),
        OwnAdditionalMass::Mass(mass) => key.extend_from_slice(&[1, mass.to_bits()]),
        OwnAdditionalMass::MassProps(props) => {
            let (c, i, f) = (
                props.local_com,
                props.inv_principal_inertia,
                props.principal_frame,
            );
            key.extend_from_slice(&[2, props.inv_mass.to_bits()]);
            key.extend_from_slice(&[c.x, c.y, c.z, i.x, i.y, i.z, f.x, f.y, f.z, f.w].map(f32::to_bits));
        }
    }
    for &ch in &rec.colliders {
        match store.collider(ch).map(|co| co.mass) {
            None => key.push(0),
            Some(OwnColliderMass::Density(d)) => key.extend_from_slice(&[1, d.to_bits()]),
            Some(OwnColliderMass::Explicit { density, props }) => {
                let (c, i, f) = (
                    props.local_com,
                    props.inv_principal_inertia,
                    props.principal_frame,
                );
                key.extend_from_slice(&[2, density.to_bits(), props.inv_mass.to_bits()]);
                key.extend_from_slice(&[c.x, c.y, c.z, i.x, i.y, i.z, f.x, f.y, f.z, f.w].map(f32::to_bits));
            }
        }
    }
    true
}

/// Copies the own store's computed mass properties into the core body.
fn copy_mass_own(world: &mut World, id: CoreBodyId, rec: &OwnBodyRecord) {
    if !rec.body_type.is_dynamic() {
        return;
    }
    if let Some(mass_data) = rec.local_mprops.to_core_mass_data() {
        world.set_mass_data(id, mass_data);
    }
}

// ---------------------------------------------------------------------------
// Joints
// ---------------------------------------------------------------------------

const AXES: [SixDofAxis; 6] = [
    SixDofAxis::TranslationX,
    SixDofAxis::TranslationY,
    SixDofAxis::TranslationZ,
    SixDofAxis::RotationX,
    SixDofAxis::RotationY,
    SixDofAxis::RotationZ,
];

/// Structural prefix, then the motor tune. The prefix length is the split: a tune-only change
/// keeps the core joint and its warm start (see ADR-15067).
fn joint_signature(data: &GenericJoint, a: CoreBodyId, b: CoreBodyId) -> (Vec<u32>, usize) {
    let mut sig = vec![
        a.index() as u32,
        b.index() as u32,
        u32::from(data.locked_axes.bits()),
        u32::from(data.limit_axes.bits()),
        u32::from(data.motor_axes.bits()),
        u32::from(data.coupled_axes.bits()),
        u32::from(data.contacts_enabled),
        u32::from(data.is_enabled()),
    ];
    for frame in [&data.local_frame1, &data.local_frame2] {
        let (t, r) = (frame.translation, frame.rotation);
        sig.extend([t.x, t.y, t.z, r.x, r.y, r.z, r.w].map(f32::to_bits));
    }
    for limit in &data.limits {
        sig.extend([limit.min, limit.max].map(f32::to_bits));
    }
    let structure_len = sig.len();
    for motor in &data.motors {
        sig.extend(
            [
                motor.target_vel,
                motor.target_pos,
                motor.stiffness,
                motor.damping,
                motor.max_force,
            ]
            .map(f32::to_bits),
        );
        sig.push(u32::from(matches!(motor.model, MotorModel::ForceBased)));
    }
    (sig, structure_len)
}

/// Builds the core joint of a rapier joint between core bodies `a` and `b`.
fn create_joint(world: &mut World, data: &GenericJoint, a: CoreBodyId, b: CoreBodyId) -> Option<CoreJointId> {
    let mut base = regia_phys_core::joint::JointDef {
        local_frame_a: ct(&data.local_frame1),
        local_frame_b: ct(&data.local_frame2),
        collide_connected: data.contacts_enabled,
        ..Default::default()
    };
    base.user_data = 0;
    if data.coupled_axes.contains(JointAxesMask::LIN_AXES) {
        let limit = data.limits[0];
        let def = DistanceJointDef {
            base,
            length: limit.max,
            enable_spring: true,
            hertz: 0.0,
            enable_limit: true,
            min_length: limit.min,
            max_length: limit.max,
            ..Default::default()
        };
        return world.create_distance_joint(a, b, &def).ok();
    }
    let mut def = SixDofJointDef {
        base,
        swing_type: SwingType::Pyramid,
        ..Default::default()
    };
    let locked = data.locked_axes.bits();
    let limited = data.limit_axes.bits();
    for (i, axis) in AXES.into_iter().enumerate() {
        let bit = 1u8 << i;
        if locked & bit != 0 {
            def.make_fixed_axis(axis);
        } else if limited & bit != 0 {
            def.set_limited_axis(axis, data.limits[i].min, data.limits[i].max);
        } else {
            def.make_free_axis(axis);
        }
    }
    apply_motors(data, &mut def);
    world.create_six_dof_joint(a, b, &def).ok()
}

/// Converts [`PathRotationMode`] into `regia_phys_core`'s [`PathRotationConstraintType`].
fn map_path_rotation(mode: PathRotationMode) -> PathRotationConstraintType {
    match mode {
        PathRotationMode::Free => PathRotationConstraintType::Free,
        PathRotationMode::AroundTangent => PathRotationConstraintType::ConstrainAroundTangent,
        PathRotationMode::AroundNormal => PathRotationConstraintType::ConstrainAroundNormal,
        PathRotationMode::AroundBinormal => PathRotationConstraintType::ConstrainAroundBinormal,
        PathRotationMode::ToPath => PathRotationConstraintType::ConstrainToPath,
        PathRotationMode::FullyConstrained => PathRotationConstraintType::FullyConstrained,
    }
}

/// Builds core motor parameters from an [`ExtendedJointSpec::Path`].
fn path_motor_params(
    motor_mode: PathMotorMode,
    motor_target: f32,
    motor_stiffness: f32,
    motor_damping: f32,
    max_force: f32,
) -> (MotorState, MotorSettings, f32, f32) {
    let limit = if max_force > 0.0 { max_force } else { f32::MAX };
    let settings = MotorSettings {
        spring: SpringSettings {
            mode: SpringMode::FrequencyAndDamping,
            frequency_or_stiffness: motor_stiffness,
            damping: motor_damping,
        },
        min_force_limit: -limit,
        max_force_limit: limit,
        min_torque_limit: -limit,
        max_torque_limit: limit,
    };
    match motor_mode {
        PathMotorMode::Off => (MotorState::Off, settings, 0.0, 0.0),
        PathMotorMode::Velocity => (MotorState::Velocity, settings, motor_target, 0.0),
        PathMotorMode::Position => (MotorState::Position, settings, 0.0, motor_target),
    }
}

/// Deterministic signature for an [`ExtendedJointSpec`]; a `Path`'s motor fields and
/// a `Pulley`'s fixed points follow `structure_len`, so editing only those updates the joint in place.
fn extended_joint_signature(
    spec: &ExtendedJointSpec,
    a: CoreBodyId,
    b: CoreBodyId,
    contacts_enabled: bool,
) -> (Vec<u32>, usize) {
    let mut sig = vec![
        0xE17E_0001u32,
        a.index() as u32,
        b.index() as u32,
        u32::from(contacts_enabled),
    ];
    match spec {
        ExtendedJointSpec::Gear {
            axis_a,
            axis_b,
            ratio,
        } => {
            sig.push(1);
            for f in [axis_a.x, axis_a.y, axis_a.z, axis_b.x, axis_b.y, axis_b.z, *ratio] {
                sig.push(f.to_bits());
            }
            let len = sig.len();
            (sig, len)
        }
        ExtendedJointSpec::RackAndPinion {
            hinge_axis,
            slider_axis,
            ratio,
        } => {
            sig.push(2);
            for f in [
                hinge_axis.x,
                hinge_axis.y,
                hinge_axis.z,
                slider_axis.x,
                slider_axis.y,
                slider_axis.z,
                *ratio,
            ] {
                sig.push(f.to_bits());
            }
            let len = sig.len();
            (sig, len)
        }
        ExtendedJointSpec::Pulley {
            anchor_a,
            anchor_b,
            fixed_point_a,
            fixed_point_b,
            ratio,
            min_length,
            max_length,
        } => {
            sig.push(3);
            for f in [
                anchor_a.x,
                anchor_a.y,
                anchor_a.z,
                anchor_b.x,
                anchor_b.y,
                anchor_b.z,
                *ratio,
                *min_length,
                *max_length,
            ] {
                sig.push(f.to_bits());
            }
            let structure_len = sig.len();
            for f in [
                fixed_point_a.x,
                fixed_point_a.y,
                fixed_point_a.z,
                fixed_point_b.x,
                fixed_point_b.y,
                fixed_point_b.z,
            ] {
                sig.push(f.to_bits());
            }
            (sig, structure_len)
        }
        ExtendedJointSpec::Path {
            anchor_a,
            anchor_b,
            points,
            looped,
            rotation_mode,
            motor_mode,
            motor_target,
            motor_stiffness,
            motor_damping,
            max_force,
            max_friction,
        } => {
            sig.push(4);
            for f in [
                anchor_a.x, anchor_a.y, anchor_a.z, anchor_b.x, anchor_b.y, anchor_b.z,
            ] {
                sig.push(f.to_bits());
            }
            sig.push(u32::from(*looped));
            sig.push(*rotation_mode as u32);
            sig.push(points.len() as u32);
            for pt in points {
                for f in [
                    pt.position.x,
                    pt.position.y,
                    pt.position.z,
                    pt.tangent.x,
                    pt.tangent.y,
                    pt.tangent.z,
                    pt.normal.x,
                    pt.normal.y,
                    pt.normal.z,
                ] {
                    sig.push(f.to_bits());
                }
            }
            let structure_len = sig.len();
            sig.push(*motor_mode as u32);
            for f in [
                *motor_target,
                *motor_stiffness,
                *motor_damping,
                *max_force,
                *max_friction,
            ] {
                sig.push(f.to_bits());
            }
            (sig, structure_len)
        }
    }
}

/// Builds a core-only joint (`Gear`, `RackAndPinion`, `Pulley` or `Path`) directly on `world`.
fn create_extended_joint(
    world: &mut World,
    spec: &ExtendedJointSpec,
    a: CoreBodyId,
    b: CoreBodyId,
    contacts_enabled: bool,
    carried_rope: Option<f32>,
) -> Option<CoreJointId> {
    match spec {
        ExtendedJointSpec::Gear {
            axis_a,
            axis_b,
            ratio,
        } => {
            let mut def = GearJointDef::from_axes(cv_glam(*axis_a), cv_glam(*axis_b), *ratio).ok()?;
            def.base.collide_connected = contacts_enabled;
            world.create_gear_joint(a, b, &def).ok()
        }
        ExtendedJointSpec::RackAndPinion {
            hinge_axis,
            slider_axis,
            ratio,
        } => {
            let mut def =
                RackAndPinionJointDef::from_axes(cv_glam(*hinge_axis), cv_glam(*slider_axis), *ratio).ok()?;
            def.base.collide_connected = contacts_enabled;
            world.create_rack_and_pinion_joint(a, b, &def).ok()
        }
        ExtendedJointSpec::Pulley {
            anchor_a,
            anchor_b,
            fixed_point_a,
            fixed_point_b,
            ratio,
            min_length,
            max_length,
        } => {
            let mut base = regia_phys_core::joint::JointDef {
                collide_connected: contacts_enabled,
                ..Default::default()
            };
            base.local_frame_a.p = cv_glam(*anchor_a);
            base.local_frame_b.p = cv_glam(*anchor_b);
            let (mut min_length, mut max_length) = (*min_length, *max_length);
            // The core would measure the negative limits again, from the poses of now.
            if let Some(rope) = carried_rope {
                if max_length < 0.0 {
                    max_length = rope;
                }
                if min_length < 0.0 {
                    min_length = rope;
                }
                min_length = regia_phys_core::float::det_min(min_length, max_length);
            }
            let def = PulleyJointDef {
                base,
                fixed_point_a: cv_glam(*fixed_point_a),
                fixed_point_b: cv_glam(*fixed_point_b),
                ratio: *ratio,
                min_length,
                max_length,
            };
            world.create_pulley_joint(a, b, &def).ok()
        }
        ExtendedJointSpec::Path {
            anchor_a,
            anchor_b,
            points,
            looped,
            rotation_mode,
            motor_mode,
            motor_target,
            motor_stiffness,
            motor_damping,
            max_force,
            max_friction,
        } => {
            let mut base = regia_phys_core::joint::JointDef {
                collide_connected: contacts_enabled,
                ..Default::default()
            };
            base.local_frame_a.p = cv_glam(*anchor_a);
            base.local_frame_b.p = cv_glam(*anchor_b);
            let core_points: Vec<PathPoint> = points
                .iter()
                .map(|pt| PathPoint {
                    position: cv_glam(pt.position),
                    tangent: cv_glam(pt.tangent),
                    normal: cv_glam(pt.normal),
                })
                .collect();
            let path = HermitePath::new(core_points, *looped).ok()?;
            let (motor_state, motor_settings, target_velocity, target_path_fraction) = path_motor_params(
                *motor_mode,
                *motor_target,
                *motor_stiffness,
                *motor_damping,
                *max_force,
            );
            let def = PathJointDef {
                base,
                path,
                path_fraction: -1.0,
                max_friction_force: *max_friction,
                motor_settings,
                motor_state,
                target_velocity,
                target_path_fraction,
                rotation_constraint: map_path_rotation(*rotation_mode),
            };
            world.create_path_joint(a, b, &def).ok()
        }
    }
}

/// Updates a live core joint in place: a path's motor tune or a pulley's fixed points.
fn write_extended_motor_tune(
    world: &mut World,
    id: CoreJointId,
    spec: &ExtendedJointSpec,
) -> Result<(), regia_phys_core::joint::JointError> {
    match spec {
        ExtendedJointSpec::Path {
            motor_mode,
            motor_target,
            motor_stiffness,
            motor_damping,
            max_force,
            max_friction,
            ..
        } => {
            let (state, settings, target_velocity, target_path_fraction) = path_motor_params(
                *motor_mode,
                *motor_target,
                *motor_stiffness,
                *motor_damping,
                *max_force,
            );
            world.update_path_joint_motor(
                id,
                state,
                settings,
                target_velocity,
                target_path_fraction,
                *max_friction,
            )
        }
        ExtendedJointSpec::Pulley {
            fixed_point_a,
            fixed_point_b,
            ..
        } => world.set_pulley_fixed_points(id, cv_glam(*fixed_point_a), cv_glam(*fixed_point_b)),
        _ => Err(regia_phys_core::joint::JointError::InvalidJoint),
    }
}

/// Copies rapier motor rows onto `def`. Undriven axes stay at the def's defaults, so an in-place
/// update matches a joint `create_joint` would build.
fn apply_motors(data: &GenericJoint, def: &mut SixDofJointDef) {
    let locked = data.locked_axes.bits();
    let motors = data.motor_axes.bits();
    let mut target_angles = [0.0f32; 3];
    for (i, motor) in data.motors.iter().enumerate() {
        let bit = 1u8 << i;
        if motors & bit == 0 || locked & bit != 0 {
            continue;
        }
        let mode = match motor.model {
            MotorModel::AccelerationBased => SpringMode::MassNormalizedStiffnessAndDamping,
            MotorModel::ForceBased => SpringMode::StiffnessAndDamping,
        };
        let limit = if motor.max_force.is_finite() {
            motor.max_force
        } else {
            f32::MAX
        };
        def.motor_settings[i] = MotorSettings {
            spring: SpringSettings {
                mode,
                frequency_or_stiffness: motor.stiffness,
                damping: motor.damping,
            },
            min_force_limit: -limit,
            max_force_limit: limit,
            min_torque_limit: -limit,
            max_torque_limit: limit,
        };
        let positional = motor.stiffness > 0.0;
        def.motor_state[i] = if positional {
            MotorState::Position
        } else {
            MotorState::Velocity
        };
        if i < 3 {
            if positional {
                set_component(&mut def.target_position, i, motor.target_pos);
            } else {
                set_component(&mut def.target_velocity, i, motor.target_vel);
            }
        } else if positional {
            target_angles[i - 3] = motor.target_pos;
        } else {
            set_component(&mut def.target_angular_velocity, i - 3, motor.target_vel);
        }
    }
    if target_angles.iter().any(|a| *a != 0.0) {
        def.target_orientation = orientation_from_angles(target_angles);
    }
}

/// Writes the rapier motor tune onto an existing six-dof joint. A distance joint returns
/// [`regia_phys_core::joint::JointError::InvalidJoint`] and the caller rebuilds it.
fn write_motor_tune(
    world: &mut World,
    id: CoreJointId,
    joint: &rapier3d::dynamics::ImpulseJoint,
) -> Result<(), regia_phys_core::joint::JointError> {
    let mut def = SixDofJointDef::default();
    apply_motors(&joint.data, &mut def);
    world.update_six_dof_motors(id, &def)
}

fn set_component(v: &mut regia_phys_core::Vec3, i: usize, value: f32) {
    match i {
        0 => v.x = value,
        1 => v.y = value,
        _ => v.z = value,
    }
}

/// Inverse of the angular motor coordinate on each Rapier axis, `angle_i = 2 asin(q_i)`.
/// A compound drive specifies the three imaginary components of one unit quaternion.
fn orientation_from_angles(angles: [f32; 3]) -> Quaternion {
    let math = PinnedLibm;
    let mut imaginary = regia_phys_core::Vec3::ZERO;
    let mut cosine = 1.0;
    let mut axes = 0;
    for (i, angle) in angles.into_iter().enumerate() {
        if angle != 0.0 {
            let (s, c) = math.sin_cos(0.5 * angle);
            set_component(&mut imaginary, i, s);
            cosine = c;
            axes += 1;
        }
    }
    if axes <= 1 {
        return Quaternion::new(imaginary, cosine);
    }
    let length_squared = imaginary.dot(imaginary);
    if length_squared > 1.0 {
        // Independently authored targets can lie outside the unit ball. The closest feasible
        // imaginary vector is on its surface, a half turn about the requested axis.
        return Quaternion::new(imaginary.normalize(), 0.0);
    }
    Quaternion::new(imaginary, math.sqrt(1.0 - length_squared))
}

// ---------------------------------------------------------------------------
// Ordered facade mutation submission (ADR-15468)
// ---------------------------------------------------------------------------

/// Invalidates every lazy compatibility view in O(1) without allocating.
#[inline]
fn invalidate_compat_views(physics: &mut PhysicsWorld) {
    physics.bodies.invalidate_compat();
    physics.colliders.invalidate_compat();
    physics.islands.invalidate_compat();
    physics.broad_phase.invalidate_compat();
}

/// Flushes pending raw compatibility edits ONLY for already-committed core bodies ahead of a
/// later facade state mutation (`SetVelocity`, `ApplyImpulse`, `SetForce`, `SetKinematicTarget`,
/// `WakeSleepingDynamic`, `SetPose`, `SyncBodyMeta`), so raw-then-facade interleavings keep exact
/// submission order without prematurely building staged bodies or touching raw rapier-only worlds.
fn flush_committed_raw_if_any(physics: &mut PhysicsWorld, target: Option<RigidBodyHandle>) {
    if !physics.bodies.has_pending_changes() && !physics.colliders.has_pending_changes() {
        return;
    }
    let should_flush = {
        let state = physics.backend.v2.read();
        if state.bodies.is_empty() {
            false
        } else if let Some(handle) = target {
            body_get(&state.bodies, key(handle)).is_some()
        } else {
            true
        }
    };
    if !should_flush {
        return;
    }
    let v2 = physics.backend.v2.clone();
    let mut state = v2.write();
    drain_mutations_and_sync(physics, &mut state, None);
    drop(state);
    invalidate_compat_views(physics);
}

/// Updates the active collider event and sensor live lists for one own-store collider record.
fn update_collider_meta_own(
    state: &mut V2State,
    handle: ColliderHandle,
    co: &OwnColliderRecord,
    is_query_only: bool,
    is_query_twin: bool,
) {
    let k = ckey(handle);
    let events = co.active_events;
    if events.contains(ActiveEvents::COLLISION_EVENTS) {
        state.collision_event_colliders.insert(k);
    } else {
        state.collision_event_colliders.remove(&k);
    }
    if events.contains(ActiveEvents::CONTACT_FORCE_EVENTS) {
        state.force_event_colliders.insert(k);
    } else {
        state.force_event_colliders.remove(&k);
    }
    if co.sensor && co.enabled && !is_query_only && !is_query_twin {
        state.active_sensors.insert(k);
    } else {
        state.active_sensors.remove(&k);
    }
}

/// Rebuilds collider event/sensor live lists directly from [`OwnStore`] after a raw edit.
fn rebuild_collider_meta(physics: &PhysicsWorld, state: &mut V2State) {
    if !state.colliders_meta_dirty {
        return;
    }
    state.collision_event_colliders.clear();
    state.force_event_colliders.clear();
    state.active_sensors.clear();
    let entries: Vec<(ColliderHandle, ActiveEvents, bool, bool)> = state
        .store
        .colliders_iter()
        .map(|(h, co)| (h, co.active_events, co.sensor, co.enabled))
        .collect();
    for (handle, events, sensor, enabled) in entries {
        let is_qo = physics.query_only.contains_key(&handle);
        let is_twin = physics.query_twins.contains_key(&handle);
        let k = ckey(handle);
        if events.contains(ActiveEvents::COLLISION_EVENTS) {
            state.collision_event_colliders.insert(k);
        }
        if events.contains(ActiveEvents::CONTACT_FORCE_EVENTS) {
            state.force_event_colliders.insert(k);
        }
        if sensor && enabled && !is_qo && !is_twin {
            state.active_sensors.insert(k);
        }
    }
    state.colliders_meta_dirty = false;
}

/// Queues a facade body insertion (`BodyOps::insert_body`).
pub(crate) fn enqueue_insert_body(physics: &mut PhysicsWorld, handle: RigidBodyHandle) {
    {
        let mut state = physics.backend.v2.write();
        state.mutations.push(FacadeMutation::InsertBody { handle });
        state.sleep_full_rescan_needed = true;
        state.mark_query_index_dirty();
    }
    invalidate_compat_views(physics);
}

/// Queues facade body removals (`BodyOps::remove_body_id` / `PhysicsWorld::remove_body`), in
/// order: each body with the range of `colliders` that went with it. One state lock and one
/// compatibility invalidation cover the whole run; the views are invalidated when one removal at a
/// time would have invalidated them after any of the bodies.
pub(crate) fn enqueue_remove_bodies(
    physics: &mut PhysicsWorld,
    removed: &[(RigidBodyHandle, std::ops::Range<usize>)],
    colliders: &[ColliderHandle],
) {
    if removed.is_empty() {
        return;
    }
    let active = {
        let mut state_guard = physics.backend.v2.write();
        let state = &mut *state_guard;
        let mut active = false;
        let has_overlays = !state.pending_overlays.is_empty();
        let has_forces = !state.persistent_forces.is_empty();
        let has_kin = !state.kinematic_position_bodies.is_empty();
        let has_locks = !state.full_lock_bodies.is_empty();
        let has_col_events = !state.collision_event_colliders.is_empty();
        let has_force_events = !state.force_event_colliders.is_empty();
        let has_sensors = !state.active_sensors.is_empty();
        let has_retries = !state.retry_bodies.is_empty();
        let mut delta = state.query_index_delta.lock().unwrap_or_else(|e| e.into_inner());
        let track_removed = !delta.full_sync;
        state.sleep_full_rescan_needed = true;
        for (handle, range) in removed {
            let k = key(*handle);
            if has_overlays {
                state.pending_overlays.remove(&k);
            }
            if has_forces {
                state.persistent_forces.remove(&k);
            }
            if has_kin {
                state.kinematic_position_bodies.remove(&k);
            }
            if has_locks {
                state.full_lock_bodies.remove(&k);
            }
            state.non_zero_com_bodies.remove(&k);
            let slice = colliders.get(range.clone()).unwrap_or_default();
            if has_col_events || has_force_events || has_sensors {
                for &ch in slice {
                    let ck = ckey(ch);
                    if has_col_events {
                        state.collision_event_colliders.remove(&ck);
                    }
                    if has_force_events {
                        state.force_event_colliders.remove(&ck);
                    }
                    if has_sensors {
                        state.active_sensors.remove(&ck);
                    }
                }
            }
            if track_removed && !slice.is_empty() {
                delta.removed.extend_from_slice(slice);
            }
            if body_get(&state.bodies, k).is_some() || (has_retries && state.retry_bodies.contains(&k.0)) {
                state
                    .mutations
                    .push(FacadeMutation::RemoveBody { handle: *handle });
            }
            active |= !state.bodies.is_empty()
                || !state.pending_overlays.is_empty()
                || state.pending_wake_all_dynamic;
        }
        drop(delta);
        if !colliders.is_empty() {
            state.query_index_dirty.store(true, Ordering::Release);
        }
        active
    };
    if active {
        physics.bodies.invalidate_compat();
        physics.colliders.invalidate_compat();
        physics.islands.invalidate_compat();
        physics.broad_phase.invalidate_compat();
    }
}

/// Queues a facade collider attachment (`ShapeOps::insert_collider_for` / `insert_shape_collider`).
pub(crate) fn enqueue_attach_collider(
    physics: &mut PhysicsWorld,
    body: RigidBodyHandle,
    collider: ColliderHandle,
) {
    let is_qo = physics.query_only.contains_key(&collider);
    let is_twin = physics.query_twins.contains_key(&collider);
    {
        let mut state = physics.backend.v2.write();
        if let Some(co) = state.store.collider(collider).cloned() {
            update_collider_meta_own(&mut state, collider, &co, is_qo, is_twin);
        }
        state.mutations.push(FacadeMutation::AttachCollider { body });
        state.mark_query_index_added(collider);
    }
    invalidate_compat_views(physics);
}

/// Queues a facade collider removal (`ShapeOps::remove_collider_id` / `PhysicsWorld::remove_collider`).
pub(crate) fn enqueue_remove_collider(
    physics: &mut PhysicsWorld,
    body: Option<RigidBodyHandle>,
    collider: ColliderHandle,
) {
    {
        let ck = ckey(collider);
        let mut state = physics.backend.v2.write();
        state.collision_event_colliders.remove(&ck);
        state.force_event_colliders.remove(&ck);
        state.active_sensors.remove(&ck);
        state.mutations.push(FacadeMutation::RemoveCollider { body });
        state.mark_query_index_removed(&[collider]);
    }
    invalidate_compat_views(physics);
}

/// Updates `ActiveHooks` on every collider directly in [`OwnStore`] without allocating compat sets.
pub(crate) fn sync_collider_hooks_own(physics: &mut PhysicsWorld, flags: rapier3d::pipeline::ActiveHooks) {
    {
        let mut state = physics.backend.v2.write();
        let mut changed = false;
        for (_, co) in state.store.colliders.iter_mut() {
            changed |= co.active_hooks != flags;
            co.active_hooks = flags;
        }
        if !changed {
            return;
        }
        state.store.touch_all_meta();
    }
    invalidate_compat_views(physics);
}

/// Applies ECS `RigidBody` and optional `Mass` edits directly on [`OwnStore`] without touching
/// compatibility storage. Returns `(switched_to_non_dynamic, non_finite_count)`.
pub(crate) fn apply_ecs_body_properties(
    physics: &mut PhysicsWorld,
    handle: RigidBodyHandle,
    body: &BodyComp,
    mass: Option<&Mass>,
) -> (bool, u64) {
    let kind = OwnBodyType::from_kind(body.kind);
    let mut non_finite = 0u64;
    let mut switched_non_dynamic = false;
    flush_committed_raw_if_any(physics, Some(handle));

    let changed = {
        let mut state = physics.backend.v2.write();
        let Some(rec) = state.store.body_mut(handle) else {
            return (false, 0);
        };
        let mut dirty = false;
        let mut wake = false;
        if rec.body_type != kind {
            rec.body_type = kind;
            dirty = true;
            wake = true;
            if !kind.is_dynamic() {
                switched_non_dynamic = true;
            }
        }
        if rec.body_type.is_dynamic() {
            if body.linear_damping.is_finite() {
                if rec.linear_damping.to_bits() != body.linear_damping.to_bits() {
                    rec.linear_damping = body.linear_damping;
                    dirty = true;
                }
            } else {
                non_finite += 1;
            }
            if body.angular_damping.is_finite() {
                if rec.angular_damping.to_bits() != body.angular_damping.to_bits() {
                    rec.angular_damping = body.angular_damping;
                    dirty = true;
                }
            } else {
                non_finite += 1;
            }
            if body.gravity_scale.is_finite() {
                if rec.gravity_scale.to_bits() != body.gravity_scale.to_bits() {
                    rec.gravity_scale = body.gravity_scale;
                    dirty = true;
                    wake = true;
                }
            } else {
                non_finite += 1;
            }
            if rec.ccd_enabled != body.ccd {
                rec.ccd_enabled = body.ccd;
                dirty = true;
            }
            let locked = body.locked_axes.to_rapier();
            if rec.locked_axes != locked {
                rec.locked_axes = locked;
                dirty = true;
                wake = true;
            }
            if rec.dominance_group != body.dominance_group {
                rec.dominance_group = body.dominance_group;
                dirty = true;
            }
            if rec.can_sleep != body.can_sleep {
                rec.can_sleep = body.can_sleep;
                if !body.can_sleep {
                    rec.sleeping = false;
                    wake = true;
                }
                dirty = true;
            }
        }
        if let Some(Mass::Explicit {
            mass,
            center_of_mass,
            principal_inertia,
        }) = mass
        {
            if crate::step::explicit_mass_usable(*mass, *center_of_mass, *principal_inertia) {
                let next = OwnAdditionalMass::MassProps(super::phys_v2_store::OwnMassProps::new(
                    *center_of_mass,
                    *mass,
                    *principal_inertia,
                ));
                if rec.additional_mass != next {
                    rec.additional_mass = next;
                    dirty = true;
                    wake = true;
                }
            } else {
                non_finite += 1;
            }
        } else if let Some(Mass::Auto) = mass
            && rec.additional_mass != OwnAdditionalMass::None
        {
            rec.additional_mass = OwnAdditionalMass::None;
            dirty = true;
            wake = true;
        }
        if dirty {
            state.store.recompute_body_mass(handle);
            state.store.touch_body_meta(handle);
            if wake {
                state.pending_overlays.entry(key(handle)).or_default().wake = true;
            }
            state
                .mutations
                .push(FacadeMutation::SyncBodyMeta { handle, wake });
            state.mark_query_index_dirty();
        }
        dirty
    };
    if changed {
        invalidate_compat_views(physics);
    }
    (switched_non_dynamic, non_finite)
}

/// Applies an ECS `Teleport` pose directly on [`OwnStore`] and the ordered mutation queue without
/// touching compatibility storage. Returns `Some(is_dynamic)` when the body exists.
pub(crate) fn apply_ecs_teleport(
    physics: &mut PhysicsWorld,
    handle: RigidBodyHandle,
    translation: Vec3,
    rotation: Quat,
) -> Option<bool> {
    flush_committed_raw_if_any(physics, Some(handle));
    let k = key(handle);
    let is_dynamic = {
        let mut state = physics.backend.v2.write();
        let rec = state.store.body_mut(handle)?;
        let is_dynamic = rec.body_type.is_dynamic();
        rec.translation = translation;
        rec.rotation = rotation;
        rec.next_translation = translation;
        rec.next_rotation = rotation;
        rec.sleeping = false;
        let ov = state.pending_overlays.entry(k).or_default();
        ov.pose = Some((translation, rotation));
        ov.wake = true;
        state.mutations.push(FacadeMutation::SetPose {
            handle,
            translation,
            rotation,
            wake: true,
        });
        state.mark_query_index_dirty();
        is_dynamic
    };
    invalidate_compat_views(physics);
    Some(is_dynamic)
}

/// Sets a body's enabled flag directly on [`OwnStore`] without materializing compatibility storage.
pub(crate) fn set_body_enabled_own(physics: &mut PhysicsWorld, handle: RigidBodyHandle, enabled: bool) {
    flush_committed_raw_if_any(physics, Some(handle));
    let changed = {
        let mut state = physics.backend.v2.write();
        let Some(rec) = state.store.body_mut(handle) else {
            return;
        };
        if rec.enabled == enabled {
            false
        } else {
            rec.enabled = enabled;
            state.store.touch_body_meta(handle);
            state
                .mutations
                .push(FacadeMutation::SyncBodyMeta { handle, wake: false });
            state.mark_query_index_dirty();
            true
        }
    };
    if changed {
        invalidate_compat_views(physics);
    }
}

/// Re-applies `PhysicsLayers` interaction groups directly on [`OwnStore`] without materializing
/// compatibility storage.
pub(crate) fn apply_layer_table_changes_own(
    physics: &mut PhysicsWorld,
    layers: &crate::layers::PhysicsLayers,
    layer_of_entity: impl Fn(regia_ecs::prelude::Entity) -> Option<crate::components::CollisionLayer>,
) {
    let mut updates: Vec<(ColliderHandle, InteractionGroups)> = Vec::new();
    let mut categories: Vec<(ColliderHandle, u32)> = Vec::new();
    {
        let state = physics.backend.v2.read();
        for (handle, co) in state.store.colliders_iter() {
            let Some(&entity) = physics.collider_entities.get(&handle) else {
                continue;
            };
            let Some(layer) = layer_of_entity(entity) else {
                continue;
            };
            let groups = layers.rapier_interaction_groups(&layer);
            if physics.query_only.contains_key(&handle) {
                categories.push((handle, groups.memberships.bits()));
                continue;
            }
            if co.collision_groups != groups || co.solver_groups != groups {
                updates.push((handle, groups));
            }
        }
    }
    for (handle, category) in categories {
        physics.query_only.insert(handle, category);
    }
    if updates.is_empty() {
        return;
    }
    {
        let mut state = physics.backend.v2.write();
        let mut woken_parents: BTreeSet<(u32, u32)> = BTreeSet::new();
        for (handle, groups) in updates {
            let Some(co) = state.store.collider_mut(handle) else {
                continue;
            };
            co.collision_groups = groups;
            co.solver_groups = groups;
            if let Some(parent) = co.parent {
                woken_parents.insert(key(parent));
            } else {
                physics.colliders.orphan_changes_mut().mark(ckey(handle).0);
            }
            state.store.touch_collider_meta(handle);
        }
        for pk in woken_parents {
            let parent = RigidBodyHandle::from_raw_parts(pk.0, pk.1);
            state.pending_overlays.entry(pk).or_default().wake = true;
            state.mutations.push(FacadeMutation::SyncBodyMeta {
                handle: parent,
                wake: true,
            });
        }
        state.mark_query_index_dirty();
    }
    invalidate_compat_views(physics);
}

/// Shifts every body and parentless collider by `-shift` directly on [`OwnStore`] and the core
/// world without materializing compatibility storage.
pub(crate) fn shift_origin_own(physics: &mut PhysicsWorld, shift: Vec3) {
    flush_committed_raw_if_any(physics, None);
    {
        let mut state = physics.backend.v2.write();
        let core_shift = cv_glam(shift);
        for (_, rec) in state.store.bodies.iter_mut() {
            rec.translation -= shift;
            rec.next_translation -= shift;
        }
        for (_, co) in state.store.colliders.iter_mut() {
            if co.parent.is_none() {
                co.local_translation -= shift;
            }
        }
        let body_ids: Vec<CoreBodyId> = state.bodies.iter().flatten().map(|m| m.id).collect();
        for id in body_ids {
            if state.world.is_alive(id) {
                let p = state.world.position(id) - core_shift;
                let q = state.world.rotation(id);
                state
                    .world
                    .set_body_transform_preserved(id, Transform::new(p, q), false);
            }
        }
        let orphan_ids: Vec<CoreBodyId> = state.orphans.iter().flatten().map(|m| m.id).collect();
        for id in orphan_ids {
            if state.world.is_alive(id) {
                let p = state.world.position(id) - core_shift;
                let q = state.world.rotation(id);
                state
                    .world
                    .set_body_transform_preserved(id, Transform::new(p, q), false);
            }
        }
        for ov in state.pending_overlays.values_mut() {
            if let Some((ref mut t, _)) = ov.pose {
                *t -= shift;
            }
            if let Some((ref mut t, _)) = ov.kinematic_target {
                *t -= shift;
            }
        }
        // The queued writes behind those overlays reach the core at the next step, in the new
        // origin's coordinates.
        for mutation in &mut state.mutations {
            if let FacadeMutation::SetPose { translation, .. }
            | FacadeMutation::SetKinematicTarget { translation, .. } = mutation
            {
                *translation -= shift;
            }
        }
        state.store.touch_all_meta();
        state.mark_query_index_dirty();
    }
    physics.colliders.orphan_changes_mut().mark_all();
    invalidate_compat_views(physics);
}

/// Reconciles raw `DerefMut` body mutations (including direct insertions/removals on
/// `&mut RigidBodySet`) back into [`OwnStore`].
pub(crate) fn absorb_raw_bodies_into_own_store(store: &mut OwnStore, compat: &mut CompatBodyStore) {
    // Collider edits made since the raw access only touch the shadow set; without them its handles
    // drift from the store's.
    replay_topo_into_bodies(
        store,
        &mut compat.set,
        &mut compat.shadow_colliders,
        &mut compat.topo_cursor,
    );
    let mut topo_changed = compat.set.len() != store.bodies.len();
    if !topo_changed {
        for (h, _) in compat.set.iter() {
            if !store.bodies.contains(h.into_raw_parts()) {
                topo_changed = true;
                break;
            }
        }
    }
    if topo_changed {
        let entries: Vec<((u32, u32), OwnBodyRecord)> = compat
            .set
            .iter()
            .map(|(h, rb)| (h.into_raw_parts(), OwnBodyRecord::from_rapier(rb)))
            .collect();
        let adopted = Arc::new(compat.set.clone());
        let mut scratch = compat.set.clone();
        let next_keys = probe_next_keys(
            entries.len(),
            store.bodies.free_len(),
            store.bodies.next_generation(),
            || {
                scratch
                    .insert(rapier3d::dynamics::RigidBodyBuilder::fixed())
                    .into_raw_parts()
            },
            entries.iter().map(|((index, _), _)| *index).max(),
        );
        store.bodies.sync_from_raw_entries(entries, &next_keys);
        store.adopt_raw_set(TopoOp::AdoptBodies(adopted));
        store.touch_all_meta();
    } else {
        for (h, rb) in compat.set.iter() {
            if let Some(rec) = store.body_mut(h) {
                let mut changed = rec.absorb_from_rapier(rb);
                if rec.colliders != rb.colliders() {
                    rec.colliders = rb.colliders().to_vec();
                    changed = true;
                }
                if changed {
                    store.touch_body_meta(h);
                }
            }
        }
    }
    let body_handles: Vec<RigidBodyHandle> = store.bodies_iter().map(|(h, _)| h).collect();
    for bh in body_handles {
        store.recompute_body_mass(bh);
    }
    compat.topo_cursor = store.topo_log.len();
    compat.meta_epoch = store.meta_epoch;
}

/// Reconciles raw `DerefMut` collider mutations (including direct insertions/removals on
/// `&mut ColliderSet`) back into [`OwnStore`].
pub(crate) fn absorb_raw_colliders_into_own_store(store: &mut OwnStore, compat: &mut CompatColliderStore) {
    // Body edits made since the raw access only touch the shadow set.
    replay_topo_into_colliders(
        store,
        &mut compat.set,
        &mut compat.shadow_bodies,
        &mut compat.topo_cursor,
    );
    let mut topo_changed = compat.set.len() != store.colliders.len();
    if !topo_changed {
        for (h, _) in compat.set.iter() {
            if !store.colliders.contains(h.into_raw_parts()) {
                topo_changed = true;
                break;
            }
        }
    }
    if topo_changed {
        let entries: Vec<((u32, u32), OwnColliderRecord)> = compat
            .set
            .iter()
            .map(|(h, co)| (h.into_raw_parts(), OwnColliderRecord::from_rapier(co)))
            .collect();
        let adopted = Arc::new(compat.set.clone());
        let mut scratch = compat.set.clone();
        let next_keys = probe_next_keys(
            entries.len(),
            store.colliders.free_len(),
            store.colliders.next_generation(),
            || {
                scratch
                    .insert(rapier3d::geometry::ColliderBuilder::ball(1.0))
                    .into_raw_parts()
            },
            entries.iter().map(|((index, _), _)| *index).max(),
        );
        store.colliders.sync_from_raw_entries(entries, &next_keys);
        store.adopt_raw_set(TopoOp::AdoptColliders(adopted));
        // Rebuild each body's attached collider list from collider parent links.
        for (_, b) in store.bodies.iter_mut() {
            b.colliders.clear();
        }
        let links: Vec<(ColliderHandle, RigidBodyHandle)> = store
            .colliders_iter()
            .filter_map(|(ch, co)| co.parent.map(|p| (ch, p)))
            .collect();
        for (ch, p) in links {
            if let Some(b) = store.body_mut(p) {
                b.colliders.push(ch);
            }
        }
        store.touch_all_meta();
    } else {
        for (h, co) in compat.set.iter() {
            if store
                .collider_mut(h)
                .is_some_and(|rec| rec.absorb_from_rapier(co))
            {
                store.touch_collider_meta(h);
            }
        }
    }
    let body_handles: Vec<RigidBodyHandle> = store.bodies_iter().map(|(h, _)| h).collect();
    for bh in body_handles {
        store.recompute_body_mass(bh);
    }
    compat.topo_cursor = store.topo_log.len();
    compat.meta_epoch = store.meta_epoch;
}

/// Empties the topology log once it is due, after replaying it into both compatibility sets.
///
/// Neither set can be rebuilt from the store alone (their free lists follow from the operation
/// order), so a set that was never allocated is allocated here.
fn compact_topo_log(physics: &mut PhysicsWorld, store: &mut OwnStore) {
    if !store.topo_compaction_due() {
        return;
    }
    let bodies = physics.bodies.compat_for_replay();
    replay_topo_into_bodies(
        store,
        &mut bodies.set,
        &mut bodies.shadow_colliders,
        &mut bodies.topo_cursor,
    );
    bodies.topo_cursor = 0;
    let colliders = physics.colliders.compat_for_replay();
    replay_topo_into_colliders(
        store,
        &mut colliders.set,
        &mut colliders.shadow_bodies,
        &mut colliders.topo_cursor,
    );
    colliders.topo_cursor = 0;
    store.topo_log = Vec::new();
    store.topo_holds_set = false;
}

/// Queues a position-based kinematic target pose (`BodyOps::set_next_kinematic_pose`).
///
/// A target that already matches the committed pose is dropped. Posting it would allocate an
/// overlay node and a mutation on every step, and the per-step drain already writes zero
/// velocity for a position kinematic that received no new target.
pub(crate) fn enqueue_set_kinematic_target(
    physics: &mut PhysicsWorld,
    handle: RigidBodyHandle,
    translation: Vec3,
    rotation: Quat,
) {
    flush_committed_raw_if_any(physics, Some(handle));
    let k = key(handle);
    let already_there = {
        let state = physics.backend.v2.read();
        let pending_target = state
            .pending_overlays
            .get(&k)
            .is_some_and(|overlay| overlay.kinematic_target.is_some());
        if pending_target {
            false
        } else if let Some(mirror) = body_get(&state.bodies, k)
            && state.world.is_alive(mirror.id)
            && mirror.body_type == RigidBodyType::KinematicPositionBased
        {
            let target = Transform::new(cv_glam(translation), cq_glam(rotation));
            state.world.position(mirror.id) == target.p && state.world.rotation(mirror.id) == target.q
        } else {
            false
        }
    };
    if already_there {
        return;
    }
    {
        let mut state = physics.backend.v2.write();
        state.pending_overlays.entry(k).or_default().kinematic_target = Some((translation, rotation));
        state.mutations.push(FacadeMutation::SetKinematicTarget {
            handle,
            translation,
            rotation,
        });
    }
    invalidate_compat_views(physics);
}

/// Queues a velocity write (`BodyOps::set_body_velocity`), waking the body.
pub(crate) fn enqueue_set_velocity(
    physics: &mut PhysicsWorld,
    handle: RigidBodyHandle,
    linear: Vec3,
    angular: Vec3,
) {
    flush_committed_raw_if_any(physics, Some(handle));
    let k = key(handle);
    {
        let mut state = physics.backend.v2.write();
        let ov = state.pending_overlays.entry(k).or_default();
        ov.linear = Some(linear);
        ov.angular = Some(angular);
        ov.wake = true;
        ov.staged_impulses.clear();
        state.mutations.push(FacadeMutation::SetVelocity {
            handle,
            linear,
            angular,
        });
    }
    invalidate_compat_views(physics);
}

/// Queues a persistent user force and torque replacement (`BodyOps::set_body_force`).
pub(crate) fn enqueue_set_force(
    physics: &mut PhysicsWorld,
    handle: RigidBodyHandle,
    force: Vec3,
    torque: Vec3,
) {
    flush_committed_raw_if_any(physics, Some(handle));
    let k = key(handle);
    {
        let mut state = physics.backend.v2.write();
        let ov = state.pending_overlays.entry(k).or_default();
        ov.force = Some((force, torque));
        ov.wake = true;
        state.mutations.push(FacadeMutation::SetForce {
            handle,
            force,
            torque,
        });
    }
    invalidate_compat_views(physics);
}

/// Queues a linear and angular impulse on a dynamic body (`BodyOps::apply_body_impulse`).
pub(crate) fn enqueue_apply_impulse(
    physics: &mut PhysicsWorld,
    handle: RigidBodyHandle,
    impulse: Vec3,
    torque_impulse: Vec3,
) -> ImpulseOutcome {
    flush_committed_raw_if_any(physics, Some(handle));
    let k = key(handle);
    let v2 = physics.backend.v2.clone();
    let outcome = {
        let mut state = v2.write();
        if let Some(mirror) = body_get(&state.bodies, k)
            && state.world.is_alive(mirror.id)
        {
            if state.world.body_type(mirror.id) != BodyType::Dynamic {
                return ImpulseOutcome::NotDynamic;
            }
            let id = mirror.id;
            let (world_rot, cur_lin, cur_ang) = {
                let ov = state.pending_overlays.get(&k);
                let rot = ov
                    .and_then(|o| o.pose.map(|(_, r)| r))
                    .unwrap_or_else(|| from_rapier_rotation(rq(state.world.rotation(id))));
                let lin = ov
                    .and_then(|o| o.linear)
                    .unwrap_or_else(|| from_rapier_vec3(rv(state.world.linear_velocity(id))));
                let ang = ov
                    .and_then(|o| o.angular)
                    .unwrap_or_else(|| from_rapier_vec3(rv(state.world.angular_velocity(id))));
                (rot, lin, ang)
            };
            let (dv, dw) = mirror.impulse_delta(world_rot, impulse, torque_impulse);
            let ov = state.pending_overlays.entry(k).or_default();
            ov.linear = Some(cur_lin + dv);
            ov.angular = Some(cur_ang + dw);
            ov.wake = true;
            state.mutations.push(FacadeMutation::ApplyImpulse {
                handle,
                impulse,
                torque_impulse,
            });
            ImpulseOutcome::Applied
        } else {
            // Staged (inserted this step, not yet committed) or non-existent body.
            let staged = if physics.bodies.has_pending_change_for(handle)
                && let Some(from_compat) = physics.bodies.with_existing_compat(|store| {
                    let rb = store.set.get(handle)?;
                    if !rb.is_dynamic() {
                        return Some(Err(ImpulseOutcome::NotDynamic));
                    }
                    let local = &rb.mass_properties().local_mprops;
                    Some(Ok((
                        local.inv_mass,
                        from_rapier_vec3(local.inv_principal_inertia),
                        from_rapier_rotation(local.principal_inertia_local_frame),
                        rb.locked_axes(),
                        from_rapier_rotation(*rb.rotation()),
                        from_rapier_vec3(rb.linvel()),
                        from_rapier_vec3(rb.angvel()),
                    )))
                }) {
                from_compat
            } else {
                state.store.body(handle).map(|rec| {
                    if !rec.body_type.is_dynamic() {
                        return Err(ImpulseOutcome::NotDynamic);
                    }
                    let local = &rec.local_mprops;
                    Ok((
                        local.inv_mass,
                        local.inv_principal_inertia,
                        local.principal_frame,
                        rec.locked_axes,
                        rec.rotation,
                        rec.linear_velocity,
                        rec.angular_velocity,
                    ))
                })
            };
            match staged {
                None => return ImpulseOutcome::NoBody,
                Some(Err(not_dyn)) => return not_dyn,
                Some(Ok((inv_mass, inv_inertia, principal_frame, locked, base_rot, base_lin, base_ang))) => {
                    let ov = state.pending_overlays.entry(k).or_default();
                    let world_rot = ov.pose.map_or(base_rot, |(_, r)| r);
                    let cur_lin = ov.linear.unwrap_or(base_lin);
                    let cur_ang = ov.angular.unwrap_or(base_ang);
                    let mut dv = impulse * inv_mass;
                    if locked.contains(LockedAxes::TRANSLATION_LOCKED_X) {
                        dv.x = 0.0;
                    }
                    if locked.contains(LockedAxes::TRANSLATION_LOCKED_Y) {
                        dv.y = 0.0;
                    }
                    if locked.contains(LockedAxes::TRANSLATION_LOCKED_Z) {
                        dv.z = 0.0;
                    }
                    let frame = quat_mul(world_rot, principal_frame);
                    let local_t = quat_rotate(frame.inverse(), torque_impulse);
                    let mut dw = quat_rotate(
                        frame,
                        Vec3::new(
                            local_t.x * inv_inertia.x,
                            local_t.y * inv_inertia.y,
                            local_t.z * inv_inertia.z,
                        ),
                    );
                    if locked.contains(LockedAxes::ROTATION_LOCKED_X) {
                        dw.x = 0.0;
                    }
                    if locked.contains(LockedAxes::ROTATION_LOCKED_Y) {
                        dw.y = 0.0;
                    }
                    if locked.contains(LockedAxes::ROTATION_LOCKED_Z) {
                        dw.z = 0.0;
                    }
                    ov.linear = Some(cur_lin + dv);
                    ov.angular = Some(cur_ang + dw);
                    ov.wake = true;
                    ov.staged_impulses.push((impulse, torque_impulse));
                    state.mutations.push(FacadeMutation::ApplyImpulse {
                        handle,
                        impulse,
                        torque_impulse,
                    });
                    ImpulseOutcome::Applied
                }
            }
        }
    };
    invalidate_compat_views(physics);
    outcome
}

/// Queues a wake of every sleeping dynamic body (`WorldBackend::wake_sleeping_dynamic_bodies`).
pub(crate) fn enqueue_wake_sleeping_dynamic(physics: &mut PhysicsWorld) {
    flush_committed_raw_if_any(physics, None);
    {
        let mut state = physics.backend.v2.write();
        state.pending_wake_all_dynamic = true;
        state.mutations.push(FacadeMutation::WakeSleepingDynamic);
    }
    invalidate_compat_views(physics);
}

/// Queues a facade joint insertion (`JointOps::insert_joint`).
pub(crate) fn enqueue_insert_joint(physics: &mut PhysicsWorld, _handle: ImpulseJointHandle) {
    physics
        .backend
        .v2
        .write()
        .mutations
        .push(FacadeMutation::SyncJoints);
}

/// Queues a joint contacts toggle (`JointOps::set_joint_contacts_enabled`).
pub(crate) fn enqueue_set_joint_contacts(
    physics: &mut PhysicsWorld,
    _handle: ImpulseJointHandle,
    _enabled: bool,
) {
    physics
        .backend
        .v2
        .write()
        .mutations
        .push(FacadeMutation::SyncJoints);
}

/// Queues a joint removal (`PhysicsWorld::remove_joint_of`).
pub(crate) fn enqueue_remove_joint(physics: &mut PhysicsWorld, _handle: ImpulseJointHandle) {
    physics
        .backend
        .v2
        .write()
        .mutations
        .push(FacadeMutation::SyncJoints);
}

// ---------------------------------------------------------------------------
// The step
// ---------------------------------------------------------------------------

/// Advances `physics` one step on the core world (see the module docs).
pub(crate) fn step_world(physics: &mut PhysicsWorld, gravity: Vec3, params: StepParams) -> StepOutcome {
    let _span = tracing::trace_span!("phys_v2.step").entered();
    let started = std::time::Instant::now();
    let v2 = physics.backend.v2.clone();
    let mut times = PhysicsStepTimes::default();
    // Report-only pairs are measured at the poses the step starts from, through the query index
    // (which takes the state read lock), before the solver runs (ADR-16082).
    physics.reported_contacts = if physics.report_only.is_empty() {
        Vec::new()
    } else {
        super::phys_v2_contacts::report_only_contacts(physics, 0.0)
    };
    {
        let mut state = v2.write();

        let (mode, exec) = physics.execution.core(state.world.exec_config());
        state.world.set_mode(mode);
        state.world.set_exec_config(exec);
        if gravity.is_finite() {
            state
                .world
                .set_gravity(regia_phys_core::Vec3::new(gravity.x, gravity.y, gravity.z));
        }
        let substeps = params.solver_iterations.max(1);
        state.world.set_substeps(substeps);
        state.step_dt = params.dt;
        // The facade still records the CCD substep cap on `StepParams`. This step does not
        // forward it to a rapier pipeline.
        let _ccd_substeps = params.ccd_substeps;

        let hooks_before = (state.last_has_filter, state.last_has_pre_solve);
        drain_mutations_and_sync(physics, &mut state, Some(params.dt));
        let hooks_changed = hooks_before != (state.last_has_filter, state.last_has_pre_solve);
        sync_orphans(physics, &mut state, hooks_changed);
        // A collider without a body queues no body mutation, so the drain above can return before
        // it refreshes the event sets, and an edit of one is only absorbed here.
        rebuild_collider_meta(physics, &mut state);
        sync_joints(physics, &mut state);
        sync_multibody_joints(physics, &mut state);
        // The facade's contact filter and pre-solve hooks run inside the core step (body order, no
        // allocation per contact). Installed fresh each step so the core-id → handle map stays current.
        install_hooks(physics, &mut state);
        // Snapshot after the facade's velocity writes, so a lock sees the velocity it was given.
        // Stationary full locks also set core motion locks so joints, contacts and post-step
        // projections see infinite mass/inertia during the step while floor contacts remain live.
        let mut locks = capture_full_locks(&state);
        apply_full_locks(&mut state.world, &mut locks);

        let core_start = started.elapsed();
        state.world.step_without_bullet_speed_cap(params.dt);
        let core_end = started.elapsed();
        // After the step, before a full-body lock overwrites the pose. See ADR-15067 and ADR-15914.
        // Anchors and rotation limits alternate. Joints with a movable endpoint resting in a
        // sticking non-partner contact project only the excess beyond the 0.5 mm deadband so soft
        // joint springs keep their elastic sag (~0.3 mm) without ratcheting across supports while
        // landed stepping ankles stay stiff, and unsupported/active joints keep 0.1 mm full
        // closure so standing and stepping ragdolls stay stiff and high-speed impact separations
        // stay bounded well below 0.05 m. The last pass is anchors, so a hinge correction cannot
        // leave the next anchor open, and the lock restore still sees the closed pose.
        const POST_STEP_ANCHOR_DEADBAND: f32 = 0.5e-3;
        if !state.joints.is_empty() || !state.multibody_joints.is_empty() {
            for _ in 0..8 {
                state
                    .world
                    .project_locked_anchors_with_contact_deadband(1, POST_STEP_ANCHOR_DEADBAND);
                state.world.project_rotation_limits(1);
            }
            state
                .world
                .project_locked_anchors_with_contact_deadband(1, POST_STEP_ANCHOR_DEADBAND);
        }
        restore_full_locks(&mut state.world, &locks, params.dt, substeps);
        canonicalize_moving_centers(&mut state);
        let projected = started.elapsed();

        state.mark_query_index_stepped();
        emit_events(physics, &mut state, params.dt);
        let emitted = started.elapsed();

        let stages = state.world.stage_times();
        let stage_ms = |nanos: u64| nanos as f64 * 1.0e-6;
        let ms = |time: std::time::Duration| time.as_secs_f64() * 1.0e3;
        times.sync_ms = ms(core_start);
        times.broadphase_ms = stage_ms(stages.broadphase);
        times.narrowphase_ms = stage_ms(stages.narrowphase);
        times.solver_ms = stage_ms(stages.solver);
        times.finalize_ms = stage_ms(stages.finalize) + ms(projected.saturating_sub(core_end));
        times.events_ms = stage_ms(stages.events) + ms(emitted.saturating_sub(projected));
    }
    invalidate_compat_views(physics);
    StepOutcome {
        elapsed_secs: started.elapsed().as_secs_f64(),
        prediction_distance: PREDICTION_DISTANCE,
        times,
    }
}

/// Drains the ordered facade mutation stream and any raw compatibility barriers into the core
/// world. When `step_dt` is `Some(dt)`, also applies per-step persistent forces and position-based
/// kinematic target velocities (zeroing kinematic bodies without a new target). When `step_dt` is
/// `None` (a pre-step flush before a later facade mutation), pending `SetKinematicTarget` entries
/// are retained for the real step.
fn drain_mutations_and_sync(physics: &mut PhysicsWorld, state: &mut V2State, step_dt: Option<f32>) {
    let has_filter = wants_custom_filter(physics);
    let has_pre_solve = physics.contact_pre_solve.is_some();
    let hooks_changed = has_filter != state.last_has_filter || has_pre_solve != state.last_has_pre_solve;
    state.last_has_filter = has_filter;
    state.last_has_pre_solve = has_pre_solve;

    let raw_pending = physics.bodies.has_pending_changes()
        || physics.colliders.has_pending_changes()
        || physics.bodies.has_raw_deref_mut()
        || physics.colliders.has_raw_deref_mut();
    let has_mutations = !state.mutations.is_empty();
    let has_retries = !state.retry_bodies.is_empty();
    let has_per_step = step_dt.is_some()
        && (!state.persistent_forces.is_empty() || !state.kinematic_position_bodies.is_empty());

    // Fast path for steady-state steps with zero mutations, zero raw edits, zero retries, and no
    // persistent forces or position-based kinematics.
    if !hooks_changed && !raw_pending && !has_mutations && !has_retries && !has_per_step {
        #[cfg(debug_assertions)]
        if state.verify_dirty_set && step_dt.is_some() {
            verify_dirty_set(physics, state, &[]);
        }
        return;
    }

    let _span = tracing::trace_span!("phys_v2.drain").entered();

    if physics.bodies.take_raw_deref_mut() {
        physics.bodies.with_existing_compat_mut(|compat| {
            absorb_raw_bodies_into_own_store(&mut state.store, compat);
        });
    }
    if physics.colliders.take_raw_deref_mut() {
        physics.colliders.with_existing_compat_mut(|compat| {
            absorb_raw_colliders_into_own_store(&mut state.store, compat);
        });
    }
    compact_topo_log(physics, &mut state.store);

    let mut gaps = Vec::new();
    let mut signature = Vec::new();
    let mut mass = Vec::new();
    let mut pending_builds: BTreeSet<u32> = BTreeSet::new();
    let mut kinematic_targeted: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut deferred_kinematic: Vec<FacadeMutation> = Vec::new();
    let mut synced_raw = std::mem::take(&mut state.sync_scratch);
    synced_raw.clear();

    if hooks_changed {
        for ((index, _), _) in state.store.bodies.iter() {
            pending_builds.insert(index);
        }
    }
    if !state.retry_bodies.is_empty() {
        let retries: Vec<u32> = state.retry_bodies.iter().copied().collect();
        for idx in retries {
            pending_builds.insert(idx);
        }
    }

    // Drain raw change logs once into `raw_indices` (used when RawBarrier entries execute).
    let mut raw_indices: Vec<u32> = Vec::new();
    let raw_all = physics.bodies.changes_mut().drain_into(&mut raw_indices)
        | physics.colliders.changes_mut().drain_into(&mut raw_indices);
    if raw_all {
        raw_indices.clear();
        raw_indices.extend(state.store.bodies.iter().map(|((idx, _), _)| idx));
    }
    raw_indices.sort_unstable();
    raw_indices.dedup();

    let flush_builds = |physics: &mut PhysicsWorld,
                        state: &mut V2State,
                        pending_builds: &mut BTreeSet<u32>,
                        gaps: &mut Vec<&'static str>,
                        signature: &mut Vec<u32>,
                        mass: &mut Vec<u32>| {
        if pending_builds.is_empty() {
            return;
        }
        let indices: Vec<u32> = std::mem::take(pending_builds).into_iter().collect();
        for index in indices {
            let handle = state
                .store
                .bodies
                .get_unknown_gen(index)
                .map(|(_, (i, g))| RigidBodyHandle::from_raw_parts(i, g));
            let Some(handle) = handle else {
                state.retry_bodies.remove(&index);
                continue;
            };
            build_or_rebuild_body(
                physics,
                state,
                handle,
                has_filter,
                has_pre_solve,
                false,
                gaps,
                signature,
                mass,
            );
        }
    };

    let mut raw_barrier_executed = false;
    let mut mutations = std::mem::take(&mut state.mutations_scratch);
    mutations.clear();
    std::mem::swap(&mut state.mutations, &mut mutations);
    state.pending_overlays.clear();
    state.pending_wake_all_dynamic = false;

    // A body's rapier compatibility slot stores only its final raw values as of its latest raw
    // barrier in this drain. Record the last barrier position per body so an earlier barrier
    // (e.g. a spawn-frame property touch before `SetVelocity`) does not prematurely consume raw
    // edits made after `SetVelocity`.
    let mut last_global_raw: Option<usize> = None;
    let mut last_body_raw: BTreeMap<u32, usize> = BTreeMap::new();
    for (pos, m) in mutations.iter().enumerate() {
        match m {
            FacadeMutation::RawBarrier { body: None } => last_global_raw = Some(pos),
            FacadeMutation::RawBarrier { body: Some(idx) } => {
                last_body_raw.insert(*idx, pos);
            }
            _ => {}
        }
    }

    let mut order = std::mem::take(&mut state.mutation_order_scratch);
    mutation_order(&mutations, &mut order);
    for &(_, _, position) in &order {
        let pos = position as usize;
        match mutations[pos].clone() {
            FacadeMutation::InsertBody { handle } => {
                let k = key(handle);
                // Only build if this generation is still present in the own store.
                if state.store.bodies.contains(k) {
                    pending_builds.insert(k.0);
                }
            }
            FacadeMutation::AttachCollider { body } => {
                let k = key(body);
                if state.store.bodies.contains(k) {
                    pending_builds.insert(k.0);
                }
            }
            FacadeMutation::RemoveCollider { body } => {
                if let Some(b) = body
                    && state.store.bodies.contains(key(b))
                {
                    pending_builds.insert(key(b).0);
                }
            }
            FacadeMutation::RemoveBody { handle } => {
                let k = key(handle);
                pending_builds.remove(&k.0);
                state.retry_bodies.remove(&k.0);
                state.persistent_forces.remove(&k);
                state.kinematic_position_bodies.remove(&k);
                state.full_lock_bodies.remove(&k);
                state.non_zero_com_bodies.remove(&k);
                state.sleep_full_rescan_needed = true;
                if let Some(mirror) = body_remove(&mut state.bodies, &mut state.core_to_body, k) {
                    if !state.joints.is_empty() || !state.multibody_joints.is_empty() {
                        drop_joints(state);
                    }
                    state.world.destroy_body(mirror.id);
                }
            }
            FacadeMutation::SetPose {
                handle,
                translation,
                rotation,
                wake,
            } => {
                flush_builds(
                    physics,
                    state,
                    &mut pending_builds,
                    &mut gaps,
                    &mut signature,
                    &mut mass,
                );
                if let Some(mirror) = body_get(&state.bodies, key(handle))
                    && state.world.is_alive(mirror.id)
                {
                    let target = Transform::new(cv_glam(translation), cq_glam(rotation));
                    state.world.set_body_transform_preserved(mirror.id, target, wake);
                    if wake {
                        state.sleep_full_rescan_needed = true;
                    }
                } else if let Some(rec) = state.store.body_mut(handle) {
                    // A disabled body lives in its record alone.
                    rec.translation = translation;
                    rec.rotation = rotation;
                    rec.next_translation = translation;
                    rec.next_rotation = rotation;
                    rec.sleeping &= !wake;
                }
            }
            FacadeMutation::SyncBodyMeta { handle, wake } => {
                flush_builds(
                    physics,
                    state,
                    &mut pending_builds,
                    &mut gaps,
                    &mut signature,
                    &mut mass,
                );
                let k = key(handle);
                if !state.store.bodies.contains(k) {
                    continue;
                }
                build_or_rebuild_body(
                    physics,
                    state,
                    handle,
                    has_filter,
                    has_pre_solve,
                    false,
                    &mut gaps,
                    &mut signature,
                    &mut mass,
                );
                let Some(mirror_id) = body_get(&state.bodies, k).map(|m| m.id) else {
                    continue;
                };
                if !state.world.is_alive(mirror_id) {
                    continue;
                }
                if let Some(rec) = state.store.body(handle).cloned() {
                    if let Some(mirror) = body_get_mut(&mut state.bodies, k) {
                        mirror.capture_meta_own(&rec);
                    }
                    if rec.body_type == OwnBodyType::KinematicPositionBased {
                        state.kinematic_position_bodies.insert(k);
                    } else {
                        state.kinematic_position_bodies.remove(&k);
                    }
                    if rec.locked_axes == LockedAxes::all() {
                        state.full_lock_bodies.insert(k);
                    } else {
                        state.full_lock_bodies.remove(&k);
                    }
                    if !rec.body_type.is_fixed() && rec.local_mprops.local_com != Vec3::ZERO {
                        state.non_zero_com_bodies.insert(k);
                    } else {
                        state.non_zero_com_bodies.remove(&k);
                    }
                    if !rec.body_type.is_dynamic() {
                        state.persistent_forces.remove(&k);
                    }
                    state.world.set_gravity_scale(mirror_id, rec.gravity_scale);
                    state.world.set_dominance(mirror_id, rec.dominance_group);
                    if wake {
                        state.world.wake_body(mirror_id);
                    }
                    state.sleep_full_rescan_needed = true;
                }
            }
            FacadeMutation::SetKinematicTarget {
                handle,
                translation,
                rotation,
            } => {
                if let Some(dt) = step_dt {
                    flush_builds(
                        physics,
                        state,
                        &mut pending_builds,
                        &mut gaps,
                        &mut signature,
                        &mut mass,
                    );
                    let k = key(handle);
                    if let Some(mirror) = body_get(&state.bodies, k)
                        && state.world.is_alive(mirror.id)
                        && mirror.body_type == RigidBodyType::KinematicPositionBased
                    {
                        let target = Transform::new(cv_glam(translation), cq_glam(rotation));
                        let cur_pos = state.world.position(mirror.id);
                        let cur_rot = state.world.rotation(mirror.id);
                        if target.p != cur_pos || target.q != cur_rot {
                            state.world.wake_body(mirror.id);
                            state.world.set_target_transform(mirror.id, target, dt, true);
                        } else {
                            state
                                .world
                                .set_linear_velocity(mirror.id, regia_phys_core::Vec3::ZERO);
                            state
                                .world
                                .set_angular_velocity(mirror.id, regia_phys_core::Vec3::ZERO);
                        }
                        kinematic_targeted.insert(k);
                    }
                } else {
                    let k = key(handle);
                    state.pending_overlays.entry(k).or_default().kinematic_target =
                        Some((translation, rotation));
                    deferred_kinematic.push(FacadeMutation::SetKinematicTarget {
                        handle,
                        translation,
                        rotation,
                    });
                }
            }
            FacadeMutation::SetVelocity {
                handle,
                linear,
                angular,
            } => {
                flush_builds(
                    physics,
                    state,
                    &mut pending_builds,
                    &mut gaps,
                    &mut signature,
                    &mut mass,
                );
                if let Some(mirror) = body_get(&state.bodies, key(handle))
                    && state.world.is_alive(mirror.id)
                {
                    state.world.wake_body(mirror.id);
                    state.world.set_linear_velocity(mirror.id, cv_glam(linear));
                    state.world.set_angular_velocity(mirror.id, cv_glam(angular));
                } else if let Some(rec) = state.store.body_mut(handle)
                    && !rec.body_type.is_fixed()
                {
                    rec.linear_velocity = linear;
                    rec.angular_velocity = angular;
                    rec.sleeping = false;
                }
            }
            FacadeMutation::SetForce {
                handle,
                force,
                torque,
            } => {
                flush_builds(
                    physics,
                    state,
                    &mut pending_builds,
                    &mut gaps,
                    &mut signature,
                    &mut mass,
                );
                let k = key(handle);
                if let Some(mirror) = body_get(&state.bodies, k)
                    && state.world.is_alive(mirror.id)
                {
                    state.world.wake_body(mirror.id);
                    if force == Vec3::ZERO && torque == Vec3::ZERO {
                        state.persistent_forces.remove(&k);
                    } else if state.world.body_type(mirror.id) == BodyType::Dynamic {
                        state.persistent_forces.insert(k, (force, torque));
                    }
                }
                // The record keeps the force, so a rebuild applies the newest one and a disabled
                // body gets it back when it is enabled.
                if let Some(rec) = state.store.body_mut(handle)
                    && rec.body_type.is_dynamic()
                {
                    rec.user_force = force;
                    rec.user_torque = torque;
                }
            }
            FacadeMutation::ApplyImpulse {
                handle,
                impulse,
                torque_impulse,
            } => {
                flush_builds(
                    physics,
                    state,
                    &mut pending_builds,
                    &mut gaps,
                    &mut signature,
                    &mut mass,
                );
                let k = key(handle);
                if let Some(mirror) = body_get(&state.bodies, k)
                    && state.world.is_alive(mirror.id)
                    && state.world.body_type(mirror.id) == BodyType::Dynamic
                {
                    let id = mirror.id;
                    let world_rot = from_rapier_rotation(rq(state.world.rotation(id)));
                    let (dv, dw) = mirror.impulse_delta(world_rot, impulse, torque_impulse);
                    let cur_lin = from_rapier_vec3(rv(state.world.linear_velocity(id)));
                    let cur_ang = from_rapier_vec3(rv(state.world.angular_velocity(id)));
                    state.world.wake_body(id);
                    state.world.set_linear_velocity(id, cv_glam(cur_lin + dv));
                    state.world.set_angular_velocity(id, cv_glam(cur_ang + dw));
                }
            }
            FacadeMutation::WakeSleepingDynamic => {
                flush_builds(
                    physics,
                    state,
                    &mut pending_builds,
                    &mut gaps,
                    &mut signature,
                    &mut mass,
                );
                for (_, mirror) in body_entries(&state.bodies) {
                    if state.world.is_alive(mirror.id)
                        && state.world.body_type(mirror.id) == BodyType::Dynamic
                        && !state.world.is_awake(mirror.id)
                    {
                        state.world.wake_body(mirror.id);
                    }
                }
            }
            FacadeMutation::SyncJoints => {
                // `sync_joints` reconciles all live joints against the core right after this drain.
            }
            FacadeMutation::RawBarrier { body } => {
                let is_last_raw_for = |index: u32| -> bool {
                    last_global_raw.is_none_or(|g| pos >= g)
                        && last_body_raw.get(&index).is_none_or(|&b| pos >= b)
                };
                match body {
                    Some(index) => {
                        if is_last_raw_for(index) {
                            flush_builds(
                                physics,
                                state,
                                &mut pending_builds,
                                &mut gaps,
                                &mut signature,
                                &mut mass,
                            );
                            raw_barrier_executed = true;
                            sync_raw_gone_bodies(physics, state);
                            synced_raw.push(index);
                            sync_raw_body(
                                physics,
                                state,
                                index,
                                step_dt,
                                has_filter,
                                has_pre_solve,
                                &mut gaps,
                                &mut signature,
                                &mut mass,
                                &mut kinematic_targeted,
                            );
                        }
                    }
                    None => {
                        let any_due = raw_indices.iter().any(|&index| is_last_raw_for(index));
                        if any_due {
                            flush_builds(
                                physics,
                                state,
                                &mut pending_builds,
                                &mut gaps,
                                &mut signature,
                                &mut mass,
                            );
                            raw_barrier_executed = true;
                            sync_raw_gone_bodies(physics, state);
                            for &index in &raw_indices {
                                if !is_last_raw_for(index) {
                                    continue;
                                }
                                synced_raw.push(index);
                                sync_raw_body(
                                    physics,
                                    state,
                                    index,
                                    step_dt,
                                    has_filter,
                                    has_pre_solve,
                                    &mut gaps,
                                    &mut signature,
                                    &mut mass,
                                    &mut kinematic_targeted,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // Flush any remaining batched builds (e.g., InsertBody + AttachCollider without trailing ops).
    flush_builds(
        physics,
        state,
        &mut pending_builds,
        &mut gaps,
        &mut signature,
        &mut mass,
    );

    // If raw changes arrived without a matching RawBarrier (e.g., untracked changes log only),
    // process them now in ascending handle order.
    if raw_pending && !raw_barrier_executed {
        sync_raw_gone_bodies(physics, state);
        for &index in &raw_indices {
            synced_raw.push(index);
            sync_raw_body(
                physics,
                state,
                index,
                step_dt,
                has_filter,
                has_pre_solve,
                &mut gaps,
                &mut signature,
                &mut mass,
                &mut kinematic_targeted,
            );
        }
    }
    if raw_pending {
        let mut dummy = Vec::new();
        physics.bodies.with_existing_compat_mut(|compat| {
            let _ = compat.dirty.drain_into(&mut dummy);
        });
        physics.colliders.with_existing_compat_mut(|compat| {
            let _ = compat.dirty_parented.drain_into(&mut dummy);
        });
    }

    // Return the drained buffers to preserve their allocated capacity across steps.
    mutations.clear();
    state.mutations_scratch = mutations;
    state.mutation_order_scratch = order;

    // Re-queue any deferred SetKinematicTarget mutations (pre-step flush only).
    if !deferred_kinematic.is_empty() {
        state.mutations.extend(deferred_kinematic);
    }

    // Per-step persistent forces and position-based kinematic stops (only when actually stepping).
    if step_dt.is_some() {
        // Persistent forces: the core clears applied forces each step, so re-apply every live one.
        let mut forces = std::mem::take(&mut state.per_step_forces);
        forces.clear();
        forces.extend(state.persistent_forces.iter().map(|(&k, &v)| (k, v)));
        for &(k, (force, torque)) in &forces {
            let Some(mirror) = body_get(&state.bodies, k) else {
                state.persistent_forces.remove(&k);
                continue;
            };
            let id = mirror.id;
            if !state.world.is_alive(id) || state.world.body_type(id) != BodyType::Dynamic {
                continue;
            }
            let com = state.world.center_of_mass(id);
            if force != Vec3::ZERO {
                state.world.apply_force(id, cv_glam(force), com, true);
            }
            if torque != Vec3::ZERO {
                apply_torque(&mut state.world, id, cv_glam(torque), com);
            }
        }
        state.per_step_forces = forces;

        // Position-based kinematic bodies without a new target this step stand still (zero
        // velocity), since the core retains a kinematic body's last velocity across steps.
        let mut kin_bodies = std::mem::take(&mut state.per_step_kinematics);
        kin_bodies.clear();
        kin_bodies.extend(state.kinematic_position_bodies.iter().copied());
        for k in kin_bodies.iter().copied() {
            if kinematic_targeted.contains(&k) {
                continue;
            }
            let Some(mirror) = body_get(&state.bodies, k) else {
                state.kinematic_position_bodies.remove(&k);
                continue;
            };
            if state.world.is_alive(mirror.id) {
                state
                    .world
                    .set_linear_velocity(mirror.id, regia_phys_core::Vec3::ZERO);
                state
                    .world
                    .set_angular_velocity(mirror.id, regia_phys_core::Vec3::ZERO);
            }
        }
        state.per_step_kinematics = kin_bodies;

        rebuild_collider_meta(physics, state);
    }

    synced_raw.sort_unstable();
    synced_raw.dedup();
    #[cfg(debug_assertions)]
    if state.verify_dirty_set && step_dt.is_some() {
        verify_dirty_set(physics, state, &synced_raw);
    }
    state.sync_scratch = synced_raw;

    for g in gaps {
        state.gap(g);
    }
}

/// Tag bit in the event pass's core-index table: the entry is a parentless collider index, not a
/// facade body index.
const ORPHAN_SLOT: u32 = 1 << 31;

/// Writes a parentless collider's rebuild signature into `sig` directly from [`OwnStore`].
/// Returns `false` when the collider is absent or attached to a body. `hooks` is
/// `(has_contact_filter, has_pre_solve)`.
fn orphan_signature_own_into(
    store: &OwnStore,
    hooks: (bool, bool),
    handle: ColliderHandle,
    sig: &mut Vec<u32>,
) -> bool {
    sig.clear();
    let Some(co) = store.collider(handle) else {
        return false;
    };
    if co.parent.is_some() {
        return false;
    }
    sig.extend_from_slice(&[
        u32::from(hooks.0),
        u32::from(hooks.1),
        u32::from(co.sensor)
            | (u32::from(co.enabled) << 1)
            | (u32::from(co.active_events.contains(ActiveEvents::COLLISION_EVENTS)) << 2),
    ]);
    let (t, r) = (co.local_translation, co.local_rotation);
    sig.extend_from_slice(&[t.x, t.y, t.z, r.x, r.y, r.z, r.w].map(f32::to_bits));
    let groups = co.collision_groups;
    sig.extend_from_slice(&[groups.memberships.bits(), groups.filter.bits()]);
    sig.extend_from_slice(&[co.friction.to_bits(), co.restitution.to_bits()]);
    sig.push(co.shape.shape_type_tag());
    let aabb = co.shape.local_aabb();
    for v in [aabb.lower, aabb.upper] {
        sig.extend_from_slice(&[v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]);
    }
    let identity = co.shape.identity();
    sig.extend_from_slice(&[identity as u32, (identity >> 32) as u32]);
    true
}

/// Builds the static core body definition for a solid, enabled parentless collider from
/// [`OwnColliderRecord`].
fn orphan_def_own(
    hooks: (bool, bool),
    co: &OwnColliderRecord,
    gaps: &mut Vec<&'static str>,
) -> Option<BodyDef> {
    if co.sensor || !co.enabled {
        return None;
    }
    let mut shapes = Vec::new();
    if !co.shape.to_core_shapes((Vec3::ZERO, Quat::IDENTITY), &mut shapes) {
        gaps.push("dynamic-mesh");
    }
    let mut children = Vec::new();
    let geometry = combine_core_shapes(shapes, &mut children, gaps)?;
    let mut shape_def = ShapeDef::new(geometry);
    shape_def.enable_custom_filtering = hooks.0;
    shape_def.enable_pre_solve_events = hooks.1;
    let groups = co.collision_groups;
    shape_def.filter = Filter {
        category_bits: u64::from(groups.memberships.bits()),
        mask_bits: u64::from(groups.filter.bits()),
        group_index: 0,
    };
    shape_def.material.friction = co.friction;
    shape_def.material.restitution = co.restitution;
    shape_def.enable_hit_events = co.active_events.contains(ActiveEvents::COLLISION_EVENTS);
    let mut def = BodyDef::new(BodyType::Static, cv_glam(co.local_translation), shape_def);
    def.rotation = cq_glam(co.local_rotation);
    Some(def)
}

/// Mirrors parentless (static) colliders into static core bodies directly from [`OwnStore`]
/// (ADR-15671, ADR-15736).
///
/// Any raw compatibility edits recorded in `CompatColliderStore::dirty_orphans` are absorbed into
/// [`OwnStore`] first; ordinary steps with no parentless edits avoid touching compatibility storage.
fn sync_orphans(physics: &mut PhysicsWorld, state: &mut V2State, hooks_changed: bool) {
    let hooks = (wants_custom_filter(physics), physics.contact_pre_solve.is_some());
    if physics.colliders.take_raw_deref_mut() {
        physics.colliders.with_existing_compat_mut(|compat| {
            absorb_raw_colliders_into_own_store(&mut state.store, compat);
        });
        state.colliders_meta_dirty = true;
    }
    let mut indices = std::mem::take(&mut state.orphan_scratch);
    indices.clear();
    let all = physics.colliders.orphan_changes_mut().drain_into(&mut indices) || hooks_changed;
    if !all && indices.is_empty() && state.resync_orphans.is_empty() && state.orphans.is_empty() {
        #[cfg(debug_assertions)]
        if state.verify_dirty_set {
            verify_orphan_dirty_set(physics, hooks, state, &indices);
        }
        state.orphan_scratch = indices;
        return;
    }
    let _span = tracing::trace_span!("phys_v2.sync_orphans").entered();
    // Absorb any unabsorbed raw compat mutations on parentless colliders into OwnStore.
    physics.colliders.with_existing_compat_mut(|compat| {
        if compat.dirty_orphans.has_pending() {
            state.colliders_meta_dirty = true;
            let current = compat.meta_epoch == state.store.meta_epoch;
            let mut dirty_list = Vec::new();
            let dirty_all = compat.dirty_orphans.drain_into(&mut dirty_list);
            if dirty_all {
                for (ch, co) in compat.set.iter() {
                    if co.parent().is_none()
                        && let Some(rec) = state.store.collider_mut(ch)
                        && rec.absorb_from_rapier(co)
                    {
                        state.store.touch_collider_meta(ch);
                    }
                }
            } else {
                dirty_list.sort_unstable();
                dirty_list.dedup();
                for idx in dirty_list {
                    if let Some((co, ch)) = compat.set.get_unknown_gen(idx)
                        && co.parent().is_none()
                        && let Some(rec) = state.store.collider_mut(ch)
                        && rec.absorb_from_rapier(co)
                    {
                        state.store.touch_collider_meta(ch);
                    }
                }
            }
            // The view already holds its own edits. Older edits it has not seen stay pending.
            if current {
                compat.meta_epoch = state.store.meta_epoch;
            }
        }
    });

    let mut gaps = Vec::new();
    let mut signature = Vec::new();
    let mut orphans_changed = false;
    let gone: Vec<(u32, u32)> = orphan_entries(&state.orphans)
        .filter(|&(k, _)| {
            state
                .store
                .collider(collider_from_key(k))
                .is_none_or(|co| co.parent.is_some())
        })
        .map(|(k, _)| k)
        .collect();
    for k in gone {
        state.resync_orphans.remove(&k.0);
        if let Some(mirror) = orphan_remove(&mut state.orphans, k) {
            state.world.destroy_body(mirror.id);
            orphans_changed = true;
        }
    }

    if all {
        indices.clear();
        indices.extend(
            state
                .store
                .colliders_iter()
                .filter(|(_, co)| co.parent.is_none())
                .map(|(h, _)| ckey(h).0),
        );
    } else {
        indices.extend(state.resync_orphans.iter().copied());
    }
    indices.sort_unstable();
    indices.dedup();
    for &index in &indices {
        let Some((parent_is_some, handle)) = state
            .store
            .colliders
            .get_unknown_gen(index)
            .map(|(co, (i, g))| (co.parent.is_some(), ColliderHandle::from_raw_parts(i, g)))
        else {
            state.resync_orphans.remove(&index);
            continue;
        };
        if parent_is_some {
            state.resync_orphans.remove(&index);
            continue;
        }
        let k = ckey(handle);
        if !orphan_signature_own_into(&state.store, hooks, handle, &mut signature) {
            continue;
        }
        if orphan_get(&state.orphans, k).is_some_and(|m| m.signature == signature) {
            state.resync_orphans.remove(&index);
            continue;
        }
        if let Some(old) = orphan_remove(&mut state.orphans, k) {
            state.world.destroy_body(old.id);
        }
        let Some(co) = state.store.collider(handle) else {
            continue;
        };
        let Some(def) = orphan_def_own(hooks, co, &mut gaps) else {
            state.resync_orphans.remove(&index);
            continue;
        };
        let Ok(id) = state.world.create_body(&def) else {
            gaps.push("body-def");
            state.resync_orphans.insert(index);
            continue;
        };
        state.resync_orphans.remove(&index);
        orphan_insert(
            &mut state.orphans,
            k,
            OrphanMirror {
                generation: k.1,
                id,
                signature: signature.clone(),
            },
        );
        orphans_changed = true;
    }
    #[cfg(debug_assertions)]
    if state.verify_dirty_set {
        verify_orphan_dirty_set(physics, hooks, state, &indices);
    }
    if orphans_changed {
        state.mark_query_index_dirty();
    }
    state.orphan_scratch = indices;
    for g in gaps {
        state.gap(g);
    }
}

/// Debug-only exactness backstop for parentless colliders: panics when a parentless collider's
/// mirror is stale and its index was not in this step's synced set.
#[cfg(debug_assertions)]
fn verify_orphan_dirty_set(physics: &PhysicsWorld, hooks: (bool, bool), state: &V2State, synced: &[u32]) {
    let mut signature = Vec::new();
    for (handle, co) in state.store.colliders_iter() {
        if co.parent.is_some() {
            continue;
        }
        let k = ckey(handle);
        if !orphan_signature_own_into(&state.store, hooks, handle, &mut signature) {
            continue;
        }
        let mirror = orphan_get(&state.orphans, k);
        let needs_mirror = !co.sensor && co.enabled;
        let changed = if needs_mirror {
            mirror.is_none_or(|m| m.signature != signature)
        } else {
            mirror.is_some()
        };
        if changed && synced.binary_search(&k.0).is_err() && !state.resync_orphans.contains(&k.0) {
            panic!(
                "phys_v2: parentless collider {} changed outside the orphan dirty set",
                k.0
            );
        }
    }
    let _ = physics;
}

/// Keeps each moving body's stored center on `p + R local_center` after the step, so a later
/// facade pose push (a restore) lands on the same center as a body the push never overwrote
/// (ADR-15669). Bodies with a zero local center are unchanged and skipped in O(1).
fn canonicalize_moving_centers(state: &mut V2State) {
    if state.non_zero_com_bodies.is_empty() {
        return;
    }
    for &k in &state.non_zero_com_bodies {
        if let Some(mirror) = body_get(&state.bodies, k)
            && mirror.body_type != RigidBodyType::Fixed
            && state.world.is_alive(mirror.id)
            && state.world.is_awake(mirror.id)
        {
            state.world.canonicalize_body_center(mirror.id);
        }
    }
}

/// Destroys core bodies whose handle was removed directly via raw access.
fn sync_raw_gone_bodies(physics: &mut PhysicsWorld, state: &mut V2State) {
    let _ = physics;
    let gone: Vec<(u32, u32)> = body_entries(&state.bodies)
        .filter(|&(k, _)| !state.store.bodies.contains(k))
        .map(|(k, _)| k)
        .collect();
    if gone.is_empty() {
        return;
    }
    if !state.joints.is_empty() || !state.multibody_joints.is_empty() {
        drop_joints(state);
    }
    state.sleep_full_rescan_needed = true;
    for k in gone {
        state.retry_bodies.remove(&k.0);
        state.persistent_forces.remove(&k);
        state.kinematic_position_bodies.remove(&k);
        state.full_lock_bodies.remove(&k);
        state.non_zero_com_bodies.remove(&k);
        if let Some(mirror) = body_remove(&mut state.bodies, &mut state.core_to_body, k) {
            state.world.destroy_body(mirror.id);
        }
    }
}

/// Whether `handle` is a static body with no enabled solid collider and no attached joint.
fn is_static_without_solid_or_joint_own(
    impulse_joints: &rapier3d::dynamics::ImpulseJointSet,
    multibody_joints: &rapier3d::dynamics::MultibodyJointSet,
    store: &OwnStore,
    handle: RigidBodyHandle,
) -> bool {
    let Some(rec) = store.body(handle) else {
        return false;
    };
    if !rec.body_type.is_fixed() {
        return false;
    }
    if rec
        .colliders
        .iter()
        .any(|&ch| store.collider(ch).is_some_and(|co| co.enabled && !co.sensor))
    {
        return false;
    }
    if impulse_joints.attached_joints(handle).next().is_some() {
        return false;
    }
    if multibody_joints.rigid_body_link(handle).is_some() {
        return false;
    }
    true
}

/// Builds or rebuilds one core body directly from [`OwnStore`] without touching compatibility sets.
#[allow(clippy::too_many_arguments)]
fn build_or_rebuild_body(
    physics: &mut PhysicsWorld,
    state: &mut V2State,
    handle: RigidBodyHandle,
    has_filter: bool,
    has_pre_solve: bool,
    use_own_pose: bool,
    gaps: &mut Vec<&'static str>,
    signature: &mut Vec<u32>,
    mass: &mut Vec<u32>,
) {
    build_or_rebuild_body_inner(
        physics,
        state,
        handle,
        has_filter,
        has_pre_solve,
        use_own_pose,
        false,
        gaps,
        signature,
        mass,
    );
}

/// Copies what the core holds of a moving body into its [`OwnStore`] record, for a body that is
/// about to leave the core while its record stays. From then on the record is the body: reads,
/// origin shifts and the build that brings it back all start from it. A fixed body never moves by
/// itself, so its record already has its pose.
fn keep_committed_state(state: &mut V2State, handle: RigidBodyHandle) {
    let k = key(handle);
    let Some(mirror) = body_get(&state.bodies, k) else {
        return;
    };
    let id = mirror.id;
    if mirror.body_type == RigidBodyType::Fixed || !state.world.is_alive(id) {
        return;
    }
    let translation = from_rapier_vec3(rv(state.world.position(id)));
    let rotation = from_rapier_rotation(rq(state.world.rotation(id)));
    let linear = from_rapier_vec3(rv(state.world.linear_velocity(id)));
    let angular = from_rapier_vec3(rv(state.world.angular_velocity(id)));
    let asleep = !state.world.is_awake(id);
    let Some(rec) = state.store.body_mut(handle) else {
        return;
    };
    rec.translation = translation;
    rec.rotation = rotation;
    rec.next_translation = translation;
    rec.next_rotation = rotation;
    if !rec.body_type.is_fixed() {
        rec.linear_velocity = linear;
        rec.angular_velocity = angular;
        rec.sleeping = asleep && rec.body_type.is_dynamic() && rec.can_sleep;
    }
}

#[allow(clippy::too_many_arguments)]
fn build_or_rebuild_body_inner(
    physics: &mut PhysicsWorld,
    state: &mut V2State,
    handle: RigidBodyHandle,
    has_filter: bool,
    has_pre_solve: bool,
    use_own_pose: bool,
    force_core: bool,
    gaps: &mut Vec<&'static str>,
    signature: &mut Vec<u32>,
    mass: &mut Vec<u32>,
) {
    let k = key(handle);
    if !force_core
        && is_static_without_solid_or_joint_own(
            &physics.impulse_joints,
            &physics.multibody_joints,
            &state.store,
            handle,
        )
    {
        if !use_own_pose {
            keep_committed_state(state, handle);
        }
        if let Some(old) = body_remove(&mut state.bodies, &mut state.core_to_body, k) {
            if !state.joints.is_empty() || !state.multibody_joints.is_empty() {
                drop_joints(state);
            }
            state.world.destroy_body(old.id);
        }
        state.retry_bodies.remove(&k.0);
        state.persistent_forces.remove(&k);
        state.kinematic_position_bodies.remove(&k);
        state.full_lock_bodies.remove(&k);
        state.non_zero_com_bodies.remove(&k);
        return;
    }
    if !body_signature_own_into(&state.store, has_filter, has_pre_solve, handle, signature) {
        return;
    }
    mass_key_own_into(&state.store, handle, mass);

    let existing = body_get(&state.bodies, k);
    let rebuild = existing.is_none_or(|m| m.signature != *signature);
    if !rebuild {
        // Only mass may have changed (e.g. collider density update).
        let mass_changed = existing.is_some_and(|m| m.mass != *mass);
        if mass_changed {
            state.store.recompute_body_mass(handle);
            if let Some(rec) = state.store.body(handle).cloned() {
                if let Some(mirror) = body_get_mut(&mut state.bodies, k) {
                    copy_mass_own(&mut state.world, mirror.id, &rec);
                    mirror.capture_mass_own(&rec);
                    std::mem::swap(&mut mirror.mass, mass);
                }
                if !rec.body_type.is_fixed() && rec.local_mprops.local_com != Vec3::ZERO {
                    state.non_zero_com_bodies.insert(k);
                } else {
                    state.non_zero_com_bodies.remove(&k);
                }
            }
        }
        return;
    }

    // Preserve committed dynamic/kinematic pose and velocity across a structural rebuild (such as
    // attaching a second collider to a live body) when the body was already in the core and has
    // no raw overwrite pending.
    let preserved = body_get(&state.bodies, k).and_then(|old| {
        if !state.world.is_alive(old.id) {
            return None;
        }
        let awake = state.world.is_awake(old.id);
        Some((
            state.world.position(old.id),
            state.world.rotation(old.id),
            state.world.linear_velocity(old.id),
            state.world.angular_velocity(old.id),
            awake,
        ))
    });

    if !use_own_pose && state.store.body(handle).is_some_and(|rec| !rec.enabled) {
        keep_committed_state(state, handle);
    }
    if let Some(old) = body_remove(&mut state.bodies, &mut state.core_to_body, k) {
        if !state.joints.is_empty() || !state.multibody_joints.is_empty() {
            drop_joints(state);
        }
        state.world.destroy_body(old.id);
    }

    state.store.recompute_body_mass(handle);
    let Some(rec) = state.store.body(handle).cloned() else {
        return;
    };
    if !rec.enabled {
        state.persistent_forces.remove(&k);
        state.kinematic_position_bodies.remove(&k);
        state.full_lock_bodies.remove(&k);
        state.non_zero_com_bodies.remove(&k);
        state.sleep_full_rescan_needed = true;
        return;
    }
    let (mut def, children) = body_def_own(&state.store, has_filter, has_pre_solve, &rec, gaps);
    if let Some((pos, rot, lin, ang, _)) = preserved
        && !use_own_pose
    {
        def.position = pos;
        def.rotation = rot;
        def.linear_velocity = lin;
        def.angular_velocity = ang;
    }
    // The record's sleep flag is the one the body entered the core with. A body the core has woken
    // since then stays awake through a rebuild.
    let awake_in_core = !use_own_pose && preserved.is_some_and(|(_, _, _, _, awake)| awake);
    def.start_asleep = def.body_type == BodyType::Dynamic
        && def.enable_sleep
        && (physics.start_asleep_running.contains(&handle) || (rec.sleeping && !awake_in_core));
    let Ok(id) = state.world.create_body(&def) else {
        gaps.push("body-def");
        state.retry_bodies.insert(k.0);
        return;
    };
    state.retry_bodies.remove(&k.0);
    copy_mass_own(&mut state.world, id, &rec);
    state.world.set_gravity_scale(id, rec.gravity_scale);
    state.world.set_dominance(id, rec.dominance_group);

    let mut mirror = BodyMirror {
        generation: k.1,
        id,
        signature: signature.clone(),
        children,
        mass: mass.clone(),
        body_type: rec.body_type.to_rapier(),
        is_ccd: rec.ccd_enabled,
        locked_axes: rec.locked_axes,
        gravity_scale: rec.gravity_scale,
        dominance: rec.dominance_group,
        inv_mass: 0.0,
        local_com: Vec3::ZERO,
        principal_inertia: Vec3::ZERO,
        inv_principal_inertia: Vec3::ZERO,
        principal_frame: Quat::IDENTITY,
    };
    mirror.capture_meta_own(&rec);

    if mirror.body_type == RigidBodyType::KinematicPositionBased {
        state.kinematic_position_bodies.insert(k);
    } else {
        state.kinematic_position_bodies.remove(&k);
    }
    if mirror.locked_axes == LockedAxes::all() {
        state.full_lock_bodies.insert(k);
    } else {
        state.full_lock_bodies.remove(&k);
    }
    if mirror.body_type != RigidBodyType::Fixed && mirror.local_com != Vec3::ZERO {
        state.non_zero_com_bodies.insert(k);
    } else {
        state.non_zero_com_bodies.remove(&k);
    }
    if rec.body_type.is_dynamic() && (rec.user_force != Vec3::ZERO || rec.user_torque != Vec3::ZERO) {
        state
            .persistent_forces
            .insert(k, (rec.user_force, rec.user_torque));
    }
    state.sleep_full_rescan_needed = true;
    body_insert(&mut state.bodies, &mut state.core_to_body, k, mirror);
}

/// Reconciles one body index touched through raw compatibility access (`bodies.get_mut`,
/// `bodies.insert`, `colliders.get_mut`, etc.) into [`OwnStore`] and the core world.
#[allow(clippy::too_many_arguments)]
fn sync_raw_body(
    physics: &mut PhysicsWorld,
    state: &mut V2State,
    index: u32,
    step_dt: Option<f32>,
    has_filter: bool,
    has_pre_solve: bool,
    gaps: &mut Vec<&'static str>,
    signature: &mut Vec<u32>,
    mass: &mut Vec<u32>,
    kinematic_targeted: &mut BTreeSet<(u32, u32)>,
) {
    let handle = state
        .store
        .bodies
        .get_unknown_gen(index)
        .map(|(_, (i, g))| RigidBodyHandle::from_raw_parts(i, g));
    let Some(handle) = handle else {
        state.retry_bodies.remove(&index);
        return;
    };
    let k = key(handle);

    // Absorb any unabsorbed raw compat collider edits attached to this body.
    let attached: Vec<ColliderHandle> = state
        .store
        .body(handle)
        .map(|b| b.colliders.clone())
        .unwrap_or_default();
    let mut absorbed_collider = false;
    physics.colliders.with_existing_compat_mut(|compat_c| {
        if compat_c.dirty_parented.contains(index) {
            let current = compat_c.meta_epoch == state.store.meta_epoch;
            for &ch in &attached {
                if let Some(co) = compat_c.set.get(ch)
                    && let Some(rec) = state.store.collider_mut(ch)
                {
                    if rec.absorb_from_rapier(co) {
                        state.store.touch_collider_meta(ch);
                    }
                    absorbed_collider = true;
                }
            }
            if absorbed_collider && current {
                compat_c.meta_epoch = state.store.meta_epoch;
            }
        }
    });
    if absorbed_collider {
        state.store.recompute_body_mass(handle);
    }

    // Absorb any unabsorbed raw compat body edits on this handle, capturing `(now, was)` diff.
    let mut raw_body_diff: Option<(Written, Option<Written>)> = None;
    physics.bodies.with_existing_compat_mut(|compat_b| {
        if compat_b.dirty.contains(index)
            && let Some(rb) = compat_b.set.get(handle)
        {
            let now = Written::of(rb);
            let was = compat_b.get_written(handle);
            let current = compat_b.meta_epoch == state.store.meta_epoch;
            let changed = state
                .store
                .body_mut(handle)
                .is_some_and(|rec| rec.absorb_from_rapier(rb));
            state.store.recompute_body_mass(handle);
            if changed {
                state.store.touch_body_meta(handle);
            }
            if current {
                compat_b.meta_epoch = state.store.meta_epoch;
            }
            compat_b.set_written(handle, now);
            raw_body_diff = Some((now, was));
        }
    });

    if !body_signature_own_into(&state.store, has_filter, has_pre_solve, handle, signature) {
        return;
    }
    mass_key_own_into(&state.store, handle, mass);

    let use_own_pose = raw_body_diff.is_some_and(|(now, was)| was.is_none_or(|w| now != w));
    let needs_rebuild = body_get(&state.bodies, k).is_none_or(|m| m.signature != *signature);
    if needs_rebuild {
        build_or_rebuild_body(
            physics,
            state,
            handle,
            has_filter,
            has_pre_solve,
            use_own_pose,
            gaps,
            signature,
            mass,
        );
    }

    let Some(mirror_id) = body_get(&state.bodies, k).map(|m| m.id) else {
        return;
    };
    if !state.world.is_alive(mirror_id) {
        return;
    }

    // Mass property update if collider densities or additional mass props changed.
    let mass_changed = body_get(&state.bodies, k).is_some_and(|m| m.mass != *mass);
    if mass_changed {
        state.store.recompute_body_mass(handle);
        if let Some(rec) = state.store.body(handle).cloned() {
            if let Some(mirror) = body_get_mut(&mut state.bodies, k) {
                copy_mass_own(&mut state.world, mirror.id, &rec);
                mirror.capture_mass_own(&rec);
                std::mem::swap(&mut mirror.mass, mass);
            }
            if !rec.body_type.is_fixed() && rec.local_mprops.local_com != Vec3::ZERO {
                state.non_zero_com_bodies.insert(k);
            } else {
                state.non_zero_com_bodies.remove(&k);
            }
        }
    }

    let Some(rec) = state.store.body(handle).cloned() else {
        return;
    };

    if let Some(mirror) = body_get_mut(&mut state.bodies, k) {
        mirror.capture_meta_own(&rec);
    }
    if rec.body_type == OwnBodyType::KinematicPositionBased {
        state.kinematic_position_bodies.insert(k);
    } else {
        state.kinematic_position_bodies.remove(&k);
    }
    if rec.locked_axes == LockedAxes::all() {
        state.full_lock_bodies.insert(k);
    } else {
        state.full_lock_bodies.remove(&k);
    }
    if !rec.body_type.is_fixed() && rec.local_mprops.local_com != Vec3::ZERO {
        state.non_zero_com_bodies.insert(k);
    } else {
        state.non_zero_com_bodies.remove(&k);
    }

    if let Some((now, was)) = raw_body_diff {
        let changed_sleep = was.is_none_or(|w| now.sleeping != w.sleeping);
        if changed_sleep && !now.sleeping {
            state.world.wake_body(mirror_id);
        }
        if was.is_none_or(|w| now.pose != w.pose) {
            // A near-unit facade quaternion keeps its bits. Renormalizing it here makes a restored
            // pose diverge from a body the step never overwrote (ADR-15669).
            state.world.set_body_transform_preserved(
                mirror_id,
                Transform::new(cv_glam(rec.translation), cq_glam(rec.rotation)),
                true,
            );
        }
        if was.is_none_or(|w| now.linear != w.linear) {
            state
                .world
                .set_linear_velocity(mirror_id, cv_glam(rec.linear_velocity));
        }
        if was.is_none_or(|w| now.angular != w.angular) {
            state
                .world
                .set_angular_velocity(mirror_id, cv_glam(rec.angular_velocity));
        }
        if rec.body_type == OwnBodyType::KinematicPositionBased
            && (rec.next_translation != rec.translation || rec.next_rotation != rec.rotation)
        {
            if let Some(dt) = step_dt {
                state.world.wake_body(mirror_id);
                state.world.set_target_transform(
                    mirror_id,
                    Transform::new(cv_glam(rec.next_translation), cq_glam(rec.next_rotation)),
                    dt,
                    true,
                );
                kinematic_targeted.insert(k);
            } else {
                state.pending_overlays.entry(k).or_default().kinematic_target =
                    Some((rec.next_translation, rec.next_rotation));
                state.mutations.push(FacadeMutation::SetKinematicTarget {
                    handle,
                    translation: rec.next_translation,
                    rotation: rec.next_rotation,
                });
            }
        }
        state.sleep_full_rescan_needed = true;
    }

    state.world.set_gravity_scale(mirror_id, rec.gravity_scale);
    state.world.set_dominance(mirror_id, rec.dominance_group);

    if rec.body_type.is_dynamic() {
        if rec.user_force != Vec3::ZERO || rec.user_torque != Vec3::ZERO {
            state
                .persistent_forces
                .insert(k, (rec.user_force, rec.user_torque));
        } else {
            state.persistent_forces.remove(&k);
        }
    } else {
        state.persistent_forces.remove(&k);
    }
}

/// Debug-only exactness backstop: checks generation bindings and verifies that no raw
/// compatibility edit bypassed the tracked sets (never triggers compatibility allocation or
/// materialization).
#[cfg(debug_assertions)]
fn verify_dirty_set(physics: &PhysicsWorld, state: &V2State, synced_raw: &[u32]) {
    let has_filter = wants_custom_filter(physics);
    let has_pre_solve = physics.contact_pre_solve.is_some();
    let mut signature = Vec::new();
    let mut mass = Vec::new();

    // Every live binding must point to an alive core body and match its own-store generation.
    for ((index, generation), mirror) in body_entries(&state.bodies) {
        assert!(
            state.world.is_alive(mirror.id),
            "phys_v2: stale dead core body for slot ({index}, {generation})"
        );
        assert!(
            state.store.bodies.contains((index, generation)),
            "phys_v2: stale generation binding ({index}, {generation}) missing from own body store"
        );
    }
    for (handle, rec) in state.store.bodies_iter() {
        let k = key(handle);
        if !body_signature_own_into(&state.store, has_filter, has_pre_solve, handle, &mut signature) {
            continue;
        }
        let mirror = body_get(&state.bodies, k);
        let static_no_solid = rec.body_type.is_fixed()
            && !rec.colliders.iter().any(|&ch| {
                state
                    .store
                    .collider(ch)
                    .is_some_and(|co| co.enabled && !co.sensor)
            });
        if (mirror.is_none() && (!rec.enabled || static_no_solid)) || state.retry_bodies.contains(&k.0) {
            continue;
        }
        mass_key_own_into(&state.store, handle, &mut mass);
        let changed = mirror.is_none_or(|m| m.signature != signature || m.mass != mass);
        if changed && synced_raw.binary_search(&k.0).is_err() {
            panic!(
                "phys_v2: body {} changed outside the dirty set (signature/mass mismatch)",
                k.0
            );
        }
    }
    // If a compatibility body store has been materialized, verify no untracked edit modified it.
    physics.bodies.with_existing_compat(|compat| {
        for (handle, rb) in compat.set.iter() {
            let k = key(handle);
            if compat.written_of(handle).is_some()
                && compat.written_differs(handle, rb)
                && synced_raw.binary_search(&k.0).is_err()
            {
                panic!(
                    "phys_v2: compat body {} changed outside the dirty set (written mismatch)",
                    k.0
                );
            }
        }
    });
}

/// Destroys the core joint of `mirror`, keeping the rope length of a pulley: a rebuild would measure a
/// slack rope shorter than it is.
fn destroy_joint_for_rebuild(state: &mut V2State, key: (u32, u32), mirror: &JointMirror) {
    if let Some(length) = mirror.rope_length {
        let structure = mirror
            .signature
            .get(EXTENDED_SIGNATURE_HEAD..mirror.structure_len)
            .unwrap_or_default()
            .to_vec();
        state.carried_ropes.insert(key, CarriedRope { structure, length });
    }
    let _ = state.world.destroy_joint(mirror.id);
}

/// Rope length of a pulley at the current poses of its bodies; `None` for any other joint.
fn pulley_rope_length(world: &World, spec: &ExtendedJointSpec, a: CoreBodyId, b: CoreBodyId) -> Option<f32> {
    let ExtendedJointSpec::Pulley {
        anchor_a,
        anchor_b,
        fixed_point_a,
        fixed_point_b,
        ratio,
        ..
    } = spec
    else {
        return None;
    };
    let side_a = world.transform(a).apply(cv_glam(*anchor_a)) - cv_glam(*fixed_point_a);
    let side_b = world.transform(b).apply(cv_glam(*anchor_b)) - cv_glam(*fixed_point_b);
    Some(side_a.length() + *ratio * side_b.length())
}

/// Destroys every core joint and forgets the joint mirrors, ahead of a core body removal.
fn drop_joints(state: &mut V2State) {
    for (k, mirror) in std::mem::take(&mut state.joints) {
        destroy_joint_for_rebuild(state, k, &mirror);
    }
    let ids: Vec<CoreJointId> = state.multibody_joints.values().map(|j| j.id).collect();
    for id in ids {
        let _ = state.world.destroy_joint(id);
    }
    state.multibody_joints.clear();
}

/// Applies `torque` as two opposite forces about `com`: `F` at `com + r` and `−F` at `com − r`
/// with `r ⊥ τ` and `F = |τ| / (2|r|) · (τ̂ × r̂)`, so the net force is zero and the moment is `τ`.
///
/// Lengths use [`regia_phys_core::linalg::sqrt`] (pinned libm, canonical NaN). A non-finite
/// length returns before the axis is used.
fn apply_torque(
    world: &mut World,
    id: CoreBodyId,
    torque: regia_phys_core::Vec3,
    com: regia_phys_core::Vec3,
) {
    let length = regia_phys_core::linalg::sqrt(torque.dot(torque));
    if !(length.is_finite() && length > 0.0) {
        return;
    }
    let axis = torque.scale(1.0 / length);
    // Any unit vector perpendicular to the axis.
    let helper = if axis.x.abs() < 0.9 {
        regia_phys_core::Vec3::new(1.0, 0.0, 0.0)
    } else {
        regia_phys_core::Vec3::new(0.0, 1.0, 0.0)
    };
    let u = axis.cross(helper);
    let u = u.scale(1.0 / regia_phys_core::linalg::sqrt(u.dot(u)));
    let r = u.scale(0.5);
    // Moment of F at +r and −F at −r: 2 · (r × F) = 2 · 0.5 · |F| · (u × (τ̂ × u)) = |F| · τ̂.
    let force = axis.cross(u).scale(length);
    world.apply_force(id, force, com + r, true);
    world.apply_force(id, force.scale(-1.0), com - r, true);
}

/// Ensures a body referenced by a joint has a core mirror (e.g. a static anchor body without
/// solid colliders that was skipped during normal body mirroring).
fn ensure_joint_body(
    physics: &mut PhysicsWorld,
    state: &mut V2State,
    handle: RigidBodyHandle,
    gaps: &mut Vec<&'static str>,
) -> Option<CoreBodyId> {
    if let Some(m) = body_get(&state.bodies, key(handle)) {
        return Some(m.id);
    }
    let has_filter = state.last_has_filter;
    let has_pre_solve = state.last_has_pre_solve;
    let mut signature = Vec::new();
    let mut mass = Vec::new();
    build_or_rebuild_body_inner(
        physics,
        state,
        handle,
        has_filter,
        has_pre_solve,
        false,
        true,
        gaps,
        &mut signature,
        &mut mass,
    );
    body_get(&state.bodies, key(handle)).map(|m| m.id)
}

/// Mirrors the rapier impulse joints into core joints.
fn sync_joints(physics: &mut PhysicsWorld, state: &mut V2State) {
    if physics.impulse_joints.is_empty() && state.joints.is_empty() {
        state.carried_ropes.clear();
        return;
    }
    let mut live = BTreeSet::new();
    let mut gaps = Vec::new();
    let joint_handles: Vec<(
        (u32, u32),
        RigidBodyHandle,
        RigidBodyHandle,
        rapier3d::dynamics::GenericJoint,
    )> = physics
        .impulse_joints
        .iter()
        .map(|(h, j)| (h.into_raw_parts(), j.body1(), j.body2(), j.data))
        .collect();
    for (k, body1, body2, data) in joint_handles {
        let (Some(a), Some(b)) = (
            ensure_joint_body(physics, state, body1, &mut gaps),
            ensure_joint_body(physics, state, body2, &mut gaps),
        ) else {
            continue;
        };
        let handle = rapier3d::dynamics::ImpulseJointHandle::from_raw_parts(k.0, k.1);
        if let Some(ext_spec) = physics.extended_joints.get(&handle) {
            live.insert(k);
            let contacts_enabled = data.contacts_enabled;
            let (signature, structure_len) = extended_joint_signature(ext_spec, a, b, contacts_enabled);
            if state.joints.get(&k).is_some_and(|m| m.signature == signature) {
                continue;
            }
            let same_structure = state.joints.get(&k).is_some_and(|m| {
                m.structure_len == structure_len
                    && m.signature.len() >= structure_len
                    && signature.len() >= structure_len
                    && m.signature[..structure_len] == signature[..structure_len]
            });
            if same_structure
                && let Some(id) = state.joints.get(&k).map(|m| m.id)
                && write_extended_motor_tune(&mut state.world, id, ext_spec).is_ok()
            {
                if let Some(mirror) = state.joints.get_mut(&k) {
                    mirror.signature = signature;
                    mirror.structure_len = structure_len;
                }
                continue;
            }
            if let Some(old) = state.joints.remove(&k) {
                destroy_joint_for_rebuild(state, k, &old);
            }
            let carried_rope = state
                .carried_ropes
                .remove(&k)
                .filter(|c| signature.get(EXTENDED_SIGNATURE_HEAD..structure_len) == Some(&c.structure[..]))
                .map(|c| c.length);
            let rope_length = carried_rope.or_else(|| pulley_rope_length(&state.world, ext_spec, a, b));
            match create_extended_joint(&mut state.world, ext_spec, a, b, contacts_enabled, carried_rope) {
                Some(id) => {
                    state.joints.insert(
                        k,
                        JointMirror {
                            id,
                            signature,
                            structure_len,
                            rope_length,
                        },
                    );
                }
                None => gaps.push("joint-def"),
            }
            continue;
        }
        if !data.is_enabled() {
            continue;
        }
        live.insert(k);
        let (signature, structure_len) = joint_signature(&data, a, b);
        if state.joints.get(&k).is_some_and(|m| m.signature == signature) {
            continue;
        }
        let same_structure = state.joints.get(&k).is_some_and(|m| {
            m.structure_len == structure_len
                && m.signature.len() >= structure_len
                && signature.len() >= structure_len
                && m.signature[..structure_len] == signature[..structure_len]
        });
        if same_structure
            && let Some(id) = state.joints.get(&k).map(|m| m.id)
            && physics
                .impulse_joints
                .get(rapier3d::dynamics::ImpulseJointHandle::from_raw_parts(k.0, k.1))
                .is_some_and(|j| write_motor_tune(&mut state.world, id, j).is_ok())
        {
            if let Some(mirror) = state.joints.get_mut(&k) {
                mirror.signature = signature;
                mirror.structure_len = structure_len;
            }
            if data.motor_axes.bits() & data.locked_axes.bits() != 0 {
                gaps.push("joint-friction");
            }
            continue;
        }
        if let Some(old) = state.joints.remove(&k) {
            let _ = state.world.destroy_joint(old.id);
        }
        match create_joint(&mut state.world, &data, a, b) {
            Some(id) => {
                state.joints.insert(
                    k,
                    JointMirror {
                        id,
                        signature,
                        structure_len,
                        rope_length: None,
                    },
                );
            }
            None => gaps.push("joint-def"),
        }
        if data.motor_axes.bits() & data.locked_axes.bits() != 0 {
            gaps.push("joint-friction");
        }
    }
    let gone: Vec<(u32, u32)> = state
        .joints
        .keys()
        .filter(|k| !live.contains(k))
        .copied()
        .collect();
    for k in gone {
        if let Some(old) = state.joints.remove(&k) {
            let _ = state.world.destroy_joint(old.id);
        }
    }
    // A joint whose body has no mirror yet is still waiting for its rebuild.
    state.carried_ropes.retain(|k, _| {
        physics
            .impulse_joints
            .contains(rapier3d::dynamics::ImpulseJointHandle::from_raw_parts(k.0, k.1))
    });
    for g in gaps {
        state.gap(g);
    }
}

/// Installs the facade's contact filter and pre-solve hooks into the core world, wrapping each to
/// translate the core body ids back to the facade's rapier body handles. Rebuilt each step so the
/// core-id → handle map stays current as bodies come and go.
fn install_hooks(physics: &PhysicsWorld, state: &mut V2State) {
    let _span = tracing::trace_span!("phys_v2.install_hooks").entered();
    let report_on = !physics.report_only.is_empty();
    if physics.contact_filter.is_none() && physics.contact_pre_solve.is_none() && !report_on {
        state
            .world
            .set_custom_filter(None::<fn(CoreBodyId, CoreBodyId) -> bool>);
        state.world.set_pre_solve(
            None::<fn(CoreBodyId, CoreBodyId, regia_phys_core::Vec3, regia_phys_core::Vec3) -> bool>,
        );
        refresh_report_only_bodies(physics, state, BTreeSet::new());
        return;
    }
    // The hook closures share the same body-handle lookup for this step.
    let reverse = std::sync::Arc::new(
        body_entries(&state.bodies)
            .map(|((index, generation), mirror)| {
                (mirror.id, RigidBodyHandle::from_raw_parts(index, generation))
            })
            .collect::<BTreeMap<CoreBodyId, RigidBodyHandle>>(),
    );
    let report = report_on.then(|| std::sync::Arc::new(report_only_core(physics, state)));
    if physics.contact_filter.is_none() && report.is_none() {
        state
            .world
            .set_custom_filter(None::<fn(CoreBodyId, CoreBodyId) -> bool>);
    } else {
        let filter = physics.contact_filter.clone();
        let reverse = std::sync::Arc::clone(&reverse);
        let blocked = report.clone();
        state
            .world
            .set_custom_filter(Some(move |a: CoreBodyId, b: CoreBodyId| {
                if blocked.as_ref().is_some_and(|r| r.blocks(a, b)) {
                    return false;
                }
                match (&filter, reverse.get(&a), reverse.get(&b)) {
                    (Some(filter), Some(ha), Some(hb)) => filter(*ha, *hb),
                    _ => true,
                }
            }));
    }
    let covered = report.as_ref().map_or_else(BTreeSet::new, |r| r.covered());
    refresh_report_only_bodies(physics, state, covered);
    match &physics.contact_pre_solve {
        Some(pre_solve) => {
            let pre_solve = pre_solve.clone();
            let reverse = std::sync::Arc::clone(&reverse);
            state.world.set_pre_solve(Some(
                move |a: CoreBodyId,
                      b: CoreBodyId,
                      point: regia_phys_core::Vec3,
                      normal: regia_phys_core::Vec3| {
                    match (reverse.get(&a), reverse.get(&b)) {
                        (Some(ha), Some(hb)) => pre_solve(*ha, *hb, to_glam(point), to_glam(normal)),
                        _ => true,
                    }
                },
            ));
        }
        None => state.world.set_pre_solve(
            None::<fn(CoreBodyId, CoreBodyId, regia_phys_core::Vec3, regia_phys_core::Vec3) -> bool>,
        ),
    }
}

/// Whether core shapes need custom pair filtering: a host contact filter or report-only rules.
fn wants_custom_filter(physics: &PhysicsWorld) -> bool {
    physics.contact_filter.is_some() || !physics.report_only.is_empty()
}

/// The report-only rules in core body ids: bodies with a collider in a report-only group, and
/// listed collider pairs as body pairs (the core filter is per body pair).
struct ReportOnlyCore {
    bodies: BTreeSet<CoreBodyId>,
    pairs: BTreeSet<(CoreBodyId, CoreBodyId)>,
}

impl ReportOnlyCore {
    /// Every body the rules name, through a group or a pair.
    fn covered(&self) -> BTreeSet<CoreBodyId> {
        self.bodies
            .iter()
            .copied()
            .chain(self.pairs.iter().flat_map(|&(a, b)| [a, b]))
            .collect()
    }

    fn blocks(&self, a: CoreBodyId, b: CoreBodyId) -> bool {
        self.bodies.contains(&a) || self.bodies.contains(&b) || self.pairs.contains(&(a.min(b), a.max(b)))
    }
}

/// On a report-only rule change, drops the contacts of every body the old or the new rules cover.
///
/// The core filter only runs when a pair is created, and the broad phase only creates pairs for
/// moved proxies, so pairs that already exist (newly covered) or were blocked (no longer covered)
/// would otherwise keep their old state. Disabling and re-enabling a body destroys its contacts
/// and re-inserts its proxy; its velocities are restored so its motion is unchanged.
fn refresh_report_only_bodies(physics: &PhysicsWorld, state: &mut V2State, covered: BTreeSet<CoreBodyId>) {
    if state.last_report_only_generation == physics.report_only_generation {
        return;
    }
    state.last_report_only_generation = physics.report_only_generation;
    let previous = std::mem::replace(&mut state.last_report_only_bodies, covered);
    let touched: BTreeSet<CoreBodyId> = previous.union(&state.last_report_only_bodies).copied().collect();
    // A body destroyed since the last rule change has no contacts left to drop.
    for id in touched {
        if !state.world.is_alive(id) {
            continue;
        }
        let linear = state.world.linear_velocity(id);
        let angular = state.world.angular_velocity(id);
        if state.world.disable_body(id) {
            state.world.enable_body(id);
            state.world.set_linear_velocity(id, linear);
            state.world.set_angular_velocity(id, angular);
        }
    }
}

/// Resolves the report-only rules against [`OwnStore`]. Runs after the drain and the orphan sync, so
/// the store already holds every raw collider edit of this step.
fn report_only_core(physics: &PhysicsWorld, state: &V2State) -> ReportOnlyCore {
    let rules = &physics.report_only;
    let core_id = |handle: ColliderHandle| -> Option<CoreBodyId> {
        match state.store.collider(handle)?.parent {
            Some(parent) => body_get(&state.bodies, key(parent)).map(|m| m.id),
            None => orphan_get(&state.orphans, ckey(handle)).map(|m| m.id),
        }
    };
    let mut bodies = BTreeSet::new();
    if rules.groups != 0 {
        for (handle, co) in state.store.colliders_iter() {
            if co.collision_groups.memberships.bits() & rules.groups != 0
                && let Some(id) = core_id(handle)
            {
                bodies.insert(id);
            }
        }
    }
    let pairs = rules
        .pairs()
        .filter_map(|(a, b)| {
            let (ia, ib) = (core_id(a.to_handle())?, core_id(b.to_handle())?);
            (ia != ib).then_some((ia.min(ib), ia.max(ib)))
        })
        .collect();
    ReportOnlyCore { bodies, pairs }
}

/// A core vector as the facade's glam [`Vec3`](regia_core::math::Vec3).
fn to_glam(v: regia_phys_core::Vec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

/// Mirrors the rapier multibody (articulated) joints into core joints, the same reduced-coordinate
/// descriptions as the impulse joints (a multibody link's `GenericJoint`), so an articulated chain
/// is really constrained by the core solver instead of left free.
fn sync_multibody_joints(physics: &mut PhysicsWorld, state: &mut V2State) {
    if physics.multibody_joints.iter().next().is_none() && state.multibody_joints.is_empty() {
        return;
    }
    let mut live = BTreeSet::new();
    let mut gaps = Vec::new();
    let links: Vec<(
        (u32, u32),
        RigidBodyHandle,
        RigidBodyHandle,
        rapier3d::dynamics::GenericJoint,
    )> = physics
        .multibody_joints
        .iter()
        .filter_map(|(handle, _link_id, multibody, link)| {
            let parent_id = link.parent_id()?;
            let parent = multibody.link(parent_id)?;
            Some((
                handle.into_raw_parts(),
                parent.rigid_body_handle(),
                link.rigid_body_handle(),
                link.joint().data,
            ))
        })
        .collect();
    for (k, parent_handle, child_handle, data) in links {
        let (Some(a), Some(b)) = (
            ensure_joint_body(physics, state, parent_handle, &mut gaps),
            ensure_joint_body(physics, state, child_handle, &mut gaps),
        ) else {
            continue;
        };
        if !data.is_enabled() {
            continue;
        }
        live.insert(k);
        let (signature, structure_len) = joint_signature(&data, a, b);
        if state
            .multibody_joints
            .get(&k)
            .is_some_and(|m| m.signature == signature)
        {
            continue;
        }
        if let Some(old) = state.multibody_joints.remove(&k) {
            let _ = state.world.destroy_joint(old.id);
        }
        match create_joint(&mut state.world, &data, a, b) {
            Some(id) => {
                state.multibody_joints.insert(
                    k,
                    JointMirror {
                        id,
                        signature,
                        structure_len,
                        rope_length: None,
                    },
                );
            }
            None => gaps.push("joint-def"),
        }
        if data.motor_axes.bits() & data.locked_axes.bits() != 0 {
            gaps.push("joint-friction");
        }
    }
    let gone: Vec<(u32, u32)> = state
        .multibody_joints
        .keys()
        .filter(|k| !live.contains(k))
        .copied()
        .collect();
    for k in gone {
        if let Some(old) = state.multibody_joints.remove(&k) {
            let _ = state.world.destroy_joint(old.id);
        }
    }
    for g in gaps {
        state.gap(g);
    }
}

// ---------------------------------------------------------------------------
// Lazy compatibility materialization (on-demand only; never called during a normal step)
// ---------------------------------------------------------------------------

/// Materializes committed core body poses, velocities, sleep flags and pending overlays into the
/// lazy rapier compatibility body store when a raw caller accesses `PhysicsWorld::bodies`.
/// Bodies already recorded in `pending_changes` carry unflushed raw compatibility mutations in
/// `store` (for example a raw `apply_impulse` followed by a facade collider edit before the step)
/// and must not be overwritten with pre-edit core state before the raw barrier drains.
pub(crate) fn materialize_bodies(
    state: &V2State,
    store: &mut CompatBodyStore,
    pending_changes: &crate::tracked_sets::ChangeLog,
) {
    replay_topo_into_bodies(
        &state.store,
        &mut store.set,
        &mut store.shadow_colliders,
        &mut store.topo_cursor,
    );
    {
        let CompatBodyStore {
            set,
            shadow_colliders,
            meta_epoch,
            dirty,
            ..
        } = store;
        sync_meta_into_compat_bodies(&state.store, set, shadow_colliders, meta_epoch, |index| {
            dirty.contains(index) || pending_changes.contains(index)
        });
    }

    for ((index, generation), mirror) in body_entries(&state.bodies) {
        if pending_changes.contains(index) || store.dirty.contains(index) {
            continue;
        }
        let handle = RigidBodyHandle::from_raw_parts(index, generation);
        let Some(rb) = store.set.get_mut(handle) else {
            continue;
        };
        let id = mirror.id;
        if !state.world.is_alive(id) {
            continue;
        }
        let ov = state.pending_overlays.get(&(index, generation));
        let mut pose = Pose::from_parts(rv(state.world.position(id)), rq(state.world.rotation(id)));
        let mut kinematic_next = pose;
        let mut linear = rv(state.world.linear_velocity(id));
        let mut angular = rv(state.world.angular_velocity(id));
        let mut awake = state.world.is_awake(id);
        if let Some(ov) = ov {
            if let Some((t, r)) = ov.pose {
                pose = to_rapier_pose(t, r);
                kinematic_next = pose;
            }
            if let Some(v) = ov.linear {
                linear = to_rapier_vec3(v);
            }
            if let Some(w) = ov.angular {
                angular = to_rapier_vec3(w);
            }
            if let Some((t, r)) = ov.kinematic_target {
                kinematic_next = to_rapier_pose(t, r);
            }
            if ov.wake {
                awake = true;
            }
        }
        if state.pending_wake_all_dynamic && rb.is_dynamic() {
            awake = true;
        }
        if rb.is_dynamic() {
            let local = &rb.mass_properties().local_mprops;
            let mass_stale = (local.inv_mass == 0.0 && mirror.inv_mass > 0.0)
                || (local.inv_mass - mirror.inv_mass).abs() > 1.0e-6 * mirror.inv_mass.max(1.0)
                || (from_rapier_vec3(local.local_com) - mirror.local_com).length_squared() > 1.0e-10
                || (from_rapier_vec3(local.inv_principal_inertia) - mirror.inv_principal_inertia)
                    .length_squared()
                    > 1.0e-10;
            if mass_stale {
                rb.recompute_mass_properties_from_colliders(&store.shadow_colliders);
            }
        }
        if rb.is_dynamic() || rb.is_kinematic() {
            rb.set_position(pose, false);
            if rb.is_kinematic() {
                rb.set_next_kinematic_position(kinematic_next);
            }
            if rb.body_type() == RigidBodyType::KinematicPositionBased {
                rb.set_body_type(RigidBodyType::KinematicVelocityBased, false);
                rb.set_linvel(linear, false);
                rb.set_angvel(angular, false);
                rb.set_body_type(RigidBodyType::KinematicPositionBased, false);
            } else {
                rb.set_linvel(linear, false);
                rb.set_angvel(angular, false);
            }
            if awake && rb.is_sleeping() {
                rb.wake_up(false);
            } else if !awake && !rb.is_sleeping() {
                rb.sleep();
            }
        } else if let Some((t, r)) = ov.and_then(|o| o.pose) {
            rb.set_position(to_rapier_pose(t, r), false);
        }
        if rb.is_dynamic() {
            // No stored force means none: the view may still hold one from an earlier refresh.
            let (f, t) = ov
                .and_then(|o| o.force)
                .or_else(|| state.persistent_forces.get(&(index, generation)).copied())
                .unwrap_or((Vec3::ZERO, Vec3::ZERO));
            rb.reset_forces(false);
            rb.reset_torques(false);
            rb.add_force(to_rapier_vec3(f), false);
            rb.add_torque(to_rapier_vec3(t), false);
        }
        let written = Written::of(rb);
        store.set_written(handle, written);
    }

    // A body without a core body (staged, disabled, or fixed with nothing solid) is its record: copy
    // the record's motion, apply the pending facade overlays and initialize `written`.
    for (handle, rec) in state.store.bodies_iter() {
        let k = key(handle);
        if body_get(&state.bodies, k).is_some() || store.dirty.contains(k.0) {
            continue;
        }
        let mut needs_written = store.written_of(handle).is_none() || state.pending_overlays.contains_key(&k);
        let written = {
            let Some(rb) = store.set.get_mut(handle) else {
                continue;
            };
            if !pending_changes.contains(k.0) {
                needs_written |= rec.sync_motion_to_rapier(rb);
            }
            if let Some(ov) = state.pending_overlays.get(&k) {
                if let Some((t, r)) = ov.pose {
                    let p = to_rapier_pose(t, r);
                    rb.set_position(p, false);
                    if rb.is_kinematic() {
                        rb.set_next_kinematic_position(p);
                    }
                }
                if let Some((t, r)) = ov.kinematic_target
                    && rb.is_kinematic()
                {
                    rb.set_next_kinematic_position(to_rapier_pose(t, r));
                }
                if let Some(v) = ov.linear {
                    rb.set_linvel(to_rapier_vec3(v), false);
                }
                if let Some(w) = ov.angular {
                    rb.set_angvel(to_rapier_vec3(w), false);
                }
                if let Some((f, t)) = ov.force
                    && rb.is_dynamic()
                {
                    rb.reset_forces(false);
                    rb.reset_torques(false);
                    rb.add_force(to_rapier_vec3(f), false);
                    rb.add_torque(to_rapier_vec3(t), false);
                }
                if ov.wake && rb.is_sleeping() {
                    rb.wake_up(false);
                }
            }
            needs_written.then(|| Written::of(rb))
        };
        if let Some(written) = written {
            store.set_written(handle, written);
        }
    }
}

/// Materializes attached collider world poses from authoritative core body poses when a raw caller
/// accesses `PhysicsWorld::colliders` or `PhysicsWorld::broad_phase`.
pub(crate) fn materialize_colliders(
    state: &V2State,
    store: &mut CompatColliderStore,
    removed_for_bp: &mut impl Extend<ColliderHandle>,
) {
    replay_topo_into_colliders(
        &state.store,
        &mut store.set,
        &mut store.shadow_bodies,
        &mut store.topo_cursor,
    );
    {
        let CompatColliderStore {
            set,
            meta_epoch,
            dirty_parented,
            dirty_orphans,
            ..
        } = store;
        sync_meta_into_compat_colliders(&state.store, set, meta_epoch, |ch, parent| match parent {
            Some(p) => dirty_parented.contains(p.into_raw_parts().0),
            None => dirty_orphans.contains(ch.into_raw_parts().0),
        });
    }
    removed_for_bp.extend(store.set.take_removed());
    for (_, co) in store.set.iter_mut() {
        let Some(parent) = co.parent() else {
            continue;
        };
        if store.dirty_parented.contains(parent.into_raw_parts().0) {
            continue;
        }
        let Some(parent_pose) = state.authoritative_body_pose(parent).or_else(|| {
            state
                .store
                .body(parent)
                .map(|b| to_rapier_pose(b.translation, b.rotation))
        }) else {
            continue;
        };
        let local = co.position_wrt_parent().copied().unwrap_or(Pose::IDENTITY);
        let world = pose_compose(&parent_pose, &local);
        if world != *co.position() {
            co.set_position(world);
        }
    }
    // Keep Rapier's `modified_colliders` intact when `phys_v2` has not stepped this world (raw
    // `PhysicsPipeline::step` worlds need newly replayed colliders to enter `broad_phase`).
    if !state.bodies.is_empty() || !state.orphans.is_empty() {
        drop(store.set.take_modified());
    }
}

/// Materializes the compatibility island view (`active_bodies`, `num_active_bodies`,
/// `persistent_island_of`) from authoritative core state in deterministic handle order.
pub(crate) fn materialize_islands(state: &V2State) -> CompatIslandView {
    let mut active = Vec::new();
    let mut islands = std::collections::HashMap::new();
    for ((index, generation), mirror) in body_entries(&state.bodies) {
        let id = mirror.id;
        if !state.world.is_alive(id) {
            continue;
        }
        let body_type = state.world.body_type(id);
        if body_type == BodyType::Static {
            continue;
        }
        let handle = RigidBodyHandle::from_raw_parts(index, generation);
        let awake = state.world.is_awake(id)
            || state
                .pending_overlays
                .get(&(index, generation))
                .is_some_and(|o| o.wake)
            || (state.pending_wake_all_dynamic && body_type == BodyType::Dynamic);
        if awake {
            active.push(handle);
        }
        if let Some(island_id) = state.world.body_island_id(id) {
            islands.insert(handle, island_id);
        }
    }
    CompatIslandView { active, islands }
}

// ---------------------------------------------------------------------------
// Direct core facade reads (sleep transitions, stats, state digest)
// ---------------------------------------------------------------------------

/// Compares dynamic bodies' committed core sleep state with `physics.asleep_bodies` and buffers
/// sleep/wake transitions in deterministic handle order without materializing compat sets.
///
/// In steady state (no spawns, removals, rebuilds, restores, or pending overlays), consumes only
/// `regia_phys_core::World::sleep_events()` in O(changed sleepers) time.
pub(crate) fn push_sleep_transitions(physics: &mut PhysicsWorld) {
    let _span = tracing::debug_span!("phys_v2.push_sleep_transitions").entered();
    let step = physics.step_count;
    let v2 = physics.backend.v2.clone();
    let mut state = v2.write();
    let PhysicsWorld {
        bodies,
        body_entities,
        asleep_bodies,
        event_buffer,
        ..
    } = physics;
    let fast_path = !state.sleep_full_rescan_needed
        && state.pending_overlays.is_empty()
        && !state.pending_wake_all_dynamic
        && !bodies.has_pending_changes();

    if fast_path {
        let events = state.world.sleep_events();
        if events.slept.is_empty() && events.woke.is_empty() {
            return;
        }
        let mut changed: Vec<((u32, u32), bool)> = Vec::with_capacity(events.slept.len() + events.woke.len());
        for ev in events.slept.iter().chain(events.woke.iter()) {
            let Some(k) = state.core_to_body.get(ev.body_id.index()).copied().flatten() else {
                continue;
            };
            if !state.world.is_alive(ev.body_id) || state.world.body_type(ev.body_id) != BodyType::Dynamic {
                continue;
            }
            changed.push((k, !state.world.is_awake(ev.body_id)));
        }
        changed.sort_unstable_by_key(|&(k, _)| k);
        changed.dedup_by_key(|(k, _)| *k);
        for (k, asleep) in changed {
            let handle = RigidBodyHandle::from_raw_parts(k.0, k.1);
            if asleep == asleep_bodies.contains(&handle) {
                continue;
            }
            if asleep {
                asleep_bodies.insert(handle);
            } else {
                asleep_bodies.remove(&handle);
            }
            if let Some(&entity) = body_entities.get(&handle) {
                event_buffer.push(RawEvent::Sleep {
                    entity,
                    step,
                    slept: asleep,
                });
            }
        }
        return;
    }

    for (handle, rec) in state.store.bodies_iter() {
        let k = key(handle);
        let asleep = if let Some(mirror) = body_get(&state.bodies, k)
            && state.world.is_alive(mirror.id)
        {
            let is_dyn = state.world.body_type(mirror.id) == BodyType::Dynamic;
            let awake = state.world.is_awake(mirror.id)
                || state.pending_overlays.get(&k).is_some_and(|o| o.wake)
                || (state.pending_wake_all_dynamic && is_dyn);
            is_dyn && !awake
        } else {
            rec.body_type.is_dynamic()
                && rec.sleeping
                && !state.pending_overlays.get(&k).is_some_and(|o| o.wake)
                && !state.pending_wake_all_dynamic
        };
        if asleep == asleep_bodies.contains(&handle) {
            continue;
        }
        if asleep {
            asleep_bodies.insert(handle);
        } else {
            asleep_bodies.remove(&handle);
        }
        if let Some(&entity) = body_entities.get(&handle) {
            event_buffer.push(RawEvent::Sleep {
                entity,
                step,
                slept: asleep,
            });
        }
    }
    if !bodies.has_pending_changes() && state.pending_overlays.is_empty() && !state.pending_wake_all_dynamic {
        state.sleep_full_rescan_needed = false;
    }
}

/// Authoritative world statistics read directly from [`OwnStore`] and core state without
/// materializing compat sets or allocating a contact pair list.
pub(crate) fn stats(physics: &PhysicsWorld) -> PhysicsStats {
    let state = physics.backend.v2.read();
    let mut out = PhysicsStats {
        query_only_shapes: physics.query_only.len(),
        complex_query_shapes: physics.twin_of.len(),
        joints: physics.impulse_joints.len(),
        steps: physics.step_count,
        last_step_ms: physics.last_step_secs * 1000.0,
        step_times: physics.last_step_times,
        non_finite_inputs: physics.non_finite_inputs,
        events_last_frame: physics.event_log.events_last_frame(),
        articulations: state.world.articulation_count(),
        articulation_links: state.world.articulation_link_count(),
        articulation_rows: state.world.articulation_dof_count(),
        ..PhysicsStats::default()
    };
    out.bodies = state.store.bodies.len();
    for (handle, rec) in state.store.bodies_iter() {
        let k = key(handle);
        let raw_override = if physics.bodies.has_pending_change_for(handle) {
            physics
                .bodies
                .with_existing_compat(|compat| {
                    compat.set.get(handle).map(|rb| {
                        (
                            rb.is_dynamic(),
                            rb.is_kinematic(),
                            rb.is_sleeping(),
                            rb.is_ccd_enabled(),
                        )
                    })
                })
                .flatten()
        } else {
            None
        };
        if let Some((is_dyn, is_kin, is_sleeping, is_ccd)) = raw_override {
            if is_dyn {
                out.dynamic += 1;
                let awake = !is_sleeping
                    || state.pending_overlays.get(&k).is_some_and(|o| o.wake)
                    || state.pending_wake_all_dynamic;
                if awake {
                    out.awake_dynamic += 1;
                } else {
                    out.sleeping_dynamic += 1;
                }
                if is_ccd {
                    out.ccd_bodies += 1;
                }
            } else if is_kin {
                out.kinematic += 1;
            } else {
                out.fixed += 1;
            }
        } else if let Some(mirror) = body_get(&state.bodies, k)
            && state.world.is_alive(mirror.id)
        {
            match state.world.body_type(mirror.id) {
                BodyType::Dynamic => {
                    out.dynamic += 1;
                    let awake = state.world.is_awake(mirror.id)
                        || state.pending_overlays.get(&k).is_some_and(|o| o.wake)
                        || state.pending_wake_all_dynamic;
                    if awake {
                        out.awake_dynamic += 1;
                    } else {
                        out.sleeping_dynamic += 1;
                    }
                    if mirror.is_ccd {
                        out.ccd_bodies += 1;
                    }
                }
                BodyType::Kinematic => out.kinematic += 1,
                BodyType::Static => out.fixed += 1,
            }
        } else if rec.body_type.is_dynamic() {
            out.dynamic += 1;
            let awake = !rec.sleeping
                || state.pending_overlays.get(&k).is_some_and(|o| o.wake)
                || state.pending_wake_all_dynamic;
            if awake {
                out.awake_dynamic += 1;
            } else {
                out.sleeping_dynamic += 1;
            }
            if rec.ccd_enabled {
                out.ccd_bodies += 1;
            }
        } else if rec.body_type.is_kinematic() {
            out.kinematic += 1;
        } else {
            out.fixed += 1;
        }
    }
    out.colliders = state
        .store
        .colliders
        .len()
        .saturating_sub(physics.query_twins.len());
    out.sensors = state
        .store
        .colliders_iter()
        .filter(|(h, c)| {
            c.sensor && !physics.query_twins.contains_key(h) && !physics.query_only.contains_key(h)
        })
        .count();
    // Count active touching solid contact pairs without allocating PairView/manifolds.
    let by_core = mirrors_by_id(&state);
    let mut pairs = 0usize;
    for contact in state.world.touching_pairs() {
        let a = by_core
            .get(contact.body_a.index())
            .copied()
            .flatten()
            .and_then(|m| m.collider(contact.child_a));
        let b = by_core
            .get(contact.body_b.index())
            .copied()
            .flatten()
            .and_then(|m| m.collider(contact.child_b));
        if let (Some(a), Some(b)) = (a, b)
            && a != b
        {
            pairs += 1;
        }
    }
    out.contact_pairs = pairs;
    out
}

/// Bit-exact FNV-1a 64-bit simulation digest read directly from [`OwnStore`] + committed core
/// state + pending overlays, in handle order, without materializing compat sets.
pub(crate) fn state_digest(physics: &PhysicsWorld) -> u64 {
    let state = physics.backend.v2.read();
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut write_u32 = |value: u32| {
        for byte in value.to_le_bytes() {
            h ^= u64::from(byte);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for (handle, rec) in state.store.bodies_iter() {
        let k = key(handle);
        write_u32(k.0);
        write_u32(k.1);
        let raw_override = if physics.bodies.has_pending_change_for(handle) {
            physics
                .bodies
                .with_existing_compat(|compat| {
                    let rb = compat.set.get(handle)?;
                    if !compat.written_differs(handle, rb) {
                        return None;
                    }
                    Some((
                        *rb.position(),
                        rb.linvel(),
                        rb.angvel(),
                        rb.is_sleeping(),
                        rb.is_dynamic(),
                    ))
                })
                .flatten()
        } else {
            None
        };
        let (pose, lin, ang, sleeping) = if let Some((rp, rl, ra, rsleep, rdyn)) = raw_override {
            let ov = state.pending_overlays.get(&k);
            let pose = ov.and_then(|o| o.pose).map_or(rp, |(t, r)| to_rapier_pose(t, r));
            let lin = ov.and_then(|o| o.linear).map_or(rl, to_rapier_vec3);
            let ang = ov.and_then(|o| o.angular).map_or(ra, to_rapier_vec3);
            let sleeping = if ov.is_some_and(|o| o.wake) || (state.pending_wake_all_dynamic && rdyn) {
                false
            } else {
                rsleep
            };
            (pose, lin, ang, sleeping)
        } else if let Some(mirror) = body_get(&state.bodies, k)
            && state.world.is_alive(mirror.id)
            && (rec.body_type.is_dynamic() || rec.body_type.is_kinematic())
        {
            let id = mirror.id;
            let ov = state.pending_overlays.get(&k);
            let pose = if let Some((t, r)) = ov.and_then(|o| o.pose) {
                to_rapier_pose(t, r)
            } else {
                Pose::from_parts(rv(state.world.position(id)), rq(state.world.rotation(id)))
            };
            let lin = ov
                .and_then(|o| o.linear)
                .map(to_rapier_vec3)
                .unwrap_or_else(|| rv(state.world.linear_velocity(id)));
            let ang = ov
                .and_then(|o| o.angular)
                .map(to_rapier_vec3)
                .unwrap_or_else(|| rv(state.world.angular_velocity(id)));
            let awake = state.world.is_awake(id)
                || ov.is_some_and(|o| o.wake)
                || (state.pending_wake_all_dynamic && rec.body_type.is_dynamic());
            (pose, lin, ang, !awake)
        } else {
            let ov = state.pending_overlays.get(&k);
            let pose = ov.and_then(|o| o.pose).map_or_else(
                || to_rapier_pose(rec.translation, rec.rotation),
                |(t, r)| to_rapier_pose(t, r),
            );
            let lin = to_rapier_vec3(ov.and_then(|o| o.linear).unwrap_or(rec.linear_velocity));
            let ang = to_rapier_vec3(ov.and_then(|o| o.angular).unwrap_or(rec.angular_velocity));
            let sleeping = if ov.is_some_and(|o| o.wake)
                || (state.pending_wake_all_dynamic && rec.body_type.is_dynamic())
            {
                false
            } else {
                rec.sleeping
            };
            (pose, lin, ang, sleeping)
        };
        let t = pose.translation;
        let r = pose.rotation;
        for value in [
            t.x, t.y, t.z, r.x, r.y, r.z, r.w, lin.x, lin.y, lin.z, ang.x, ang.y, ang.z,
        ] {
            write_u32(value.to_bits());
        }
        write_u32(u32::from(sleeping));
    }
    h
}

/// Whether `handle` carries `flag` in [`OwnStore`].
fn has_in_own(store: &OwnStore, handle: ColliderHandle, flag: ActiveEvents) -> bool {
    store
        .collider(handle)
        .is_some_and(|co| co.active_events.contains(flag))
}

/// How a core body maps back to its facade collider(s).
#[derive(Clone, Copy)]
enum CoreColliderSource<'a> {
    Body(&'a BodyMirror),
    Orphan(ColliderHandle),
}

impl CoreColliderSource<'_> {
    fn collider(self, index: i32) -> Option<ColliderHandle> {
        match self {
            Self::Body(mirror) => mirror.children.get(index.max(0) as usize).copied(),
            Self::Orphan(handle) => Some(handle),
        }
    }
}

/// Maps each live core body (parented body or parentless static collider) to its facade collider
/// source by `BodyId::index`.
///
/// `BodyId` is the slot index and has no generation, which is the same key the per-step
/// `BTreeMap` used. One `Vec` replaces that map. A slot with no live mirror is `None`. A slot
/// that `sync_bodies` / `sync_orphans` freed and reused earlier in this step holds the new
/// occupant's mirror: `World::destroy_body` drops the previous occupant's contacts before the
/// slot can be reused, and the callers read contacts only after `World::step`, so a contact's
/// `BodyId` names the body that stepped in that slot.
fn mirrors_by_id(state: &V2State) -> Vec<Option<CoreColliderSource<'_>>> {
    let max_body = body_entries(&state.bodies)
        .map(|(_, m)| m.id.index())
        .max()
        .unwrap_or(0);
    let max_orphan = orphan_entries(&state.orphans)
        .map(|(_, m)| m.id.index())
        .max()
        .unwrap_or(0);
    let max = max_body.max(max_orphan);
    let mut by_id = vec![None; max + 1];
    for (_, mirror) in body_entries(&state.bodies) {
        by_id[mirror.id.index()] = Some(CoreColliderSource::Body(mirror));
    }
    for (k, mirror) in orphan_entries(&state.orphans) {
        by_id[mirror.id.index()] = Some(CoreColliderSource::Orphan(collider_from_key(k)));
    }
    by_id
}

/// Turns the step's touching pairs, sensor overlaps and joint reactions into the facade's
/// events and joint loads. Skips the contact/sensor work in O(1) when nothing subscribes.
fn emit_events(physics: &mut PhysicsWorld, state: &mut V2State, dt: f32) {
    let need_collision = !state.collision_event_colliders.is_empty() || !state.touching.is_empty();
    let need_force = !state.force_event_colliders.is_empty();
    let need_sensors = (!state.active_sensors.is_empty() && !state.collision_event_colliders.is_empty())
        || !state.sensing.is_empty();
    let need_joints = !state.joints.is_empty() || !state.joint_loads.is_empty();

    if !need_collision && !need_force && !need_sensors && !need_joints {
        return;
    }

    if need_collision || need_force {
        // Populate reusable core-index -> facade-body-index lookup table.
        let mut by_core = std::mem::take(&mut state.by_core_scratch);
        by_core.clear();
        let max_core = body_entries(&state.bodies)
            .map(|(_, m)| m.id.index())
            .chain(orphan_entries(&state.orphans).map(|(_, m)| m.id.index()))
            .max()
            .unwrap_or(0);
        if by_core.len() <= max_core {
            by_core.resize(max_core + 1, None);
        }
        for ((index, _), mirror) in body_entries(&state.bodies) {
            by_core[mirror.id.index()] = Some(index);
        }
        for ((index, _), mirror) in orphan_entries(&state.orphans) {
            by_core[mirror.id.index()] = Some(ORPHAN_SLOT | index);
        }
        let child = |bodies: &[Option<BodyMirror>],
                     orphans: &[Option<OrphanMirror>],
                     body: CoreBodyId,
                     idx: i32|
         -> Option<ColliderHandle> {
            let slot = (*by_core.get(body.index())?)?;
            if slot & ORPHAN_SLOT != 0 {
                let index = slot & !ORPHAN_SLOT;
                let generation = orphans.get(index as usize)?.as_ref()?.generation;
                return Some(ColliderHandle::from_raw_parts(index, generation));
            }
            let body_idx = slot as usize;
            bodies
                .get(body_idx)?
                .as_ref()?
                .children
                .get(idx.max(0) as usize)
                .copied()
        };

        let mut closing: BTreeMap<PairKey, f32> = BTreeMap::new();
        if need_collision {
            let mut cursor = 0;
            while let Some((next, slot)) = state.world.touching_slot(cursor) {
                cursor = next;
                let Some(contact) = state.world.touching_contact(slot) else {
                    continue;
                };
                let (Some(a), Some(b)) = (
                    child(&state.bodies, &state.orphans, contact.body_a, contact.child_a),
                    child(&state.bodies, &state.orphans, contact.body_b, contact.child_b),
                ) else {
                    continue;
                };
                if !state.collision_event_colliders.contains(&ckey(a))
                    && !state.collision_event_colliders.contains(&ckey(b))
                {
                    continue;
                }
                let mut speed = 0.0f32;
                for manifold in contact.manifolds {
                    for point in manifold.points() {
                        speed = speed.max(-point.normal_velocity);
                    }
                }
                let entry = closing.entry(pair(a, b)).or_insert(0.0);
                *entry = entry.max(speed);
            }
        }

        let mut touching = BTreeSet::new();
        let mut forces: Vec<(ColliderHandle, ColliderHandle, f32)> = Vec::new();
        let mut force_slots: BTreeMap<PairKey, usize> = BTreeMap::new();
        for contact in state.world.touching_pairs() {
            let (Some(a), Some(b)) = (
                child(&state.bodies, &state.orphans, contact.body_a, contact.child_a),
                child(&state.bodies, &state.orphans, contact.body_b, contact.child_b),
            ) else {
                continue;
            };
            if a == b {
                continue;
            }
            if need_collision
                && (state.collision_event_colliders.contains(&ckey(a))
                    || state.collision_event_colliders.contains(&ckey(b)))
            {
                touching.insert(pair(a, b));
            }
            if need_force
                && (state.force_event_colliders.contains(&ckey(a))
                    || state.force_event_colliders.contains(&ckey(b)))
            {
                let force = if dt > 0.0 {
                    contact.normal_impulse / dt
                } else {
                    0.0
                };
                // A compound touches with one contact per child: the pair's total is their sum.
                let slot = *force_slots.entry(pair(a, b)).or_insert_with(|| {
                    forces.push((a, b, 0.0));
                    forces.len() - 1
                });
                forces[slot].2 += force;
            }
        }
        state.by_core_scratch = by_core;

        if need_collision {
            let collision = ActiveEvents::COLLISION_EVENTS;
            for &(ka, kb) in state.touching.difference(&touching) {
                let (a, b) = (collider_from_key(ka), collider_from_key(kb));
                let removed = !state.store.colliders.contains(ka) || !state.store.colliders.contains(kb);
                if removed || has_in_own(&state.store, a, collision) || has_in_own(&state.store, b, collision)
                {
                    physics.event_buffer.push(RawEvent::Pair {
                        started: false,
                        a: Cid::from_rapier(a),
                        b: Cid::from_rapier(b),
                        closing_speed: 0.0,
                    });
                }
            }
            for &(ka, kb) in touching.difference(&state.touching) {
                let (a, b) = (collider_from_key(ka), collider_from_key(kb));
                if has_in_own(&state.store, a, collision) || has_in_own(&state.store, b, collision) {
                    physics.event_buffer.push(RawEvent::Pair {
                        started: true,
                        a: Cid::from_rapier(a),
                        b: Cid::from_rapier(b),
                        closing_speed: closing.get(&(ka, kb)).copied().unwrap_or(0.0),
                    });
                }
            }
            state.touching = touching;
        }

        if need_force {
            for (a, b, magnitude) in forces {
                let threshold = [a, b]
                    .into_iter()
                    .filter(|h| has_in_own(&state.store, *h, ActiveEvents::CONTACT_FORCE_EVENTS))
                    .filter_map(|h| state.store.collider(h).map(|co| co.contact_force_event_threshold))
                    .fold(f32::INFINITY, f32::min);
                if (threshold.is_finite() && magnitude > threshold) || (threshold == 0.0 && magnitude > 0.0) {
                    physics.event_buffer.push(RawEvent::Force {
                        a: Cid::from_rapier(a),
                        b: Cid::from_rapier(b),
                        magnitude,
                    });
                }
            }
        }
    }

    if need_sensors {
        let sensing = if state.active_sensors.is_empty() || state.collision_event_colliders.is_empty() {
            BTreeSet::new()
        } else {
            let sensors: Vec<ColliderHandle> = state
                .active_sensors
                .iter()
                .map(|&k| collider_from_key(k))
                .collect();
            super::phys_v2_query::sensor_overlaps(physics, state, &sensors, &state.sensing)
        };
        let collision = ActiveEvents::COLLISION_EVENTS;
        for &(ka, kb) in state.sensing.difference(&sensing) {
            let (a, b) = (collider_from_key(ka), collider_from_key(kb));
            let removed = !state.store.colliders.contains(ka) || !state.store.colliders.contains(kb);
            if removed || has_in_own(&state.store, a, collision) || has_in_own(&state.store, b, collision) {
                physics.event_buffer.push(RawEvent::Pair {
                    started: false,
                    a: Cid::from_rapier(a),
                    b: Cid::from_rapier(b),
                    closing_speed: 0.0,
                });
            }
        }
        for &(ka, kb) in sensing.difference(&state.sensing) {
            let (a, b) = (collider_from_key(ka), collider_from_key(kb));
            if has_in_own(&state.store, a, collision) || has_in_own(&state.store, b, collision) {
                physics.event_buffer.push(RawEvent::Pair {
                    started: true,
                    a: Cid::from_rapier(a),
                    b: Cid::from_rapier(b),
                    closing_speed: 0.0,
                });
            }
        }
        state.sensing = sensing;
    }

    if need_joints {
        state.joint_loads.clear();
        for (&k, mirror) in &state.joints {
            if let Ok((force, torque)) = state.world.joint_reaction(mirror.id, dt) {
                state.joint_loads.insert(k, (force, torque));
            }
        }
    }
}

/// Restores a saved phys_v2 state and invalidates lazy compatibility views.
pub(crate) fn restore(physics: &mut PhysicsWorld, snapshot: &V2Snapshot) -> Result<(), String> {
    let result = {
        let mut state = physics.backend.v2.write();
        let res = state
            .world
            .restore_snapshot(&snapshot.core)
            .map_err(|e| format!("{e:?}"));
        if res.is_ok() {
            state.orphans = snapshot.orphans.clone();
            state.resync_orphans = snapshot.resync_orphans.clone();
            state.touching = snapshot.touching.clone();
            state.sensing = snapshot.sensing.clone();
            state.mutations.clear();
            state.pending_overlays.clear();
            state.pending_wake_all_dynamic = false;
            state.sleep_full_rescan_needed = true;
            Arc::make_mut(&mut state.lock_query_index()).clear();
            state.set_query_index_moving_dirty(false);
            state.set_query_index_moving_mask(0);
            state.mark_query_index_dirty();
        }
        res
    };
    if result.is_ok() {
        // Discarding pre-restore pending raw body edits ensures the next materialization writes
        // every restored snapshot pose back into the compatibility store.
        physics.bodies.changes_mut().clear();
        physics.colliders.changes_mut().clear();
        // A parentless collider edited, added or removed since the save no longer matches the
        // restored mirror table: re-check every one on the next step (unchanged ones are skipped by
        // signature).
        physics.colliders.orphan_changes_mut().mark_all();
        invalidate_compat_views(physics);
    }
    result.map(|_| ())
}

/// Every sensor collider overlapping a solid collider at the current poses, ordered by collider
/// key, with the same overlap rules as the trigger events.
///
/// Evaluated on demand: [`emit_events`] only keeps `sensing` up to date while some collider
/// subscribes to collision events, so that set can miss overlaps nobody listens to. Only the
/// query index cache is touched; the step never reads what this returns.
pub(crate) fn sensed_pairs(physics: &PhysicsWorld) -> Vec<(ColliderHandle, ColliderHandle)> {
    let state = physics.backend.v2.read();
    let sensors: Vec<ColliderHandle> = state
        .active_sensors
        .iter()
        .map(|&k| collider_from_key(k))
        .collect();
    super::phys_v2_query::sensor_overlaps(physics, &state, &sensors, &state.sensing)
        .into_iter()
        .map(|(a, b)| (collider_from_key(a), collider_from_key(b)))
        .collect()
}

/// The joint-load key of a rapier joint handle.
pub(crate) fn joint_key(handle: ImpulseJointHandle) -> (u32, u32) {
    handle.into_raw_parts()
}

/// The world-space linear and angular impulses (N·s, N·m·s) the core joint mirrored from
/// `handle` applied on the last substep, or `None` without a mirrored joint.
pub(crate) fn joint_impulses(state: &V2State, handle: ImpulseJointHandle) -> Option<(Vec3, Vec3)> {
    let mirror = state.joints.get(&joint_key(handle))?;
    let (linear, angular) = state.world.joint_reaction_impulses(mirror.id).ok()?;
    Some((to_glam(linear), to_glam(angular)))
}

/// A body locked on every axis, snapshotted after the facade's writes and before the step.
struct FullLock {
    id: CoreBodyId,
    position: regia_phys_core::Vec3,
    rotation: Quaternion,
    linear: regia_phys_core::Vec3,
    angular: regia_phys_core::Vec3,
    /// True when core `MotionLocks::ALL` was applied for this step and must be cleared on restore.
    motion_locked: bool,
}

/// Bodies whose rapier lock covers every axis, with the pose and velocity the step must keep.
///
/// Iterates only `state.full_lock_bodies` (O(1) and zero allocation when empty).
fn capture_full_locks(state: &V2State) -> Vec<FullLock> {
    if state.full_lock_bodies.is_empty() {
        return Vec::new();
    }
    let mut locks = Vec::with_capacity(state.full_lock_bodies.len());
    for &k in &state.full_lock_bodies {
        let Some(mirror) = body_get(&state.bodies, k) else {
            continue;
        };
        let id = mirror.id;
        if !state.world.is_alive(id) {
            continue;
        }
        locks.push(FullLock {
            id,
            position: state.world.position(id),
            rotation: state.world.rotation(id),
            linear: state.world.linear_velocity(id),
            angular: state.world.angular_velocity(id),
            motion_locked: false,
        });
    }
    locks
}

/// Applies core `MotionLocks::ALL` to awake stationary full-lock bodies before solving so contacts,
/// joints and post-step projections treat them as infinite mass/inertia instead of deflecting them.
fn apply_full_locks(world: &mut World, locks: &mut [FullLock]) {
    for lock in locks {
        if lock.linear == regia_phys_core::Vec3::ZERO
            && lock.angular == regia_phys_core::Vec3::ZERO
            && world.is_awake(lock.id)
        {
            world.set_motion_locks(lock.id, regia_phys_core::MotionLocks::ALL);
            lock.motion_locked = true;
        }
    }
}

/// Puts each fully locked body back on `position + velocity * dt`, rotation integrated per
/// substep, and writes the snapshotted velocity back so the next step keeps it.
fn restore_full_locks(world: &mut World, locks: &[FullLock], dt: f32, substeps: usize) {
    if locks.is_empty() {
        return;
    }
    let n = substeps.max(1);
    let step = dt.is_finite() && dt > 0.0;
    let h = if step { dt / n as f32 } else { 0.0 };
    for lock in locks {
        if lock.motion_locked {
            world.set_motion_locks(lock.id, regia_phys_core::MotionLocks::NONE);
        }
        let mut position = lock.position;
        let mut rotation = lock.rotation;
        if step {
            for _ in 0..n {
                position += lock.linear.scale(h);
                rotation = rotation.integrate(lock.angular.scale(h));
            }
        }
        world.set_body_transform(lock.id, Transform::new(position, rotation), false);
        world.set_linear_velocity(lock.id, lock.linear);
        world.set_angular_velocity(lock.id, lock.angular);
    }
}

/// The core world's touching contacts after the last step, in contact-array order, without
/// materializing rapier's compatibility sets.
pub(crate) fn borrowed_contacts(
    physics: &PhysicsWorld,
    only: Option<ColliderHandle>,
) -> BorrowedContacts<'_> {
    BorrowedContacts {
        physics,
        index: 0,
        only,
    }
}

/// A walk of [`borrowed_contacts`] reading directly from authoritative core state.
pub(crate) struct BorrowedContacts<'a> {
    physics: &'a PhysicsWorld,
    index: usize,
    only: Option<ColliderHandle>,
}

impl<'a> Iterator for BorrowedContacts<'a> {
    type Item = PairRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let state = self.physics.backend.v2.read();
        loop {
            let (resume, slot) = state.world.touching_slot(self.index)?;
            self.index = resume;
            let Some(pair) = pair_from_slot(self.physics, &state, slot) else {
                continue;
            };
            if self
                .only
                .is_some_and(|collider| collider != pair.collider1 && collider != pair.collider2)
            {
                continue;
            }
            return Some(pair);
        }
    }
}

/// One contact slot as a collider pair, or `None` when it is not touching or a side has no collider.
fn pair_from_slot<'a>(physics: &'a PhysicsWorld, state: &V2State, slot: usize) -> Option<PairRef<'a>> {
    let contact = state.world.touching_contact(slot)?;
    let a = child_collider(state, contact.body_a, contact.child_a)?;
    let b = child_collider(state, contact.body_b, contact.child_b)?;
    if a == b {
        return None;
    }
    let (shape_a_body, sign) = if contact.flipped {
        (contact.body_b, -1.0)
    } else {
        (contact.body_a, 1.0)
    };
    let center_a = state.world.center_of_mass(shape_a_body);
    let pose1 = state.collider_world_pose_own(physics, a)?;
    let pose2 = state.collider_world_pose_own(physics, b)?;
    let core = CorePair {
        manifolds: CoreManifolds::from_slice(contact.manifolds),
        sign,
        center_a,
        pose1,
        pose2,
    };
    let (total_impulse, total_impulse_vector) = core.totals();
    Some(PairRef::from_core(
        a,
        b,
        total_impulse,
        total_impulse_vector,
        core,
    ))
}

/// The collider of one core child. Child `-1` (not a compound) is the first child.
fn child_collider(state: &V2State, body: CoreBodyId, index: i32) -> Option<ColliderHandle> {
    if let Some(k) = state.core_to_body.get(body.index()).copied().flatten()
        && let Some(mirror) = body_get(&state.bodies, k)
        && mirror.id == body
    {
        return mirror.children.get(index.max(0) as usize).copied();
    }
    orphan_entries(&state.orphans)
        .find(|(_, mirror)| mirror.id == body)
        .map(|(k, _)| collider_from_key(k))
}

/// The core world's touching contacts after the last step as collider pairs, in the core's
/// `(body, child)` order; with `only`, the pairs that involve that collider.
pub(crate) fn contact_pairs(physics: &PhysicsWorld, only: Option<ColliderHandle>) -> Vec<PairView> {
    let _span = tracing::trace_span!("phys_v2.contact_pairs").entered();
    let state = physics.backend.v2.read();
    let by_core = mirrors_by_id(&state);
    let child = |body: CoreBodyId, index: i32| -> Option<ColliderHandle> {
        by_core.get(body.index()).copied().flatten()?.collider(index)
    };
    let local = |collider: ColliderHandle, p: regia_phys_core::Vec3| -> Option<Vec3> {
        let (t, r) = state.collider_world_pose_own(physics, collider)?;
        Some(r.inverse() * (from_rapier_vec3(rv(p)) - t))
    };
    let mut out = Vec::new();
    for contact in state.world.touching_pairs() {
        let (Some(a), Some(b)) = (
            child(contact.body_a, contact.child_a),
            child(contact.body_b, contact.child_b),
        ) else {
            continue;
        };
        if a == b || only.is_some_and(|c| c != a && c != b) {
            continue;
        }
        let (shape_a_body, sign) = if contact.flipped {
            (contact.body_b, -1.0)
        } else {
            (contact.body_a, 1.0)
        };
        let center_a = state.world.center_of_mass(shape_a_body);
        let mut manifolds = Vec::new();
        for (child_a, child_b, list) in state.world.contacts_between(contact.body_a, contact.body_b) {
            if child_a != contact.child_a || child_b != contact.child_b {
                continue;
            }
            for manifold in list {
                let n = manifold.normal.scale(sign);
                let mut points = Vec::with_capacity(manifold.point_count);
                for point in manifold.points() {
                    let mid = center_a + point.anchor_a;
                    let half = n.scale(0.5 * point.separation);
                    let (Some(local_p1), Some(local_p2)) = (local(a, mid - half), local(b, mid + half))
                    else {
                        continue;
                    };
                    points.push(PointView {
                        local_p1,
                        local_p2,
                        dist: point.separation,
                        impulse: point.total_normal_impulse,
                    });
                }
                manifolds.push(ManifoldView {
                    normal: from_rapier_vec3(rv(n)),
                    #[cfg(feature = "capture")]
                    subshape1: None,
                    points,
                });
            }
        }
        out.push(PairView {
            collider1: a,
            #[cfg(feature = "capture")]
            collider2: b,
            #[cfg(feature = "capture")]
            active: true,
            manifolds,
        });
    }
    out
}

#[cfg(test)]
mod dirty_tracking_tests {
    //! Regression tests for the mirror/write-back change tracking (ADR-15092): each change a
    //! tracker could miss must still reach the core. Each test settles a scene, applies one change
    //! on a path the tracking skips when nothing changed, and asserts the core state hash moved
    //! (or, for the joint wake, that the rapier body woke). A tracker that dropped the change
    //! would leave the hash (or the sleep state) unchanged and fail the test.

    use std::time::Duration;

    use regia_app::{App, FixedTime, TimeUpdateStrategy};
    use regia_core::math::Vec3;
    use regia_ecs::prelude::Entity;
    use regia_scene::Transform;

    use crate::components::{BodyHandle as RigidBodyHandle, ColliderHandle};
    use crate::{
        Collider, ColliderShape, Joint, JointKind, JointNoContacts, PhysicsPlugin, PhysicsWorld, RigidBody,
        Velocity,
    };

    fn app() -> App {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        let mut fixed = FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed);
        app.add_plugins(PhysicsPlugin);
        app
    }

    fn run(app: &mut App, steps: u32) {
        for _ in 0..steps {
            app.update();
        }
    }

    fn core_hash(app: &App) -> u64 {
        app.world()
            .resource::<PhysicsWorld>()
            .backend_state_hash()
            .expect("phys_v2 reports a core hash")
    }

    fn at(x: f32, y: f32, z: f32) -> Transform {
        Transform::from_translation(Vec3::new(x, y, z))
    }

    fn boxed(half: f32) -> ColliderShape {
        ColliderShape::Box {
            half_extents: Vec3::splat(half),
        }
    }

    /// A floor slab 40 m wide and 1 m thick: placed at y = -0.5, its top face is y = 0.
    fn slab() -> ColliderShape {
        ColliderShape::Box {
            half_extents: Vec3::new(20.0, 0.5, 20.0),
        }
    }

    fn solid(shape: ColliderShape) -> Collider {
        Collider {
            shape,
            ..Collider::default()
        }
    }

    /// Spawns a floor and one dynamic box resting on it.
    fn floor_and_box(app: &mut App, x: f32) -> regia_ecs::prelude::Entity {
        app.world_mut()
            .spawn((at(0.0, -0.5, 0.0), RigidBody::static_body(), solid(slab())));
        app.world_mut()
            .spawn((at(x, 0.6, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id()
    }

    /// A direct edit on the rapier body (bypassing the ECS components) must reach the core: the
    /// written-state fingerprint catches the velocity change the ECS sync systems never saw.
    #[test]
    fn a_direct_body_set_edit_reaches_the_core() {
        let mut app = app();
        let body = floor_and_box(&mut app, 0.0);
        run(&mut app, 120);
        let handle = app
            .world()
            .get::<RigidBodyHandle>(body)
            .expect("body handle")
            .to_handle();
        let baseline = core_hash(&app);
        // Wake the sleeping box with a velocity, directly on the rapier body.
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .bodies
            .get_mut(handle)
            .expect("rapier body")
            .set_linvel(rapier3d::math::Vector::new(6.0, 0.0, 0.0), true);
        run(&mut app, 120);
        assert_ne!(
            core_hash(&app),
            baseline,
            "a direct RigidBodySet edit did not reach the core"
        );
    }

    /// The rapier x position of `entity`'s body.
    fn rapier_x(app: &App, entity: Entity) -> f32 {
        let handle = app
            .world()
            .get::<RigidBodyHandle>(entity)
            .expect("body handle")
            .to_handle();
        app.world()
            .resource::<PhysicsWorld>()
            .bodies
            .get(handle)
            .expect("rapier body")
            .translation()
            .x
    }

    /// Spawns a thin floor whose top face is at y = 0 and one dynamic box resting on it.
    fn thin_floor_and_box(app: &mut App) -> Entity {
        app.world_mut().spawn((
            at(0.0, -0.5, 0.0),
            RigidBody::static_body(),
            solid(ColliderShape::Box {
                half_extents: Vec3::new(50.0, 0.5, 50.0),
            }),
        ));
        app.world_mut()
            .spawn((at(0.0, 0.5, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id()
    }

    /// A user force added directly on the rapier body must keep pushing every step (the core
    /// clears its force after each step, so the sync re-applies it), not only on the step after
    /// the edit.
    #[test]
    fn a_direct_force_edit_keeps_pushing() {
        let mut app = app();
        let body = thin_floor_and_box(&mut app);
        run(&mut app, 120);
        let handle = app
            .world()
            .get::<RigidBodyHandle>(body)
            .expect("body handle")
            .to_handle();
        let start = rapier_x(&app, body);
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .bodies
            .get_mut(handle)
            .expect("rapier body")
            .add_force(rapier3d::math::Vector::new(40.0, 0.0, 0.0), true);
        run(&mut app, 30);
        let mid = rapier_x(&app, body);
        run(&mut app, 30);
        let end = rapier_x(&app, body);
        assert!(
            mid > start + 0.05,
            "the force did not move the box: {start} -> {mid}"
        );
        assert!(
            end - mid > mid - start,
            "the force stopped pushing: {start} -> {mid} -> {end}"
        );
    }

    /// Spawns one dynamic box falling freely from y = 10 and steps until it is moving.
    fn falling_box(app: &mut App) -> Entity {
        let body = app
            .world_mut()
            .spawn((at(0.0, 10.0, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id();
        run(app, 3);
        body
    }

    /// A committed read uses the core even when the compatibility copy has not been projected.
    #[test]
    fn core_body_view_reads_committed_state_without_compatibility_projection() {
        use crate::backend::BodyOps;

        let mut app = app();
        let entity = falling_box(&mut app);
        let handle = handle_of(&app, entity);
        let physics = app.world_mut().resource_mut::<PhysicsWorld>();
        let translation = Vec3::new(6.0, 11.0, -7.0);
        let linear = Vec3::new(2.0, -3.0, 4.0);
        let angular = Vec3::new(0.25, -0.5, 1.0);
        {
            let mut v2 = physics.backend.v2.write();
            let id = super::body_get(&v2.bodies, handle.into_raw_parts())
                .expect("core binding")
                .id;
            v2.world.set_body_transform(
                id,
                regia_phys_core::linalg::Transform::new(
                    regia_phys_core::Vec3::new(translation.x, translation.y, translation.z),
                    regia_phys_core::Quaternion::IDENTITY,
                ),
                true,
            );
            v2.world
                .set_linear_velocity(id, regia_phys_core::Vec3::new(linear.x, linear.y, linear.z));
            v2.world
                .set_angular_velocity(id, regia_phys_core::Vec3::new(angular.x, angular.y, angular.z));
        }
        let hash = physics.backend_state_hash();
        let mat_before = physics.bodies.compat_materializations();
        assert!(
            !physics.bodies.compat_allocated(),
            "ordinary ECS stepping must not allocate rapier compatibility body storage"
        );
        let staged_translation = physics
            .backend
            .v2
            .read()
            .store
            .body(handle)
            .expect("own-store body")
            .translation;
        assert_ne!(
            staged_translation, translation,
            "the staged own-store spawn pose must remain stale for this control"
        );

        let view = physics
            .body_state(RigidBodyHandle::from_rapier(handle))
            .expect("live body view");
        assert_eq!(
            physics.bodies.compat_materializations(),
            mat_before,
            "body_state must not materialize compatibility bodies"
        );
        assert!(
            !physics.bodies.compat_allocated(),
            "body_state must not allocate compatibility bodies"
        );
        assert!(view.is_dynamic);
        assert!(!view.is_kinematic);
        assert_eq!(view.translation, translation);
        assert_eq!(view.rotation, regia_core::math::Quat::IDENTITY);
        assert_eq!(view.linear, linear);
        assert_eq!(view.angular, angular);
        assert_eq!(
            physics.backend_state_hash(),
            hash,
            "a read must not commit writes"
        );
    }

    /// Pending edits remain immediately visible without advancing or mutating the core.
    #[test]
    fn core_body_view_observes_pending_pose_velocity_and_type_edits() {
        use crate::backend::BodyOps;

        let mut app = app();
        let entity = falling_box(&mut app);
        let handle = handle_of(&app, entity);
        let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
        let hash = physics.backend_state_hash();
        let translation = Vec3::new(-4.0, 8.0, 12.0);
        let linear = Vec3::new(1.0, 2.0, 3.0);
        let rb = physics.bodies.get_mut(handle).expect("live body");
        rb.set_translation(crate::convert::to_rapier_vec3(translation), true);
        rb.set_linvel(crate::convert::to_rapier_vec3(linear), true);
        rb.set_body_type(rapier3d::dynamics::RigidBodyType::KinematicVelocityBased, false);

        let view = physics
            .body_state(RigidBodyHandle::from_rapier(handle))
            .expect("pending body view");
        assert!(!view.is_dynamic);
        assert!(view.is_kinematic);
        assert_eq!(view.translation, translation);
        assert_eq!(view.linear, linear);
        assert_eq!(
            physics.backend_state_hash(),
            hash,
            "a read must not drain pending edits"
        );
    }

    /// An edit to one body does not replace another body's committed core view with an old copy.
    #[test]
    fn core_body_view_keeps_other_bodies_committed_while_an_edit_is_pending() {
        use crate::backend::BodyOps;

        let mut app = app();
        let first = falling_box(&mut app);
        let second = falling_box(&mut app);
        let first_handle = handle_of(&app, first);
        let second_handle = handle_of(&app, second);
        let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
        {
            let mut v2 = physics.backend.v2.write();
            let id = super::body_get(&v2.bodies, first_handle.into_raw_parts())
                .expect("core binding")
                .id;
            v2.world.set_body_transform(
                id,
                regia_phys_core::linalg::Transform::new(
                    regia_phys_core::Vec3::new(9.0, 12.0, 15.0),
                    regia_phys_core::Quaternion::IDENTITY,
                ),
                true,
            );
        }
        let hash = physics.backend_state_hash();
        physics
            .bodies
            .get_mut(second_handle)
            .expect("second body")
            .set_linvel(rapier3d::math::Vector::new(1.0, 2.0, 3.0), true);
        let view = physics
            .body_state(RigidBodyHandle::from_rapier(first_handle))
            .expect("first body view");
        assert_eq!(view.translation, Vec3::new(9.0, 12.0, 15.0));
        assert_eq!(physics.backend_state_hash(), hash);
    }

    /// A staged body can be read before the first step; a different generation cannot alias it.
    #[test]
    fn core_body_view_reads_staged_bodies_and_rejects_stale_generations() {
        use crate::backend::BodyOps;

        let mut physics = PhysicsWorld::default();
        let handle = physics.bodies.insert(
            rapier3d::dynamics::RigidBodyBuilder::dynamic()
                .translation(rapier3d::math::Vector::new(3.0, 5.0, 7.0)),
        );
        let view = physics
            .body_state(RigidBodyHandle::from_rapier(handle))
            .expect("staged body view");
        assert_eq!(view.translation, Vec3::new(3.0, 5.0, 7.0));
        let (index, generation) = handle.into_raw_parts();
        let stale = rapier3d::dynamics::RigidBodyHandle::from_raw_parts(index, generation.wrapping_add(1));
        assert!(physics.body_state(RigidBodyHandle::from_rapier(stale)).is_none());
        physics.remove_body_raw(handle);
        assert!(physics.body_state(RigidBodyHandle::from_rapier(handle)).is_none());
    }

    /// A direct velocity edit on an awake, moving body must reach the core: the step's write-back
    /// copies the core's state over rapier's, so an edit the core never saw is overwritten.
    #[test]
    fn a_direct_edit_on_an_awake_body_reaches_the_core() {
        let mut app = app();
        let body = falling_box(&mut app);
        let handle = app
            .world()
            .get::<RigidBodyHandle>(body)
            .expect("body handle")
            .to_handle();
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .bodies
            .get_mut(handle)
            .expect("rapier body")
            .set_linvel(rapier3d::math::Vector::new(6.0, 0.0, 0.0), true);
        run(&mut app, 10);
        let x = rapier_x(&app, body);
        assert!(x > 0.5, "the velocity edit was overwritten: x = {x}");
    }

    /// An edit through `bodies.iter_mut()` on an awake, moving body must reach the core.
    #[test]
    fn an_iter_mut_edit_reaches_the_core() {
        let mut app = app();
        let body = falling_box(&mut app);
        for (_, rb) in app.world_mut().resource_mut::<PhysicsWorld>().bodies.iter_mut() {
            if rb.is_dynamic() {
                rb.set_linvel(rapier3d::math::Vector::new(6.0, 0.0, 0.0), true);
            }
        }
        run(&mut app, 10);
        let x = rapier_x(&app, body);
        assert!(x > 0.5, "the iter_mut edit was overwritten: x = {x}");
    }

    /// A body spawned into a re-used rapier index (new generation) gets its own mirror.
    #[test]
    fn a_body_at_a_reused_index_is_mirrored() {
        use rapier3d::dynamics::RigidBodyHandle as RapierHandle;

        let mut app = app();
        let first = floor_and_box(&mut app, 0.0);
        run(&mut app, 30);
        let old = app
            .world()
            .get::<RigidBodyHandle>(first)
            .expect("body handle")
            .to_handle()
            .into_raw_parts();
        app.world_mut().despawn(first);
        run(&mut app, 1);
        let second = app
            .world_mut()
            .spawn((at(3.0, 2.0, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id();
        run(&mut app, 30);
        let new = app
            .world()
            .get::<RigidBodyHandle>(second)
            .expect("body handle")
            .to_handle()
            .into_raw_parts();
        assert_eq!(new.0, old.0, "rapier did not re-use the index");
        assert_ne!(new.1, old.1, "a re-used index carries a new generation");
        let physics = app.world().resource::<PhysicsWorld>();
        let core = {
            let v2 = physics.backend.v2.read();
            let mirror = super::body_get(&v2.bodies, new).expect("mirror at the new generation");
            v2.world.position(mirror.id)
        };
        let rapier = physics
            .bodies
            .get(RapierHandle::from_raw_parts(new.0, new.1))
            .expect("rapier body")
            .translation();
        assert_eq!(
            [core.x, core.y, core.z].map(f32::to_bits),
            [rapier.x, rapier.y, rapier.z].map(f32::to_bits),
            "the re-used index mirror is not the live body"
        );
    }

    /// Moving a kinematic body's parent changes its world pose, which `sync_kinematic_poses` pushes
    /// as the next pose; the written-state fingerprint (the kinematic target) must catch it.
    #[test]
    fn a_parent_transform_change_reaches_the_core() {
        let mut app = app();
        app.world_mut()
            .spawn((at(0.0, -0.5, 0.0), RigidBody::static_body(), solid(slab())));
        let parent = app.world_mut().spawn(at(0.0, 0.0, 0.0)).id();
        let mover = app
            .world_mut()
            .spawn((at(0.0, 1.0, 0.0), RigidBody::kinematic(), solid(boxed(0.5))))
            .id();
        app.world_mut().entity_mut(parent).add_child(mover);
        run(&mut app, 60);
        let baseline = core_hash(&app);
        app.world_mut()
            .get_mut::<Transform>(parent)
            .expect("parent transform")
            .translation
            .x += 4.0;
        run(&mut app, 60);
        assert_ne!(
            core_hash(&app),
            baseline,
            "a parent transform change did not reach the core"
        );
    }

    /// Adding a body mid-run (a fresh mirror) and removing one must both reach the core: a tracker
    /// that only re-mirrors previously-known bodies would drop the new one, and one that never
    /// notices a removal would leave a ghost.
    #[test]
    fn a_component_insert_and_remove_reaches_the_core() {
        let mut app = app();
        let b0 = floor_and_box(&mut app, -2.0);
        let b1 = floor_and_box(&mut app, 0.0);
        run(&mut app, 60);
        let baseline = core_hash(&app);
        app.world_mut()
            .spawn((at(2.0, 0.6, 0.0), RigidBody::dynamic(), solid(boxed(0.5))));
        app.world_mut().despawn(b1);
        run(&mut app, 60);
        let after = core_hash(&app);
        assert_ne!(
            after, baseline,
            "a component insert and remove did not reach the core"
        );
        // The removed body's entity is gone; the remaining bodies still settle deterministically.
        let _ = b0;
    }

    /// A body the core woke through a joint must be written back awake: the write-back skip must
    /// not treat it as still-asleep-and-unchanged.
    #[test]
    fn a_body_woken_by_a_joint_reaches_the_core() {
        let mut app = app();
        app.world_mut()
            .spawn((at(0.0, -0.5, 0.0), RigidBody::static_body(), solid(slab())));
        let a = app
            .world_mut()
            .spawn((at(0.0, 0.6, 0.0), RigidBody::dynamic(), solid(boxed(0.4))))
            .id();
        let b = app
            .world_mut()
            .spawn((
                at(2.0, 0.6, 0.0),
                RigidBody::dynamic(),
                solid(boxed(0.4)),
                Joint {
                    kind: JointKind::Revolute {
                        axis: Vec3::Z,
                        limits: None,
                        motor: None,
                    },
                    connected: a,
                    anchor: Vec3::new(-1.0, 0.0, 0.0),
                    connected_anchor: Vec3::ZERO,
                    break_force: 0.0,
                },
                JointNoContacts,
            ))
            .id();
        settle(&mut app, b);
        let handle = app.world().get::<RigidBodyHandle>(b).expect("handle").to_handle();
        let sleeping_before = app
            .world()
            .resource::<PhysicsWorld>()
            .bodies
            .get(handle)
            .expect("rapier body")
            .is_sleeping();
        // Wake `a` (connected through the joint to `b`); the core wakes `b` and the write-back
        // must propagate that wake into rapier.
        app.world_mut().entity_mut(a).insert(Velocity {
            linear: Vec3::new(0.0, 4.0, 0.0),
            angular: Vec3::ZERO,
        });
        run(&mut app, 30);
        let sleeping_after = app
            .world()
            .resource::<PhysicsWorld>()
            .bodies
            .get(handle)
            .expect("rapier body")
            .is_sleeping();
        assert!(
            sleeping_before,
            "precondition: the jointed body must be asleep before the wake, or the test proves nothing"
        );
        assert!(!sleeping_after, "a joint-woken body was not written back awake");
    }

    /// The rapier handle of `entity`'s body.
    fn handle_of(app: &App, entity: regia_ecs::prelude::Entity) -> rapier3d::dynamics::RigidBodyHandle {
        app.world()
            .get::<RigidBodyHandle>(entity)
            .expect("body handle")
            .to_handle()
    }

    /// The first collider of `entity`'s body.
    fn collider_of(app: &App, entity: regia_ecs::prelude::Entity) -> rapier3d::geometry::ColliderHandle {
        let handle = handle_of(app, entity);
        app.world().resource::<PhysicsWorld>().bodies[handle].colliders()[0]
    }

    /// The rapier translation of `entity`'s body.
    fn rapier_translation(app: &App, entity: regia_ecs::prelude::Entity) -> rapier3d::math::Vector {
        let handle = handle_of(app, entity);
        app.world().resource::<PhysicsWorld>().bodies[handle].translation()
    }

    fn rapier_sleeping(app: &App, entity: regia_ecs::prelude::Entity) -> bool {
        let handle = handle_of(app, entity);
        app.world().resource::<PhysicsWorld>().bodies[handle].is_sleeping()
    }

    /// Steps until `entity`'s rapier body sleeps, at most 20 simulated seconds.
    fn settle(app: &mut App, entity: regia_ecs::prelude::Entity) {
        for _ in 0..1200 {
            run(app, 1);
            if rapier_sleeping(app, entity) {
                return;
            }
        }
    }

    /// Spawns a static floor and a dynamic box resting on it at `x`; returns `(floor, box)`.
    fn floor_and_box_pair(app: &mut App, x: f32) -> (regia_ecs::prelude::Entity, regia_ecs::prelude::Entity) {
        let floor = app
            .world_mut()
            .spawn((at(0.0, -0.5, 0.0), RigidBody::static_body(), solid(slab())))
            .id();
        let body = app
            .world_mut()
            .spawn((at(x, 0.6, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id();
        (floor, body)
    }

    /// A rollback restores a body that is asleep both in the snapshot and before the restore, but
    /// at another pose: the restore's write-back must still move the rapier body to the restored
    /// pose. A write-back that skips every body asleep in both worlds leaves it at the pre-restore
    /// pose (a hidden teleport the facade never sees).
    #[test]
    fn a_restore_moves_a_body_asleep_in_both_worlds() {
        let mut app = app();
        let (_, body) = floor_and_box_pair(&mut app, 0.0);
        settle(&mut app, body);
        assert!(
            rapier_sleeping(&app, body),
            "precondition: the box sleeps before the snapshot"
        );
        let saved_at = rapier_translation(&app, body);
        let snapshot = app
            .world()
            .resource::<PhysicsWorld>()
            .save_backend_state()
            .expect("phys_v2 saves its state");
        let handle = handle_of(&app, body);
        app.world_mut().resource_mut::<PhysicsWorld>().bodies[handle]
            .set_linvel(rapier3d::math::Vector::new(6.0, 0.0, 0.0), true);
        // Two steps first, so the body is awake in both worlds before settling again.
        run(&mut app, 2);
        settle(&mut app, body);
        let moved_to = rapier_translation(&app, body);
        assert!(
            rapier_sleeping(&app, body) && (moved_to.x - saved_at.x).abs() > 1.0,
            "precondition: the box slides away and sleeps again (at {moved_to:?})"
        );
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .restore_backend_state(&snapshot)
            .expect("phys_v2 restores its state");
        let restored = rapier_translation(&app, body);
        assert!(
            (restored - saved_at).length() < 1e-4,
            "the restore left the rapier body at {restored:?}, not the restored pose {saved_at:?}"
        );
    }

    /// A position-based kinematic body moved once and then left alone must stay where it was put.
    /// The core keeps a kinematic body's last velocity until told otherwise, so the per-step "no
    /// new target: stand still" write must reach the core even when the facade wrote nothing new.
    #[test]
    fn a_kinematic_body_stops_when_its_target_stops() {
        let mut app = app();
        let mover = app
            .world_mut()
            .spawn((at(0.0, 1.0, 0.0), RigidBody::kinematic(), solid(boxed(0.5))))
            .id();
        run(&mut app, 10);
        app.world_mut()
            .get_mut::<Transform>(mover)
            .expect("transform")
            .translation
            .x = 1.0;
        run(&mut app, 60);
        let at_rest = rapier_translation(&app, mover);
        assert!(
            (at_rest.x - 1.0).abs() < 1e-3 && (at_rest.y - 1.0).abs() < 1e-3,
            "a kinematic body kept moving after its target stopped: {at_rest:?}"
        );
    }

    /// A collider disabled in place (`Collider::set_enabled`, as a trailer stand does) keeps its
    /// handle: the core body must still drop it. The box resting on a disabled floor falls.
    #[test]
    fn an_in_place_collider_disable_reaches_the_core() {
        let mut app = app();
        let (floor, body) = floor_and_box_pair(&mut app, 0.0);
        run(&mut app, 120);
        let floor_collider = collider_of(&app, floor);
        let handle = handle_of(&app, body);
        {
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            physics.colliders[floor_collider].set_enabled(false);
            physics.bodies[handle].wake_up(true);
        }
        run(&mut app, 60);
        let y = rapier_translation(&app, body).y;
        assert!(
            y < -1.0,
            "the box still rests on a floor collider disabled in place (y = {y})"
        );
    }

    /// A collider reshaped in place (`Collider::set_shape`, as a vehicle or aircraft config
    /// change does) keeps its handle: the core body must take the new geometry. The box resting
    /// near the floor's edge falls once the floor shrinks under it.
    #[test]
    fn an_in_place_shape_edit_reaches_the_core() {
        let mut app = app();
        let (floor, body) = floor_and_box_pair(&mut app, 5.0);
        run(&mut app, 120);
        let floor_collider = collider_of(&app, floor);
        let handle = handle_of(&app, body);
        {
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            physics.colliders[floor_collider]
                .set_shape(rapier3d::geometry::SharedShape::cuboid(1.0, 0.5, 1.0));
            physics.bodies[handle].wake_up(true);
        }
        run(&mut app, 60);
        let y = rapier_translation(&app, body).y;
        assert!(
            y < -1.0,
            "the box still rests on the floor's old shape after an in-place reshape (y = {y})"
        );
    }

    /// The core friction of `entity`'s mirrored body, read straight out of the core world so a
    /// test can see whether an in-place collider edit reached it.
    fn core_friction(app: &App, entity: Entity) -> f32 {
        let physics = app.world().resource::<PhysicsWorld>();
        let handle = app
            .world()
            .get::<RigidBodyHandle>(entity)
            .expect("body handle")
            .to_handle();
        let key = handle.into_raw_parts();
        let v2 = physics.backend.v2.read();
        let mirror = super::body_get(&v2.bodies, key).expect("mirror");
        v2.world.body_material(mirror.id).friction
    }

    /// A collider edited in place (its material, without a rebuild) must re-mirror its body: the
    /// edit records the parent body, and the signature folds in the collider material, so the
    /// core body is rebuilt with the new friction.
    #[test]
    fn a_collider_edited_in_place_reaches_the_core() {
        let mut app = app();
        let body = floor_and_box(&mut app, 0.0);
        run(&mut app, 120);
        let collider = app
            .world()
            .get::<ColliderHandle>(body)
            .expect("collider handle")
            .to_handle();
        let before = core_friction(&app, body);
        // An in-place collider edit (no rebuild), straight on the rapier collider.
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .colliders
            .get_mut(collider)
            .expect("collider")
            .set_friction(2.0);
        run(&mut app, 1);
        let after = core_friction(&app, body);
        assert_ne!(
            after, before,
            "an in-place collider friction edit did not reach the core"
        );
    }

    /// Whether `entity`'s mirrored core body is awake (read straight out of the core world, so a
    /// test can compare the core and rapier sleep states).
    fn core_is_awake(app: &App, entity: Entity) -> bool {
        let physics = app.world().resource::<PhysicsWorld>();
        let handle = app
            .world()
            .get::<RigidBodyHandle>(entity)
            .expect("body handle")
            .to_handle();
        let key = handle.into_raw_parts();
        let v2 = physics.backend.v2.read();
        let mirror = super::body_get(&v2.bodies, key).expect("mirror");
        v2.world.is_awake(mirror.id)
    }

    /// A body woken inside a sleeping island (two stacked boxes, settled asleep together) must be
    /// written back awake once the core wakes it: the write-back skip treats a body asleep in both
    /// worlds as unchanged, so when only the core side wakes (the top box losing its support), the
    /// write-back must not leave the core and rapier sleep states divergent.
    #[test]
    fn a_woken_body_in_a_sleeping_island_is_written_back() {
        let mut app = app();
        app.world_mut()
            .spawn((at(0.0, -0.5, 0.0), RigidBody::static_body(), solid(boxed(20.0))));
        let bottom = app
            .world_mut()
            .spawn((at(0.0, 0.6, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id();
        let top = app
            .world_mut()
            .spawn((at(0.0, 1.7, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id();
        run(&mut app, 600);
        let rapier_sleeping = |app: &App, entity: Entity| {
            let handle = app
                .world()
                .get::<RigidBodyHandle>(entity)
                .expect("body handle")
                .to_handle();
            app.world()
                .resource::<PhysicsWorld>()
                .bodies
                .get(handle)
                .expect("rapier body")
                .is_sleeping()
        };
        assert!(
            rapier_sleeping(&app, bottom) && rapier_sleeping(&app, top),
            "the stacked boxes did not settle asleep"
        );
        // Wake the bottom box; it slides out from under the top, whose core body then falls.
        let bottom_handle = app
            .world()
            .get::<RigidBodyHandle>(bottom)
            .expect("body handle")
            .to_handle();
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .bodies
            .get_mut(bottom_handle)
            .expect("rapier body")
            .set_linvel(rapier3d::math::Vector::new(4.0, 0.0, 0.0), true);
        run(&mut app, 5);
        // The write-back skip must never leave the top box's core and rapier sleep states
        // divergent: once the core wakes it, rapier must be written awake too.
        assert_eq!(
            core_is_awake(&app, top),
            !rapier_sleeping(&app, top),
            "a body woken in a sleeping island was not written back awake"
        );
        assert_eq!(
            core_is_awake(&app, bottom),
            !rapier_sleeping(&app, bottom),
            "the woken box's core and rapier sleep states diverged"
        );
    }

    /// The debug full-scan exactness backstop must fire when a body changes through a path the
    /// change logs do not record (here the step's own untracked access), proving it would catch
    /// a mutable path that stopped recording.
    #[test]
    #[cfg(debug_assertions)]
    fn the_debug_full_scan_assert_fires_when_a_path_is_removed() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        let mut app = app();
        let body = floor_and_box(&mut app, 0.0);
        run(&mut app, 120);
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .backend
            .v2
            .write()
            .verify_dirty_set = true;
        let handle = app
            .world()
            .get::<RigidBodyHandle>(body)
            .expect("body handle")
            .to_handle();
        // An edit outside the change logs: the next step's full-scan verify must panic.
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .bodies
            .untracked_mut()
            .get_mut(handle)
            .expect("rapier body")
            .set_linvel(rapier3d::math::Vector::new(6.0, 0.0, 0.0), true);
        let result = catch_unwind(AssertUnwindSafe(|| run(&mut app, 1)));
        assert!(
            result.is_err(),
            "the full-scan verify did not fire for a body edited outside the dirty set"
        );
    }

    /// Steps two boxes joined in free fall with one of them disabled, so it has no core mirror.
    /// Returns the app, the free box's handle and the disabled box's handle.
    #[cfg(debug_assertions)]
    fn jointed_pair_with_one_disabled() -> (App, RigidBodyHandle, RigidBodyHandle) {
        let mut app = app();
        let free = app
            .world_mut()
            .spawn((at(0.0, 6.0, 0.0), RigidBody::dynamic(), solid(boxed(0.3))))
            .id();
        let disabled = app
            .world_mut()
            .spawn((
                at(0.0, 4.0, 0.0),
                RigidBody::dynamic(),
                solid(boxed(0.3)),
                Joint {
                    kind: JointKind::Fixed,
                    connected: free,
                    anchor: Vec3::ZERO,
                    connected_anchor: Vec3::new(0.0, -2.0, 0.0),
                    break_force: 0.0,
                },
            ))
            .id();
        run(&mut app, 2);
        let free = RigidBodyHandle::from_rapier(handle_of(&app, free));
        let disabled = RigidBodyHandle::from_rapier(handle_of(&app, disabled));
        let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
        physics
            .bodies
            .get_mut(disabled.to_handle())
            .expect("rapier body")
            .set_enabled(false);
        for _ in 0..2 {
            physics.step_simulation(Vec3::ZERO, 1.0 / 60.0);
        }
        let v2 = physics.backend.v2.read();
        assert!(
            super::body_get(&v2.bodies, disabled.to_handle().into_raw_parts()).is_none(),
            "precondition: a disabled body has no mirror"
        );
        drop(v2);
        (app, free, disabled)
    }

    /// Asserts that the next step has nothing to drain.
    #[cfg(debug_assertions)]
    fn assert_nothing_to_drain(physics: &PhysicsWorld) {
        let v2 = physics.backend.v2.read();
        assert!(
            v2.mutations.is_empty()
                && v2.retry_bodies.is_empty()
                && v2.persistent_forces.is_empty()
                && v2.kinematic_position_bodies.is_empty()
                && !physics.bodies.has_pending_changes()
                && !physics.colliders.has_pending_changes()
                && !physics.bodies.has_raw_deref_mut()
                && !physics.colliders.has_raw_deref_mut(),
            "precondition: the step takes the drain's fast path"
        );
    }

    /// Enables the body in its record without marking it dirty, steps once and returns the panic
    /// message of the dirty-set check.
    #[cfg(debug_assertions)]
    fn enable_unmarked_and_step(physics: &mut PhysicsWorld, body: RigidBodyHandle) -> Option<String> {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        physics
            .backend
            .v2
            .write()
            .store
            .body_mut(body.to_handle())
            .expect("body record")
            .enabled = true;
        catch_unwind(AssertUnwindSafe(|| {
            physics.step_simulation(Vec3::ZERO, 1.0 / 60.0);
        }))
        .err()
        .map(|panic| *panic.downcast::<String>().expect("a formatted panic message"))
    }

    /// The joint pass builds a missing mirror from the current record. A step with nothing to
    /// drain must still report an unmarked change to that body before the joint pass hides it.
    #[test]
    #[cfg(debug_assertions)]
    fn an_unmarked_change_to_a_jointed_body_trips_the_check_with_nothing_to_drain() {
        let (mut app, _, disabled) = jointed_pair_with_one_disabled();
        let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
        assert_nothing_to_drain(&physics);
        let message = enable_unmarked_and_step(&mut physics, disabled)
            .expect("the unmarked change must trip the dirty-set check");
        assert!(message.contains("changed outside the dirty set"), "{message}");
    }

    /// The same unmarked change in a step that drains a mutation of another body.
    #[test]
    #[cfg(debug_assertions)]
    fn an_unmarked_change_to_a_jointed_body_trips_the_check_beside_a_drained_mutation() {
        use crate::backend::BodyOps;

        let (mut app, free, disabled) = jointed_pair_with_one_disabled();
        let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
        physics.set_body_velocity(free, Vec3::X, Vec3::ZERO);
        assert!(!physics.backend.v2.read().mutations.is_empty());
        let message = enable_unmarked_and_step(&mut physics, disabled)
            .expect("the unmarked change must trip the dirty-set check");
        assert!(message.contains("changed outside the dirty set"), "{message}");
    }

    /// A joint inserted straight into the public joint set queues no mutation. The sensor-only
    /// anchor it needs is built by the joint pass, so its absence before that pass is no error.
    #[test]
    fn a_raw_joint_to_a_sensor_only_anchor_steps_with_nothing_to_drain() {
        let mut app = app();
        let anchor = app
            .world_mut()
            .spawn((
                at(0.0, 5.0, 0.0),
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Sphere { radius: 0.25 },
                    sensor: true,
                    ..Collider::default()
                },
            ))
            .id();
        let bob = app
            .world_mut()
            .spawn((at(0.0, 3.0, 0.0), RigidBody::dynamic(), solid(boxed(0.3))))
            .id();
        run(&mut app, 2);
        let (anchor, bob) = (handle_of(&app, anchor), handle_of(&app, bob));
        let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
        physics.step_simulation(Vec3::ZERO, 1.0 / 60.0);
        #[cfg(debug_assertions)]
        assert_nothing_to_drain(&physics);
        assert!(super::body_get(&physics.backend.v2.read().bodies, anchor.into_raw_parts()).is_none());
        let joint = rapier3d::dynamics::FixedJointBuilder::new()
            .local_anchor2(rapier3d::math::Vector::new(0.0, 2.0, 0.0))
            .build();
        physics.impulse_joints.insert(anchor, bob, joint, true);
        physics.step_simulation(Vec3::ZERO, 1.0 / 60.0);
        assert!(super::body_get(&physics.backend.v2.read().bodies, anchor.into_raw_parts()).is_some());
    }

    /// The core dominance group of `entity`'s mirrored body.
    fn core_dominance(app: &App, entity: Entity) -> i8 {
        let physics = app.world().resource::<PhysicsWorld>();
        let key = handle_of(app, entity).into_raw_parts();
        let v2 = physics.backend.v2.read();
        let mirror = super::body_get(&v2.bodies, key).expect("mirror");
        v2.world.dominance(mirror.id)
    }

    /// A dominance group set straight on a settled rapier body (no other change) must reach the
    /// core: dominance is written per body but is part of no signature or mass input, so only the
    /// written-state fingerprint can see it.
    #[test]
    fn a_dominance_edit_on_an_untouched_body_reaches_the_core() {
        let mut app = app();
        let body = floor_and_box(&mut app, 0.0);
        run(&mut app, 120);
        assert_eq!(core_dominance(&app, body), 0, "precondition: default dominance");
        let handle = handle_of(&app, body);
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .bodies
            .get_mut(handle)
            .expect("rapier body")
            .set_dominance_group(5);
        run(&mut app, 1);
        assert_eq!(
            core_dominance(&app, body),
            5,
            "a dominance edit on an otherwise untouched body did not reach the core"
        );
    }

    /// Ordered facade mutations (`set_body_velocity` vs `apply_body_impulse`) apply in exact
    /// submission order both for immediate reads and after stepping.
    #[test]
    fn ordered_facade_mutations_velocity_and_impulse_depend_on_submission_order() {
        use crate::backend::BodyOps;
        use crate::components::Mass;

        let mut app = app();
        app.insert_resource(crate::PhysicsSettings {
            gravity: Vec3::ZERO,
            ..Default::default()
        });
        let a = app
            .world_mut()
            .spawn((
                at(0.0, 4.0, 0.0),
                RigidBody::dynamic(),
                Mass::Explicit {
                    mass: 2.0,
                    center_of_mass: Vec3::ZERO,
                    principal_inertia: Vec3::ONE,
                },
                solid(boxed(0.5)),
            ))
            .id();
        let b = app
            .world_mut()
            .spawn((
                at(4.0, 4.0, 0.0),
                RigidBody::dynamic(),
                Mass::Explicit {
                    mass: 2.0,
                    center_of_mass: Vec3::ZERO,
                    principal_inertia: Vec3::ONE,
                },
                solid(boxed(0.5)),
            ))
            .id();
        run(&mut app, 1);
        let ha = RigidBodyHandle::from_rapier(handle_of(&app, a));
        let hb = RigidBodyHandle::from_rapier(handle_of(&app, b));
        let mass_a = app
            .world()
            .resource::<PhysicsWorld>()
            .body_mass_info(a)
            .expect("mass a")
            .mass;
        let mass_b = app
            .world()
            .resource::<PhysicsWorld>()
            .body_mass_info(b)
            .expect("mass b")
            .mass;
        assert!((mass_a - mass_b).abs() < 1e-5 && mass_a > 0.0);

        {
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            // A: velocity(4) then impulse(2) -> 4 + 2/m
            physics.set_body_velocity(ha, Vec3::new(4.0, 0.0, 0.0), Vec3::ZERO);
            assert_eq!(
                physics.apply_body_impulse(ha, Vec3::new(2.0, 0.0, 0.0), Vec3::ZERO),
                crate::backend::ImpulseOutcome::Applied
            );
            // B: impulse(2) then velocity(4) -> 4
            assert_eq!(
                physics.apply_body_impulse(hb, Vec3::new(2.0, 0.0, 0.0), Vec3::ZERO),
                crate::backend::ImpulseOutcome::Applied
            );
            physics.set_body_velocity(hb, Vec3::new(4.0, 0.0, 0.0), Vec3::ZERO);

            let immediate_a = physics.body_state(ha).expect("state a").linear.x;
            let immediate_b = physics.body_state(hb).expect("state b").linear.x;
            assert!(
                (immediate_a - (4.0 + 2.0 / mass_a)).abs() < 1e-4,
                "immediate A velocity expected {}, got {immediate_a}",
                4.0 + 2.0 / mass_a
            );
            assert!(
                (immediate_b - 4.0).abs() < 1e-4,
                "immediate B velocity expected 4.0, got {immediate_b}"
            );
        }

        run(&mut app, 1);
        let physics = app.world().resource::<PhysicsWorld>();
        let post_a = physics.body_state(ha).expect("post a").linear.x;
        let post_b = physics.body_state(hb).expect("post b").linear.x;
        assert!(
            (post_a - (4.0 + 2.0 / mass_a)).abs() < 1e-3,
            "post-step A velocity expected {}, got {post_a}",
            4.0 + 2.0 / mass_a
        );
        assert!(
            (post_b - 4.0).abs() < 1e-3,
            "post-step B velocity expected 4.0, got {post_b}"
        );
        assert!(
            post_a > post_b + 0.1,
            "submission order must produce distinct outcomes"
        );
    }

    /// Same-step remove and reuse of a handle slot (same index, new generation) does not leak
    /// queued velocity or stale core bindings onto the newly created body.
    #[test]
    fn ordered_facade_mutations_same_step_remove_and_reuse_preserves_generation_order() {
        use crate::backend::{BodyDesc, BodyOps, ShapeOps};

        let mut app = app();
        app.insert_resource(crate::PhysicsSettings {
            gravity: Vec3::ZERO,
            ..Default::default()
        });
        let first = app
            .world_mut()
            .spawn((at(0.0, 2.0, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id();
        run(&mut app, 2);
        let old_handle = handle_of(&app, first);
        let old_id = RigidBodyHandle::from_rapier(old_handle);

        let placeholder = app.world_mut().spawn_empty().id();
        let new_id = {
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            physics.set_body_velocity(old_id, Vec3::new(25.0, 0.0, 0.0), Vec3::ZERO);
            physics.remove_body_id(old_id);
            let (new_id, _) = physics.insert_body(
                placeholder,
                BodyDesc::Full {
                    body: &RigidBody::dynamic(),
                    mass: None,
                },
                (Vec3::new(5.0, 2.0, 0.0), regia_core::math::Quat::IDENTITY),
            );
            physics
                .insert_shape_collider(placeholder, new_id, &boxed(0.5))
                .expect("collider");
            new_id
        };
        assert_eq!(
            new_id.to_handle().into_raw_parts().0,
            old_handle.into_raw_parts().0,
            "rapier reuses freed slot index"
        );
        assert_ne!(
            new_id.to_handle().into_raw_parts().1,
            old_handle.into_raw_parts().1,
            "reused slot carries a new generation"
        );

        run(&mut app, 2);
        let physics = app.world().resource::<PhysicsWorld>();
        assert!(physics.body_state(old_id).is_none(), "removed generation is dead");
        let new_state = physics.body_state(new_id).expect("new generation is live");
        assert!(
            new_state.linear.length() < 1e-4,
            "removed body's queued velocity leaked into reused generation: {:?}",
            new_state.linear
        );
        assert!(
            (new_state.translation - Vec3::new(5.0, 2.0, 0.0)).length() < 1e-3,
            "reused generation should stay at its spawn pose: {:?}",
            new_state.translation
        );
    }

    /// Interleaving raw compatibility writes (`bodies.get_mut`) and facade mutations (`BodyOps`)
    /// in both orders produces exact submission-order results.
    #[test]
    fn ordered_facade_mutations_interleave_raw_and_facade_edits_in_both_orders() {
        use crate::backend::BodyOps;

        let mut app = app();
        app.insert_resource(crate::PhysicsSettings {
            gravity: Vec3::ZERO,
            ..Default::default()
        });
        let raw_then_facade = app
            .world_mut()
            .spawn((at(0.0, 4.0, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id();
        let facade_then_raw = app
            .world_mut()
            .spawn((at(4.0, 4.0, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id();
        let facade_then_raw_grav = app
            .world_mut()
            .spawn((at(8.0, 4.0, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id();
        run(&mut app, 1);

        let h1 = handle_of(&app, raw_then_facade);
        let h2 = handle_of(&app, facade_then_raw);
        let h3 = handle_of(&app, facade_then_raw_grav);
        let m1 = app
            .world()
            .resource::<PhysicsWorld>()
            .body_mass_info(raw_then_facade)
            .expect("m1")
            .mass;

        {
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            // 1. Raw set_linvel(5) then facade apply_body_impulse(3) -> 5 + 3/m1
            physics
                .bodies
                .get_mut(h1)
                .expect("b1")
                .set_linvel(rapier3d::math::Vector::new(5.0, 0.0, 0.0), true);
            assert_eq!(
                physics.apply_body_impulse(
                    RigidBodyHandle::from_rapier(h1),
                    Vec3::new(3.0, 0.0, 0.0),
                    Vec3::ZERO
                ),
                crate::backend::ImpulseOutcome::Applied
            );

            // 2. Facade apply_body_impulse(3) then raw set_linvel(5) -> 5
            assert_eq!(
                physics.apply_body_impulse(
                    RigidBodyHandle::from_rapier(h2),
                    Vec3::new(3.0, 0.0, 0.0),
                    Vec3::ZERO
                ),
                crate::backend::ImpulseOutcome::Applied
            );
            physics
                .bodies
                .get_mut(h2)
                .expect("b2")
                .set_linvel(rapier3d::math::Vector::new(5.0, 0.0, 0.0), true);

            // 3. Facade set_body_velocity(2) then raw set_gravity_scale(0.5) -> vel stays 2, grav = 0.5
            physics.set_body_velocity(
                RigidBodyHandle::from_rapier(h3),
                Vec3::new(2.0, 0.0, 0.0),
                Vec3::ZERO,
            );
            physics
                .bodies
                .get_mut(h3)
                .expect("b3")
                .set_gravity_scale(0.5, true);
        }

        run(&mut app, 1);
        let physics = app.world().resource::<PhysicsWorld>();
        let v1 = physics
            .body_state(RigidBodyHandle::from_rapier(h1))
            .expect("s1")
            .linear
            .x;
        let v2 = physics
            .body_state(RigidBodyHandle::from_rapier(h2))
            .expect("s2")
            .linear
            .x;
        let v3 = physics
            .body_state(RigidBodyHandle::from_rapier(h3))
            .expect("s3")
            .linear
            .x;
        assert!(
            (v1 - (5.0 + 3.0 / m1)).abs() < 1e-3,
            "raw->facade expected {}, got {v1}",
            5.0 + 3.0 / m1
        );
        assert!((v2 - 5.0).abs() < 1e-3, "facade->raw expected 5.0, got {v2}");
        assert!(
            (v3 - 2.0).abs() < 1e-3,
            "facade vel preserved across raw gravity edit: {v3}"
        );
    }

    /// Ordinary ECS stepping, `WorldQueries`, `stats()`, `state_digest()`, `body_mass_info()`,
    /// and `contact_pairs_with()` never materialize rapier compatibility views (`bodies`,
    /// `colliders`, `islands`, `broad_phase`); explicit raw access materializes on demand and
    /// matches ECS `Transform` bit-for-bit.
    #[test]
    fn ordinary_ecs_step_queries_stats_and_digest_never_materialize_compat_views() {
        use crate::backend::QueryOps;

        let mut app = app();
        let body = floor_and_box(&mut app, 0.0);
        // Also add a sensor so the core query index is exercised by sensor overlaps too.
        app.world_mut().spawn((
            at(0.0, 0.5, 0.0),
            RigidBody::static_body(),
            Collider {
                shape: boxed(1.0),
                sensor: true,
                active_events: crate::ActiveEvents {
                    collision: true,
                    contact_force: false,
                },
                ..Default::default()
            },
        ));
        run(&mut app, 60);

        let handle = handle_of(&app, body);
        let collider = app
            .world()
            .get::<ColliderHandle>(body)
            .expect("collider handle")
            .to_handle();
        let ecs_pos = app.world().get::<Transform>(body).expect("transform").translation;

        let physics = app.world().resource::<PhysicsWorld>();
        let stats = physics.stats();
        assert_eq!(stats.bodies, 3);
        let digest_before = physics.state_digest();
        assert_ne!(digest_before, 0);
        assert!(physics.body_mass_info(body).is_some());

        let scope = crate::backend::QueryScope {
            layers: None,
            from_layer: None,
            layer_mask: Some(u32::MAX),
            exclude_sensors: true,
            complex: false,
            allow: &|_| true,
        };
        let ray = physics.ray_closest(&scope, Vec3::new(0.0, 10.0, 0.0), Vec3::NEG_Y, 20.0);
        assert_eq!(ray.map(|h| h.entity), Some(body));
        let overlaps = physics.overlap_box(&scope, Vec3::splat(-2.0), Vec3::splat(4.0));
        assert!(overlaps.iter().any(|&(_, e)| e == body));
        assert!(
            physics
                .closest_point(&scope, Vec3::new(0.0, 10.0, 0.0), 20.0)
                .is_some()
        );
        let _contacts: usize = physics.contact_pairs_with(collider).count();

        assert!(
            !physics.bodies.compat_allocated(),
            "bodies compat allocated during ordinary ECS lifecycle"
        );
        assert!(
            !physics.colliders.compat_allocated(),
            "colliders compat allocated during ordinary ECS lifecycle"
        );
        assert_eq!(
            physics.bodies.compat_materializations(),
            0,
            "bodies compat materialized"
        );
        assert_eq!(
            physics.colliders.compat_materializations(),
            0,
            "colliders compat materialized"
        );
        assert_eq!(
            physics.islands.compat_materializations(),
            0,
            "islands compat materialized"
        );
        assert_eq!(
            physics.broad_phase.compat_materializations(),
            0,
            "broad_phase compat materialized"
        );

        // O(1) metadata methods on the tracked sets stay on OwnStore without allocating compat.
        assert_eq!(physics.bodies.len(), 3);
        assert!(!physics.bodies.is_empty());
        assert!(physics.bodies.contains(handle));
        assert_eq!(physics.colliders.len(), 3);
        assert!(!physics.colliders.is_empty());
        assert!(physics.colliders.contains(collider));
        assert!(physics.dynamic_island_count() <= 1);
        assert!(!physics.bodies.compat_allocated());
        assert!(!physics.colliders.compat_allocated());

        // Explicit raw read materializes bodies on demand and agrees with ECS Transform bit-for-bit.
        let raw_pos = crate::convert::from_rapier_vec3(physics.bodies.get(handle).expect("rb").translation());
        assert!(physics.bodies.compat_allocated());
        assert_eq!(physics.bodies.compat_materializations(), 1);
        assert_eq!(
            raw_pos.to_array().map(f32::to_bits),
            ecs_pos.to_array().map(f32::to_bits)
        );
        assert_eq!(physics.state_digest(), digest_before);
    }

    /// Full ECS lifecycle (spawn, step, property edits, mass edit, teleport, layer change,
    /// LayerParked, contact_sample, debug_draw::collect_lines, queries, stats, digest, despawn)
    /// never allocates or materializes rapier compatibility sets.
    #[test]
    fn own_store_never_allocates_compat_sets_across_full_ecs_lifecycle() {
        use crate::components::{CollisionLayer, Mass, Teleport};
        use crate::layers::{LayerEntry, LayerFile, PhysicsLayers};
        use regia_scene::layers::LayerParked;
        use regia_scene::prelude::Visibility;

        let mut app = app();
        let layers = PhysicsLayers::from_file(&LayerFile {
            layers: vec![LayerEntry::new(0, "default"), LayerEntry::new(1, "props")],
            collides: vec![
                ("default".to_owned(), "default".to_owned()),
                ("default".to_owned(), "props".to_owned()),
            ],
            queries: vec![
                ("default".to_owned(), "default".to_owned()),
                ("default".to_owned(), "props".to_owned()),
                ("props".to_owned(), "default".to_owned()),
            ],
        })
        .expect("valid layer table");
        app.insert_resource(layers);

        let (_floor, body) = floor_and_box_pair(&mut app, 0.0);
        app.world_mut().entity_mut(body).insert(CollisionLayer::new(1));
        run(&mut app, 15);

        // Edit RigidBody + Mass + Teleport + LayerParked + PhysicsLayers + debug draw + contact sample.
        if let Some(mut rb) = app.world_mut().get_mut::<RigidBody>(body) {
            rb.gravity_scale = 0.75;
            rb.linear_damping = 0.2;
        }
        app.world_mut().entity_mut(body).insert(Mass::Explicit {
            mass: 3.0,
            center_of_mass: Vec3::new(0.0, 0.1, 0.0),
            principal_inertia: Vec3::splat(0.5),
        });
        run(&mut app, 5);
        if let Some(mut tf) = app.world_mut().get_mut::<Transform>(body) {
            tf.translation = Vec3::new(1.0, 2.0, 0.0);
        }
        app.world_mut().entity_mut(body).insert(Teleport);
        run(&mut app, 5);
        app.world_mut().entity_mut(body).insert(LayerParked {
            restore: Visibility::Inherited,
            inherited: false,
        });
        run(&mut app, 2);
        app.world_mut().entity_mut(body).remove::<LayerParked>();
        let layers_updated = PhysicsLayers::from_file(&LayerFile {
            layers: vec![LayerEntry::new(0, "default"), LayerEntry::new(1, "props")],
            collides: vec![("default".to_owned(), "default".to_owned())],
            queries: vec![("default".to_owned(), "default".to_owned())],
        })
        .expect("valid layer table");
        app.insert_resource(layers_updated);
        run(&mut app, 10);

        {
            let physics = app.world().resource::<PhysicsWorld>();
            let mut dbg_lines = Vec::new();
            let _ = crate::debug_draw::collect_lines(
                physics,
                crate::debug_draw::PhysicsDebugKinds::ALL,
                &mut dbg_lines,
            );
            let _ = physics.stats();
            let _ = physics.state_digest();
            let _ = physics.body_mass_info(body);
            let _ = physics.dynamic_island_count();
            assert!(
                !physics.bodies.compat_allocated(),
                "bodies compat must stay unallocated"
            );
            assert!(
                !physics.colliders.compat_allocated(),
                "colliders compat must stay unallocated"
            );
            assert_eq!(physics.bodies.compat_materializations(), 0);
            assert_eq!(physics.colliders.compat_materializations(), 0);
            assert_eq!(physics.islands.compat_materializations(), 0);
            assert_eq!(physics.broad_phase.compat_materializations(), 0);
        }

        // Despawn and verify compat stays unallocated.
        app.world_mut().despawn(body);
        run(&mut app, 2);
        let physics = app.world().resource::<PhysicsWorld>();
        assert!(!physics.bodies.compat_allocated());
        assert!(!physics.colliders.compat_allocated());
        assert_eq!(physics.bodies.len(), 1);
        assert_eq!(physics.colliders.len(), 1);
    }

    /// `PhysicsWorld::islands` reports core sleep and wake state deterministically in handle order
    /// without running rapier's solver.
    #[test]
    fn raw_islands_active_bodies_tracks_core_sleep_and_wake_deterministically() {
        use crate::backend::BodyOps;

        let mut app = app();
        app.world_mut()
            .spawn((at(0.0, -0.5, 0.0), RigidBody::static_body(), solid(slab())));
        let mut boxes = Vec::new();
        for i in 0..4 {
            let e = app
                .world_mut()
                .spawn((
                    at(i as f32 * 2.0, 0.6, 0.0),
                    RigidBody::dynamic(),
                    solid(boxed(0.5)),
                ))
                .id();
            boxes.push(e);
        }
        run(&mut app, 600);
        {
            let physics = app.world().resource::<PhysicsWorld>();
            assert_eq!(physics.islands.num_active_bodies(), 0, "settled boxes must sleep");
            assert_eq!(physics.islands.active_bodies().count(), 0);
        }

        // Wake boxes in reverse order; islands.active_bodies() must report all 4 in ascending
        // handle order.
        let handles: Vec<_> = boxes.iter().map(|&e| handle_of(&app, e)).collect();
        let mut expected: Vec<(u32, u32)> = handles.iter().map(|h| h.into_raw_parts()).collect();
        expected.sort_unstable();
        {
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            for &raw in handles.iter().rev() {
                let h = RigidBodyHandle::from_rapier(raw);
                assert_eq!(
                    physics.apply_body_impulse(h, Vec3::new(3.0, 0.0, 0.0), Vec3::ZERO),
                    crate::backend::ImpulseOutcome::Applied
                );
            }
        }
        run(&mut app, 1);
        let physics = app.world().resource::<PhysicsWorld>();
        let active: Vec<(u32, u32)> = physics
            .islands
            .active_bodies()
            .map(|h| h.into_raw_parts())
            .collect();
        assert_eq!(physics.islands.num_active_bodies(), boxes.len());
        assert_eq!(active, expected);
    }

    /// A parentless static collider inserted straight into `PhysicsWorld::colliders` (as
    /// `add_static_box` and `VehicleSimWorld` do) must mirror into the core, support a falling
    /// dynamic body, report active contact pairs, and update when disabled (ADR-15671).
    #[test]
    fn a_parentless_collider_supports_bodies_reports_contact_and_tracks_edits() {
        let mut app = app();
        let floor = app.world_mut().resource_mut::<PhysicsWorld>().colliders.insert(
            rapier3d::geometry::ColliderBuilder::cuboid(10.0, 0.5, 10.0)
                .translation(rapier3d::math::Vector::new(0.0, -0.5, 0.0)),
        );
        let box_entity = app
            .world_mut()
            .spawn((at(0.0, 0.6, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id();
        run(&mut app, 120);
        let y_resting = rapier_translation(&app, box_entity).y;
        assert!(
            (y_resting - 0.5).abs() < 0.05,
            "box did not rest on the parentless floor (y = {y_resting})"
        );
        let box_collider = collider_of(&app, box_entity);
        let touching = app
            .world()
            .resource::<PhysicsWorld>()
            .contact_pairs_with(box_collider)
            .any(|pair| pair.active && pair.other(box_collider) == floor);
        assert!(
            touching,
            "active contact with the parentless floor was not reported"
        );
        // Disable the parentless floor in place and wake the box: it must fall.
        let box_body = handle_of(&app, box_entity);
        {
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            physics.colliders[floor].set_enabled(false);
            physics.bodies[box_body].wake_up(true);
        }
        run(&mut app, 60);
        let y_fallen = rapier_translation(&app, box_entity).y;
        assert!(
            y_fallen < -1.0,
            "box still rested on a disabled parentless collider (y = {y_fallen})"
        );
    }

    #[test]
    fn raw_impulse_survives_facade_collider_removal_and_compat_read() {
        let mut app = app();
        let (floor_entity, box_entity) = floor_and_box_pair(&mut app, 0.0);
        // Settle once so both bodies are committed in the core world.
        run(&mut app, 2);
        let box_body = handle_of(&app, box_entity);
        let floor_collider = collider_of(&app, floor_entity);
        let x_before = rapier_translation(&app, box_entity).x;
        {
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            let mass = physics.bodies.get(box_body).expect("box body").mass();
            if let Some(rb) = physics.bodies.get_mut(box_body) {
                rb.apply_impulse(rapier3d::math::Vector::new(mass * 12.0, 0.0, 0.0), true);
            }
            // Mirrors `DestructionPhysics::sync` removing an intact collider after
            // `apply_explosions` queued raw impulses on debris bodies.
            physics.remove_collider_raw(floor_collider);
            let vx_after_read = physics.bodies.get(box_body).expect("box body").linvel().x;
            assert!(
                vx_after_read > 10.0,
                "compat materialization clobbered pending raw impulse: vx={vx_after_read}"
            );
        }
        run(&mut app, 5);
        let x_after = rapier_translation(&app, box_entity).x;
        assert!(
            x_after > x_before + 0.5,
            "raw impulse did not reach core step: x_before={x_before}, x_after={x_after}"
        );
    }

    /// Bulk-removing static sensor bodies that raise trigger events while dynamic bodies overlap
    /// them emits `TriggerExit` for every removed overlapping sensor, keeps remaining overlapping
    /// sensors intact, and clears removed proxies from `CoreQueryIndex`.
    #[test]
    fn bulk_remove_static_sensors_with_live_overlaps_emits_trigger_exit_and_updates_query_index() {
        use crate::backend::{QueryOps, QueryScope};
        use crate::events::{TriggerEnter, TriggerExit};

        let mut app = app();
        app.world_mut()
            .spawn((at(0.0, -0.5, 0.0), RigidBody::static_body(), solid(slab())));
        // Dynamic solid body resting on the floor at (0, 0.5, 0).
        let mover = app
            .world_mut()
            .spawn((at(0.0, 0.5, 0.0), RigidBody::dynamic(), solid(boxed(0.5))))
            .id();
        // 16 overlapping static sensors around the mover, plus 16 distant static sensors. Each
        // asks for its trigger events: the step tracks sensor overlaps only while some collider
        // does (ADR-17538).
        let trigger_events = crate::ActiveEvents {
            collision: true,
            contact_force: false,
        };
        let mut overlapping = Vec::new();
        let mut distant = Vec::new();
        for i in 0..16 {
            let s = app
                .world_mut()
                .spawn((
                    at((i as f32 - 7.5) * 0.02, 0.5, 0.0),
                    RigidBody::static_body(),
                    Collider {
                        shape: ColliderShape::Sphere { radius: 0.4 },
                        sensor: true,
                        active_events: trigger_events,
                        ..Collider::default()
                    },
                ))
                .id();
            overlapping.push(s);
        }
        for i in 0..16 {
            let s = app
                .world_mut()
                .spawn((
                    at(40.0 + i as f32, 0.5, 0.0),
                    RigidBody::static_body(),
                    Collider {
                        shape: ColliderShape::Sphere { radius: 0.4 },
                        sensor: true,
                        active_events: trigger_events,
                        ..Collider::default()
                    },
                ))
                .id();
            distant.push(s);
        }

        // Step once to create handles, and once more to evaluate sensor overlaps.
        run(&mut app, 3);

        // Static sensor-only bodies skip core world mirroring.
        {
            let physics = app.world().resource::<PhysicsWorld>();
            let v2 = physics.backend.v2.read();
            for &s in overlapping.iter().chain(distant.iter()) {
                let h = handle_of(&app, s);
                assert!(
                    super::body_get(&v2.bodies, h.into_raw_parts()).is_none(),
                    "static sensor-only body should not allocate a core mirror"
                );
            }
        }

        let entered: Vec<Entity> = app
            .world()
            .resource::<regia_ecs::prelude::Messages<TriggerEnter>>()
            .iter_current_update_messages()
            .map(|e| e.trigger)
            .collect();
        let _ = entered; // Messages are cleared per update; check live sensing set directly.
        {
            let physics = app.world().resource::<PhysicsWorld>();
            let v2 = physics.backend.v2.read();
            assert_eq!(
                v2.sensing.len(),
                overlapping.len(),
                "every overlapping static sensor should be active"
            );
        }

        // Bulk-despawn half of the overlapping sensors and all distant sensors in one tick.
        let removed_overlap: Vec<Entity> = overlapping[..8].to_vec();
        let kept_overlap: Vec<Entity> = overlapping[8..].to_vec();
        for &e in removed_overlap.iter().chain(distant.iter()) {
            app.world_mut().despawn(e);
        }
        // One fixed step processes sync_removed, steps, and flushes TriggerExit messages.
        app.update();

        let exits: Vec<(Entity, Entity)> = app
            .world()
            .resource::<regia_ecs::prelude::Messages<TriggerExit>>()
            .iter_current_update_messages()
            .map(|e| (e.trigger, e.other))
            .collect();
        assert_eq!(
            exits.len(),
            removed_overlap.len(),
            "expected one TriggerExit per removed overlapping sensor, got {exits:?}"
        );
        for &s in &removed_overlap {
            assert!(
                exits.contains(&(s, mover)),
                "missing TriggerExit for removed overlapping sensor {s:?}"
            );
        }
        let physics = app.world().resource::<PhysicsWorld>();
        {
            let v2 = physics.backend.v2.read();
            assert_eq!(
                v2.sensing.len(),
                kept_overlap.len(),
                "only kept overlapping sensors should remain active"
            );
        }
        // Incremental CoreQueryIndex must no longer return removed sensors and still find kept ones.
        let scope = QueryScope {
            layers: None,
            from_layer: None,
            layer_mask: Some(u32::MAX),
            exclude_sensors: false,
            complex: false,
            allow: &|_| true,
        };
        let near = physics.overlap_box(&scope, Vec3::new(-2.0, -0.5, -2.0), Vec3::new(2.0, 2.0, 2.0));
        for &s in &removed_overlap {
            assert!(
                !near.iter().any(|&(_, e)| e == s),
                "removed sensor {s:?} still found in query index"
            );
        }
        for &s in &kept_overlap {
            assert!(
                near.iter().any(|&(_, e)| e == s),
                "kept sensor {s:?} missing from query index"
            );
        }
        let far = physics.overlap_box(&scope, Vec3::new(35.0, -0.5, -2.0), Vec3::new(60.0, 2.0, 2.0));
        assert!(
            far.is_empty(),
            "removed distant sensors still found in query index"
        );
    }

    /// Bulk-removing bodies that are mid-contact (including a static support under sleeping
    /// dynamic bodies) emits `CollisionEnded`, wakes supported dynamic bodies so they fall, and
    /// removes every stale proxy from `CoreQueryIndex`.
    #[test]
    fn bulk_remove_mid_contact_bodies_and_support_emits_collision_ended_and_wakes_sleepers() {
        use crate::backend::{QueryOps, QueryScope};
        use crate::events::CollisionEnded;

        let solid_events = |shape: ColliderShape| Collider {
            shape,
            active_events: crate::ActiveEvents {
                collision: true,
                contact_force: false,
            },
            ..Collider::default()
        };
        let mut app = app();
        let floor = app
            .world_mut()
            .spawn((at(0.0, -0.5, 0.0), RigidBody::static_body(), solid_events(slab())))
            .id();
        // A stack of boxes resting on the floor; settle until contacts are established and asleep.
        let lower = app
            .world_mut()
            .spawn((at(0.0, 0.5, 0.0), RigidBody::dynamic(), solid_events(boxed(0.5))))
            .id();
        let upper = app
            .world_mut()
            .spawn((at(0.0, 1.55, 0.0), RigidBody::dynamic(), solid_events(boxed(0.5))))
            .id();
        // Side-by-side contact pair removed mid-contact.
        let side_a = app
            .world_mut()
            .spawn((at(4.0, 0.5, 0.0), RigidBody::dynamic(), solid_events(boxed(0.5))))
            .id();
        let side_b = app
            .world_mut()
            .spawn((at(4.0, 1.55, 0.0), RigidBody::dynamic(), solid_events(boxed(0.5))))
            .id();

        run(&mut app, 180);
        let upper_y_before = rapier_translation(&app, upper).y;

        // Bulk-remove floor, lower, and side_a while mid-contact.
        app.world_mut().despawn(floor);
        app.world_mut().despawn(lower);
        app.world_mut().despawn(side_a);

        // One step drains removals and emits CollisionEnded.
        app.update();
        let ended: Vec<(Entity, Entity)> = app
            .world()
            .resource::<regia_ecs::prelude::Messages<CollisionEnded>>()
            .iter_current_update_messages()
            .map(|e| (e.entity_a, e.entity_b))
            .collect();
        let pair_ended = |x: Entity, y: Entity| ended.contains(&(x, y)) || ended.contains(&(y, x));
        assert!(
            pair_ended(upper, lower),
            "missing CollisionEnded for (upper, lower): {ended:?}"
        );
        assert!(
            pair_ended(side_a, side_b),
            "missing CollisionEnded for (side_a, side_b): {ended:?}"
        );

        // Step further: upper and side_b must have woken and fallen freely.
        run(&mut app, 60);
        let upper_y_after = rapier_translation(&app, upper).y;
        assert!(
            upper_y_after < upper_y_before - 1.0,
            "upper body did not fall after bulk support removal: before={upper_y_before}, after={upper_y_after}"
        );

        let physics = app.world().resource::<PhysicsWorld>();
        let scope = QueryScope {
            layers: None,
            from_layer: None,
            layer_mask: Some(u32::MAX),
            exclude_sensors: true,
            complex: false,
            allow: &|_| true,
        };
        let hits = physics.overlap_box(&scope, Vec3::splat(-30.0), Vec3::splat(30.0));
        for gone in [floor, lower, side_a] {
            assert!(
                !hits.iter().any(|&(_, e)| e == gone),
                "removed body {gone:?} still present in CoreQueryIndex"
            );
        }
        assert!(hits.iter().any(|&(_, e)| e == upper));
        assert!(hits.iter().any(|&(_, e)| e == side_b));
    }

    /// A static body without solid colliders still builds its core anchor on demand when a joint
    /// attaches to it, so the joint constrains dynamic bodies normally.
    #[test]
    fn static_sensor_only_body_with_joint_builds_core_anchor_on_demand() {
        let mut app = app();
        let anchor = app
            .world_mut()
            .spawn((
                at(0.0, 5.0, 0.0),
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Sphere { radius: 0.25 },
                    sensor: true,
                    ..Collider::default()
                },
            ))
            .id();
        let bob = app
            .world_mut()
            .spawn((at(0.0, 3.0, 0.0), RigidBody::dynamic(), solid(boxed(0.3))))
            .id();
        run(&mut app, 2);
        app.world_mut().entity_mut(bob).insert(Joint {
            kind: JointKind::Fixed,
            connected: anchor,
            anchor: Vec3::ZERO,
            connected_anchor: Vec3::new(0.0, -2.0, 0.0),
            break_force: 0.0,
        });
        run(&mut app, 60);
        let bob_y = rapier_translation(&app, bob).y;
        assert!(
            (bob_y - 3.0).abs() < 0.25,
            "joint to static sensor-only anchor did not hold bob (y = {bob_y})"
        );
    }

    /// Clearing a persistent force clears it in the compatibility body too: that body is what
    /// typed readers and the raw-edit path see, and a stale force there would come back.
    #[test]
    fn a_cleared_force_leaves_the_compat_body() {
        use crate::components::ExternalForce;
        let mut app = app();
        let body = app
            .world_mut()
            .spawn((
                at(0.0, 10.0, 0.0),
                RigidBody::dynamic(),
                solid(boxed(0.5)),
                ExternalForce {
                    force: Vec3::new(5.0, 0.0, 0.0),
                    torque: Vec3::new(0.0, 2.0, 0.0),
                },
            ))
            .id();
        run(&mut app, 4);
        let handle = handle_of(&app, body);
        let user = |app: &App| {
            let physics = app.world().resource::<PhysicsWorld>();
            let rb = &physics.bodies[handle];
            (rb.user_force().x, rb.user_torque().y)
        };
        assert_eq!(user(&app), (5.0, 2.0));
        app.world_mut().entity_mut(body).remove::<ExternalForce>();
        run(&mut app, 4);
        assert_eq!(user(&app), (0.0, 0.0));
    }

    /// A collider without a body queues no body mutation, so a steady world takes the fast path
    /// when one arrives or changes: its event flags must reach the event sets all the same.
    #[test]
    fn a_bodyless_collider_in_a_steady_world_raises_events() {
        use crate::events::RawEvent;
        use rapier3d::geometry::ColliderBuilder;
        use rapier3d::math::Vector;
        for (events_at_insert, sensor) in [(true, false), (true, true), (false, false)] {
            let mut physics = PhysicsWorld::default();
            let ball = physics
                .spawn_body(&crate::BodyDescriptor::dynamic().with_translation(Vec3::new(0.0, 3.0, 0.0)));
            physics
                .spawn_collider(&crate::ColliderDescriptor::ball(0.5), Some(ball))
                .expect("ball");
            let step = |physics: &mut PhysicsWorld| {
                physics.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
            };
            for _ in 0..5 {
                step(&mut physics);
            }
            let flags = rapier3d::pipeline::ActiveEvents::COLLISION_EVENTS;
            let mut slab = ColliderBuilder::cuboid(20.0, 0.5, 20.0)
                .translation(Vector::new(0.0, -0.5, 0.0))
                .sensor(sensor);
            if events_at_insert {
                slab = slab.active_events(flags);
            }
            let slab = physics.colliders.insert(slab);
            step(&mut physics);
            if !events_at_insert {
                physics
                    .colliders
                    .get_mut(slab)
                    .expect("slab")
                    .set_active_events(flags);
            }
            let mut started = 0;
            for _ in 0..55 {
                step(&mut physics);
                started += physics
                    .event_buffer
                    .drain()
                    .iter()
                    .filter(|event| matches!(event, RawEvent::Pair { started: true, .. }))
                    .count();
            }
            assert_eq!(started, 1, "events at insert {events_at_insert}, sensor {sensor}");
        }
    }

    /// `ContactForce::total_force` is the pair's total: a compound resting on two feet raises one
    /// event a step holding its whole weight, not one event per foot.
    #[test]
    fn a_compound_on_two_feet_reports_one_total_force() {
        use crate::components::ActiveEvents;
        use crate::events::ContactForce;
        let mut app = app();
        app.world_mut()
            .spawn((at(0.0, -0.5, 0.0), RigidBody::static_body(), solid(slab())));
        let foot = ColliderShape::Box {
            half_extents: Vec3::new(0.25, 0.25, 0.25),
        };
        app.world_mut().spawn((
            at(0.0, 0.25, 0.0),
            RigidBody {
                can_sleep: false,
                ..RigidBody::dynamic()
            },
            Collider {
                active_events: ActiveEvents {
                    collision: false,
                    contact_force: true,
                },
                ..solid(ColliderShape::Compound {
                    shapes: vec![(at(-1.0, 0.0, 0.0), foot.clone()), (at(1.0, 0.0, 0.0), foot)],
                })
            },
        ));
        run(&mut app, 120);
        // Two cubes of side 0.5 at the default density of 1.
        let weight = 2.0 * 0.125 * 9.81;
        for _ in 0..5 {
            app.update();
            let forces: Vec<f32> = app
                .world()
                .resource::<regia_ecs::prelude::Messages<ContactForce>>()
                .iter_current_update_messages()
                .map(|m| m.total_force)
                .collect();
            assert_eq!(forces.len(), 1, "{forces:?}");
            assert!(
                (forces[0] - weight).abs() < 0.05 * weight,
                "{forces:?} vs {weight}"
            );
        }
    }
}
