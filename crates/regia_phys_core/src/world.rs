// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/physics_world.c, src/contact.c, src/body.c, src/shape.c and src/solver.c (b3FinalizeBodiesTask, b3SolverStage sleep pass),
// MIT licence.
//
// MIT License
//
// Copyright (c) 2026 Erin Catto
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
//! The world: bodies, contacts, islands and solver sets, and the step.
//!
//! A step runs the stages in a fixed order:
//!
//! 0. **Displace.** Queued [`crate::field::HeightDeltaEdit`]s are applied to their target
//!    [`Shape::HeightField`] bodies in queue order, and attached analytic waves advance to
//!    `step_count + 1`. Each modified height field refreshes its bounds and invalidates contact
//!    recycling on its live contacts; every sleeping body whose fat AABB overlaps any dirty cell's
//!    world wake box is woken in ascending [`BodyId`] order, and the strictly ascending
//!    [`crate::field::DirtyCell`] list is published through [`World::last_dirty_cells`].
//! 1. **Pairs.** The broadphase reports overlapping fat boxes; a pair without a contact gets one.
//! 2. **Collide.** Every awake contact (graph colors, then the awake set's non-touching list) reruns
//!    the narrowphase. Contacts whose fat boxes separated are destroyed; contacts that started or
//!    stopped touching move into or out of the constraint graph and the island graph, in contact-id
//!    order.
//! 3. **Solve.** The pending island split, the soft-step substeps ([`crate::solver`]), then finalize:
//!    positions, sleep timers, the fast-body test and the boxes.
//! 4. **Sleep.** Every awake island whose bodies all rested for [`TIME_TO_SLEEP`] moves to a new
//!    sleeping set; a touch from an awake body wakes the whole set.
//!
//! Everything a step keeps is in [`World`]'s [`Snapshot`](crate::Snapshot) and [`StateHash`]; nothing
//! iterates a hash container and every list is in id or insertion order, so a [`Mode::Strict`] step is
//! bit-identical on every supported target.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::collections::BTreeSet;
use std::fmt;
use std::iter::FusedIterator;
use std::sync::{Arc, Mutex};

use crate::body::{
    Body, BodyDef, BodyType, Filter, MAX_QUERY_GEOMETRY_OVERHANG, MassSource, Material, MotionLocks, NULL,
    ShapeRole,
};
use crate::broad::Proxy;
use crate::ccd::{ContinuousHitEvent, ContinuousSensorHit, ContinuousStats, ContinuousTargets};
use crate::constants::{
    CONTACT_RECYCLE_DISTANCE, GRAPH_COLOR_COUNT, HUGE, OVERFLOW_INDEX, PI, SPECULATIVE_DISTANCE,
    TIME_TO_SLEEP,
};
use crate::contact::sim::{
    CollideSettings, ContactShape, DeferredShapes, RELATIVE_TRANSFORM_VALID, SIM_DISJOINT, SIM_RECYCLE_HINT,
    SIM_RECYCLED, SIM_STARTED_TOUCHING, SIM_STOPPED_TOUCHING, SIM_TOUCHING, has_pair_function,
};
use crate::contact::{Contact, Manifold, contact_body, contact_shape};
use crate::det_math::{DetMath, Mode, PinnedLibm};
use crate::event::{
    BodyEvents, BodyMoveEvent, ContactBeginTouchEvent, ContactEndTouchEvent, ContactEvents, ContactHitEvent,
    EventBuffers, SensorEvents, ShapeId, SleepEvents,
};
use crate::field::{DirtyCell, HeightDeltaEdit, HeightDeltaHook};
use crate::float::{det_max, det_min};
use crate::geom::planar::{
    PlanarDef, planar_shape_mass, project_planar_angular, project_planar_linear, project_planar_quat,
    project_planar_transform, shape_is_planar,
};
use crate::geom::shape::{MassData, Shape};
use crate::geom::tri_source::HeightField;
use crate::graph::{BitSet, ConstraintGraph};
use crate::hash::{Mix, StateHash};
use crate::island::{AWAKE_SET, DISABLED_SET, FIRST_SLEEPING_SET, IdPool, Island, STATIC_SET, SolverSet};
use crate::joint::{
    ConeJointDef, DistanceJointDef, GearJointDef, Joint, JointDef, JointError, JointEvent, JointId,
    JointKind, JointSet, JointType, MotorJointDef, MotorSettings, MotorState, PathJointDef,
    PrismaticJointDef, PulleyJointDef, RackAndPinionJointDef, RevoluteJointDef, SixDofJointDef,
    SphericalJointDef, SwingTwistJointDef, WeldJointDef, WheelJointDef,
    part::{SwingTwistPart, swing_twist_x, twist_angle_x},
    swing_angle, twist_angle, valid_unit_quaternion,
};
use crate::linalg::{Aabb, Mat3, Quaternion, Transform, Vec3};
use crate::narrow::hull::transform_aabb;
use crate::narrow::vec_math::{invert_transform, mul_transforms};
use crate::pairs::TreeBroadPhase;
use crate::sensor::{Sensor, Visitor, is_convex, overlap_shapes};
use crate::solver::sync_buf::SyncSlice;
use crate::solver::tasks::{
    MAX_WORKERS, SerialExecutor, TaskExecutor, block_partition_with_factor, with_fast_executor,
};
use crate::solver::wide::dispatch::SolverScratch;
use crate::solver::wide::lanes::{SimdWidth, prefetch_offset, prefetch_read};
use crate::solver::{self, BodyState, SolveStats, StepContext};

/// The stiffest contact a step uses, as a fraction of its substep rate: [`WorldDef::contact_hertz`] is
/// clamped to this times `substeps / dt` ([`WorldDef::max_contact_hertz`]).
pub const CONTACT_HERTZ_PER_SUBSTEP_RATE: f32 = 0.125;

/// World settings (Box3D's `b3WorldDef`, the parts a contact-only world uses).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldDef {
    /// Gravity (m/s²).
    pub gravity: Vec3,
    /// Approach speed above which contact hit events fire (m/s, Box3D `hitEventThreshold`, default 1.0).
    pub hit_event_threshold: f32,
    /// Approach speed above which restitution applies (m/s).
    pub restitution_threshold: f32,
    /// Restitution passes after the substeps.
    pub restitution_iterations: usize,
    /// The largest speed the solver pushes overlapping shapes apart at (m/s). A body found overlapping,
    /// however deep, leaves no faster than this: the relax stage removes the push-out velocity, so it
    /// moves the position only. The cap holds at each contact point; with several points the centre can
    /// move a few percent faster while it is pushed out. Negative or NaN is used as `0` (no push-out).
    pub contact_speed: f32,
    /// Contact stiffness (Hz) of the soft contact spring.
    ///
    /// **Safe range: `0 ..= substep_rate / 8`**, where `substep_rate = substeps / dt` (240 Hz at 60 Hz
    /// steps of 4 substeps, a 30 Hz limit, which the default sits at). Contacts with a static body use
    /// twice this stiffness, so they stay within a quarter of the substep rate. The step clamps the
    /// request into the range ([`WorldDef::effective_contact_hertz`]); a negative or NaN request is used
    /// as `0`, which turns the push-out off. The limit moves with `dt` and `substeps`, so the clamp is
    /// applied each step rather than when the world is made.
    ///
    /// Within the range the soft contact adds no energy beyond the push-out bound of `contact_speed`:
    /// drops gain no height and deep starts leave no faster than `contact_speed` for any request from
    /// 5 Hz to 10⁶ Hz at 1 to 8 substeps (`tests/energy_acceptance.rs`).
    pub contact_hertz: f32,
    /// Contact damping ratio. Negative or NaN is used as `0`.
    pub contact_damping_ratio: f32,
    /// Linear speed cap (m/s). The ported default is 400 m/s; a faster body is clamped to the cap at the
    /// end of each substep's velocity stage, so it leaves the step at the cap, and a scene that needs
    /// faster bodies raises it.
    pub max_linear_speed: f32,
    /// Lets resting islands sleep.
    pub enable_sleep: bool,
    /// Starts each step from last step's impulses.
    pub enable_warm_starting: bool,
    /// Runs continuous collision (fast-body sweeps and bullet time-of-impact; see [`crate::ccd`]).
    pub enable_continuous: bool,
    /// Substeps per step.
    pub substeps: usize,
    /// Strict or Fast.
    pub mode: Mode,
    /// Puts every contact in the overflow color (a debugging and test switch, Box3D's
    /// `B3_FORCE_OVERFLOW`).
    ///
    /// The solve order changes, so the switch can change the state hash; in [`Mode::Fast`] overflow
    /// contacts also leave the wide kernel for the per-contact scalar solver.
    pub force_overflow: bool,
    /// Optional planar (2D XY) simulation settings (ADR-15433).
    ///
    /// When `Some`, the world confines motion to the XY plane (`z = 0`, pure-Z rotation),
    /// dispatches narrowphase pairs to 2D planar contact functions (`normal.z == 0`,
    /// `anchor.z == 0`, at most two points per manifold), computes areal mass properties
    /// independent of Z slab thickness, and rejects non-planar shapes and poses. When `None` (the
    /// default), 3D simulation, snapshots, and state hashes are bit-identical to pre-planar worlds.
    pub planar: Option<PlanarDef>,
}

/// Local execution settings for [`Mode::Fast`] steps.
///
/// These settings are absent from simulation state, snapshots and [`StateHash`]. Solver width,
/// worker count and `wide_solver` change packaging while preserving the scalar row arithmetic.
/// A newly restored world starts from [`ExecConfig::default`]; restoring into an existing world
/// retains that world's settings. [`Mode::Strict`] ignores these settings: it uses the
/// bit-identical 4-wide SIMD backend (SSE2 on `x86_64`, NEON on `aarch64`, scalar fallback
/// elsewhere), wide hull SAT, and one thread without invoking the task executor. Non-default solve
/// schedules use the scalar stages in both modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecConfig {
    /// Group supported contact rows into wide lanes in [`Mode::Fast`] (default `true`).
    /// Turning this off selects scalar rows with the same arithmetic and graph order.
    pub wide_solver: bool,
    /// Worker threads for wide [`Mode::Fast`] steps (default `1`, single-threaded; clamped to 1
    /// through 64 and to the executor's concurrency).
    pub worker_count: usize,
    /// Wide SIMD lane backend for wide [`Mode::Fast`] steps (default [`SimdWidth::Auto`]).
    pub simd_width: SimdWidth,
    /// Use the scalar hull SAT in Fast mode while retaining the selected solver lanes and workers.
    /// Default `false`; Strict always uses the bit-identical wide SAT and ignores this setting.
    pub force_scalar_sat: bool,
    /// Fewest awake contacts for which a [`Mode::Fast`] step hands contact updates (narrowphase) to
    /// the workers (default [`MIN_PARALLEL_COLLISIONS`]). Smaller steps update them inline.
    pub min_parallel_collisions: usize,
    /// Fewest solver contacts for which a [`Mode::Fast`] step hands the solver stages to the workers
    /// (default [`MIN_PARALLEL_CONTACTS`]). Smaller steps solve inline.
    pub min_parallel_contacts: usize,
}

/// Default of [`ExecConfig::min_parallel_collisions`]. Splitting contact updates over four or
/// eight workers lost time or stayed within noise below about 1500 contacts and gained from about
/// 3000 on both measured desktop CPUs (see ADR-16071).
pub const MIN_PARALLEL_COLLISIONS: usize = 2048;

/// Default of [`ExecConfig::min_parallel_contacts`]. A solver contact costs far less than a contact
/// update, and splitting the solver gave no consistent gain at any measured size up to about 3500
/// solver contacts (see ADR-16071).
pub const MIN_PARALLEL_CONTACTS: usize = 4096;

/// Time spent in each stage of the last [`World::step`], in the unit of the clock given to
/// [`World::set_stage_clock`]. All zero without a clock. Local output: absent from simulation
/// state, snapshots and [`StateHash`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageTimes {
    /// Broadphase: proxy updates, pair search, contact creation and removal.
    pub broadphase: u64,
    /// Narrowphase: contact updates and their begin and end transitions.
    pub narrowphase: u64,
    /// Constraint solver: island split, constraint preparation, substeps and impulse storage.
    pub solver: u64,
    /// Final poses and bounds, hit events, continuous collision and sleeping.
    pub finalize: u64,
    /// Sensor overlaps and event buffers.
    pub events: u64,
}

impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            wide_solver: true,
            worker_count: 1,
            simd_width: SimdWidth::Auto,
            force_scalar_sat: false,
            min_parallel_collisions: MIN_PARALLEL_COLLISIONS,
            min_parallel_contacts: MIN_PARALLEL_CONTACTS,
        }
    }
}

impl Default for WorldDef {
    fn default() -> Self {
        Self {
            gravity: Vec3::new(0.0, -10.0, 0.0),
            hit_event_threshold: 1.0,
            restitution_threshold: 1.0,
            restitution_iterations: 2,
            contact_speed: 3.0,
            contact_hertz: 30.0,
            contact_damping_ratio: 10.0,
            max_linear_speed: 400.0,
            enable_sleep: true,
            enable_warm_starting: true,
            enable_continuous: true,
            substeps: 4,
            mode: Mode::Strict,
            force_overflow: false,
            planar: None,
        }
    }
}

impl WorldDef {
    /// The stiffest contact (Hz) a step of `dt` seconds uses: an eighth of the substep rate
    /// `substeps / dt` (`substeps` of `0` runs one). A `dt` of zero or less gives `0`.
    #[must_use]
    pub fn max_contact_hertz(&self, dt: f32) -> f32 {
        let substeps = self.substeps.max(1);
        let inv_dt = if dt > 0.0 { 1.0 / dt } else { 0.0 };
        CONTACT_HERTZ_PER_SUBSTEP_RATE * (substeps as f32 * inv_dt)
    }

    /// The contact stiffness (Hz) a step of `dt` seconds uses: [`WorldDef::contact_hertz`] clamped
    /// to `0 ..= max_contact_hertz(dt)`, a negative or NaN request as `0`.
    #[must_use]
    pub fn effective_contact_hertz(&self, dt: f32) -> f32 {
        if self.contact_hertz > 0.0 {
            det_min(self.contact_hertz, self.max_contact_hertz(dt))
        } else {
            0.0
        }
    }
}

/// One live touching contact borrowed from the contact array ([`World::touching_contact`]).
///
/// Unlike [`TouchingPair`], this holds the contact's manifolds in place, so a per-step reader
/// does not allocate a pair list or a manifold list.
#[derive(Clone, Copy, Debug)]
pub struct TouchingContact<'a> {
    /// The lower body of the pair.
    pub body_a: BodyId,
    /// Compound child index on `body_a` (`-1` when it is not a compound).
    pub child_a: i32,
    /// The higher body of the pair.
    pub body_b: BodyId,
    /// Compound child index on `body_b` (`-1` when it is not a compound).
    pub child_b: i32,
    /// Normal impulse the contact applied over the last step (N·s), summed the same way as
    /// [`TouchingPair::normal_impulse`].
    pub normal_impulse: f32,
    /// `true` when the contact's shape A is on `body_b`. See [`World::touching_contact`].
    pub flipped: bool,
    /// The contact's active manifolds, in the contact's own shape order.
    pub manifolds: &'a [Manifold],
}

/// Slop rule for locked-anchor position projection.
#[derive(Clone, Copy)]
enum AnchorSlop {
    /// Leave errors with squared length `<= slop_sq` alone; close larger errors in full.
    FullAbove { slop_sq: f32 },
    /// Leave errors with length `<= deadband` alone; close only the excess beyond `deadband`.
    ExcessBeyond { deadband: f32 },
    /// Apply `ExcessBeyond { deadband }` when either movable endpoint has a touching non-partner
    /// sticking solid contact, and `FullAbove { slop_sq }` otherwise (ADR-15914).
    ContactExcessBeyond { slop_sq: f32, deadband: f32 },
}

/// One touching contact, as listed by [`World::touching_pairs`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchingPair {
    /// The lower body of the pair.
    pub body_a: BodyId,
    /// Compound child index on `body_a` (`-1` when it is not a compound).
    pub child_a: i32,
    /// The higher body of the pair.
    pub body_b: BodyId,
    /// Compound child index on `body_b` (`-1` when it is not a compound).
    pub child_b: i32,
    /// Normal impulse the contact applied over the last step (N·s).
    pub normal_impulse: f32,
    /// `true` when the contact's shape A (the higher-ranked shape kind) is on `body_b`. The
    /// manifolds [`World::contacts_between`] returns keep the contact's own order, so their normals
    /// then point from `body_b` to `body_a` and each point's `anchor_a` is relative to `body_b`'s
    /// center of mass.
    pub flipped: bool,
}

/// A body slot index, without a generation counter.
///
/// Destroying a body invalidates its id for that body's lifetime. A later creation may reuse the
/// same slot; retain [`ShapeId`] and check [`World::is_shape_alive`] to validate event identities
/// across destruction. A `BodyId` alone identifies whichever body currently occupies the slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BodyId(i32);

impl BodyId {
    /// The body's slot index.
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// Construct a body handle from a zero-based slot index (for [`World::create_body_with_id`]).
    #[inline]
    pub const fn from_index(index: u32) -> Self {
        Self(index as i32)
    }

    #[inline]
    pub(crate) const fn raw(self) -> i32 {
        self.0
    }

    #[inline]
    pub(crate) const fn from_raw(raw: i32) -> Self {
        Self(raw)
    }
}

impl StateHash for BodyId {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(i64::from(self.0) as u64);
    }
}

/// A read-only view of a live contact in a [`World`], yielded by [`World::contacts`].
#[derive(Clone, Copy, Debug)]
pub struct ContactView<'a> {
    /// The contact's slot id in the world's contact array.
    pub id: u32,
    /// Body carrying shape A.
    pub body_a: BodyId,
    /// Body carrying shape B.
    pub body_b: BodyId,
    /// Compound child index on body A, or `None` when body A is not a compound.
    pub child_a: Option<u32>,
    /// Compound child index on body B, or `None` when body B is not a compound.
    pub child_b: Option<u32>,
    /// Whether the pair is touching (has at least one manifold with points).
    pub touching: bool,
    /// The constraint-graph color index while awake and touching (`Some(`[`OVERFLOW_INDEX`]`)`
    /// for the overflow color), or `None` when not touching, disabled, or sleeping.
    pub color: Option<usize>,
    /// The contact's active manifolds in solver order (empty when not touching; more than one for
    /// mesh and height-field contacts).
    pub manifolds: &'a [Manifold],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContactsPhase {
    Overflow,
    Colors,
    Sets,
    Done,
}

/// Zero-allocation iterator over every live contact of a [`World`], yielding awake touching
/// contacts first in solve order (the overflow color [`OVERFLOW_INDEX`], then colors
/// `0..OVERFLOW_INDEX` in index order), followed by not-touching, disabled, and sleeping contacts
/// in solver-set order.
#[derive(Clone, Debug)]
pub struct Contacts<'a> {
    world: &'a World,
    phase: ContactsPhase,
    group_index: usize,
    item_index: usize,
}

impl<'a> Contacts<'a> {
    fn new(world: &'a World) -> Self {
        Self {
            world,
            phase: ContactsPhase::Overflow,
            group_index: 0,
            item_index: 0,
        }
    }

    fn view(&self, contact_id: i32) -> ContactView<'a> {
        let c = &self.world.contacts[contact_id as usize];
        ContactView {
            id: contact_id as u32,
            body_a: BodyId(c.body_a()),
            body_b: BodyId(c.body_b()),
            child_a: (c.child_a != NULL).then_some(c.child_a as u32),
            child_b: (c.child_b != NULL).then_some(c.child_b as u32),
            touching: c.touching,
            color: (c.color_index != NULL).then_some(c.color_index as usize),
            manifolds: c.sim.manifolds(),
        }
    }
}

impl<'a> Iterator for Contacts<'a> {
    type Item = ContactView<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.phase {
                ContactsPhase::Overflow => {
                    let list = &self.world.graph.colors[OVERFLOW_INDEX].contacts;
                    if let Some(&id) = list.get(self.item_index) {
                        self.item_index += 1;
                        return Some(self.view(id));
                    }
                    self.phase = ContactsPhase::Colors;
                    self.group_index = 0;
                    self.item_index = 0;
                }
                ContactsPhase::Colors => {
                    while self.group_index < OVERFLOW_INDEX {
                        let list = &self.world.graph.colors[self.group_index].contacts;
                        if let Some(&id) = list.get(self.item_index) {
                            self.item_index += 1;
                            return Some(self.view(id));
                        }
                        self.group_index += 1;
                        self.item_index = 0;
                    }
                    self.phase = ContactsPhase::Sets;
                    self.group_index = 0;
                    self.item_index = 0;
                }
                ContactsPhase::Sets => {
                    while self.group_index < self.world.sets.len() {
                        let set = &self.world.sets[self.group_index];
                        if set.alive
                            && let Some(&id) = set.contacts.get(self.item_index)
                        {
                            self.item_index += 1;
                            return Some(self.view(id));
                        }
                        self.group_index += 1;
                        self.item_index = 0;
                    }
                    self.phase = ContactsPhase::Done;
                }
                ContactsPhase::Done => return None,
            }
        }
    }
}

impl FusedIterator for Contacts<'_> {}

/// Why [`World::create_body`] or [`World::create_body_with_id`] refused a body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyError {
    /// A plane is a half-space with no mass; a dynamic body may not carry one (a static or kinematic
    /// body may).
    PlaneNeedsStatic,
    /// A position, rotation, velocity or shape size is not finite, or a size is not positive.
    InvalidDefinition,
    /// The requested [`BodyId`] slot is occupied, out of range, or retired after generation exhaustion.
    IdInUse,
    /// The shape sets both `is_sensor` and the `QueryOnly` role.
    SensorAndQueryOnly,
    /// The query geometry is invalid, or its box extends more than
    /// [`MAX_QUERY_GEOMETRY_OVERHANG`] past the simple geometry box.
    QueryGeometryOutOfBounds,
    /// [`BodyDef::start_asleep`] is set on a body that is not dynamic or has `enable_sleep` off.
    StartAsleepNotAllowed,
    /// A planar world (`WorldDef::planar.is_some()`) received a non-planar shape (for example, a
    /// general 3D hull not constructed as a planar prism, a height field, or an off-plane circle
    /// or capsule).
    NonPlanarShape,
    /// A planar world (`WorldDef::planar.is_some()`) received a body pose outside the XY plane
    /// (`position.z != 0.0` or non-zero quaternion X/Y components).
    NonPlanarPose,
}

impl fmt::Display for BodyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PlaneNeedsStatic => f.write_str("a plane shape needs a static or kinematic body"),
            Self::InvalidDefinition => {
                f.write_str("the body definition has a non-finite value or a non-positive size")
            }
            Self::IdInUse => f.write_str("the requested body id is already in use or invalid"),
            Self::SensorAndQueryOnly => f.write_str("a shape may not be both a sensor and query-only"),
            Self::QueryGeometryOutOfBounds => {
                f.write_str("the query geometry is invalid or extends too far past the simple geometry")
            }
            Self::StartAsleepNotAllowed => {
                f.write_str("only a dynamic body with sleep enabled can start asleep")
            }
            Self::NonPlanarShape => {
                f.write_str("planar worlds accept only planar prisms, circles, capsules, half-spaces, outlines, and planar compounds")
            }
            Self::NonPlanarPose => {
                f.write_str("planar worlds require position.z == 0 and a pure-Z rotation")
            }
        }
    }
}

impl std::error::Error for BodyError {}

/// Why [`World::set_body_scale`] or [`World::set_body_geometry`] refused a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScaleError {
    /// The body id is out of range or the body is destroyed.
    NotFound,
    /// A scale component is not finite or not positive, or a rescaling mass override is not a
    /// usable mass at that scale (it overflows).
    InvalidScale,
    /// Spheres and capsules take only a uniform scale.
    NonUniformOnRound,
    /// Half-spaces, height fields and compounds cannot be scaled.
    Unsupported,
    /// The scaled or replacement geometry is degenerate, or a dynamic body was given a
    /// static-only shape.
    InvalidGeometry,
}

impl fmt::Display for ScaleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFound => "no live body has this id",
            Self::InvalidScale => {
                "a scale component is not finite or not positive, or the rescaled mass override overflows"
            }
            Self::NonUniformOnRound => "spheres and capsules take only a uniform scale",
            Self::Unsupported => "half-spaces, height fields and compounds cannot be scaled",
            Self::InvalidGeometry => "the scaled or replacement geometry is not valid for this body",
        })
    }
}

impl std::error::Error for ScaleError {}

/// Whether `data` can be a dynamic body's mass: positive finite mass with finite inverse, finite
/// center and inertia, and finite inverse inertia.
fn mass_data_is_usable(data: &MassData) -> bool {
    if !(data.mass.is_finite()
        && data.mass > 0.0
        && (1.0 / data.mass).is_finite()
        && data.center.is_finite()
        && data.inertia.cx.is_finite()
        && data.inertia.cy.is_finite()
        && data.inertia.cz.is_finite())
    {
        return false;
    }
    let inv = data.inertia.inverse();
    inv.cx.is_finite() && inv.cy.is_finite() && inv.cz.is_finite()
}

/// The geometry `base` takes at `scale`: sphere and capsule radii and centers scale uniformly,
/// hull points and mesh scales scale per axis. A hull is rebuilt from its scaled face fans so its
/// planes, volume and inertia match the new points.
fn scaled_geometry(base: &Shape, scale: Vec3) -> Result<Shape, ScaleError> {
    let uniform = scale.x.to_bits() == scale.y.to_bits() && scale.y.to_bits() == scale.z.to_bits();
    let mul = |v: Vec3| Vec3::new(v.x * scale.x, v.y * scale.y, v.z * scale.z);
    match base {
        Shape::Sphere(sphere) => {
            if !uniform {
                return Err(ScaleError::NonUniformOnRound);
            }
            Ok(Shape::sphere(mul(sphere.center), sphere.radius * scale.x))
        }
        Shape::Capsule(capsule) => {
            if !uniform {
                return Err(ScaleError::NonUniformOnRound);
            }
            Ok(Shape::capsule(
                mul(capsule.center1),
                mul(capsule.center2),
                capsule.radius * scale.x,
            ))
        }
        Shape::Hull(hull) => {
            let points: Vec<Vec3> = hull.points.iter().map(|&p| mul(p)).collect();
            let mut triangles = Vec::new();
            for face in &hull.faces {
                let first = face.edge;
                let origin = u32::from(hull.edges[usize::from(first)].origin);
                let mut edge = hull.edges[usize::from(first)].next;
                // Fan the face polygon from its first vertex; the loop is counter-clockwise outward.
                let mut guard = 0;
                loop {
                    let next = hull.edges[usize::from(edge)].next;
                    if next == first {
                        break;
                    }
                    triangles.push([
                        origin,
                        u32::from(hull.edges[usize::from(edge)].origin),
                        u32::from(hull.edges[usize::from(next)].origin),
                    ]);
                    edge = next;
                    guard += 1;
                    if guard > hull.edges.len() {
                        return Err(ScaleError::InvalidGeometry);
                    }
                }
            }
            crate::narrow::hull::Hull::from_triangles(&points, &triangles)
                .map(Shape::Hull)
                .map_err(|_| ScaleError::InvalidGeometry)
        }
        Shape::Mesh(mesh) => crate::geom::mesh::Mesh::with_scale(mesh.data.clone(), mul(mesh.scale))
            .map(Shape::mesh)
            .ok_or(ScaleError::InvalidGeometry),
        Shape::HalfSpace(_) | Shape::HeightField(_) | Shape::Compound(_) => Err(ScaleError::Unsupported),
    }
}

fn def_is_valid(def: &BodyDef) -> bool {
    let mat = def.shape.material;
    let finite = def.position.is_finite()
        && def.rotation.v.is_finite()
        && def.rotation.s.is_finite()
        && def.linear_velocity.is_finite()
        && def.angular_velocity.is_finite()
        && def.linear_damping.is_finite()
        && def.linear_damping >= 0.0
        && def.angular_damping.is_finite()
        && def.angular_damping >= 0.0
        && def.gravity_scale.is_finite()
        && def.sleep_threshold.is_finite()
        && def.sleep_threshold >= 0.0
        && def.safety_factor.is_finite()
        && def.safety_factor >= 0.0
        && mat.friction.is_finite()
        && mat.friction >= 0.0
        && mat.restitution.is_finite()
        && mat.restitution >= 0.0
        && mat.rolling_resistance.is_finite()
        && mat.rolling_resistance >= 0.0
        && mat.tangent_velocity.is_finite();
    if !finite || !def.shape.geometry.is_valid() {
        return false;
    }
    let xf = Transform::new(def.position, def.rotation.normalize());
    let margin = if def.body_type == BodyType::Static {
        SPECULATIVE_DISTANCE
    } else {
        def.shape.geometry.margin()
    };
    let fat_aabb = def
        .shape
        .geometry
        .compute_aabb(xf)
        .inflate(SPECULATIVE_DISTANCE)
        .inflate(margin);
    if !fat_aabb.lower.is_finite()
        || !fat_aabb.upper.is_finite()
        || !(fat_aabb.upper - fat_aabb.lower).is_finite()
        || !(fat_aabb.lower + fat_aabb.upper).is_finite()
    {
        return false;
    }
    // A query-only shape carries no mass, so its density is not read.
    if def.body_type == BodyType::Dynamic && def.shape.role != ShapeRole::QueryOnly {
        if !(def.shape.density.is_finite() && def.shape.density > 0.0) {
            return false;
        }
        let md = def.shape.geometry.mass_data(def.shape.density);
        if !(md.mass.is_finite()
            && md.center.is_finite()
            && md.inertia.cx.is_finite()
            && md.inertia.cy.is_finite()
            && md.inertia.cz.is_finite())
        {
            return false;
        }
    }
    true
}

/// Whether `complex` is valid and its body-space box lies within
/// [`MAX_QUERY_GEOMETRY_OVERHANG`] of the box of `simple`. A half-space has no finite box and is refused
/// as query geometry.
fn query_geometry_in_bounds(simple: &Shape, complex: &Shape) -> bool {
    if !complex.is_valid() || matches!(complex, Shape::HalfSpace(_)) || matches!(simple, Shape::HalfSpace(_))
    {
        return false;
    }
    let bound = simple
        .compute_aabb(Transform::IDENTITY)
        .inflate(MAX_QUERY_GEOMETRY_OVERHANG);
    let complex_box = complex.compute_aabb(Transform::IDENTITY);
    complex_box.lower.is_finite() && complex_box.upper.is_finite() && bound.contains(complex_box)
}

type CustomFilterArc = Arc<dyn Fn(BodyId, BodyId) -> bool + Send + Sync>;
type PreSolveArc = Arc<dyn Fn(BodyId, BodyId, Vec3, Vec3) -> bool + Send + Sync>;

#[derive(Clone)]
pub(crate) struct CustomFilterHook(CustomFilterArc);

impl fmt::Debug for CustomFilterHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CustomFilterHook(..)")
    }
}

#[derive(Clone)]
pub(crate) struct PreSolveHook(PreSolveArc);

impl fmt::Debug for PreSolveHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PreSolveHook(..)")
    }
}

/// Box3D's `b3DotQuat`.
fn quat_dot(a: Quaternion, b: Quaternion) -> f32 {
    a.v.dot(b.v) + a.s * b.s
}

/// The component-wise product (Box3D's `b3Mul` on two vectors).
fn component_mul(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(a.x * b.x, a.y * b.y, a.z * b.z)
}

/// Canonical key for a contact between `(body_a, child_a)` and `(body_b, child_b)`.
pub(crate) type PairKey = (i32, i32, i32, i32);

#[inline(always)]
const fn hash_pair_key_slot(key: PairKey, shift: u32) -> usize {
    let a = ((key.0 as u32 as u64) << 32) | (key.1 as u32 as u64);
    let b = ((key.2 as u32 as u64) << 32) | (key.3 as u32 as u64);
    let mixed = a.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ b.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    (mixed.wrapping_mul(0x94D0_49BB_1331_11EB) >> shift) as usize
}

/// Deterministic flat open-addressed set of live contact [`PairKey`]s (backward-shift linear
/// probing, zero per-insert allocations, sorted order materialized into a reusable scratch buffer
/// for [`StateHash`] and snapshots).
#[derive(Default)]
pub(crate) struct PairKeySet {
    keys: Vec<PairKey>,
    slots: Vec<u32>,
    shift: u32,
    /// Reusable buffer for [`Self::with_sorted_keys`] so repeated snapshots and hashes never
    /// allocate after warmup (derived, never saved or hashed).
    sorted_scratch: std::sync::Mutex<Vec<PairKey>>,
}

impl Clone for PairKeySet {
    fn clone(&self) -> Self {
        Self {
            keys: self.keys.clone(),
            slots: self.slots.clone(),
            shift: self.shift,
            sorted_scratch: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl core::fmt::Debug for PairKeySet {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PairKeySet")
            .field("len", &self.keys.len())
            .finish()
    }
}

impl PairKeySet {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_capacity(cap: usize) -> Self {
        let mut out = Self::default();
        if cap > 0 {
            out.reserve(cap);
        }
        out
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    #[inline]
    pub(crate) fn contains(&self, key: &PairKey) -> bool {
        if self.slots.is_empty() {
            return false;
        }
        let mask = self.slots.len() - 1;
        let mut slot = hash_pair_key_slot(*key, self.shift);
        loop {
            let val = self.slots[slot];
            if val == 0 {
                return false;
            }
            if self.keys[(val - 1) as usize] == *key {
                return true;
            }
            slot = (slot + 1) & mask;
        }
    }

    fn grow(&mut self, min_keys: usize) {
        let new_slots = min_keys.saturating_mul(2).max(16).next_power_of_two();
        self.slots.clear();
        self.slots.resize(new_slots, 0);
        self.shift = 64 - new_slots.trailing_zeros();
        let mask = new_slots - 1;
        for (idx, &key) in self.keys.iter().enumerate() {
            let mut slot = hash_pair_key_slot(key, self.shift);
            while self.slots[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            self.slots[slot] = (idx + 1) as u32;
        }
    }

    pub(crate) fn reserve(&mut self, additional: usize) {
        let needed = self.keys.len().saturating_add(additional);
        self.keys.reserve(additional);
        if needed.saturating_mul(2) > self.slots.len() {
            self.grow(needed);
        }
    }

    pub(crate) fn insert(&mut self, key: PairKey) -> bool {
        if (self.keys.len() + 1).saturating_mul(2) > self.slots.len() {
            self.grow(self.keys.len() + 1);
        }
        let mask = self.slots.len() - 1;
        let mut slot = hash_pair_key_slot(key, self.shift);
        loop {
            let val = self.slots[slot];
            if val == 0 {
                break;
            }
            if self.keys[(val - 1) as usize] == key {
                return false;
            }
            slot = (slot + 1) & mask;
        }
        let idx = self.keys.len() as u32;
        self.keys.push(key);
        self.slots[slot] = idx + 1;
        true
    }

    pub(crate) fn remove(&mut self, key: &PairKey) -> bool {
        if self.slots.is_empty() {
            return false;
        }
        let mask = self.slots.len() - 1;
        let mut slot = hash_pair_key_slot(*key, self.shift);
        let idx = loop {
            let val = self.slots[slot];
            if val == 0 {
                return false;
            }
            let cand = (val - 1) as usize;
            if self.keys[cand] == *key {
                break cand;
            }
            slot = (slot + 1) & mask;
        };

        // Backward-shift delete in `slots` before `swap_remove` changes `keys`.
        let mut hole = slot;
        let mut cur = (hole + 1) & mask;
        loop {
            let val = self.slots[cur];
            if val == 0 {
                self.slots[hole] = 0;
                break;
            }
            let home = hash_pair_key_slot(self.keys[(val - 1) as usize], self.shift);
            let dist_cur = cur.wrapping_sub(home) & mask;
            let dist_hole = hole.wrapping_sub(home) & mask;
            if dist_hole < dist_cur {
                self.slots[hole] = val;
                hole = cur;
            }
            cur = (cur + 1) & mask;
        }

        let last = self.keys.len() - 1;
        self.keys.swap_remove(idx);
        if idx < last {
            let moved = self.keys[idx];
            let old_val = (last + 1) as u32;
            let mut s = hash_pair_key_slot(moved, self.shift);
            while self.slots[s] != old_val {
                s = (s + 1) & mask;
            }
            self.slots[s] = (idx + 1) as u32;
        }
        true
    }

    pub(crate) fn with_sorted_keys(&self, mut visit: impl FnMut(&[PairKey])) {
        if self.keys.is_empty() {
            visit(&[]);
            return;
        }
        let mut scratch = match self.sorted_scratch.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        scratch.clear();
        scratch.extend_from_slice(&self.keys);
        scratch.sort_unstable();
        visit(&scratch);
    }
}

pub(crate) fn pair_key(body_a: i32, child_a: i32, body_b: i32, child_b: i32) -> PairKey {
    if (body_a, child_a) < (body_b, child_b) {
        (body_a, child_a, body_b, child_b)
    } else {
        (body_b, child_b, body_a, child_a)
    }
}

/// Resolved compound-child (or root) contact side with its already-computed world transform and
/// tight speculative bounds so narrowphase does not recompute `mul_transforms` or `compute_aabb`.
fn resolve_contact_side_with_bounds<'a>(
    body: &'a Body,
    child_index: i32,
) -> (
    ContactShape<'a>,
    Option<Transform>,
    Option<Transform>,
    crate::linalg::Aabb,
    crate::linalg::Aabb,
) {
    if child_index != NULL
        && let Shape::Compound(compound) = body.shape.geometry.as_ref()
        && let Some(child) = compound.child(child_index as usize)
    {
        let world_xf = mul_transforms(body.transform, child.transform);
        let raw_aabb = child.shape.compute_aabb(world_xf);
        let fat_aabb = raw_aabb.inflate(SPECULATIVE_DISTANCE + body.shape.aabb_margin);
        let world_bounds = raw_aabb.inflate(SPECULATIVE_DISTANCE);
        let side = ContactShape {
            shape: &child.shape,
            material: child.material.unwrap_or(body.shape.material),
            // The hit-event switch belongs to the body's shape, so every child contact samples
            // its pre-solve normal velocity when the switch is on.
            enable_hit_events: body.shape.enable_hit_events,
        };
        return (
            side,
            Some(child.transform),
            Some(world_xf),
            fat_aabb,
            world_bounds,
        );
    }
    (
        contact_shape(body),
        None,
        Some(body.transform),
        body.shape.fat_aabb,
        speculative_bounds(body),
    )
}

/// The body's tight box grown by [`SPECULATIVE_DISTANCE`], as the mesh contact query needs it.
///
/// The cached `shape.aabb` is that box for every body except a fast one: continuous collision
/// without an impact stores the end-of-step box with no speculative growth, so it is rebuilt here.
/// A smaller box would refresh the mesh triangle cache at a different step and over a smaller area.
#[inline]
fn speculative_bounds(body: &Body) -> crate::linalg::Aabb {
    if body.is_fast {
        body.shape
            .geometry
            .compute_aabb(body.transform)
            .inflate(SPECULATIVE_DISTANCE)
    } else {
        body.shape.aabb
    }
}

/// The world overlap box [`resolve_contact_side_with_bounds`] gives for the same side.
fn contact_side_aabb(body: &Body, child_index: i32) -> crate::linalg::Aabb {
    if child_index == NULL {
        body.shape.fat_aabb
    } else {
        resolve_contact_side_with_bounds(body, child_index).3
    }
}

/// Returns the resolved [`crate::geom::ShapeKind`] of `(body, child_index)`.
fn resolved_shape_kind(body: &Body, child_index: i32) -> crate::geom::ShapeKind {
    if child_index != NULL
        && let Shape::Compound(compound) = body.shape.geometry.as_ref()
        && let Some(child) = compound.child(child_index as usize)
    {
        return child.shape.kind();
    }
    body.shape.shape_kind
}

/// Allocates a non-zero process-local id distinguishing distinct `World` instances for derived
/// query-index caching (never saved in snapshots or folded into `StateHash`).
fn next_world_instance_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

/// Reusable derived per-step scratch buffers and shape-kind counters (never saved or hashed).
#[derive(Clone, Debug)]
pub(crate) struct StepScratch {
    pub proxies: Vec<Proxy>,
    pub dirty_proxies: Vec<i32>,
    pub proxies_synced: bool,
    pub pairs: Vec<(i32, i32)>,
    pub child_pairs: Vec<(i32, i32, i32, i32)>,
    pub children_a: Vec<usize>,
    pub children_b: Vec<usize>,
    pub awake_bits: BitSet,
    pub fast_non_bullets: Vec<i32>,
    static_face_starts: Vec<(i32, Transform)>,
    /// Bodies an enabled joint holds, sorted (only filled while `static_face_starts` has entries).
    static_face_jointed: Vec<i32>,
    pub bullet_bodies: Vec<i32>,
    pub disjoint_pairs: Vec<(i32, i32)>,
    pub split_parents: Vec<usize>,
    pub split_ranks: Vec<u32>,
    pub split_counts: Vec<u32>,
    pub split_root_map: Vec<i32>,
    /// Continuous-collision candidate lists, rebuilt in place on each step that has a fast body.
    pub ccd_targets: ContinuousTargets,
    pub pair_cache_synced: bool,
    pub height_field_count: usize,
    pub compound_body_count: usize,
    /// Per-instance cache tag distinguishing newly created or restored worlds (derived; never saved or hashed).
    pub query_world_id: u64,
    /// Monotonic counter incremented on every step or body/shape mutation (derived; never saved or hashed).
    pub query_epoch: u64,
    /// Monotonic counter incremented on topology, shape, or out-of-step pose mutations (derived; never saved or hashed).
    pub query_full_epoch: u64,
    #[cfg(debug_assertions)]
    pub debug_sweep: crate::broad::SweepX,
    #[cfg(debug_assertions)]
    pub debug_swept_pairs: Vec<(i32, i32)>,
    #[cfg(debug_assertions)]
    pub debug_tree_pairs: Vec<(i32, i32)>,
}

impl Default for StepScratch {
    fn default() -> Self {
        Self {
            proxies: Vec::new(),
            dirty_proxies: Vec::new(),
            proxies_synced: false,
            pairs: Vec::new(),
            child_pairs: Vec::new(),
            children_a: Vec::new(),
            children_b: Vec::new(),
            awake_bits: BitSet::default(),
            fast_non_bullets: Vec::new(),
            static_face_starts: Vec::new(),
            static_face_jointed: Vec::new(),
            bullet_bodies: Vec::new(),
            disjoint_pairs: Vec::new(),
            split_parents: Vec::new(),
            split_ranks: Vec::new(),
            split_counts: Vec::new(),
            split_root_map: Vec::new(),
            ccd_targets: ContinuousTargets::default(),
            pair_cache_synced: false,
            height_field_count: 0,
            compound_body_count: 0,
            query_world_id: next_world_instance_id(),
            query_epoch: 0,
            query_full_epoch: 0,
            #[cfg(debug_assertions)]
            debug_sweep: crate::broad::SweepX::default(),
            #[cfg(debug_assertions)]
            debug_swept_pairs: Vec::new(),
            #[cfg(debug_assertions)]
            debug_tree_pairs: Vec::new(),
        }
    }
}

impl StepScratch {
    pub fn from_bodies(bodies: &[Body]) -> Self {
        let mut height_field_count = 0;
        let mut compound_body_count = 0;
        for b in bodies {
            if !b.alive {
                continue;
            }
            match b.shape.geometry.as_ref() {
                Shape::HeightField(_) => height_field_count += 1,
                Shape::Compound(_) => compound_body_count += 1,
                _ => {}
            }
        }
        Self {
            height_field_count,
            compound_body_count,
            ..Self::default()
        }
    }
}

/// Read-only per-step settings shared across body finalization workers.
pub(crate) struct FinalizeShared<'a> {
    pub islands: &'a [Island],
    pub ctx: &'a StepContext,
    pub enable_sleep: bool,
    pub enable_continuous: bool,
    pub proxies_synced: bool,
    /// Planar (2D XY) world: project every finalized pose and velocity back onto the plane.
    pub planar: bool,
}

/// Per-block side outputs collected during parallel body finalization and merged in block order.
#[derive(Default)]
pub(crate) struct FinalizeBlockOut {
    pub fast_bodies: usize,
    pub fast_non_bullets: Vec<i32>,
    pub bullet_bodies: Vec<i32>,
    pub dirty_proxies: Vec<i32>,
    pub awake_island_locals: Vec<i32>,
    pub split: (i32, f32),
}

impl FinalizeBlockOut {
    pub(crate) fn clear(&mut self) {
        self.fast_bodies = 0;
        self.fast_non_bullets.clear();
        self.bullet_bodies.clear();
        self.dirty_proxies.clear();
        self.awake_island_locals.clear();
        self.split = (NULL, 0.0);
    }
}

trait FinalizeSink {
    fn record_fast(&mut self, body_id: i32, is_bullet: bool);
    fn record_dirty_proxy(&mut self, body_id: i32);
    fn record_awake_island(&mut self, local_index: i32);
    fn record_split(&mut self, island_id: i32, sleep_time: f32);
}

struct SerialFinalizeSink<'a> {
    fast_bodies: &'a mut usize,
    scratch: &'a mut FinalizeScratch,
}

impl FinalizeSink for SerialFinalizeSink<'_> {
    #[inline(always)]
    fn record_fast(&mut self, body_id: i32, is_bullet: bool) {
        *self.fast_bodies += 1;
        if is_bullet {
            self.scratch.bullet_bodies.push(body_id);
        } else {
            self.scratch.fast_non_bullets.push(body_id);
        }
    }

    #[inline(always)]
    fn record_dirty_proxy(&mut self, body_id: i32) {
        self.scratch.dirty_proxies.push(body_id);
    }

    #[inline(always)]
    fn record_awake_island(&mut self, local_index: i32) {
        self.scratch.awake_bits.set(local_index);
    }

    #[inline(always)]
    fn record_split(&mut self, island_id: i32, sleep_time: f32) {
        if sleep_time > self.scratch.split.1
            || (sleep_time == self.scratch.split.1 && island_id > self.scratch.split.0)
        {
            self.scratch.split = (island_id, sleep_time);
        }
    }
}

impl FinalizeSink for FinalizeBlockOut {
    #[inline(always)]
    fn record_fast(&mut self, body_id: i32, is_bullet: bool) {
        self.fast_bodies += 1;
        if is_bullet {
            self.bullet_bodies.push(body_id);
        } else {
            self.fast_non_bullets.push(body_id);
        }
    }

    #[inline(always)]
    fn record_dirty_proxy(&mut self, body_id: i32) {
        self.dirty_proxies.push(body_id);
    }

    #[inline(always)]
    fn record_awake_island(&mut self, local_index: i32) {
        self.awake_island_locals.push(local_index);
    }

    #[inline(always)]
    fn record_split(&mut self, island_id: i32, sleep_time: f32) {
        if sleep_time > self.split.1 || (sleep_time == self.split.1 && island_id > self.split.0) {
            self.split = (island_id, sleep_time);
        }
    }
}

struct FinalizeScratch {
    awake_bits: BitSet,
    split: (i32, f32),
    fast_non_bullets: Vec<i32>,
    bullet_bodies: Vec<i32>,
    dirty_proxies: Vec<i32>,
}

/// A physics world of rigid bodies, contacts, sensors and events.
#[derive(Clone, Debug)]
pub struct World {
    pub(crate) def: WorldDef,
    pub(crate) bodies: Vec<Body>,
    pub(crate) body_ids: IdPool,
    pub(crate) contacts: Vec<Contact>,
    pub(crate) contact_ids: IdPool,
    /// Pair keys of every live contact (sorted in ascending key order for hashing and snapshots).
    pub(crate) pairs: PairKeySet,
    /// Joint store: joints in creation order under stable ids.
    pub(crate) joints: JointSet,
    /// Per-joint `(island_id, island_joint_index)` mirror for O(1) island unlinking.
    pub(crate) joint_islands: Vec<(i32, i32)>,
    /// Ordered body pairs `(min, max)` whose collisions are suppressed by a joint with `!collide_connected`.
    pub(crate) no_collide_pairs: BTreeSet<(i32, i32)>,
    pub(crate) islands: Vec<Island>,
    pub(crate) island_ids: IdPool,
    pub(crate) sets: Vec<SolverSet>,
    pub(crate) set_ids: IdPool,
    pub(crate) graph: ConstraintGraph,
    /// The island to split at the start of the next solve (the sleepiest island with removed contacts).
    pub(crate) split_island_id: i32,
    pub(crate) step_count: u64,
    /// Saved per-joint, per-body and per-pair scheduling requests (ADR-14464).
    pub(crate) schedule: solver::schedule::ScheduleState,
    /// Derived scheduling buffers, rebuilt each solve and never saved or hashed.
    pub(crate) schedule_scratch: solver::schedule::ScheduleScratch,
    /// Queued height-field displacement edits `(body_index, edit)` applied at Stage 0 of the next step.
    pub(crate) pending_displacement_edits: Vec<(i32, HeightDeltaEdit)>,
    /// Strictly ascending `(BodyId, DirtyCell)` list produced by the most recent displacement stage or hook.
    pub(crate) last_dirty_cells: Vec<(BodyId, DirtyCell)>,
    pub(crate) last_stats: SolveStats,
    /// Whether the most recent solve dispatched to the wide SIMD solver (derived diagnostic; never
    /// saved or hashed).
    pub(crate) last_used_wide_solver: bool,
    /// Number of colored contacts solved by the wide SIMD kernel on the most recent solve (derived
    /// diagnostic; never saved or hashed).
    pub(crate) last_wide_constraints: usize,
    pub(crate) last_ccd_stats: ContinuousStats,
    pub(crate) fast_bodies: usize,
    pub(crate) ccd_sensor_hits: Vec<ContinuousSensorHit>,
    pub(crate) ccd_hit_events: Vec<ContinuousHitEvent>,
    pub(crate) custom_filter: Option<CustomFilterHook>,
    pub(crate) pre_solve: Option<PreSolveHook>,
    pub(crate) reverse_ccd_order: bool,
    /// The tree broadphase (ADR-14235): proxy `i` is body `i`.
    pub(crate) broad: TreeBroadPhase,
    /// Local execution settings for Fast steps (not state: never saved or hashed).
    pub(crate) exec: ExecConfig,
    /// Clock read between stages to fill `stage_times` (local: never saved or hashed).
    pub(crate) stage_clock: Option<fn() -> u64>,
    /// Stage durations of the last step (local output: never saved or hashed).
    pub(crate) stage_times: StageTimes,
    /// Reusable solver scratch buffers; `states` holds the last solve's awake-body states for
    /// finalize (cache, not state).
    pub(crate) solver_scratch: SolverScratch,
    /// Derived per-step buffers and shape-kind counters (never saved or hashed).
    pub(crate) step_scratch: StepScratch,
    /// Live sensor shapes, swap-removed when their body is destroyed.
    pub(crate) sensors: Vec<Sensor>,
    /// This step's events and the end events queued for delivery after the next step.
    pub(crate) events: EventBuffers,
    /// Contacts whose solver store crossed the hit threshold this step.
    pub(crate) hit_candidates: Vec<i32>,
    // Scratch buffers kept across steps to avoid steady-state allocations.
    pub(crate) sensor_candidates: Vec<i32>,
    pub(crate) sensor_prefix_max_x: Vec<f32>,
    pub(crate) sensor_changed: Vec<usize>,
    pub(crate) collide_ids: Vec<i32>,
    pub(crate) collide_flagged: Vec<i32>,
    /// Separation change (m) below which a touching contact reuses its manifold instead of running
    /// the narrow phase again; zero disables recycling.
    pub(crate) contact_recycle_distance: f32,
    /// The opt-in event list across the steps of one host frame: local output, never saved or hashed.
    pub(crate) frame: crate::event::FrameEvents,
    /// The capture observer (spec 15 "Capture hook"): never saved, hashed or cloned.
    pub(crate) capture: crate::capture::CaptureSlot,
    /// Ascending ids of start-asleep bodies created since the last step; they pair like awake
    /// bodies for one broadphase pass so touching ones can join one sleeping island. A body
    /// leaves the list when it is woken, disabled or destroyed before that step.
    pub(crate) pending_asleep: Vec<i32>,
    /// Articulations whose links are bodies of this world.
    pub(crate) articulations: crate::articulation::ArticulationStore,
}

/// Squared-length distance from 1 within which a quaternion is already a rotation.
///
/// `normalize` multiplies by `1/sqrt(l2)`. Inside this band that factor is not 1, so the
/// last bits move. A pose copied from the facade keeps the bits it arrived with.
const NEAR_UNIT_SLACK: f32 = 1.0e-6;

/// The rotation to store for `transform`. `always_normalize` is the historical pose write.
/// A non-finite translation or rotation is refused.
fn accepted_rotation(transform: Transform, always_normalize: bool) -> Option<Quaternion> {
    if !transform.p.is_finite() || !transform.q.v.is_finite() || !transform.q.s.is_finite() {
        return None;
    }
    let q = transform.q;
    let l2 = q.v.length_squared() + q.s * q.s;
    if !always_normalize && (l2 - 1.0).abs() <= NEAR_UNIT_SLACK {
        Some(q)
    } else {
        Some(q.normalize())
    }
}

/// Read-only obstacle pose snapshot read from [`World::body_obstacle_pose`] in one generation-checked
/// lookup without mutating simulation state, snapshots, or `StateHash`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BodyObstaclePose {
    /// Body classification (`Dynamic`, `Kinematic`, or `Static`).
    pub body_type: BodyType,
    /// Center of mass in world coordinates.
    pub center_of_mass: Vec3,
    /// Body-to-world unit quaternion.
    pub rotation: Quaternion,
    /// World-space linear velocity (m/s).
    pub linear_velocity: Vec3,
    /// World-space angular velocity (rad/s).
    pub angular_velocity: Vec3,
    /// Tight world-space bounding box.
    pub aabb: Aabb,
    /// Low 32 bits of the body's shape filter `category_bits`.
    pub category_mask: u32,
}

impl World {
    /// An empty world.
    pub fn new(mut def: WorldDef) -> Self {
        if def.planar.is_some() {
            def.gravity.z = 0.0;
        }
        let mut world = Self {
            def,
            bodies: Vec::new(),
            body_ids: IdPool::default(),
            contacts: Vec::new(),
            contact_ids: IdPool::default(),
            pairs: PairKeySet::new(),
            joints: JointSet::default(),
            joint_islands: Vec::new(),
            no_collide_pairs: BTreeSet::new(),
            islands: Vec::new(),
            island_ids: IdPool::default(),
            sets: Vec::new(),
            set_ids: IdPool::default(),
            graph: ConstraintGraph::new(def.force_overflow),
            split_island_id: NULL,
            step_count: 0,
            pending_displacement_edits: Vec::new(),
            last_dirty_cells: Vec::new(),
            schedule: solver::schedule::ScheduleState::default(),
            schedule_scratch: solver::schedule::ScheduleScratch::default(),
            sensors: Vec::new(),
            events: EventBuffers::default(),
            hit_candidates: Vec::new(),
            last_stats: SolveStats::default(),
            last_used_wide_solver: false,
            last_wide_constraints: 0,
            last_ccd_stats: ContinuousStats::default(),
            fast_bodies: 0,
            ccd_sensor_hits: Vec::new(),
            ccd_hit_events: Vec::new(),
            custom_filter: None,
            pre_solve: None,
            reverse_ccd_order: false,
            capture: crate::capture::CaptureSlot::default(),
            broad: TreeBroadPhase::new(),
            exec: ExecConfig::default(),
            stage_clock: None,
            stage_times: StageTimes::default(),
            solver_scratch: SolverScratch::default(),
            step_scratch: StepScratch::default(),
            sensor_candidates: Vec::new(),
            sensor_prefix_max_x: Vec::new(),
            sensor_changed: Vec::new(),
            collide_ids: Vec::new(),
            collide_flagged: Vec::new(),
            contact_recycle_distance: CONTACT_RECYCLE_DISTANCE,
            frame: crate::event::FrameEvents::default(),
            pending_asleep: Vec::new(),
            articulations: crate::articulation::ArticulationStore::default(),
        };
        // The static, disabled and awake sets always exist.
        for _ in 0..FIRST_SLEEPING_SET {
            world.set_ids.alloc();
            world.sets.push(SolverSet {
                alive: true,
                ..SolverSet::default()
            });
        }
        world
    }

    /// The settings the world was made with.
    pub fn def(&self) -> &WorldDef {
        &self.def
    }

    /// Keep the solve statistics and the wide-solver diagnostics derived from them.
    fn record_solve_stats(&mut self, stats: solver::SolveStats) {
        self.last_used_wide_solver = stats.wide_rows > 0;
        self.last_wide_constraints = stats.wide_rows;
        self.last_stats = stats;
    }

    /// True when this world runs in planar (2D XY) mode (`WorldDef::planar.is_some()`).
    #[must_use]
    pub fn is_planar(&self) -> bool {
        self.def.planar.is_some()
    }

    /// Planar (2D XY) configuration of this world, if enabled.
    #[must_use]
    pub fn planar_def(&self) -> Option<PlanarDef> {
        self.def.planar
    }

    /// True when the most recent step's contact solve dispatched to the wide SIMD solver path.
    #[must_use]
    pub fn last_step_used_wide_solver(&self) -> bool {
        self.last_used_wide_solver
    }

    /// Number of colored contact constraints solved by the wide SIMD solver on the most recent
    /// step (`0` when the scalar reference solver ran).
    #[must_use]
    pub fn last_wide_constraints(&self) -> usize {
        self.last_wide_constraints
    }

    /// The local execution settings for [`Mode::Fast`] steps (see [`ExecConfig`]).
    pub fn exec_config(&self) -> ExecConfig {
        self.exec
    }

    /// Sets the local execution settings for [`Mode::Fast`] steps. The worker count and SIMD width
    /// never change a step's result; `wide_solver` chooses between the reference and wide solvers
    /// (see [`ExecConfig`]).
    pub fn set_exec_config(&mut self, exec: ExecConfig) {
        self.exec = exec;
    }

    /// Sets the clock a step reads between its stages to fill [`World::stage_times`], or removes it.
    /// The clock returns a monotonic time in a unit the host chooses; its value never reaches
    /// simulation state. Restoring a snapshot into this world keeps the clock.
    pub fn set_stage_clock(&mut self, clock: Option<fn() -> u64>) {
        self.stage_clock = clock;
        self.stage_times = StageTimes::default();
    }

    /// Where the last step spent its time (all zero without a [`World::set_stage_clock`] clock).
    pub fn stage_times(&self) -> StageTimes {
        self.stage_times
    }

    /// The stage clock's time, or 0 without a clock.
    fn stage_now(&self) -> u64 {
        self.stage_clock.map_or(0, |clock| clock())
    }

    /// Approach speed threshold (m/s) above which contact hit events fire.
    pub fn hit_event_threshold(&self) -> f32 {
        self.def.hit_event_threshold
    }

    /// Set the approach speed threshold (m/s) above which contact hit events fire
    /// (`b3World_SetHitEventThreshold`). Non-finite values are ignored; negative values clamp to 0.
    pub fn set_hit_event_threshold(&mut self, value: f32) {
        if value.is_finite() {
            self.def.hit_event_threshold = det_max(value, 0.0);
        }
    }

    /// The contact recycling distance (m): a touching contact whose shapes moved less than this since
    /// its last narrow-phase update reuses its manifold. Zero disables recycling.
    pub fn contact_recycle_distance(&self) -> f32 {
        self.contact_recycle_distance
    }

    /// Set the contact recycling distance (m). Non-finite values are ignored; negative values clamp
    /// to zero, which disables recycling, and values above 1e9 m clamp to 1e9 m, the largest distance
    /// a snapshot restores.
    pub fn set_contact_recycle_distance(&mut self, distance: f32) {
        if distance.is_finite() {
            self.contact_recycle_distance =
                det_min(det_max(distance, 0.0), crate::world_snapshot::MAX_SAFE_SCALAR);
        }
    }

    /// Box3D's `b3CreateBody` with one shape: a static body joins the static set; a dynamic or kinematic
    /// body joins the awake set in an island of its own. Reuses freed body ids when available.
    pub fn create_body(&mut self, def: &BodyDef) -> Result<BodyId, BodyError> {
        Self::validate_body_def(def)?;
        self.validate_planar_body_def(def)?;
        Ok(BodyId::from_index(self.create_validated_shape(def).index))
    }

    /// Allocate after a whole batch has passed `validate_body_def` so its commit is infallible.
    pub(crate) fn create_validated_shape(&mut self, def: &BodyDef) -> ShapeId {
        let id = self.body_ids.alloc();
        self.init_body_slot(id, def);
        ShapeId::new(id as u32, self.bodies[id as usize].shape.generation)
    }

    /// Create a body at an explicit [`BodyId`] slot index.
    ///
    /// Returns [`BodyError::IdInUse`] if `id` is negative, occupied, or retired after its shape
    /// generation was exhausted.
    /// Intermediate unallocated slots are added to the free list as dead slots so callers can
    /// populate a world in any order with predetermined ids.
    pub fn create_body_with_id(&mut self, id: BodyId, def: &BodyDef) -> Result<BodyId, BodyError> {
        if id.0 < 0 {
            return Err(BodyError::IdInUse);
        }
        Self::validate_body_def(def)?;
        self.validate_planar_body_def(def)?;
        let idx = id.0 as usize;
        if idx < self.bodies.len() && self.bodies[idx].alive {
            return Err(BodyError::IdInUse);
        }
        if id.0 < self.body_ids.next && !self.body_ids.free.contains(&id.0) {
            return Err(BodyError::IdInUse);
        }
        while self.bodies.len() <= idx {
            self.bodies.push(Body::dead_slot(0));
        }
        self.body_ids.claim(id.0);
        self.init_body_slot(id.0, def);
        Ok(id)
    }

    fn init_body_slot(&mut self, id: i32, def: &BodyDef) {
        let idx = id as usize;
        let generation = if idx < self.bodies.len() {
            self.bodies[idx].generation
        } else {
            0
        };
        let set = if def.body_type == BodyType::Static {
            STATIC_SET
        } else if def.start_asleep {
            self.alloc_sleeping_set()
        } else {
            AWAKE_SET
        };
        let mut body = Body::new(def, generation);
        if self.def.planar.is_some() {
            // In a planar world the narrowphase and finalize pass enforce XY confinement without
            // needing per-axis motion locks on Z / X-rot / Y-rot (preserving friction rank and
            // wide-solver eligibility). Keep any caller-requested in-plane locks (`linear_x`,
            // `linear_y`, `angular_z`).
            body.motion_locks.linear_z = false;
            body.motion_locks.angular_x = false;
            body.motion_locks.angular_y = false;
            body.transform = project_planar_transform(body.transform);
            body.rotation0 = body.transform.q;
            body.linear_velocity = project_planar_linear(body.linear_velocity);
            body.angular_velocity = project_planar_angular(body.angular_velocity);
            if body.body_type == BodyType::Dynamic && !body.shape.query_only && body.shape.density > 0.0 {
                let md = planar_shape_mass(&body.shape.geometry, body.shape.density);
                if body.set_mass_data(md) {
                    body.set_mass_source(MassSource::Override {
                        data: md,
                        rescale: false,
                    });
                }
            } else {
                body.local_center.z = 0.0;
                body.center = project_planar_linear(body.transform.apply(body.local_center));
                body.center0 = body.center;
                if body.body_type == BodyType::Dynamic {
                    body.inv_inertia_world = body.world_inv_inertia_at(body.transform.q);
                }
            }
            let aabb = body
                .shape
                .geometry
                .compute_aabb(body.transform)
                .inflate(SPECULATIVE_DISTANCE);
            let margin = if body.body_type == BodyType::Static {
                SPECULATIVE_DISTANCE
            } else {
                body.shape.aabb_margin
            };
            body.shape.aabb = aabb;
            body.shape.fat_aabb = aabb.inflate(margin);
        }
        if def.start_asleep {
            body.linear_velocity = Vec3::ZERO;
            body.angular_velocity = Vec3::ZERO;
            if let Err(at) = self.pending_asleep.binary_search(&id) {
                self.pending_asleep.insert(at, id);
            }
        }
        body.set_index = set;
        body.local_index = self.sets[set as usize].bodies.len() as i32;
        if body.shape.is_sensor {
            let sensor_index = self.sensors.len() as i32;
            let shape_id = ShapeId::new(id as u32, body.shape.generation);
            self.sensors
                .push(Sensor::new(shape_id, BodyId(id), body.shape.user_data));
            body.shape.sensor_index = sensor_index;
        }
        self.sets[set as usize].bodies.push(id);
        match body.shape.geometry.as_ref() {
            Shape::HeightField(_) => self.step_scratch.height_field_count += 1,
            Shape::Compound(_) => self.step_scratch.compound_body_count += 1,
            _ => {}
        }
        if idx == self.bodies.len() {
            self.bodies.push(body);
        } else {
            self.bodies[idx] = body;
        }
        if set >= AWAKE_SET {
            self.create_island_for_body(set, id);
        }
        self.step_scratch.proxies_synced = false;
        self.step_scratch.dirty_proxies.clear();
        self.capture_mark_shape(id as usize);
        self.bump_query_full_epoch();
    }

    /// Validate authoring before creating any bodies in a multi-part object.
    pub(crate) fn validate_body_def(def: &BodyDef) -> Result<(), BodyError> {
        if def.body_type == BodyType::Dynamic
            && (matches!(
                def.shape.geometry,
                Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_)
            ) || matches!(
                &def.shape.geometry,
                Shape::Compound(c) if c.has_static_only_child()
            ))
        {
            return Err(BodyError::PlaneNeedsStatic);
        }
        if !def_is_valid(def) {
            return Err(BodyError::InvalidDefinition);
        }
        if def.shape.is_sensor && def.shape.role == ShapeRole::QueryOnly {
            return Err(BodyError::SensorAndQueryOnly);
        }
        if let Some(complex) = &def.shape.query_geometry
            && !query_geometry_in_bounds(&def.shape.geometry, complex)
        {
            return Err(BodyError::QueryGeometryOutOfBounds);
        }
        if def.start_asleep && (def.body_type != BodyType::Dynamic || !def.enable_sleep) {
            return Err(BodyError::StartAsleepNotAllowed);
        }
        Ok(())
    }

    fn validate_planar_body_def(&self, def: &BodyDef) -> Result<(), BodyError> {
        let Some(planar) = self.def.planar else {
            return Ok(());
        };
        if !planar.is_valid() {
            return Err(BodyError::InvalidDefinition);
        }
        if !shape_is_planar(&def.shape.geometry) {
            return Err(BodyError::NonPlanarShape);
        }
        if let Some(complex) = &def.shape.query_geometry
            && !shape_is_planar(complex)
        {
            return Err(BodyError::NonPlanarShape);
        }
        if def.position.z != 0.0 || def.rotation.v.x != 0.0 || def.rotation.v.y != 0.0 {
            return Err(BodyError::NonPlanarPose);
        }
        Ok(())
    }

    /// Disable a body (`b3Body_Disable`): destroys its contacts (waking touching partners), moves it
    /// to the disabled solver set, and excludes it from contacts, solving and sensor overlaps.
    ///
    /// The joints of a disabled dynamic or kinematic body are parked: they stay in the world and
    /// keep their enabled flag, but apply no impulse and wake nothing until [`Self::enable_body`].
    ///
    /// Any sensor currently overlapping this body emits a sensor end event on the next step; if this
    /// body is itself a sensor, it drops all overlaps on the next step with one end event each.
    pub fn disable_body(&mut self, id: BodyId) -> bool {
        let idx = id.0 as usize;
        if id.0 < 0 || idx >= self.bodies.len() || !self.bodies[idx].alive {
            return false;
        }
        if self.bodies[idx].set_index == DISABLED_SET {
            return false;
        }

        self.destroy_body_contacts(id.0, true);
        if self.bodies[idx].body_type != BodyType::Static {
            self.park_joints(id);
        }
        self.remove_body_from_island(id.0);

        let old_set = self.bodies[idx].set_index;
        let old_local = self.bodies[idx].local_index;
        self.remove_body_from_set(old_set, old_local);
        self.destroy_empty_sleeping_set(old_set);

        // Destroying its contacts can wake this body's own set; a disabled body reports nothing.
        self.events.retract_sleep_events(id);
        self.pending_asleep.retain(|&b| b != id.0);

        let local = self.sets[DISABLED_SET as usize].bodies.len() as i32;
        self.sets[DISABLED_SET as usize].bodies.push(id.0);
        let body = &mut self.bodies[idx];
        body.set_index = DISABLED_SET;
        body.local_index = local;
        body.sleep_time = 0.0;
        body.linear_velocity = Vec3::ZERO;
        body.angular_velocity = Vec3::ZERO;
        body.delta_position = Vec3::ZERO;
        body.delta_rotation = Quaternion::IDENTITY;
        body.body_move_index = NULL;
        self.step_scratch.proxies_synced = false;
        self.step_scratch.dirty_proxies.clear();
        self.bump_query_full_epoch();
        true
    }

    /// Re-enable a disabled body (`b3Body_Enable`), returning static bodies to the static set and
    /// dynamic or kinematic bodies to the awake set with a fresh island. A joint parked by
    /// [`Self::disable_body`] acts again once both of its bodies are enabled.
    pub fn enable_body(&mut self, id: BodyId) -> bool {
        let idx = id.0 as usize;
        if id.0 < 0 || idx >= self.bodies.len() || !self.bodies[idx].alive {
            return false;
        }
        if self.bodies[idx].set_index != DISABLED_SET {
            return false;
        }

        let old_local = self.bodies[idx].local_index;
        self.remove_body_from_set(DISABLED_SET, old_local);

        let target_set = if self.bodies[idx].body_type == BodyType::Static {
            STATIC_SET
        } else {
            AWAKE_SET
        };
        let local = self.sets[target_set as usize].bodies.len() as i32;
        self.sets[target_set as usize].bodies.push(id.0);
        let body = &mut self.bodies[idx];
        body.set_index = target_set;
        body.local_index = local;
        body.sleep_time = 0.0;
        let aabb = body
            .shape
            .geometry
            .compute_aabb(body.transform)
            .inflate(SPECULATIVE_DISTANCE);
        body.shape.aabb = aabb;
        let margin = if body.body_type == BodyType::Static {
            SPECULATIVE_DISTANCE
        } else {
            body.shape.aabb_margin
        };
        body.shape.fat_aabb = aabb.inflate(margin);

        if target_set >= AWAKE_SET {
            self.create_island_for_body(target_set, id.0);
            for joint in self.attached_joints(id) {
                self.link_and_color_joint(joint);
            }
        }
        self.step_scratch.pair_cache_synced = false;
        self.step_scratch.proxies_synced = false;
        self.step_scratch.dirty_proxies.clear();
        self.bump_query_full_epoch();
        true
    }

    /// Whether a joint between `a` and `b` is parked because one end is a disabled body that is not
    /// static.
    fn joint_is_parked(&self, a: i32, b: i32) -> bool {
        [a, b].into_iter().any(|id| {
            let body = &self.bodies[id as usize];
            body.set_index == DISABLED_SET && body.body_type != BodyType::Static
        })
    }

    /// Whether `joint` belongs in the island and constraint graphs: enabled, not a filter, not
    /// parked, and with a dynamic body to push.
    fn joint_participates(&self, joint: &Joint) -> bool {
        joint.enabled
            && !matches!(joint.kind, JointKind::Filter)
            && (self.bodies[joint.body_a as usize].is_dynamic()
                || self.bodies[joint.body_b as usize].is_dynamic())
            && !self.joint_is_parked(joint.body_a, joint.body_b)
    }

    /// Take the participating joints of `id` out of the island and constraint graphs, waking its
    /// sleeping set first. The joints keep their enabled flag.
    fn park_joints(&mut self, id: BodyId) {
        let mut attached = self.attached_joints(id);
        attached.retain(|jid| {
            self.joints
                .get(*jid)
                .is_ok_and(|joint| self.joint_participates(joint))
        });
        if attached.is_empty() {
            return;
        }
        let set_index = self.bodies[id.index()].set_index;
        if set_index >= FIRST_SLEEPING_SET {
            self.wake_solver_set(set_index);
        }
        for jid in attached {
            self.unlink_and_uncolor_joint(jid);
        }
    }

    /// Remove `jid` from its island and graph color and clear its warm start.
    fn unlink_and_uncolor_joint(&mut self, jid: JointId) {
        self.unlink_joint(jid.0);
        let Ok(joint) = self.joints.get_mut(jid) else {
            return;
        };
        if joint.color != NULL {
            self.graph
                .remove_joint_bits(joint.color as usize, joint.body_a, joint.body_b);
            joint.color = NULL;
        }
        joint.reset_warm_start();
    }

    /// Give `jid` a graph color and an island when it participates in solving.
    fn link_and_color_joint(&mut self, jid: JointId) {
        let Some((a, b)) = self
            .joints
            .get(jid)
            .ok()
            .filter(|joint| self.joint_participates(joint))
            .map(|joint| (joint.body_a, joint.body_b))
        else {
            return;
        };
        let (dyn_a, dyn_b) = (
            self.bodies[a as usize].is_dynamic(),
            self.bodies[b as usize].is_dynamic(),
        );
        let color = self.graph.assign_joint_color(a, b, dyn_a, dyn_b) as i32;
        if let Ok(joint) = self.joints.get_mut(jid) {
            joint.color = color;
        }
        self.link_joint(jid.0, a, b);
    }

    fn destroy_body_contacts(&mut self, body_id: i32, wake_bodies: bool) {
        let mut key = self.bodies[body_id as usize].head_contact_key;
        while key != NULL {
            let contact_id = key >> 1;
            let edge = (key & 1) as usize;
            key = self.contacts[contact_id as usize].edges[edge].next_key;
            self.destroy_contact(contact_id, wake_bodies);
        }
    }

    fn destroy_sensor(&mut self, body_id: i32) {
        let sensor_index = self.bodies[body_id as usize].shape.sensor_index as usize;
        let cur = self.events.end_index;
        self.sensors[sensor_index].emit_destroy_ends(&mut self.events.sensor_end[cur]);
        self.sensors.swap_remove(sensor_index);
        if let Some(moved) = self.sensors.get(sensor_index) {
            let moved_body_id = moved.sensor_body_id.index();
            self.bodies[moved_body_id].shape.sensor_index = sensor_index as i32;
        }
        self.bodies[body_id as usize].shape.sensor_index = NULL;
    }

    /// Advance the world by `dt` seconds using [`PinnedLibm`]. A zero `dt` applies displacements and
    /// updates pairs and contacts only.
    ///
    /// Tick numbering saturates at `u64::MAX - 1`, the snapshot counter ceiling.
    ///
    /// [`Mode::Strict`] runs single-threaded. [`Mode::Fast`] runs its parallel stages on the executor
    /// the host registered with [`crate::set_default_executor`] when [`ExecConfig::worker_count`] is
    /// above 1 and the `parallel` feature is enabled, and on the calling thread otherwise; the result
    /// is the same bits for every worker count, executor and SIMD width.
    pub fn step(&mut self, dt: f32) {
        self.step_on_executor(
            dt,
            solver::SolverMath::Sync(&PinnedLibm),
            None,
            solver::BulletSpeed::WorldLimit,
        );
    }

    /// Advances one step with full linear velocity for bodies marked [`BodyDef::is_bullet`].
    ///
    /// Bullet sweeps use the complete displacement. Other bodies retain the world's linear
    /// speed cap, and angular caps still apply. A replay must use the same stepping method
    /// for each recorded tick. [`World::step`] applies the world cap to every body.
    pub fn step_without_bullet_speed_cap(&mut self, dt: f32) {
        self.step_on_executor(
            dt,
            solver::SolverMath::Sync(&PinnedLibm),
            None,
            solver::BulletSpeed::Uncapped,
        );
    }

    /// Advance the world by `dt` seconds with an explicit [`DetMath`] provider (used by joints).
    /// A zero `dt` applies displacements and updates pairs and contacts only.
    pub fn step_with_math(&mut self, dt: f32, math: &dyn DetMath) {
        self.step_on_executor(
            dt,
            solver::SolverMath::Local(math),
            None,
            solver::BulletSpeed::WorldLimit,
        );
    }

    /// Advance the world by `dt` seconds using [`PinnedLibm`], running `hook` inside each solver
    /// substep alongside contacts and joints (used by vehicles).
    pub(crate) fn step_with_hook(&mut self, dt: f32, hook: &mut dyn solver::SubstepConstraintHook) {
        self.step_on_executor(
            dt,
            solver::SolverMath::Sync(&PinnedLibm),
            Some(hook),
            solver::BulletSpeed::WorldLimit,
        );
    }

    /// Advance the world by `dt` seconds using [`PinnedLibm`] and an explicit [`TaskExecutor`].
    ///
    /// [`Mode::Strict`] never invokes `executor`. [`Mode::Fast`] dispatches its parallel stages to
    /// `executor` when [`ExecConfig::worker_count`] is above 1.
    pub fn step_with(&mut self, dt: f32, executor: &dyn TaskExecutor) {
        self.step_internal(
            dt,
            solver::SolverMath::Sync(&PinnedLibm),
            None,
            executor,
            solver::BulletSpeed::WorldLimit,
            None,
        );
    }

    /// Advance only the dynamic bodies marked `true` in `active_bodies` by `dt` seconds, skipping
    /// narrow-phase, support solving, constraint solving and integration for all other dynamic
    /// bodies (ADR-16727).
    ///
    /// Static and kinematic bodies remain active as collision obstacles. Skipped dynamic bodies
    /// keep their transforms, velocities and sleep states untouched, while `World::step_count`
    /// still increments by one. Isolated active islands match full [`World::step`] bit for bit.
    /// An articulation with only some of its links marked is held where it is, and its links keep
    /// their velocities.
    pub fn step_body_subset(&mut self, dt: f32, active_bodies: &[bool]) {
        self.step_internal(
            dt,
            solver::SolverMath::Sync(&PinnedLibm),
            None,
            &SerialExecutor,
            solver::BulletSpeed::WorldLimit,
            Some(active_bodies),
        );
    }

    /// Steps on the serial executor in [`Mode::Strict`] and on the configured worker pool in
    /// [`Mode::Fast`].
    fn step_on_executor(
        &mut self,
        dt: f32,
        math: solver::SolverMath<'_>,
        hook: Option<&mut dyn solver::SubstepConstraintHook>,
        bullet_speed: solver::BulletSpeed,
    ) {
        match self.def.mode {
            Mode::Strict => self.step_internal(dt, math, hook, &SerialExecutor, bullet_speed, None),
            Mode::Fast => {
                let workers = self.exec.worker_count;
                with_fast_executor(workers, |executor| {
                    self.step_internal(dt, math, hook, executor, bullet_speed, None)
                });
            }
        }
    }

    fn step_internal(
        &mut self,
        dt: f32,
        math: solver::SolverMath<'_>,
        hook: Option<&mut dyn solver::SubstepConstraintHook>,
        executor: &dyn TaskExecutor,
        bullet_speed: solver::BulletSpeed,
        active_filter: Option<&[bool]>,
    ) {
        let _span = tracing::trace_span!("phys_core.step").entered();
        let _fp_report = self.def.mode.enter_step();
        let start = self.stage_now();
        self.apply_displacements();
        self.events.begin_step();
        self.update_pairs(executor);
        self.join_start_asleep();
        let paired = self.stage_now();
        self.collide(executor, active_filter);
        self.recolor_priorities();
        let collided = self.stage_now();
        self.stage_times = StageTimes {
            broadphase: paired.saturating_sub(start),
            narrowphase: collided.saturating_sub(paired),
            ..StageTimes::default()
        };
        if dt > 0.0 {
            self.solve(dt, math, hook, executor, bullet_speed, active_filter);
        }
        let solved = self.stage_now();
        self.update_sensors();
        self.events.finish_step();
        self.stage_times.events = self.stage_now().saturating_sub(solved);
        self.step_count = self.step_count.saturating_add(1).min(u64::MAX - 1);
        if self.frame.is_enabled() {
            // Taken out for the read of the step's buffers; `FrameEvents::default` allocates nothing.
            let mut frame = std::mem::take(&mut self.frame);
            frame.record(self, self.step_count);
            self.frame = frame;
        }
        self.capture_after_step(dt);
        self.bump_query_epoch();
    }

    // ----- Stage 0: height-field displacement hook -----

    /// Enqueue a deterministic [`HeightDeltaEdit`] (crater, raise, vertex delta/set, or quake wave)
    /// to be applied to height-field body `id` at Stage 0 (**Displace**) of the next
    /// [`World::step`].
    ///
    /// Returns `false` if `id` is out of range or does not hold a [`Shape::HeightField`]. Queued
    /// edits are persisted in [`World`]'s [`Snapshot`](crate::Snapshot) and [`StateHash`].
    pub fn queue_displacement_edit(&mut self, id: BodyId, edit: HeightDeltaEdit) -> bool {
        let Some(body) = self.bodies.get(id.index()) else {
            return false;
        };
        if !matches!(body.shape.geometry.as_ref(), Shape::HeightField(_)) {
            return false;
        }
        self.pending_displacement_edits.push((id.0, edit));
        true
    }

    /// Apply a custom integer-millimetre [`HeightDeltaHook`] immediately to height-field body
    /// `id`, refreshing bounds, invalidating affected contact caches, waking every sleeping body
    /// whose fat box overlaps the dirty cells in ascending [`BodyId`] order, and updating
    /// [`World::last_dirty_cells`].
    ///
    /// Returns the strictly ascending, deduplicated [`DirtyCell`] list (empty if `id` is not a
    /// height field or no vertex changed).
    pub fn apply_displacement_hook(&mut self, id: BodyId, hook: &dyn HeightDeltaHook) -> Vec<DirtyCell> {
        let (dirty, local_wake, body_xf) = {
            let Some(body) = self.bodies.get_mut(id.index()) else {
                return Vec::new();
            };
            let xf = body.transform;
            let Shape::HeightField(hf) = body.shape.geometry.as_mut() else {
                return Vec::new();
            };
            let (dirty, wake) = hf.apply_displacement_hook(hook);
            (dirty, wake, xf)
        };
        if dirty.is_empty() {
            return dirty;
        }
        self.last_dirty_cells.clear();
        self.last_dirty_cells
            .extend(dirty.iter().copied().map(|cell| (id, cell)));
        let mut wake_boxes = Vec::new();
        if let Some(lw) = local_wake {
            wake_boxes.push(transform_aabb(body_xf, lw).inflate(SPECULATIVE_DISTANCE));
        }
        self.finish_displacement_updates(&[id.0], &wake_boxes);
        dirty
    }

    /// The strictly ascending `(BodyId, DirtyCell)` list produced by Stage 0 of the last step (or
    /// the last [`World::apply_displacement_hook`] call), for waking or re-settling external
    /// debris.
    #[must_use]
    pub fn last_dirty_cells(&self) -> &[(BodyId, DirtyCell)] {
        &self.last_dirty_cells
    }

    /// Inspect a body's [`HeightField`], if its shape is [`Shape::HeightField`].
    #[must_use]
    pub fn height_field(&self, id: BodyId) -> Option<&HeightField> {
        match self.bodies.get(id.index())?.shape.geometry.as_ref() {
            Shape::HeightField(hf) => Some(hf),
            _ => None,
        }
    }

    /// Stage 0 (**Displace**): apply queued displacement edits, advance analytic waves to
    /// `step_count + 1`, refresh affected height-field bounds and contact caches, and wake every
    /// sleeping body whose fat box overlaps the dirty region.
    fn apply_displacements(&mut self) {
        let _span = tracing::trace_span!("phys_core.displace").entered();
        self.last_dirty_cells.clear();
        if self.step_scratch.height_field_count == 0 && self.pending_displacement_edits.is_empty() {
            return;
        }
        let has_waves = self.bodies.iter().any(|b| {
            b.alive
                && matches!(
                    b.shape.geometry.as_ref(),
                    Shape::HeightField(hf) if hf.displacement().has_waves()
                )
        });
        if self.pending_displacement_edits.is_empty() && !has_waves {
            return;
        }

        let pending = core::mem::take(&mut self.pending_displacement_edits);
        let mut touched_bodies: Vec<i32> = Vec::new();
        let mut wake_boxes: Vec<Aabb> = Vec::new();

        for (body_idx, edit) in pending {
            if let Some(body) = self.bodies.get_mut(body_idx as usize) {
                let xf = body.transform;
                if let Shape::HeightField(hf) = body.shape.geometry.as_mut() {
                    let (dirty, local_wake) = hf.apply_displacement_edit(&edit);
                    if !dirty.is_empty() {
                        touched_bodies.push(body_idx);
                        self.last_dirty_cells
                            .extend(dirty.into_iter().map(|cell| (BodyId(body_idx), cell)));
                        if let Some(lw) = local_wake {
                            wake_boxes.push(transform_aabb(xf, lw).inflate(SPECULATIVE_DISTANCE));
                        }
                    }
                }
            }
        }

        let next_tick = self.step_count + 1;
        for (body_idx, body) in self.bodies.iter_mut().enumerate() {
            let xf = body.transform;
            if let Shape::HeightField(hf) = body.shape.geometry.as_mut()
                && hf.displacement().has_waves()
            {
                let (dirty, local_wake) = hf.advance_displacement_tick(next_tick);
                if !dirty.is_empty() {
                    let id_i32 = body_idx as i32;
                    touched_bodies.push(id_i32);
                    self.last_dirty_cells
                        .extend(dirty.into_iter().map(|cell| (BodyId(id_i32), cell)));
                    if let Some(lw) = local_wake {
                        wake_boxes.push(transform_aabb(xf, lw).inflate(SPECULATIVE_DISTANCE));
                    }
                }
            }
        }

        if !touched_bodies.is_empty() {
            touched_bodies.sort_unstable();
            touched_bodies.dedup();
            self.last_dirty_cells.sort_unstable();
            self.last_dirty_cells.dedup();
            self.finish_displacement_updates(&touched_bodies, &wake_boxes);
        }
    }

    fn finish_displacement_updates(&mut self, touched_bodies: &[i32], wake_boxes: &[Aabb]) {
        for &hf_id in touched_bodies {
            self.capture_mark_shape(hf_id as usize);
            let body = &mut self.bodies[hf_id as usize];
            let aabb = body
                .shape
                .geometry
                .compute_aabb(body.transform)
                .inflate(SPECULATIVE_DISTANCE);
            body.shape.aabb = aabb;
            body.shape.fat_aabb = aabb.inflate(body.shape.aabb_margin);

            // Invalidate contact recycling and mesh caches on every live contact of this height
            // field so Stage 2 recomputes fresh manifolds against the displaced triangles.
            let mut key = body.head_contact_key;
            while key != NULL {
                let c = &mut self.contacts[(key >> 1) as usize];
                let edge = (key & 1) as usize;
                c.sim.flags &= !(RELATIVE_TRANSFORM_VALID | SIM_RECYCLED | SIM_RECYCLE_HINT);
                c.sim.mesh_cache = None;
                key = c.edges[edge].next_key;
            }
            self.mark_proxy_dirty(hf_id);
        }

        self.bump_query_full_epoch();
        if wake_boxes.is_empty() {
            return;
        }
        let mut to_wake: Vec<BodyId> = Vec::new();
        for (idx, body) in self.bodies.iter_mut().enumerate() {
            if body.body_type == BodyType::Static || body.set_index == DISABLED_SET {
                continue;
            }
            if wake_boxes.iter().any(|wb| body.shape.fat_aabb.overlaps(*wb)) {
                if body.set_index >= FIRST_SLEEPING_SET {
                    to_wake.push(BodyId(idx as i32));
                } else {
                    body.sleep_time = 0.0;
                }
            }
        }
        for id in to_wake {
            self.wake_body(id);
        }
    }

    /// Workers for a stage over `count` contacts: 1 below `min_contacts`, because a small batch
    /// costs less to process inline than to hand off to a worker pool.
    pub(crate) fn contact_workers(
        &self,
        executor: &dyn TaskExecutor,
        min_contacts: usize,
        count: impl FnOnce() -> usize,
    ) -> usize {
        // An empty stage never starts the pool, whatever the setting.
        let min_contacts = min_contacts.max(1);
        // The contact arena bounds every stage. Small worlds can skip counting their graph colors.
        if self.contacts.len() < min_contacts
            || self.def.mode == Mode::Strict
            || self.exec.worker_count <= 1
            || count() < min_contacts
        {
            return 1;
        }
        self.exec
            .worker_count
            .clamp(1, executor.max_concurrency().clamp(1, MAX_WORKERS))
    }

    /// Worker count for the unified support/solve/finalize session.
    ///
    /// Activates either when wide colored contacts reach the parallel floor or when enough
    /// independent stack islands exist for per-island support and body work to amortize a single
    /// worker session.
    pub(crate) fn solve_workers(&self, executor: &dyn TaskExecutor) -> usize {
        const MIN_PARALLEL_STACK_ISLANDS: usize = 64;
        if self.def.mode == Mode::Strict || self.exec.worker_count <= 1 {
            return 1;
        }
        let min_contacts = self.exec.min_parallel_contacts.max(1);
        let wide_contacts: usize = if self.contacts.len() >= min_contacts {
            self.graph.colors[..OVERFLOW_INDEX]
                .iter()
                .map(|color| color.contacts.len())
                .sum()
        } else {
            0
        };
        let enough_work = wide_contacts >= min_contacts || {
            let mut stack_islands = 0usize;
            for &island_id in &self.sets[AWAKE_SET as usize].islands {
                let island = &self.islands[island_id as usize];
                if !island.contacts.is_empty()
                    && island.bodies.len() >= crate::solver::support::STACK_MIN_BODIES
                    && island.joints.is_empty()
                {
                    stack_islands += 1;
                    if stack_islands >= MIN_PARALLEL_STACK_ISLANDS {
                        break;
                    }
                }
            }
            stack_islands >= MIN_PARALLEL_STACK_ISLANDS
        };
        if !enough_work {
            return 1;
        }
        self.exec
            .worker_count
            .clamp(1, executor.max_concurrency().clamp(1, MAX_WORKERS))
    }

    // ----- pairs and contacts -----

    /// Mark `body_id` as needing a broadphase proxy update on the next step.
    #[inline]
    pub(crate) fn mark_proxy_dirty(&mut self, body_id: i32) {
        if self.step_scratch.proxies_synced {
            self.step_scratch.dirty_proxies.push(body_id);
        }
    }

    #[inline]
    fn proxy_for_body(b: &Body, index: usize, pending_asleep: &[i32]) -> Proxy {
        const EMPTY_BOX: Aabb = Aabb {
            lower: Vec3::new(HUGE, HUGE, HUGE),
            upper: Vec3::new(-HUGE, -HUGE, -HUGE),
        };
        if b.can_collide() && b.shape.fat_aabb.lower.is_finite() && b.shape.fat_aabb.upper.is_finite() {
            Proxy {
                fat_aabb: b.shape.fat_aabb,
                // A just-created start-asleep body pairs once like an awake body so it can
                // find the sleeping and static bodies it rests on.
                awake: b.set_index == AWAKE_SET
                    || (!pending_asleep.is_empty() && pending_asleep.binary_search(&(index as i32)).is_ok()),
                dynamic: b.is_dynamic(),
                query_only: b.shape.query_only,
            }
        } else {
            Proxy {
                fat_aabb: EMPTY_BOX,
                awake: false,
                dynamic: false,
                query_only: false,
            }
        }
    }

    /// Box3D's `b3UpdateBroadPhasePairs`: create a contact for every new candidate pair, in pair order.
    fn update_pairs(&mut self, executor: &dyn TaskExecutor) {
        let _span = tracing::trace_span!("phys_core.pairs").entered();
        let bp_workers = if self.def.mode == Mode::Strict
            || self.exec.worker_count <= 1
            || self.pre_solve.is_some()
            || (self.bodies.len() < 8192 && self.broad.inner().pair_count() < 16_384)
        {
            1
        } else {
            self.exec
                .worker_count
                .clamp(1, executor.max_concurrency().clamp(1, MAX_WORKERS))
        };
        let mut proxies = core::mem::take(&mut self.step_scratch.proxies);
        let full_scan = !self.step_scratch.pair_cache_synced
            || self.custom_filter.is_some()
            || self.step_scratch.compound_body_count > 0
            || !self.pending_asleep.is_empty();
        let incremental_proxies = self.step_scratch.proxies_synced
            && self.pending_asleep.is_empty()
            && proxies.len() == self.bodies.len();
        let mut pairs = core::mem::take(&mut self.step_scratch.pairs);
        if incremental_proxies {
            let mut dirty = core::mem::take(&mut self.step_scratch.dirty_proxies);
            for &raw in &dirty {
                let idx = raw as usize;
                if let Some(b) = self.bodies.get(idx) {
                    proxies[idx] = Self::proxy_for_body(b, idx, &self.pending_asleep);
                }
            }
            #[cfg(debug_assertions)]
            {
                for (idx, b) in self.bodies.iter().enumerate() {
                    let expected = Self::proxy_for_body(b, idx, &self.pending_asleep);
                    debug_assert!(
                        proxies[idx].bit_eq(&expected),
                        "incremental broadphase proxy cache diverged at body {idx}: left={:?}, right={:?}",
                        proxies[idx],
                        expected
                    );
                }
            }
            self.broad.update_dirty_and_find_pairs_with(
                &proxies, &dirty, full_scan, executor, bp_workers, &mut pairs,
            );
            dirty.clear();
            self.step_scratch.dirty_proxies = dirty;
        } else {
            proxies.clear();
            proxies.reserve(self.bodies.len());
            let pending_asleep = &self.pending_asleep;
            for (index, b) in self.bodies.iter().enumerate() {
                proxies.push(Self::proxy_for_body(b, index, pending_asleep));
            }
            self.broad
                .update_and_find_pairs_with(&proxies, full_scan, executor, bp_workers, &mut pairs);
            self.step_scratch.dirty_proxies.clear();
            self.step_scratch.proxies_synced = self.pending_asleep.is_empty();
        }
        if full_scan {
            self.step_scratch.disjoint_pairs.clear();
        } else if !self.step_scratch.disjoint_pairs.is_empty() {
            let mut added = false;
            for (a, b) in self.step_scratch.disjoint_pairs.drain(..) {
                if self.broad.inner().contains_pair(a as u32, b as u32)
                    && crate::broad::can_pair(&proxies[a as usize], &proxies[b as usize])
                {
                    pairs.push((a, b));
                    added = true;
                }
            }
            if added {
                pairs.sort_unstable();
                pairs.dedup();
            }
        }
        // Debug builds re-derive all live pairs by sort and sweep: the tree must match it and the
        // incremental candidate list must cover every missing non-filtered pair.
        #[cfg(debug_assertions)]
        {
            use crate::broad::BroadPhase as _;
            let mut sweep = core::mem::take(&mut self.step_scratch.debug_sweep);
            let mut swept = core::mem::take(&mut self.step_scratch.debug_swept_pairs);
            sweep.find_pairs(&proxies, &mut swept);
            if full_scan {
                debug_assert_eq!(pairs, swept, "tree broadphase pairs differ from sort and sweep");
            } else {
                let mut tree_all = core::mem::take(&mut self.step_scratch.debug_tree_pairs);
                tree_all.clear();
                self.broad.inner().visit_pairs(|key| {
                    let (a, b) = crate::pairs::pair_ids(key);
                    if crate::broad::can_pair(&proxies[a as usize], &proxies[b as usize]) {
                        tree_all.push((a as i32, b as i32));
                    }
                });
                tree_all.sort_unstable();
                debug_assert_eq!(
                    tree_all, swept,
                    "incremental tree pairs differ from sort and sweep"
                );
                self.step_scratch.debug_tree_pairs = tree_all;
                for &(i, j) in &swept {
                    let bi = &self.bodies[i as usize];
                    let bj = &self.bodies[j as usize];
                    if !bi.can_collide()
                        || !bj.can_collide()
                        || bi.shape.query_only
                        || bj.shape.query_only
                        || !Filter::should_collide(bi.shape.filter, bj.shape.filter)
                        || (bi.collision_group < 0 && bi.collision_group == bj.collision_group)
                        || self.no_collide_pairs.contains(&(i.min(j), i.max(j)))
                    {
                        continue;
                    }
                    if !self.pairs.contains(&pair_key(i, NULL, j, NULL)) {
                        debug_assert!(
                            pairs.binary_search(&(i, j)).is_ok(),
                            "incremental update_pairs missed new pair ({i}, {j})"
                        );
                    }
                }
            }
            self.step_scratch.debug_sweep = sweep;
            self.step_scratch.debug_swept_pairs = swept;
        }
        let simple_pairs = self.step_scratch.compound_body_count == 0
            && self.custom_filter.is_none()
            && self.no_collide_pairs.is_empty();
        if simple_pairs {
            for &(i, j) in &pairs {
                let body_i = &self.bodies[i as usize];
                let body_j = &self.bodies[j as usize];
                if !body_i.can_collide()
                    || !body_j.can_collide()
                    || body_i.shape.query_only
                    || body_j.shape.query_only
                {
                    continue;
                }
                if !Filter::should_collide(body_i.shape.filter, body_j.shape.filter) {
                    continue;
                }
                let ga = body_i.collision_group;
                let gb = body_j.collision_group;
                if ga < 0 && ga == gb {
                    continue;
                }
                if !self.pairs.contains(&pair_key(i, NULL, j, NULL)) {
                    self.create_contact(i, NULL, j, NULL);
                }
            }
        } else {
            let mut child_pairs = core::mem::take(&mut self.step_scratch.child_pairs);
            let mut children_a = core::mem::take(&mut self.step_scratch.children_a);
            let mut children_b = core::mem::take(&mut self.step_scratch.children_b);
            for &(i, j) in &pairs {
                let body_i = &self.bodies[i as usize];
                let body_j = &self.bodies[j as usize];
                if !body_i.can_collide()
                    || !body_j.can_collide()
                    || body_i.shape.query_only
                    || body_j.shape.query_only
                {
                    continue;
                }
                if !Filter::should_collide(body_i.shape.filter, body_j.shape.filter) {
                    continue;
                }
                if (body_i.shape.enable_custom_filtering || body_j.shape.enable_custom_filtering)
                    && !self.allow_custom_pair(BodyId(i), BodyId(j))
                {
                    continue;
                }
                let ga = self.bodies[i as usize].collision_group;
                let gb = self.bodies[j as usize].collision_group;
                if ga < 0 && ga == gb {
                    continue;
                }
                let body_pair = if i < j { (i, j) } else { (j, i) };
                if self.no_collide_pairs.contains(&body_pair) {
                    continue;
                }
                child_pairs.clear();
                let bi = &self.bodies[i as usize];
                let bj = &self.bodies[j as usize];
                match (bi.shape.geometry.as_ref(), bj.shape.geometry.as_ref()) {
                    (Shape::Compound(ca), Shape::Compound(cb)) => {
                        let local_j = transform_aabb(invert_transform(bi.transform), bj.shape.fat_aabb);
                        ca.overlapping_children_into(local_j, &mut children_a);
                        let inv_bj = invert_transform(bj.transform);
                        for &ci in &children_a {
                            if let Some(child_i) = ca.child(ci) {
                                let world_ci = mul_transforms(bi.transform, child_i.transform);
                                let world_aabb_ci = child_i
                                    .shape
                                    .compute_aabb(world_ci)
                                    .inflate(SPECULATIVE_DISTANCE + bi.shape.aabb_margin);
                                let local_ci = transform_aabb(inv_bj, world_aabb_ci);
                                cb.overlapping_children_into(local_ci, &mut children_b);
                                for &cj in &children_b {
                                    child_pairs.push((i, ci as i32, j, cj as i32));
                                }
                            }
                        }
                    }
                    (Shape::Compound(ca), _) => {
                        let local_j = transform_aabb(invert_transform(bi.transform), bj.shape.fat_aabb);
                        ca.overlapping_children_into(local_j, &mut children_a);
                        for &ci in &children_a {
                            child_pairs.push((i, ci as i32, j, NULL));
                        }
                    }
                    (_, Shape::Compound(cb)) => {
                        let local_i = transform_aabb(invert_transform(bj.transform), bi.shape.fat_aabb);
                        cb.overlapping_children_into(local_i, &mut children_b);
                        for &cj in &children_b {
                            child_pairs.push((i, NULL, j, cj as i32));
                        }
                    }
                    _ => {
                        child_pairs.push((i, NULL, j, NULL));
                    }
                }
                for &(bi_id, ci, bj_id, cj) in &child_pairs {
                    if !self.pairs.contains(&pair_key(bi_id, ci, bj_id, cj)) {
                        self.create_contact(bi_id, ci, bj_id, cj);
                    }
                }
            }
            self.step_scratch.child_pairs = child_pairs;
            self.step_scratch.children_a = children_a;
            self.step_scratch.children_b = children_b;
        }
        if self.custom_filter.is_none()
            && self.step_scratch.compound_body_count == 0
            && self.pending_asleep.is_empty()
        {
            self.step_scratch.pair_cache_synced = true;
        }
        self.step_scratch.proxies = proxies;
        self.step_scratch.pairs = pairs;
    }

    /// Box3D's `b3CreateContact`: a non-touching contact with the higher-ranked resolved shape as A,
    /// linked at the head of both bodies' contact lists, in the awake set when either body is awake.
    fn create_contact(&mut self, i: i32, child_i: i32, j: i32, child_j: i32) {
        let kind_i = resolved_shape_kind(&self.bodies[i as usize], child_i);
        let kind_j = resolved_shape_kind(&self.bodies[j as usize], child_j);
        if !has_pair_function(kind_i, kind_j) {
            return;
        }
        let ((a, child_a), (b, child_b)) = if kind_j > kind_i {
            ((j, child_j), (i, child_i))
        } else {
            ((i, child_i), (j, child_j))
        };
        let set = if self.bodies[a as usize].set_index == AWAKE_SET
            || self.bodies[b as usize].set_index == AWAKE_SET
        {
            AWAKE_SET
        } else {
            DISABLED_SET
        };
        let id = self.contact_ids.alloc();
        // The candidate test of a compound pair is wider than the contact's own box test, so most
        // new child pairs are apart already and end in the `collide` that follows. They take the
        // id and the awake-set slot a contact would, which keeps id reuse and set order the same,
        // and skip the pair table and the body lists. A pending start-asleep body is not decided
        // until `join_start_asleep` has read its contacts, so those pairs are created in full.
        if set == AWAKE_SET
            && (child_a != NULL || child_b != NULL)
            && self.pending_asleep.is_empty()
            && !contact_side_aabb(&self.bodies[a as usize], child_a)
                .overlaps(contact_side_aabb(&self.bodies[b as usize], child_b))
        {
            if id as usize == self.contacts.len() {
                self.contacts.push(Contact::dead());
            }
            let c = &mut self.contacts[id as usize];
            debug_assert!(!c.alive, "a free contact slot is dead");
            c.edges[0].body_id = a;
            c.edges[1].body_id = b;
            c.sim.flags |= SIM_DISJOINT;
            self.push_contact_to_set(AWAKE_SET, id);
            return;
        }
        let contact = Contact::with_children(a, child_a, b, child_b);
        if id as usize == self.contacts.len() {
            self.contacts.push(contact);
        } else {
            self.contacts[id as usize] = contact;
        }
        for (edge, body_id) in [(0usize, a), (1usize, b)] {
            let key = (id << 1) | edge as i32;
            let head = self.bodies[body_id as usize].head_contact_key;
            let e = &mut self.contacts[id as usize].edges[edge];
            e.prev_key = NULL;
            e.next_key = head;
            if head != NULL {
                self.contacts[(head >> 1) as usize].edges[(head & 1) as usize].prev_key = key;
            }
            let body = &mut self.bodies[body_id as usize];
            body.head_contact_key = key;
            body.contact_count += 1;
        }
        self.pairs.insert(pair_key(a, child_a, b, child_b));
        self.push_contact_to_set(set, id);
    }

    /// Free a slot that `create_contact` took for a child pair that was already apart, leaving the
    /// slot, the awake set and the id pool as destroying a contact there would.
    fn release_disjoint_slot(&mut self, id: i32) {
        let c = &mut self.contacts[id as usize];
        let local = c.local_index;
        c.edges[0].body_id = NULL;
        c.edges[1].body_id = NULL;
        self.remove_contact_from_set(AWAKE_SET, local);
        let c = &mut self.contacts[id as usize];
        c.set_index = NULL;
        c.local_index = NULL;
        self.contact_ids.free(id);
    }

    /// Box3D's `b3DestroyContact`: emit an end event if touching and enabled, optionally wake
    /// sleeping partners, unlink from both bodies, the island and the graph or set, and free the id.
    fn destroy_contact(&mut self, id: i32, wake_bodies: bool) {
        let c = &self.contacts[id as usize];
        let body_a_id = c.body_a();
        let body_b_id = c.body_b();
        let (child_a, child_b) = (c.child_a, c.child_b);
        let edges = c.edges;
        let touching = c.touching;
        let (island_id, color_index) = (c.island_id, c.color_index);
        if touching {
            let a = &self.bodies[body_a_id as usize];
            let b = &self.bodies[body_b_id as usize];
            if a.shape.enable_contact_events || b.shape.enable_contact_events {
                let event = ContactEndTouchEvent::canonical(
                    ShapeId::new(body_a_id as u32, a.shape.generation),
                    BodyId(body_a_id),
                    a.shape.user_data,
                    ShapeId::new(body_b_id as u32, b.shape.generation),
                    BodyId(body_b_id),
                    b.shape.user_data,
                );
                self.events.push_contact_end(event);
            }
        }
        self.pairs
            .remove(&pair_key(body_a_id, child_a, body_b_id, child_b));
        for (edge, e) in edges.iter().enumerate() {
            let key = (id << 1) | edge as i32;
            if e.prev_key != NULL {
                self.contacts[(e.prev_key >> 1) as usize].edges[(e.prev_key & 1) as usize].next_key =
                    e.next_key;
            }
            if e.next_key != NULL {
                self.contacts[(e.next_key >> 1) as usize].edges[(e.next_key & 1) as usize].prev_key =
                    e.prev_key;
            }
            let body = &mut self.bodies[e.body_id as usize];
            if body.head_contact_key == key {
                body.head_contact_key = e.next_key;
            }
            body.contact_count -= 1;
        }
        if island_id != NULL {
            self.unlink_contact(id);
        }
        if color_index != NULL {
            self.remove_contact_from_graph(id);
        } else {
            let c = &self.contacts[id as usize];
            let (set, local) = (c.set_index, c.local_index);
            self.remove_contact_from_set(set, local);
        }
        self.contacts[id as usize].sim.release_storage();
        self.contacts[id as usize] = Contact::dead();
        self.contact_ids.free(id);

        if wake_bodies && touching {
            if self.bodies[body_a_id as usize].set_index >= FIRST_SLEEPING_SET {
                self.wake_body(BodyId(body_a_id));
            }
            if self.bodies[body_b_id as usize].set_index >= FIRST_SLEEPING_SET {
                self.wake_body(BodyId(body_b_id));
            }
        }
    }

    /// A fresh sleeping solver set.
    pub(crate) fn alloc_sleeping_set(&mut self) -> i32 {
        let set = self.set_ids.alloc();
        if set as usize == self.sets.len() {
            self.sets.push(SolverSet::default());
        }
        self.sets[set as usize] = SolverSet {
            alive: true,
            ..SolverSet::default()
        };
        set
    }

    /// Move every body, contact, joint and island of sleeping set `from` into sleeping set `into`
    /// and free `from`.
    fn merge_sleeping_sets(&mut self, from: i32, into: i32) {
        let src = std::mem::take(&mut self.sets[from as usize]);
        for body_id in src.bodies {
            let local = self.sets[into as usize].bodies.len() as i32;
            let body = &mut self.bodies[body_id as usize];
            body.set_index = into;
            body.local_index = local;
            self.sets[into as usize].bodies.push(body_id);
        }
        for contact_id in src.contacts {
            self.push_contact_to_set(into, contact_id);
        }
        self.sets[into as usize].joints.extend(src.joints);
        for island_id in src.islands {
            let local = self.sets[into as usize].islands.len() as i32;
            let island = &mut self.islands[island_id as usize];
            island.set_index = into;
            island.local_index = local;
            self.sets[into as usize].islands.push(island_id);
        }
        self.set_ids.free(from);
    }

    /// Join start-asleep bodies that touch other sleeping or static bodies into one sleeping
    /// island, without waking anything.
    ///
    /// Runs once after the broadphase that first pairs them. Each candidate contact (not touching,
    /// in the disabled set, between a still-sleeping start-asleep body and a sleeping or static
    /// body) gets one narrowphase update in contact-id order; a touching one becomes a sleeping
    /// contact of the merged set, which keeps the lower set id. A contact with an awake body is
    /// left to the normal collide stage, which wakes the set.
    fn join_start_asleep(&mut self) {
        if self.pending_asleep.is_empty() {
            return;
        }
        let _span = tracing::trace_span!("phys_core.join_start_asleep").entered();
        let pending = std::mem::take(&mut self.pending_asleep);
        let mut candidates = Vec::new();
        for &body_id in &pending {
            let body = &self.bodies[body_id as usize];
            if !body.alive || body.set_index < FIRST_SLEEPING_SET {
                continue;
            }
            let mut key = body.head_contact_key;
            while key != NULL {
                let contact_id = key >> 1;
                let edge = (key & 1) as usize;
                let c = &self.contacts[contact_id as usize];
                key = c.edges[edge].next_key;
                if c.touching || c.set_index != DISABLED_SET {
                    continue;
                }
                let other = self.bodies[c.edges[edge ^ 1].body_id as usize].set_index;
                if other == STATIC_SET || other >= FIRST_SLEEPING_SET {
                    candidates.push(contact_id);
                }
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        let settings = CollideSettings {
            recycle_distance: CONTACT_RECYCLE_DISTANCE,
            defer_recycled_update: false,
        };
        let planar = self.def.planar.is_some();
        for contact_id in candidates {
            let touching = {
                let bodies = &self.bodies;
                let c = &mut self.contacts[contact_id as usize];
                let a = &bodies[c.body_a() as usize];
                let b = &bodies[c.body_b() as usize];
                let (side_a, local_xf_a, _, aabb_a, _) = resolve_contact_side_with_bounds(a, c.child_a);
                let (side_b, local_xf_b, _, aabb_b, _) = resolve_contact_side_with_bounds(b, c.child_b);
                let overlap = aabb_a.overlaps(aabb_b);
                if planar {
                    c.sim.collide_with_local_transforms_planar(
                        side_a,
                        &contact_body(a),
                        local_xf_a,
                        side_b,
                        &contact_body(b),
                        local_xf_b,
                        overlap,
                        &settings,
                    );
                } else {
                    c.sim.collide_with_local_transforms(
                        side_a,
                        &contact_body(a),
                        local_xf_a,
                        side_b,
                        &contact_body(b),
                        local_xf_b,
                        overlap,
                        &settings,
                    );
                }
                c.sim.flags &= !(SIM_DISJOINT | SIM_STARTED_TOUCHING | SIM_STOPPED_TOUCHING);
                c.sim.touching()
            };
            if !touching {
                continue;
            }
            let (body_a_id, body_b_id) = {
                let c = &self.contacts[contact_id as usize];
                (c.body_a(), c.body_b())
            };
            let set_a = self.bodies[body_a_id as usize].set_index;
            let set_b = self.bodies[body_b_id as usize].set_index;
            let target = match (set_a >= FIRST_SLEEPING_SET, set_b >= FIRST_SLEEPING_SET) {
                (true, true) => {
                    let (low, high) = if set_a <= set_b {
                        (set_a, set_b)
                    } else {
                        (set_b, set_a)
                    };
                    if low != high {
                        self.merge_sleeping_sets(high, low);
                    }
                    low
                }
                (true, false) => set_a,
                (false, true) => set_b,
                (false, false) => continue,
            };
            let a = &self.bodies[body_a_id as usize];
            let b = &self.bodies[body_b_id as usize];
            if a.shape.enable_contact_events || b.shape.enable_contact_events {
                let event = ContactBeginTouchEvent::canonical(
                    ShapeId::new(body_a_id as u32, a.shape.generation),
                    BodyId(body_a_id),
                    a.shape.user_data,
                    ShapeId::new(body_b_id as u32, b.shape.generation),
                    BodyId(body_b_id),
                    b.shape.user_data,
                );
                self.events.contact_begin.push(event);
            }
            let local = self.contacts[contact_id as usize].local_index;
            self.remove_contact_from_set(DISABLED_SET, local);
            self.contacts[contact_id as usize].touching = true;
            let island_a = self.bodies[body_a_id as usize].island_id;
            let island_b = self.bodies[body_b_id as usize].island_id;
            let island = self.merge_islands(island_a, island_b);
            self.add_contact_to_island(island, contact_id);
            self.push_contact_to_set(target, contact_id);
        }
    }

    /// Box3D's `b3Collide` and `b3UpdateContacts`: update every awake contact, then apply the
    /// begin/end/disjoint transitions in contact-id order.
    fn collide(&mut self, executor: &dyn TaskExecutor, active_filter: Option<&[bool]>) {
        let _span = tracing::trace_span!("phys_core.collide").entered();

        // Box3D's world defaults: recycling on, and the recycled separations updated here because
        // the poses do not move between collide and the solver's prepare stage.
        let settings = CollideSettings {
            recycle_distance: self.contact_recycle_distance,
            defer_recycled_update: false,
        };
        // Solver width and scalar SAT can be selected independently in Fast mode to isolate
        // platform parity failures; Strict always runs the bit-identical wide SAT.
        let planar = self.def.planar.is_some();
        let use_wide_sat = !planar
            && (self.def.mode == Mode::Strict
                || (!self.exec.force_scalar_sat
                    && !matches!(self.exec.simd_width, SimdWidth::Scalar4 | SimdWidth::Scalar8)));
        // The host callback runs on the caller. Check it before a capacity query can start the pool.
        let workers = if self.pre_solve.is_some() || active_filter.is_some() {
            1
        } else {
            let w = self.contact_workers(executor, self.exec.min_parallel_collisions, || {
                self.graph
                    .colors
                    .iter()
                    .map(|color| color.contacts.len())
                    .sum::<usize>()
                    + self.sets[AWAKE_SET as usize].contacts.len()
            });
            if w > 1 { w } else { self.solve_workers(executor) }
        };
        let mut flagged = if workers <= 1 {
            // The serial path iterates color/awake lists directly without copying contact ids, and
            // reuses the flagged scratch buffer's capacity.
            let mut out = core::mem::take(&mut self.collide_flagged);
            out.clear();
            let bodies = &self.bodies;
            let contacts = &mut self.contacts;
            let graph_colors = &self.graph.colors;
            let awake_contacts = &self.sets[AWAKE_SET as usize].contacts;
            let pre_solve = &self.pre_solve;
            let slices = graph_colors
                .iter()
                .map(|color| color.contacts.as_slice())
                .chain(core::iter::once(awake_contacts.as_slice()));
            for ids in slices {
                let n = ids.len();
                for (k, &id) in ids.iter().enumerate() {
                    if k + 6 < n {
                        let c6 = &contacts[ids[k + 6] as usize];
                        prefetch_read(c6);
                        prefetch_offset(c6, 128);
                        prefetch_offset(c6, 256);
                        prefetch_offset(c6, 384);
                    }
                    if k + 2 < n {
                        let c2 = &contacts[ids[k + 2] as usize];
                        let ba = &bodies[c2.body_a() as usize];
                        let bb = &bodies[c2.body_b() as usize];
                        prefetch_read(ba);
                        prefetch_offset(ba, 128);
                        prefetch_offset(ba, 192);
                        prefetch_read(bb);
                        prefetch_offset(bb, 128);
                        prefetch_offset(bb, 192);
                    }
                    let c = &mut contacts[id as usize];
                    if !c.alive {
                        // Found apart when the pair was created, from the poses of this step.
                        out.push(id);
                        continue;
                    }
                    let a = &bodies[c.body_a() as usize];
                    let b = &bodies[c.body_b() as usize];
                    if let Some(mask) = active_filter {
                        let a_ok = a.body_type != BodyType::Dynamic
                            || mask.get(c.body_a() as usize).copied().unwrap_or(false);
                        let b_ok = b.body_type != BodyType::Dynamic
                            || mask.get(c.body_b() as usize).copied().unwrap_or(false);
                        if !(a_ok && b_ok) {
                            continue;
                        }
                    }
                    let mut notify = if c.child_a == NULL && c.child_b == NULL {
                        if !a.shape.fat_aabb.overlaps(b.shape.fat_aabb) {
                            c.sim.flags |= SIM_DISJOINT;
                            c.sim.flags &= !SIM_TOUCHING;
                            true
                        } else {
                            c.sim.collide_deferred_shapes(
                                &contact_body(a),
                                &contact_body(b),
                                true,
                                &settings,
                                use_wide_sat,
                                planar,
                                || DeferredShapes {
                                    a: contact_shape(a),
                                    local_xf_a: None,
                                    world_xf_a: Some(a.transform),
                                    b: contact_shape(b),
                                    local_xf_b: None,
                                    world_xf_b: Some(b.transform),
                                    world_bounds_b: Some(speculative_bounds(b)),
                                },
                            )
                        }
                    } else {
                        let (side_a, local_xf_a, world_xf_a, aabb_a, _) = if c.child_a == NULL {
                            (
                                contact_shape(a),
                                None,
                                Some(a.transform),
                                a.shape.fat_aabb,
                                a.shape.aabb,
                            )
                        } else {
                            resolve_contact_side_with_bounds(a, c.child_a)
                        };
                        let (side_b, local_xf_b, world_xf_b, aabb_b, world_bounds_b) = if c.child_b == NULL {
                            (
                                contact_shape(b),
                                None,
                                Some(b.transform),
                                b.shape.fat_aabb,
                                speculative_bounds(b),
                            )
                        } else {
                            resolve_contact_side_with_bounds(b, c.child_b)
                        };
                        let overlap = aabb_a.overlaps(aabb_b);
                        c.sim.collide_deferred_shapes(
                            &contact_body(a),
                            &contact_body(b),
                            overlap,
                            &settings,
                            use_wide_sat,
                            planar,
                            || DeferredShapes {
                                a: side_a,
                                local_xf_a,
                                world_xf_a,
                                b: side_b,
                                local_xf_b,
                                world_xf_b,
                                world_bounds_b: Some(world_bounds_b),
                            },
                        )
                    };
                    if c.sim.touching()
                        && (a.shape.enable_pre_solve_events || b.shape.enable_pre_solve_events)
                        && let Some(hook) = pre_solve
                    {
                        // A veto at any manifold point rejects the entire child contact.
                        let allowed = c.sim.manifolds().iter().all(|manifold| {
                            manifold.points.iter().take(manifold.point_count).all(|point| {
                                (hook.0)(
                                    BodyId(c.body_a()),
                                    BodyId(c.body_b()),
                                    a.center + point.anchor_a,
                                    manifold.normal,
                                )
                            })
                        });
                        if !allowed {
                            let was_touching = c.touching;
                            c.sim.resize_manifolds(0);
                            c.sim.flags &= !(SIM_TOUCHING | RELATIVE_TRANSFORM_VALID | SIM_STARTED_TOUCHING);
                            if was_touching {
                                c.sim.flags |= SIM_STOPPED_TOUCHING;
                                notify = true;
                            } else {
                                notify = (c.sim.flags & SIM_DISJOINT) != 0;
                            }
                        }
                    }
                    if notify {
                        out.push(id);
                    }
                }
            }
            out
        } else {
            self.collide_ids.clear();
            for color in &self.graph.colors {
                self.collide_ids.extend_from_slice(&color.contacts);
            }
            self.collide_ids
                .extend_from_slice(&self.sets[AWAKE_SET as usize].contacts);
            parallel_collide(
                &self.bodies,
                &mut self.contacts,
                &self.collide_ids,
                &settings,
                planar,
                use_wide_sat,
                executor,
                workers,
            )
        };
        flagged.sort_unstable();
        self.collide_flagged = flagged;

        let flagged_count = self.collide_flagged.len();
        for k in 0..flagged_count {
            let id = self.collide_flagged[k];
            let c = &mut self.contacts[id as usize];
            let flags = c.sim.flags;
            let disjoint = flags & SIM_DISJOINT != 0;
            let started = flags & SIM_STARTED_TOUCHING != 0;
            let stopped = flags & SIM_STOPPED_TOUCHING != 0;
            let body_a_id = c.body_a();
            let body_b_id = c.body_b();
            c.sim.flags &= !(SIM_DISJOINT | SIM_STARTED_TOUCHING | SIM_STOPPED_TOUCHING);
            if disjoint {
                self.step_scratch
                    .disjoint_pairs
                    .push((body_a_id.min(body_b_id), body_a_id.max(body_b_id)));
                if self.contacts[id as usize].alive {
                    self.destroy_contact(id, false);
                } else {
                    self.release_disjoint_slot(id);
                }
            } else if started {
                let a = &self.bodies[body_a_id as usize];
                let b = &self.bodies[body_b_id as usize];
                if a.shape.enable_contact_events || b.shape.enable_contact_events {
                    let event = ContactBeginTouchEvent::canonical(
                        ShapeId::new(body_a_id as u32, a.shape.generation),
                        BodyId(body_a_id),
                        a.shape.user_data,
                        ShapeId::new(body_b_id as u32, b.shape.generation),
                        BodyId(body_b_id),
                        b.shape.user_data,
                    );
                    self.events.contact_begin.push(event);
                }
                // Link first: it wakes a sleeping partner, which keeps the awake set consistent.
                self.contacts[id as usize].touching = true;
                let local = self.contacts[id as usize].local_index;
                self.link_contact(id);
                self.add_contact_to_graph(id);
                self.remove_contact_from_set(AWAKE_SET, local);
            } else if stopped {
                self.contacts[id as usize].touching = false;
                let a = &self.bodies[body_a_id as usize];
                let b = &self.bodies[body_b_id as usize];
                if a.shape.enable_contact_events || b.shape.enable_contact_events {
                    let event = ContactEndTouchEvent::canonical(
                        ShapeId::new(body_a_id as u32, a.shape.generation),
                        BodyId(body_a_id),
                        a.shape.user_data,
                        ShapeId::new(body_b_id as u32, b.shape.generation),
                        BodyId(body_b_id),
                        b.shape.user_data,
                    );
                    self.events.push_contact_end(event);
                }
                self.unlink_contact(id);
                self.remove_contact_from_graph(id);
                self.push_contact_to_set(AWAKE_SET, id);
            }
        }
    }

    // ----- solve, finalize, sleep, sensors -----

    /// Solves the step; a world that holds articulations runs them inside the substeps.
    fn solve(
        &mut self,
        dt: f32,
        math: solver::SolverMath<'_>,
        hook: Option<&mut dyn solver::SubstepConstraintHook>,
        executor: &dyn TaskExecutor,
        bullet_speed: solver::BulletSpeed,
        active_filter: Option<&[bool]>,
    ) {
        if self.articulations.is_empty() {
            self.solve_bodies(dt, math, hook, executor, bullet_speed, active_filter);
        } else {
            crate::articulation::solve_with_links(
                self,
                dt,
                math,
                hook,
                executor,
                bullet_speed,
                active_filter,
            );
        }
    }

    pub(crate) fn solve_bodies(
        &mut self,
        dt: f32,
        math: solver::SolverMath<'_>,
        hook: Option<&mut dyn solver::SubstepConstraintHook>,
        executor: &dyn TaskExecutor,
        bullet_speed: solver::BulletSpeed,
        active_filter: Option<&[bool]>,
    ) {
        self.ccd_sensor_hits.clear();
        self.ccd_hit_events.clear();
        self.last_ccd_stats = ContinuousStats::default();

        let start = self.stage_now();
        let ctx = StepContext::new(self, dt, bullet_speed);
        if self.split_island_id != NULL {
            let id = self.split_island_id;
            self.split_island(id);
        }
        self.split_island_id = NULL;
        let awake_islands = self.sets[AWAKE_SET as usize].islands.len();
        self.fast_bodies = 0;

        // Start-of-step poses for the finite-face recovery, taken before either finalize path runs.
        let mut static_face_starts = core::mem::take(&mut self.step_scratch.static_face_starts);
        static_face_starts.clear();
        if self.def.enable_continuous && self.def.planar.is_none() {
            for &body_id in &self.sets[AWAKE_SET as usize].bodies {
                let body = &self.bodies[body_id as usize];
                if body.continuous
                    && body.is_dynamic()
                    && body.head_contact_key != NULL
                    && !body.shape.is_sensor
                    && !body.shape.query_only
                    && matches!(body.shape.geometry.as_ref(), Shape::Hull(_) | Shape::Compound(_))
                    // An articulation poses its links: moving one body would part it from its link.
                    && self.articulations.owner_of(body_id).is_none()
                {
                    static_face_starts.push((body_id, body.transform));
                }
            }
        }
        if !static_face_starts.is_empty() {
            // Moving one end of a joint after the solve would pull its anchors apart, and the joint
            // would answer with a velocity the next step. A filter joint holds nothing.
            let mut jointed = core::mem::take(&mut self.step_scratch.static_face_jointed);
            jointed.clear();
            for joint in self.joints.joints.iter().flatten() {
                if joint.enabled && !matches!(joint.kind, JointKind::Filter) {
                    jointed.extend([joint.body_a, joint.body_b]);
                }
            }
            jointed.sort_unstable();
            static_face_starts.retain(|(id, _)| jointed.binary_search(id).is_err());
            self.step_scratch.static_face_jointed = jointed;
        }

        let parallel_split = if active_filter.is_none()
            && self.schedule.is_default()
            && self.def.mode == Mode::Fast
            && self.exec.wide_solver
            && hook.is_none()
            && !self.capture_wants_substeps()
        {
            let workers = self.solve_workers(executor);
            if workers > 1 {
                self.hit_candidates.clear();
                solver::wide::dispatch::solve_and_finalize_parallel(self, &ctx, math, executor, workers)
            } else {
                None
            }
        } else {
            None
        };

        // The parallel session fuses solve and finalize, so its whole time counts as solver time.
        let (split, solved) = if let Some((stats, split)) = parallel_split {
            self.record_solve_stats(stats);
            (split, self.stage_now())
        } else {
            let stats = solver::solve_contacts(self, &ctx, math, hook, executor, active_filter);
            self.record_solve_stats(stats);
            let solved = self.stage_now();

            // Collect hit events while `body.center` still holds the start-of-step poses.
            self.collect_hit_events();

            let _span = tracing::trace_span!("phys_core.finalize").entered();
            let mut awake_bits = core::mem::take(&mut self.step_scratch.awake_bits);
            awake_bits.reset(awake_islands);
            let mut fast_non_bullets = core::mem::take(&mut self.step_scratch.fast_non_bullets);
            fast_non_bullets.clear();
            let mut bullet_bodies = core::mem::take(&mut self.step_scratch.bullet_bodies);
            bullet_bodies.clear();
            let dirty_proxies = core::mem::take(&mut self.step_scratch.dirty_proxies);
            let shared = FinalizeShared {
                islands: &self.islands,
                ctx: &ctx,
                enable_sleep: self.def.enable_sleep,
                enable_continuous: self.def.enable_continuous,
                proxies_synced: self.step_scratch.proxies_synced,
                planar: self.def.planar.is_some(),
            };
            let mut scratch = FinalizeScratch {
                awake_bits,
                split: (NULL, 0.0f32),
                fast_non_bullets,
                bullet_bodies,
                dirty_proxies,
            };
            let states = core::mem::take(&mut self.solver_scratch.states);
            {
                let awake_bodies = &self.sets[AWAKE_SET as usize].bodies;
                self.events.body_move.reserve(awake_bodies.len());
                let mut sink = SerialFinalizeSink {
                    fast_bodies: &mut self.fast_bodies,
                    scratch: &mut scratch,
                };
                for (state, &body_id) in states.iter().zip(awake_bodies.iter()) {
                    if let Some(mask) = active_filter {
                        let body = &self.bodies[body_id as usize];
                        let active = body.body_type != BodyType::Dynamic
                            || mask.get(body_id as usize).copied().unwrap_or(false);
                        if !active {
                            if body.island_id != NULL {
                                let local = self.islands[body.island_id as usize].local_index;
                                if local >= 0 {
                                    sink.scratch.awake_bits.set(local);
                                }
                            }
                            continue;
                        }
                    }
                    let move_index = self.events.body_move.len() as i32;
                    let ev = finalize_body_with(
                        &mut self.bodies[body_id as usize],
                        body_id,
                        move_index,
                        state,
                        &shared,
                        &mut sink,
                    );
                    self.events.body_move.push(ev);
                }
            }
            self.solver_scratch.states = states;
            self.step_scratch.awake_bits = scratch.awake_bits;
            self.step_scratch.fast_non_bullets = scratch.fast_non_bullets;
            self.step_scratch.bullet_bodies = scratch.bullet_bodies;
            self.step_scratch.dirty_proxies = scratch.dirty_proxies;
            (scratch.split, solved)
        };
        // Both paths cleared `force` and `torque` of every awake body in `finalize_body`.
        self.solver_scratch.no_applied_force = true;

        let mut fast_non_bullets = core::mem::take(&mut self.step_scratch.fast_non_bullets);
        let mut bullet_bodies = core::mem::take(&mut self.step_scratch.bullet_bodies);
        if !fast_non_bullets.is_empty() || !bullet_bodies.is_empty() {
            // The candidate lists and the hit lists (cleared at the top of this function) keep
            // their capacity across steps.
            let mut targets = core::mem::take(&mut self.step_scratch.ccd_targets);
            targets.rebuild(&self.bodies);
            if self.reverse_ccd_order {
                fast_non_bullets.reverse();
                bullet_bodies.reverse();
            }
            let mut sensor_hits = core::mem::take(&mut self.ccd_sensor_hits);
            let mut hit_events = core::mem::take(&mut self.ccd_hit_events);
            let mut ccd_stats = ContinuousStats {
                fast_non_bullet_bodies: fast_non_bullets.len(),
                bullet_bodies: bullet_bodies.len(),
                ..ContinuousStats::default()
            };
            // Non-bullet fast bodies sweep static shapes only and finalize their AABBs before bullets run.
            let planar = self.def.planar.is_some();
            for &body_id in &fast_non_bullets {
                crate::ccd::solve_continuous(
                    self,
                    body_id,
                    ctx.dt,
                    &targets,
                    &mut sensor_hits,
                    &mut hit_events,
                    &mut ccd_stats,
                );
                if planar {
                    let b = &mut self.bodies[body_id as usize];
                    b.transform = project_planar_transform(b.transform);
                    b.center = project_planar_linear(b.center);
                    b.center0 = project_planar_linear(b.center0);
                    b.rotation0 = project_planar_quat(b.rotation0);
                }
            }
            // Bullet bodies sweep static, kinematic and non-bullet dynamic shapes.
            for &body_id in &bullet_bodies {
                crate::ccd::solve_continuous(
                    self,
                    body_id,
                    ctx.dt,
                    &targets,
                    &mut sensor_hits,
                    &mut hit_events,
                    &mut ccd_stats,
                );
                if planar {
                    let b = &mut self.bodies[body_id as usize];
                    b.transform = project_planar_transform(b.transform);
                    b.center = project_planar_linear(b.center);
                    b.center0 = project_planar_linear(b.center0);
                    b.rotation0 = project_planar_quat(b.rotation0);
                }
            }
            sensor_hits.sort_unstable_by_key(ContinuousSensorHit::sort_key);
            hit_events.sort_unstable_by_key(ContinuousHitEvent::sort_key);
            self.ccd_sensor_hits = sensor_hits;
            self.ccd_hit_events = hit_events;
            self.last_ccd_stats = ccd_stats;
            self.step_scratch.ccd_targets = targets;
        }

        {
            let _span = tracing::trace_span!("phys_core.static_face_crossings").entered();
            for &(id, start) in &static_face_starts {
                crate::ccd::recover_crossed_static_faces(self, id, start);
            }
        }
        self.step_scratch.static_face_starts = static_face_starts;

        let awake_bits = core::mem::take(&mut self.step_scratch.awake_bits);
        if self.def.enable_sleep {
            self.split_island_id = split.0;
            // Reverse order: sleeping an island swap-removes it from the awake list, so the unvisited
            // indices stay put.
            for index in (0..awake_islands).rev() {
                if awake_bits.get(index as i32) {
                    continue;
                }
                let island_id = self.sets[AWAKE_SET as usize].islands[index];
                self.try_sleep_island(island_id);
            }
        }
        self.step_scratch.awake_bits = awake_bits;
        self.step_scratch.fast_non_bullets = fast_non_bullets;
        self.step_scratch.bullet_bodies = bullet_bodies;
        self.stage_times.solver = solved.saturating_sub(start);
        self.stage_times.finalize = self.stage_now().saturating_sub(solved);
    }

    /// Collect contact hit events from candidates flagged during impulse storage
    /// (Box3D `solver.c:2002-2104`). Runs before finalize so `body.center` is the start-of-step pose.
    fn collect_hit_events(&mut self) {
        collect_hit_events_from(
            &self.bodies,
            &self.contacts,
            &mut self.hit_candidates,
            self.def.hit_event_threshold,
            &mut self.events.contact_hit,
        );
    }

    /// Run the end-of-step sensor overlap pass (`b3BeginSensors` + `b3EndSensors` of `sensor.c`).
    ///
    /// Uses a reusable X-axis sweep over all live, non-disabled convex shapes with sensor events
    /// enabled, followed by exact narrowphase overlap tests and a sorted diff against the previous
    /// step's overlap list.
    fn update_sensors(&mut self) {
        if self.sensors.is_empty() {
            return;
        }
        let any_active = self.sensors.iter().any(|sensor| {
            let b = &self.bodies[sensor.sensor_body_id.index()];
            (b.alive && b.set_index != DISABLED_SET && b.shape.enable_sensor_events)
                || !sensor.overlaps2.is_empty()
        });
        if !any_active {
            return;
        }
        let _span = tracing::trace_span!("phys_core.sensors").entered();

        self.sensor_candidates.clear();
        for (idx, body) in self.bodies.iter().enumerate() {
            if body.alive
                && body.set_index != DISABLED_SET
                && body.shape.enable_sensor_events
                && is_convex(&body.shape.geometry)
            {
                self.sensor_candidates.push(idx as i32);
            }
        }
        self.sensor_candidates.sort_unstable_by(|&a, &b| {
            self.bodies[a as usize]
                .shape
                .aabb
                .lower
                .x
                .total_cmp(&self.bodies[b as usize].shape.aabb.lower.x)
                .then(a.cmp(&b))
        });

        self.sensor_prefix_max_x.clear();
        let mut running_max = f32::NEG_INFINITY;
        for &cand in &self.sensor_candidates {
            let ux = self.bodies[cand as usize].shape.aabb.upper.x;
            running_max = det_max(running_max, ux);
            self.sensor_prefix_max_x.push(running_max);
        }

        self.sensor_changed.clear();
        let bodies = &self.bodies;
        let candidates = &self.sensor_candidates;
        let prefix_max_x = &self.sensor_prefix_max_x;

        for (sensor_index, sensor) in self.sensors.iter_mut().enumerate() {
            sensor.begin_pass();
            let sensor_body_id = sensor.sensor_body_id.0;
            let sensor_body = &bodies[sensor_body_id as usize];
            if !sensor_body.alive
                || sensor_body.set_index == DISABLED_SET
                || !sensor_body.shape.enable_sensor_events
            {
                if !sensor.overlaps1.is_empty() {
                    self.sensor_changed.push(sensor_index);
                }
                continue;
            }

            let query_bounds = sensor_body.shape.aabb;
            let sensor_xf = sensor_body.transform;
            let sensor_geom = &sensor_body.shape.geometry;

            let upper_end = candidates
                .partition_point(|&cand| bodies[cand as usize].shape.aabb.lower.x <= query_bounds.upper.x);
            let mut k = upper_end;
            while k > 0 {
                k -= 1;
                if prefix_max_x[k] < query_bounds.lower.x {
                    break;
                }
                let other_id = candidates[k];
                if other_id == sensor_body_id {
                    continue;
                }
                let other_body = &bodies[other_id as usize];
                if !query_bounds.overlaps(other_body.shape.aabb) {
                    continue;
                }
                if overlap_shapes(
                    sensor_geom,
                    sensor_xf,
                    &other_body.shape.geometry,
                    other_body.transform,
                ) {
                    sensor.overlaps2.push(Visitor {
                        shape_id: ShapeId::new(other_id as u32, other_body.shape.generation),
                        body_id: BodyId(other_id),
                        user_data: other_body.shape.user_data,
                    });
                }
            }

            if sensor.finish_pass() {
                self.sensor_changed.push(sensor_index);
            }
        }

        let cur = self.events.end_index;
        for &sensor_index in &self.sensor_changed {
            self.sensors[sensor_index]
                .emit_diff(&mut self.events.sensor_begin, &mut self.events.sensor_end[cur]);
        }
    }

    /// Box3D's `b3FinalizeBodiesTask` for one awake body (called from parallel finalize blocks).
    pub(crate) fn finalize_one_body_parallel(
        body: &mut Body,
        body_id: i32,
        move_index: i32,
        state: &BodyState,
        shared: &FinalizeShared<'_>,
        out: &mut FinalizeBlockOut,
    ) -> BodyMoveEvent {
        finalize_body_with(body, body_id, move_index, state, shared, out)
    }

    pub(crate) fn allow_custom_pair(&self, a: BodyId, b: BodyId) -> bool {
        match &self.custom_filter {
            Some(hook) => (hook.0)(a, b),
            None => true,
        }
    }

    pub(crate) fn allow_pre_solve(&self, a: BodyId, b: BodyId, point: Vec3, normal: Vec3) -> bool {
        match &self.pre_solve {
            Some(hook) => (hook.0)(a, b, point, normal),
            None => true,
        }
    }

    // ----- body access -----

    fn body(&self, id: BodyId) -> &Body {
        &self.bodies[id.index()]
    }

    /// Number of body slots allocated (including destroyed bodies).
    pub fn body_count(&self) -> usize {
        self.bodies.len()
    }

    /// Number of destroyed body slots available to subsequent allocations. Slots whose
    /// generation has been exhausted stay retired and are excluded.
    pub fn reusable_body_slots(&self) -> usize {
        self.body_ids.free.len()
    }

    /// Number of live bodies.
    pub fn live_body_count(&self) -> usize {
        self.bodies.iter().filter(|b| b.alive).count()
    }

    /// Whether `id` names a live body in this world.
    pub fn is_alive(&self, id: BodyId) -> bool {
        self.bodies.get(id.index()).is_some_and(|b| b.alive)
    }

    /// Whether `id` is static, dynamic or kinematic.
    pub fn body_type(&self, id: BodyId) -> BodyType {
        self.body(id).body_type
    }

    /// The body's collision shape in body coordinates.
    pub fn shape(&self, id: BodyId) -> &Shape {
        &self.body(id).shape.geometry
    }

    /// The body's tight world AABB (inflated by [`SPECULATIVE_DISTANCE`]).
    pub fn aabb(&self, id: BodyId) -> Aabb {
        self.body(id).shape.aabb
    }

    /// Destroy `id`, unlinking all of its contacts, waking any sleeping partners, and removing it
    /// from its island and solver set. Returns `false` if `id` is out of range or already destroyed.
    ///
    /// Every joint attached to `id`, filter joints and disabled joints included, is destroyed with
    /// it (in joint id order), so their [`JointId`]s are free for later joints.
    ///
    /// Each touching contact with contact events enabled emits a contact end event (Box3D's
    /// `b3DestroyContact`); sensors that overlapped it emit a sensor end event on the next step. The
    /// slot is reused by a later `create_body` with a bumped generation, so stale [`ShapeId`]s in
    /// old events never match the new occupant.
    pub fn destroy_body(&mut self, id: BodyId) -> bool {
        let Some(body) = self.bodies.get(id.index()) else {
            return false;
        };
        if !body.alive {
            return false;
        }
        // A link's body cannot leave its tree: the articulation is dissolved first.
        if let Some(slot) = self.articulations.owner_of(id.0) {
            self.dissolve_articulation_slot(slot);
        }
        let set_index = self.bodies[id.index()].set_index;
        if set_index >= FIRST_SLEEPING_SET {
            self.wake_solver_set(set_index);
        }

        // A joint left behind would act on whatever body reuses this slot. Destroying it also wakes
        // the body at its other end.
        for joint in self.attached_joints(id) {
            let destroyed = self.destroy_joint(joint);
            debug_assert!(destroyed.is_ok(), "attached joint {joint:?} is live");
        }

        // Wake any sleeping partners before unlinking contacts, so bodies resting on a destroyed
        // static or kinematic support wake and fall.
        let mut partner_sets = Vec::new();
        let mut key = self.bodies[id.index()].head_contact_key;
        while key != NULL {
            let contact_id = key >> 1;
            let edge = (key & 1) as usize;
            let c = &self.contacts[contact_id as usize];
            let other = c.edges[edge ^ 1].body_id;
            let other_set = self.bodies[other as usize].set_index;
            if other_set >= FIRST_SLEEPING_SET {
                partner_sets.push(other_set);
            }
            key = c.edges[edge].next_key;
        }
        partner_sets.sort_unstable();
        partner_sets.dedup();
        for s in partner_sets {
            if self.sets[s as usize].alive {
                self.wake_solver_set(s);
            }
        }

        while self.bodies[id.index()].head_contact_key != NULL {
            let contact_id = self.bodies[id.index()].head_contact_key >> 1;
            self.destroy_contact(contact_id, false);
        }

        if self.bodies[id.index()].shape.sensor_index != NULL {
            self.destroy_sensor(id.0);
        }

        let island_id = self.bodies[id.index()].island_id;
        let island_index = self.bodies[id.index()].island_index;
        if island_id != NULL {
            let island = &mut self.islands[island_id as usize];
            island.bodies.swap_remove(island_index as usize);
            if let Some(&moved) = island.bodies.get(island_index as usize) {
                self.bodies[moved as usize].island_index = island_index;
            }
            if island.bodies.is_empty() {
                self.destroy_island(island_id);
            }
        }

        let set_now = self.bodies[id.index()].set_index;
        let local_now = self.bodies[id.index()].local_index;
        if set_now != NULL {
            self.remove_body_from_set(set_now, local_now);
        }

        // Waking its own set above queued a wake for this body; a destroyed body reports nothing.
        self.events.retract_sleep_events(id);
        self.pending_asleep.retain(|&b| b != id.0);

        let empty_aabb = Aabb {
            lower: Vec3::new(HUGE, HUGE, HUGE),
            upper: Vec3::new(-HUGE, -HUGE, -HUGE),
        };
        let body = &mut self.bodies[id.index()];
        match body.shape.geometry.as_ref() {
            Shape::HeightField(_) => {
                self.step_scratch.height_field_count = self.step_scratch.height_field_count.saturating_sub(1);
            }
            Shape::Compound(_) => {
                self.step_scratch.compound_body_count =
                    self.step_scratch.compound_body_count.saturating_sub(1);
            }
            _ => {}
        }
        body.alive = false;
        self.step_scratch.pair_cache_synced = false;
        self.step_scratch.proxies_synced = false;
        self.step_scratch.dirty_proxies.clear();
        body.set_index = NULL;
        body.local_index = NULL;
        body.island_id = NULL;
        body.island_index = NULL;
        body.linear_velocity = Vec3::ZERO;
        body.angular_velocity = Vec3::ZERO;
        body.delta_position = Vec3::ZERO;
        body.delta_rotation = Quaternion::IDENTITY;
        body.force = Vec3::ZERO;
        body.torque = Vec3::ZERO;
        body.sleep_time = 0.0;
        body.is_fast = false;
        body.shape.aabb = empty_aabb;
        body.shape.fat_aabb = empty_aabb;
        body.head_contact_key = NULL;
        body.contact_count = 0;
        body.body_move_index = NULL;
        // Retire exhausted slots so an old event shape id can never alias a new occupant.
        let reusable = body.generation < u16::MAX && body.shape.generation < u16::MAX;
        if reusable {
            body.generation += 1;
            body.shape.generation += 1;
        }
        body.shape.sensor_index = NULL;
        if reusable {
            self.body_ids.free(id.0);
        }
        self.bump_query_full_epoch();
        true
    }

    /// Overwrite a dynamic body's pose and velocity in place (used by quantize-on-store debris).
    /// Never wakes a sleeping body and preserves `sleep_time` so resting piles still settle and
    /// sleep. When `allow_sleeping` is `true`, updates a sleeping body's pose in place (keeping
    /// its velocities zero and its sleeping set intact). Ignores dead, non-dynamic or non-finite
    /// inputs.
    pub(crate) fn write_quantized_state(
        &mut self,
        id: BodyId,
        position: Vec3,
        rotation: Quaternion,
        linear_velocity: Vec3,
        angular_velocity: Vec3,
        allow_sleeping: bool,
    ) {
        let Some(body) = self.bodies.get_mut(id.index()) else {
            return;
        };
        if !body.alive || !body.is_dynamic() {
            return;
        }
        let is_awake = body.set_index == AWAKE_SET;
        if !is_awake && !allow_sleeping {
            return;
        }
        if !position.is_finite()
            || !rotation.v.is_finite()
            || !rotation.s.is_finite()
            || !linear_velocity.is_finite()
            || !angular_velocity.is_finite()
        {
            return;
        }
        let q = rotation.normalize();
        body.transform = Transform::new(position, q);
        body.center = body.transform.apply(body.local_center);
        body.center0 = body.center;
        body.rotation0 = q;
        body.inv_inertia_world = body.world_inv_inertia_at(q);
        if is_awake {
            body.linear_velocity = linear_velocity;
            body.angular_velocity = angular_velocity;
        } else {
            body.linear_velocity = Vec3::ZERO;
            body.angular_velocity = Vec3::ZERO;
        }
        let aabb = body
            .shape
            .geometry
            .compute_aabb(body.transform)
            .inflate(SPECULATIVE_DISTANCE);
        body.shape.aabb = aabb;
        if !body.shape.fat_aabb.contains(aabb) {
            body.shape.fat_aabb = aabb.inflate(body.shape.aabb_margin);
            self.mark_proxy_dirty(id.0);
        }
    }

    /// Live static body handles in ascending [`BodyId`] order.
    pub(crate) fn static_body_ids_sorted(&self) -> Vec<BodyId> {
        self.bodies
            .iter()
            .enumerate()
            .filter_map(|(idx, b)| {
                if b.alive && b.body_type == BodyType::Static {
                    Some(BodyId(idx as i32))
                } else {
                    None
                }
            })
            .collect()
    }

    /// The body at creation index `index`, if it exists.
    pub fn body_at(&self, index: u64) -> Option<BodyId> {
        let i = usize::try_from(index).ok()?;
        if i < self.bodies.len() {
            i32::try_from(i).ok().map(BodyId::from_raw)
        } else {
            None
        }
    }

    /// Number of live sensor shapes.
    pub fn sensor_count(&self) -> usize {
        self.sensors.len()
    }

    /// Whether `id`'s slot is occupied by a live body.
    ///
    /// This does not distinguish a destroyed body from a replacement in the same slot. Use
    /// [`Self::is_shape_alive`] with the event's shape id before accessing its body.
    pub fn is_body_alive(&self, id: BodyId) -> bool {
        id.0 >= 0 && (id.0 as usize) < self.bodies.len() && self.bodies[id.0 as usize].alive
    }

    /// Whether `id` refers to a live, enabled body (not in the disabled solver set).
    pub fn is_body_enabled(&self, id: BodyId) -> bool {
        self.is_body_alive(id) && self.bodies[id.0 as usize].set_index != DISABLED_SET
    }

    /// Whether `id` refers to a live sensor shape.
    pub fn is_sensor(&self, id: BodyId) -> bool {
        self.is_body_alive(id) && self.bodies[id.0 as usize].shape.is_sensor
    }

    /// The live shape handle of `id`, or `None` if `id` is not alive.
    pub fn shape_id(&self, id: BodyId) -> Option<ShapeId> {
        if self.is_body_alive(id) {
            Some(ShapeId::new(
                id.0 as u32,
                self.bodies[id.0 as usize].shape.generation,
            ))
        } else {
            None
        }
    }

    /// The live body slot's generation counter, or `None` if `id` is not alive.
    ///
    /// Increments each time the slot is destroyed and recycled so stale external handles can be
    /// rejected.
    pub fn body_generation(&self, id: BodyId) -> Option<u32> {
        if self.is_body_alive(id) {
            Some(u32::from(self.bodies[id.0 as usize].generation))
        } else {
            None
        }
    }

    /// Whether the shape's slot and generation identify a live shape in this world.
    ///
    /// Use the shape id carried by an event to reject a destroyed shape even after its body slot
    /// has been reused. Shape ids are world-local; the caller must retain the originating world.
    pub fn is_shape_alive(&self, id: ShapeId) -> bool {
        self.bodies
            .get(id.slot_index())
            .is_some_and(|body| body.alive && body.shape.generation == id.generation)
    }

    /// The body's user-data word.
    pub fn body_user_data(&self, id: BodyId) -> u64 {
        self.body(id).user_data
    }

    /// Set the body's user-data word.
    pub fn set_body_user_data(&mut self, id: BodyId, user_data: u64) {
        if self.is_body_alive(id) {
            self.bodies[id.index()].user_data = user_data;
        }
    }

    /// The shape's user-data word.
    pub fn shape_user_data(&self, id: BodyId) -> u64 {
        self.body(id).shape.user_data
    }

    /// Set the shape's user-data word (updating the cached sensor record if this shape is a sensor).
    pub fn set_shape_user_data(&mut self, id: BodyId, user_data: u64) {
        if self.is_body_alive(id) {
            let body = &mut self.bodies[id.index()];
            body.shape.user_data = user_data;
            let sensor_index = body.shape.sensor_index;
            if sensor_index != NULL {
                self.sensors[sensor_index as usize].sensor_user_data = user_data;
            }
        }
    }

    /// Enable or disable sensor overlap events for `id`'s shape (`b3Shape_EnableSensorEvents`).
    pub fn set_sensor_events_enabled(&mut self, id: BodyId, enabled: bool) {
        if self.is_body_alive(id) {
            self.bodies[id.index()].shape.enable_sensor_events = enabled;
        }
    }

    /// Whether sensor overlap events are enabled on `id`'s shape.
    pub fn are_sensor_events_enabled(&self, id: BodyId) -> bool {
        self.is_body_alive(id) && self.bodies[id.index()].shape.enable_sensor_events
    }

    /// Enable or disable contact touch begin/end events for `id`'s shape (`b3Shape_EnableContactEvents`).
    /// Ignored for sensor shapes.
    pub fn set_contact_events_enabled(&mut self, id: BodyId, enabled: bool) {
        if self.is_body_alive(id) && !self.bodies[id.index()].shape.is_sensor {
            self.bodies[id.index()].shape.enable_contact_events = enabled;
        }
    }

    /// Whether contact touch events are enabled on `id`'s shape.
    pub fn are_contact_events_enabled(&self, id: BodyId) -> bool {
        self.is_body_alive(id) && self.bodies[id.index()].shape.enable_contact_events
    }

    /// Enable or disable contact hit events for `id`'s shape (`b3Shape_EnableHitEvents`).
    /// Ignored for sensor shapes.
    pub fn set_hit_events_enabled(&mut self, id: BodyId, enabled: bool) {
        if self.is_body_alive(id) && !self.bodies[id.index()].shape.is_sensor {
            self.bodies[id.index()].shape.enable_hit_events = enabled;
            // Recycled manifolds bypass material and event-flag refresh in the narrowphase.
            let mut key = self.bodies[id.index()].head_contact_key;
            while key != NULL {
                let contact = &mut self.contacts[(key >> 1) as usize];
                contact.sim.flags &= !crate::contact::sim::RELATIVE_TRANSFORM_VALID;
                key = contact.edges[(key & 1) as usize].next_key;
            }
        }
    }

    /// Whether contact hit events are enabled on `id`'s shape.
    pub fn are_hit_events_enabled(&self, id: BodyId) -> bool {
        self.is_body_alive(id) && self.bodies[id.index()].shape.enable_hit_events
    }

    /// Sensor begin and end events from the last [`Self::step`], sorted by
    /// `(sensor_shape_id, visitor_shape_id)`.
    pub fn sensor_events(&self) -> SensorEvents<'_> {
        self.events.sensor_events()
    }

    /// Contact begin, end and hit events from the last [`Self::step`], sorted by
    /// `(shape_id_a, shape_id_b)` with `shape_id_a <= shape_id_b`.
    pub fn contact_events(&self) -> ContactEvents<'_> {
        self.events.contact_events()
    }

    /// Body move events from the last [`Self::step`], sorted by `body_id`.
    pub fn body_events(&self) -> BodyEvents<'_> {
        self.events.body_events()
    }

    /// Sleep and wake events delivered with the last [`Self::step`], each sorted by `body_id`.
    ///
    /// Emitted at the two places a body changes solver set: an island falling asleep at the end of a
    /// step, and a sleeping set waking (whatever woke it). Wakes between steps are queued and
    /// delivered with the next step. [`BodyMoveEvent::fell_asleep`] is kept and marks the same
    /// bodies as [`SleepEvents::slept`].
    pub fn sleep_events(&self) -> SleepEvents<'_> {
        self.events.sleep_events()
    }

    /// The "inside" query: visitors currently overlapping the sensor on `sensor_body`, in ascending
    /// `visitor.shape_id` order. Returns an empty slice if `sensor_body` is not a live sensor.
    pub fn sensor_overlaps(&self, sensor_body: BodyId) -> &[Visitor] {
        if !self.is_body_alive(sensor_body) {
            return &[];
        }
        let sensor_index = self.bodies[sensor_body.index()].shape.sensor_index;
        if sensor_index == NULL {
            &[]
        } else {
            self.sensors[sensor_index as usize].overlaps()
        }
    }

    /// Teleport a body to a new world `transform`, updating its centre of mass, inverse inertia and
    /// broadphase boxes, and waking it (and any touching sleeping bodies). Non-finite transforms are
    /// ignored.
    pub fn set_transform(&mut self, id: BodyId, transform: Transform) {
        if !self.is_body_alive(id)
            || !transform.p.is_finite()
            || !transform.q.v.is_finite()
            || !transform.q.s.is_finite()
        {
            return;
        }
        let xf = if self.def.planar.is_some() {
            project_planar_transform(transform)
        } else {
            Transform::new(transform.p, transform.q.normalize())
        };
        let q = xf.q;
        if self.bodies[id.index()].set_index >= FIRST_SLEEPING_SET {
            self.wake_body(id);
        }
        // A static support has no island of its own; its touching sleepers must be woken
        // explicitly so their cached contacts are updated after the support moves.
        let mut key = self.bodies[id.index()].head_contact_key;
        while key != NULL {
            let contact = &self.contacts[(key >> 1) as usize];
            let edge = (key & 1) as usize;
            let other = contact.edges[1 - edge].body_id;
            let touching = contact.touching;
            key = contact.edges[edge].next_key;
            if touching {
                self.wake_body(BodyId(other));
            }
        }
        let body = &mut self.bodies[id.index()];
        body.transform = xf;
        body.center = xf.apply(body.local_center);
        body.center0 = body.center;
        body.rotation0 = q;
        let rot = q.to_matrix();
        body.inv_inertia_world = body.world_inv_inertia_with_rot(rot);
        let aabb = body
            .shape
            .compute_aabb_with_rot(xf, rot)
            .inflate(SPECULATIVE_DISTANCE);
        body.shape.aabb = aabb;
        if !body.shape.fat_aabb.contains(aabb) {
            let margin = if body.body_type == BodyType::Static {
                SPECULATIVE_DISTANCE
            } else {
                body.shape.aabb_margin
            };
            body.shape.fat_aabb = aabb.inflate(margin);
            self.mark_proxy_dirty(id.0);
        }
        self.bump_query_full_epoch();
    }

    /// Close translation-locked anchors by a mass-weighted position correction.
    ///
    /// This is not part of [`Self::step`]. Each pass walks joints in id order. A joint that holds
    /// its anchors together (see the joint kinds that lock translation, and a six-dof joint only
    /// when all three translation axes are locked with no translation spring) moves the awake
    /// dynamic bodies on its ends. The anchor error is split by inverse mass, so a static,
    /// kinematic, sleeping or disabled body stays put. An error whose squared length is at most
    /// `1e-8` (0.1 mm) is left as it is; a larger error is removed in full. Velocities are not
    /// changed. `iterations` above 32 is capped, and `0` does nothing.
    ///
    /// Each body's share of the anchor error is clamped against every touching solid contact whose
    /// other body is not an enabled joint partner of the moved body (static, kinematic, or dynamic)
    /// before it is applied. The manifold normal points from contact edge 0 (shape A) to edge 1
    /// (shape B); the clamp orients it from the other body toward the body being moved. Against an
    /// immobile support (static, kinematic, sleeping, or linearly locked), any inward component is
    /// removed; against an awake movable dynamic non-partner, the partner yields by at most its
    /// inverse-mass share clamped against its own contacts (zero when backed by a floor or wall)
    /// and the moved body's inward component is clamped to match so relative inward penetration
    /// remains zero. When the touching manifold is sticking inside its Coulomb friction cone
    /// (positive friction, positive final-substep normal impulse, and tangential friction impulse
    /// strictly below `friction * normal_impulse`), the tangential component of the share is
    /// dropped as well while outward normal separation stays allowed; against an immobile support,
    /// tangential suppression applies only while the body is not actively rocking or rolling
    /// (`|omega_body - omega_support| <= 0.5 rad/s`), so a grounded foot pivoting during an active
    /// recovery step keeps its inward normal clamped without freezing horizontal ankle closure. A
    /// share reduced to zero is not applied. The clamp does not use continuous collision. A slow
    /// shape is not swept, so this is what keeps a resting jointed body from being driven into or
    /// dragged across its support (ADR-15914).
    ///
    /// When continuous collision is enabled, each body this pass moved is then swept from the
    /// pose the step left (`center0`, `rotation0`) to the corrected pose. A solid hit strictly
    /// between those poses stops the body there. A correction that already touches a solid and
    /// moves deeper into it is dropped. The velocity and that sweep start stay, and a body joined
    /// by an enabled joint is not an obstacle, so the anchor can still close onto its partner.
    /// The next [`Self::step`] sweeps from the published pose. See ADR-15123.
    pub fn project_locked_anchors(&mut self, iterations: u32) {
        // 0.1 mm. A settled soft lock sits closer than this and must not be snapped.
        const SLOP_SQ: f32 = 1.0e-8;
        self.project_locked_anchors_impl(iterations, AnchorSlop::FullAbove { slop_sq: SLOP_SQ });
    }

    /// Close only the excess anchor separation beyond `deadband` (metres) for translation-locked
    /// joints, never snapping an anchor closer than `deadband`.
    ///
    /// This follows the same joint walk, inverse-mass split, non-partner solid contact clamp
    /// (inward normal and sticking-friction tangential suppression), and continuous-collision sweep
    /// as [`Self::project_locked_anchors`], except that an anchor error of length `sep <= deadband`
    /// is left untouched and an error `sep > deadband` is projected by `(sep - deadband) / sep` of
    /// the separation vector instead of closing the full error to zero (ADR-15914). Leaving the
    /// elastic sag band inside `deadband` untouched keeps post-step projection from fighting soft
    /// joint springs while still bounding large impact separations.
    ///
    /// `iterations` above 32 is capped, and `0` does nothing. A non-finite `deadband` does nothing;
    /// a negative finite `deadband` is clamped to `0.0`.
    pub fn project_locked_anchors_with_deadband(&mut self, iterations: u32, deadband: f32) {
        if !deadband.is_finite() {
            return;
        }
        let deadband = det_max(deadband, 0.0);
        self.project_locked_anchors_impl(iterations, AnchorSlop::ExcessBeyond { deadband });
    }

    /// Close only the excess anchor separation beyond `deadband` (metres) for translation-locked
    /// joints that have a movable endpoint in a touching non-partner sticking solid contact, while
    /// keeping the `0.1 mm` full-closure contract for free joints without sticking contacts
    /// (ADR-15914).
    ///
    /// Applying the deadband only when a movable endpoint is resting in a sticking contact stops
    /// resting limbs on floors or other dynamic bodies from ratcheting against elastic sag while
    /// preserving full anchor stiffness on unsupported or active-motor chains (such as standing
    /// and stepping ragdolls whose feet are locked in place).
    ///
    /// `iterations` above 32 is capped, and `0` does nothing. A non-finite `deadband` does nothing;
    /// a negative finite `deadband` is clamped to `0.0`.
    pub fn project_locked_anchors_with_contact_deadband(&mut self, iterations: u32, deadband: f32) {
        if !deadband.is_finite() {
            return;
        }
        // 0.1 mm, matching `project_locked_anchors` for joints without sticking non-partner contacts.
        const SLOP_SQ: f32 = 1.0e-8;
        let deadband = det_max(deadband, 0.0);
        self.project_locked_anchors_impl(
            iterations,
            AnchorSlop::ContactExcessBeyond {
                slop_sq: SLOP_SQ,
                deadband,
            },
        );
    }

    fn project_locked_anchors_impl(&mut self, iterations: u32, slop: AnchorSlop) {
        let passes = iterations.min(32);
        if passes == 0 {
            return;
        }
        let mut moved = Vec::new();
        for _ in 0..passes {
            let count = self.joints.joints.len();
            for index in 0..count {
                let Some((raw_a, raw_b, frame_a, frame_b)) = self.locked_anchor_ends(index) else {
                    continue;
                };
                self.close_locked_anchor(raw_a, raw_b, frame_a, frame_b, slop, &mut moved);
            }
        }
        if !moved.is_empty() {
            self.bump_query_full_epoch();
        }
        self.clamp_projected_motion(&mut moved);
    }

    /// True when an enabled joint connects bodies `a` and `b` in either order.
    ///
    /// A position correction is allowed to close onto its own joint partner, so that partner is
    /// skipped by both the touching-contact clamp (ADR-15914) and the projection CCD sweep
    /// (ADR-15123).
    pub(crate) fn shares_enabled_joint(&self, a: i32, b: i32) -> bool {
        self.joints.joints.iter().any(|slot| {
            slot.as_ref().is_some_and(|joint| {
                joint.enabled
                    && ((joint.body_a == a && joint.body_b == b) || (joint.body_a == b && joint.body_b == a))
            })
        })
    }

    /// Body ids and local frames of joint `index` when it locks its anchors and is enabled.
    fn locked_anchor_ends(&self, index: usize) -> Option<(i32, i32, Transform, Transform)> {
        let joint = self.joints.joints.get(index)?.as_ref()?;
        if !joint.enabled || !joint.locks_anchor() || self.joint_is_parked(joint.body_a, joint.body_b) {
            return None;
        }
        Some((
            joint.body_a,
            joint.body_b,
            joint.local_frame_a,
            joint.local_frame_b,
        ))
    }

    /// Inverse mass of an awake dynamic body, or zero when the body must not move.
    fn anchor_weight(&self, id: BodyId) -> f32 {
        if !self.is_body_alive(id) {
            return 0.0;
        }
        let body = &self.bodies[id.index()];
        if body.body_type == BodyType::Dynamic
            && body.set_index == AWAKE_SET
            && body.inv_mass > 0.0
            && !body.motion_locks.all_linear()
        {
            body.inv_mass
        } else {
            0.0
        }
    }

    /// Translate an awake dynamic body by `delta` and refresh its boxes. The sweep start
    /// (`center0`, `rotation0`) and the velocities stay as the step left them.
    fn nudge_awake_origin(&mut self, id: BodyId, delta: Vec3, moved: &mut Vec<i32>) {
        if !delta.is_finite() {
            return;
        }
        let body = &mut self.bodies[id.index()];
        body.transform.p += delta;
        body.center += delta;
        let aabb = body
            .shape
            .geometry
            .compute_aabb(body.transform)
            .inflate(SPECULATIVE_DISTANCE);
        body.shape.aabb = aabb;
        if !body.shape.fat_aabb.contains(aabb) {
            body.shape.fat_aabb = aabb.inflate(body.shape.aabb_margin);
            self.mark_proxy_dirty(id.0);
        }
        moved.push(id.raw());
    }

    /// True when `manifold` is sticking strictly inside its Coulomb friction cone.
    fn is_manifold_sticking(friction: f32, manifold: &Manifold, n: Vec3) -> bool {
        // Margin below the Coulomb cone boundary so a sliding contact clamped onto
        // `friction * normal_impulse` (whose 3D reconstruction can round a few ULPs inward)
        // is not misclassified as sticking.
        const STICK_CONE_SCALE: f32 = 1.0 - 1.0e-4;
        if !(friction > 0.0 && friction.is_finite()) {
            return false;
        }
        let mut normal_impulse = 0.0f32;
        for point in manifold.points() {
            normal_impulse += point.normal_impulse;
        }
        if !(normal_impulse > 0.0 && normal_impulse.is_finite()) {
            return false;
        }
        let ft = manifold.friction_impulse - n.scale(manifold.friction_impulse.dot(n));
        let limit = friction * normal_impulse * STICK_CONE_SCALE;
        let ft_sq = ft.length_squared();
        ft_sq.is_finite() && limit.is_finite() && ft_sq < limit * limit
    }

    /// True when `id` has at least one touching non-partner solid manifold that is sticking
    /// strictly inside its Coulomb friction cone (ADR-15914).
    fn has_sticking_non_partner_contact(&self, id: BodyId) -> bool {
        let body = &self.bodies[id.index()];
        if body.shape.is_sensor || body.shape.query_only {
            return false;
        }
        let mut key = body.head_contact_key;
        while key != NULL {
            let contact_id = (key >> 1) as usize;
            let edge = (key & 1) as usize;
            let c = &self.contacts[contact_id];
            key = c.edges[edge].next_key;
            if !(c.alive && c.sim.touching()) {
                continue;
            }
            let other_id = c.edges[1 - edge].body_id;
            let Some(other) = self.bodies.get(other_id as usize) else {
                continue;
            };
            if !other.alive
                || other.set_index == DISABLED_SET
                || other.shape.is_sensor
                || other.shape.query_only
            {
                continue;
            }
            if self.shares_enabled_joint(id.0, other_id) {
                continue;
            }
            let sign = if edge == 1 { 1.0 } else { -1.0 };
            for manifold in c.sim.manifolds() {
                if manifold.point_count == 0 {
                    continue;
                }
                let n = manifold.normal.scale(sign);
                if !(n.is_finite() && n.length_squared() > 0.0) {
                    continue;
                }
                if Self::is_manifold_sticking(c.sim.friction, manifold, n) {
                    return true;
                }
            }
        }
        false
    }

    /// Clamp `delta` against every touching solid contact of `id` (skipping `skip_body` and any
    /// enabled joint partner of `id`) without pushing the other body.
    fn clamp_delta_against_solid_contacts(&self, id: BodyId, mut delta: Vec3, skip_body: i32) -> Vec3 {
        let body = &self.bodies[id.index()];
        if body.shape.is_sensor || body.shape.query_only {
            return delta;
        }
        let mut key = body.head_contact_key;
        while key != NULL {
            let contact_id = (key >> 1) as usize;
            let edge = (key & 1) as usize;
            let c = &self.contacts[contact_id];
            key = c.edges[edge].next_key;
            if !(c.alive && c.sim.touching()) {
                continue;
            }
            let other_id = c.edges[1 - edge].body_id;
            if other_id == skip_body {
                continue;
            }
            let Some(other) = self.bodies.get(other_id as usize) else {
                continue;
            };
            if !other.alive
                || other.set_index == DISABLED_SET
                || other.shape.is_sensor
                || other.shape.query_only
            {
                continue;
            }
            if self.shares_enabled_joint(id.0, other_id) {
                continue;
            }
            // Manifold normal points from edge 0 to edge 1; orient outward from `other` toward `id`.
            let sign = if edge == 1 { 1.0 } else { -1.0 };
            for manifold in c.sim.manifolds() {
                if manifold.point_count == 0 {
                    continue;
                }
                let n = manifold.normal.scale(sign);
                if !(n.is_finite() && n.length_squared() > 0.0) {
                    continue;
                }
                let into = delta.dot(n);
                if Self::is_manifold_sticking(c.sim.friction, manifold, n) {
                    delta = if into > 0.0 { n.scale(into) } else { Vec3::ZERO };
                    if delta == Vec3::ZERO {
                        return Vec3::ZERO;
                    }
                } else if into < 0.0 {
                    delta -= n.scale(into);
                }
            }
        }
        delta
    }

    /// Clamp `delta` against every touching solid contact whose other body is not an enabled joint
    /// partner of `id`, allowing non-sticking or violent (`> 1 cm` inward) awake dynamic contacts
    /// to recoil by their combined-mass share so `id` never penetrates `other` without pinning a
    /// jointed limb to a free-flying dynamic collider.
    ///
    /// Pass 1 removes inward normal motion into every immobile non-partner contact (Static,
    /// Kinematic, sleeping, or linearly locked Dynamic), drops the tangential component across
    /// sticking awake dynamic contacts and non-rocking (`|omega_body - omega_other| <= 0.5 rad/s`)
    /// sticking immobile contacts, and drops gentle (`<= 1 cm` inward) normal motion into sticking
    /// Dynamic contacts with zero recoil. Pass 2 resolves any remaining inward normal motion into
    /// an awake movable Dynamic non-partner (non-sticking contacts and violent `> 1 cm` sticking
    /// impacts) by computing its combined-mass recoil clamped against its own contacts, then
    /// clamping `id`'s inward normal to match so relative inward penetration stays zero
    /// (ADR-15914).
    fn clamp_delta_against_contacts(
        &self,
        id: BodyId,
        w_self: f32,
        w_partner: f32,
        mut delta: Vec3,
        recoils: &mut Vec<(BodyId, Vec3)>,
    ) -> Vec3 {
        // Minimum inward normal displacement (1 cm) required before a sticking awake dynamic
        // non-partner contact recoils in Pass 2. Gentle sticking displacements (<= 1 cm, such as
        // resting or landing ragdoll limbs) drop their inward normal with zero recoil, while
        // non-sticking contacts and violent impacts (> 1 cm inward) keep combined-mass recoil
        // (ADR-15914).
        const STICKING_DYNAMIC_RECOIL_THRESHOLD: f32 = 1.0e-2;
        // Maximum relative angular speed (rad/s) for an immobile-support contact to count as
        // statically sticking for tangential projection clamping. A body rocking or rolling over
        // an immobile contact patch (e.g., a swing foot pivoting on a static floor under active
        // ankle torque) can sit inside the linear friction cone at the patch center while actively
        // rotating; allowing tangential ankle closure above this threshold keeps inward normal
        // clamping intact without stalling lateral foot alignment (ADR-15914).
        const IMMOBILE_STICKING_MAX_ANGULAR_SPEED: f32 = 0.5;
        const IMMOBILE_STICKING_MAX_ANGULAR_SPEED_SQ: f32 =
            IMMOBILE_STICKING_MAX_ANGULAR_SPEED * IMMOBILE_STICKING_MAX_ANGULAR_SPEED;
        recoils.clear();
        let body = &self.bodies[id.index()];
        if body.shape.is_sensor || body.shape.query_only {
            return delta;
        }
        // Pass 1: immobile supports (normal + sticking tangential) and sticking clamps on all
        // awake dynamic contacts.
        let mut has_movable_dynamic = false;
        let mut key = body.head_contact_key;
        while key != NULL {
            let contact_id = (key >> 1) as usize;
            let edge = (key & 1) as usize;
            let c = &self.contacts[contact_id];
            key = c.edges[edge].next_key;
            if !(c.alive && c.sim.touching()) {
                continue;
            }
            let other_id = c.edges[1 - edge].body_id;
            let Some(other) = self.bodies.get(other_id as usize) else {
                continue;
            };
            if !other.alive
                || other.set_index == DISABLED_SET
                || other.shape.is_sensor
                || other.shape.query_only
            {
                continue;
            }
            if self.shares_enabled_joint(id.0, other_id) {
                continue;
            }
            let other_body_id = BodyId::from_raw(other_id);
            let w_other = self.anchor_weight(other_body_id);
            let sign = if edge == 1 { 1.0 } else { -1.0 };
            if w_other > 0.0 {
                has_movable_dynamic = true;
                for manifold in c.sim.manifolds() {
                    if manifold.point_count == 0 {
                        continue;
                    }
                    let n = manifold.normal.scale(sign);
                    if !(n.is_finite() && n.length_squared() > 0.0) {
                        continue;
                    }
                    if Self::is_manifold_sticking(c.sim.friction, manifold, n) {
                        let into = delta.dot(n);
                        // Drop tangential drag; also drop gentle (<= 1 cm) inward normal
                        // displacement without dynamic recoil. Outward separation (`into > 0`)
                        // stays permitted and violent inward impacts (`-into > threshold`) defer
                        // to Pass 2's combined-mass recoil.
                        delta = if into > 0.0 || -into > STICKING_DYNAMIC_RECOIL_THRESHOLD {
                            n.scale(into)
                        } else {
                            Vec3::ZERO
                        };
                        if delta == Vec3::ZERO {
                            return Vec3::ZERO;
                        }
                    }
                }
            } else {
                let rel_w = body.angular_velocity - other.angular_velocity;
                let rel_w_sq = rel_w.length_squared();
                let immobile_sticking_allowed =
                    rel_w_sq.is_finite() && rel_w_sq <= IMMOBILE_STICKING_MAX_ANGULAR_SPEED_SQ;
                for manifold in c.sim.manifolds() {
                    if manifold.point_count == 0 {
                        continue;
                    }
                    let n = manifold.normal.scale(sign);
                    if !(n.is_finite() && n.length_squared() > 0.0) {
                        continue;
                    }
                    let into = delta.dot(n);
                    if immobile_sticking_allowed && Self::is_manifold_sticking(c.sim.friction, manifold, n) {
                        delta = if into > 0.0 { n.scale(into) } else { Vec3::ZERO };
                        if delta == Vec3::ZERO {
                            return Vec3::ZERO;
                        }
                    } else if into < 0.0 {
                        delta -= n.scale(into);
                    }
                }
            }
        }
        if !has_movable_dynamic || delta == Vec3::ZERO {
            return delta;
        }
        // Pass 2: inward normal against awake movable dynamic non-partners with combined-mass
        // recoil clamped against each dynamic partner's own contacts.
        // Moving `id` (inv mass `w_self`) together with `other` (inv mass `w_other`) has effective
        // inverse mass `w12 = w_self * w_other / (w_self + w_other)`, so the share relative to the
        // joint's initial `w_self / (w_self + w_partner)` split is
        // `w_other * (w_self + w_partner) / (w_self * w_other + w_partner * (w_self + w_other))`.
        let mut key = self.bodies[id.index()].head_contact_key;
        while key != NULL {
            let contact_id = (key >> 1) as usize;
            let edge = (key & 1) as usize;
            let c = &self.contacts[contact_id];
            key = c.edges[edge].next_key;
            if !(c.alive && c.sim.touching()) {
                continue;
            }
            let other_id = c.edges[1 - edge].body_id;
            let Some(other) = self.bodies.get(other_id as usize) else {
                continue;
            };
            if !other.alive
                || other.set_index == DISABLED_SET
                || other.shape.is_sensor
                || other.shape.query_only
            {
                continue;
            }
            if self.shares_enabled_joint(id.0, other_id) {
                continue;
            }
            let other_body_id = BodyId::from_raw(other_id);
            let w_other = self.anchor_weight(other_body_id);
            if w_other <= 0.0 {
                continue;
            }
            let sign = if edge == 1 { 1.0 } else { -1.0 };
            for manifold in c.sim.manifolds() {
                if manifold.point_count == 0 {
                    continue;
                }
                let n = manifold.normal.scale(sign);
                if !(n.is_finite() && n.length_squared() > 0.0) {
                    continue;
                }
                let into = delta.dot(n);
                if into >= 0.0 {
                    continue;
                }
                if -into <= STICKING_DYNAMIC_RECOIL_THRESHOLD
                    && Self::is_manifold_sticking(c.sim.friction, manifold, n)
                {
                    delta -= n.scale(into);
                    if delta == Vec3::ZERO {
                        recoils.clear();
                        return Vec3::ZERO;
                    }
                    continue;
                }
                let denom = w_self * w_other + w_partner * (w_self + w_other);
                let other_delta = if denom.is_finite() && denom > 0.0 {
                    let ratio = det_min(1.0, (w_other * (w_self + w_partner)) / denom);
                    let want_other = n.scale(into * ratio);
                    self.clamp_delta_against_solid_contacts(other_body_id, want_other, id.0)
                } else {
                    Vec3::ZERO
                };
                // Clamp `id`'s inward normal to match what `other` actually vacated along `n`.
                let other_into = det_max(into, det_min(0.0, other_delta.dot(n)));
                let blocked = into - other_into;
                if blocked < 0.0 {
                    delta -= n.scale(blocked);
                }
                if other_into < 0.0 && other_delta.dot(other_delta) > 0.0 {
                    recoils.push((other_body_id, other_delta));
                }
                if delta == Vec3::ZERO {
                    recoils.clear();
                    return Vec3::ZERO;
                }
            }
        }
        delta
    }

    fn close_locked_anchor(
        &mut self,
        raw_a: i32,
        raw_b: i32,
        frame_a: Transform,
        frame_b: Transform,
        slop: AnchorSlop,
        moved: &mut Vec<i32>,
    ) {
        let id_a = BodyId::from_raw(raw_a);
        let id_b = BodyId::from_raw(raw_b);
        if !self.is_body_alive(id_a) || !self.is_body_alive(id_b) {
            return;
        }
        let weight_a = self.anchor_weight(id_a);
        let weight_b = self.anchor_weight(id_b);
        let weight = weight_a + weight_b;
        if !(weight.is_finite() && weight > 0.0) {
            return;
        }
        let effective_slop = match slop {
            AnchorSlop::ContactExcessBeyond { slop_sq, deadband } => {
                let sticking = (weight_a > 0.0 && self.has_sticking_non_partner_contact(id_a))
                    || (weight_b > 0.0 && self.has_sticking_non_partner_contact(id_b));
                if sticking {
                    AnchorSlop::ExcessBeyond { deadband }
                } else {
                    AnchorSlop::FullAbove { slop_sq }
                }
            }
            other => other,
        };
        let anchor = |body: &Body, frame: Transform| body.transform.p + body.transform.q.rotate(frame.p);
        let separation =
            anchor(&self.bodies[id_b.index()], frame_b) - anchor(&self.bodies[id_a.index()], frame_a);
        let sep_sq = separation.dot(separation);
        let correction = match effective_slop {
            AnchorSlop::FullAbove { slop_sq } => {
                if !(sep_sq.is_finite() && sep_sq > slop_sq) {
                    return;
                }
                separation
            }
            AnchorSlop::ExcessBeyond { deadband } => {
                let deadband_sq = deadband * deadband;
                if !(sep_sq.is_finite() && sep_sq > deadband_sq) {
                    return;
                }
                if deadband > 0.0 {
                    let sep = crate::linalg::sqrt(sep_sq);
                    if !(sep.is_finite() && sep > deadband) {
                        return;
                    }
                    separation.scale((sep - deadband) / sep)
                } else {
                    separation
                }
            }
            AnchorSlop::ContactExcessBeyond { .. } => unreachable!(),
        };
        let mut recoils = Vec::new();
        if weight_a > 0.0 {
            let delta = self.clamp_delta_against_contacts(
                id_a,
                weight_a,
                weight_b,
                correction.scale(weight_a / weight),
                &mut recoils,
            );
            if delta.dot(delta) > 0.0 {
                self.nudge_awake_origin(id_a, delta, moved);
                for &(other_id, other_delta) in &recoils {
                    self.nudge_awake_origin(other_id, other_delta, moved);
                }
            }
        }
        if weight_b > 0.0 {
            let delta = self.clamp_delta_against_contacts(
                id_b,
                weight_b,
                weight_a,
                correction.scale(-weight_b / weight),
                &mut recoils,
            );
            if delta.dot(delta) > 0.0 {
                self.nudge_awake_origin(id_b, delta, moved);
                for &(other_id, other_delta) in &recoils {
                    self.nudge_awake_origin(other_id, other_delta, moved);
                }
            }
        }
    }

    /// Stop bodies in `moved` at the first solid time of impact of the correction just applied.
    ///
    /// Fractions are computed against the corrected poses, then the rewinds are applied, so the
    /// result does not depend on body order. An empty list builds no candidate set. Continuous
    /// collision turned off leaves every correction as the pass wrote it.
    fn clamp_projected_motion(&mut self, moved: &mut Vec<i32>) {
        if moved.is_empty() || !self.def.enable_continuous {
            moved.clear();
            return;
        }
        let _span = tracing::trace_span!("phys_core.projection_ccd").entered();
        moved.sort_unstable();
        moved.dedup();
        let mut targets = core::mem::take(&mut self.step_scratch.ccd_targets);
        targets.rebuild(&self.bodies);
        let mut hits = Vec::new();
        for &id in &*moved {
            if let Some(fraction) = crate::ccd::projection_toi_fraction(self, id, &targets) {
                hits.push((id, fraction));
            }
        }
        self.step_scratch.ccd_targets = targets;
        for (id, fraction) in hits {
            if let Some(body) = self.bodies.get_mut(id as usize) {
                crate::ccd::rewind_projected_body(body, fraction);
                self.mark_proxy_dirty(id);
            }
        }
        moved.clear();
    }

    /// Pull six-dof rotation limits back onto their bounds by a position correction.
    ///
    /// This is not part of [`Self::step`]. Each pass walks joints in id order. A free rotation
    /// axis (`limit` at ±π) is left alone, so a drive sag on a free hinge stays. A limited or
    /// locked axis is clamped with the swing-twist limit. The correction is one world rotation,
    /// split by inverse inertia about that axis, and each awake dynamic body rotates about its
    /// own anchor. A sticking contact with a static or kinematic support lifts the rotating body
    /// along the contact normal as needed to preserve the clearance of its contact points.
    /// A static, kinematic, sleeping or disabled body stays put. An angle error of
    /// 0.001 rad or less is left as it is. Velocities and the sweep start (`center0`,
    /// `rotation0`) are not changed. Other joint kinds are not projected. `iterations` above 32
    /// is capped, and `0` does nothing.
    ///
    /// When continuous collision is enabled, each body this pass rotated is then swept from the
    /// pose the step left to the corrected pose. A solid hit strictly between those poses stops
    /// the body there. A correction that already touches a solid and moves deeper into it is
    /// dropped. The velocity and that sweep start stay, and a body joined by an enabled joint is
    /// not an obstacle. The next [`Self::step`] sweeps from the published pose. See ADR-15123.
    pub fn project_rotation_limits(&mut self, iterations: u32) {
        let passes = iterations.min(32);
        if passes == 0 {
            return;
        }
        let _span = tracing::trace_span!("phys_core.project_rotation_limits").entered();
        let mut moved = Vec::new();
        for _ in 0..passes {
            let count = self.joints.joints.len();
            for index in 0..count {
                self.close_rotation_limit_at(index, &mut moved);
            }
        }
        if !moved.is_empty() {
            self.bump_query_full_epoch();
        }
        self.clamp_projected_motion(&mut moved);
    }

    /// Inverse inertia of an awake dynamic body about a unit `axis`, or zero when it must not turn.
    fn angular_weight(&self, id: BodyId, axis: Vec3) -> f32 {
        if !self.is_body_alive(id) {
            return 0.0;
        }
        let body = &self.bodies[id.index()];
        if body.body_type != BodyType::Dynamic || body.set_index != AWAKE_SET {
            return 0.0;
        }
        let weight = axis.dot(body.inv_inertia_world.mul_v(axis));
        if weight.is_finite() && weight > 0.0 {
            weight
        } else {
            0.0
        }
    }

    /// Keep sticking contact points from moving deeper into an immovable support. An anchor
    /// above the contact patch can otherwise rotate a resting limb back into the floor after
    /// the velocity solve. Each touching point can use any clearance it already has.
    fn supported_rotation_origin(&self, id: BodyId, q: Quaternion, mut origin: Vec3) -> Vec3 {
        let body = &self.bodies[id.index()];
        if body.shape.is_sensor || body.shape.query_only {
            return origin;
        }
        let mut key = body.head_contact_key;
        while key != NULL {
            let edge = (key & 1) as usize;
            let contact = &self.contacts[(key >> 1) as usize];
            key = contact.edges[edge].next_key;
            if !contact.alive || !contact.sim.touching() {
                continue;
            }
            let other_id = contact.edges[1 - edge].body_id;
            let other = &self.bodies[other_id as usize];
            if other.body_type == BodyType::Dynamic
                || !other.alive
                || other.set_index == DISABLED_SET
                || other.shape.is_sensor
                || other.shape.query_only
                || self.shares_enabled_joint(id.0, other_id)
            {
                continue;
            }
            let (cached, other_cached) = if edge == 0 {
                (contact.sim.cached_rotation_a, contact.sim.cached_rotation_b)
            } else {
                (contact.sim.cached_rotation_b, contact.sim.cached_rotation_a)
            };
            for manifold in contact.sim.manifolds() {
                let outward = if edge == 0 {
                    -manifold.normal
                } else {
                    manifold.normal
                };
                // A sticking patch has material points that stay paired across the correction.
                // Sliding points can leave the patch as a limb rolls across the support.
                if !Self::is_manifold_sticking(contact.sim.friction, manifold, outward) {
                    continue;
                }
                for point in manifold.points() {
                    let (arm, other_arm) = if edge == 0 {
                        (point.anchor_a, point.anchor_b)
                    } else {
                        (point.anchor_b, point.anchor_a)
                    };
                    let local_arm = cached.inv_rotate(arm);
                    let current_arm = body.transform.q.rotate(local_arm);
                    let other_arm = other.transform.q.rotate(other_cached.inv_rotate(other_arm));
                    let separation = point.base_separation
                        + ((body.center - other.center) + (current_arm - other_arm)).dot(outward);
                    let local_point = body.local_center + local_arm;
                    let displacement = (origin - body.transform.p)
                        + (q.rotate(local_point) - body.transform.q.rotate(local_point));
                    let remaining = det_max(separation, 0.0) + displacement.dot(outward);
                    if remaining < 0.0 {
                        origin -= outward.scale(remaining);
                    }
                }
            }
        }
        origin
    }

    /// Rotate an awake dynamic body by `radians` about `axis` through its anchor. The sweep start
    /// (`center0`, `rotation0`) and the velocities stay as the step left them.
    fn rotate_awake_about_anchor(
        &mut self,
        id: BodyId,
        axis: Vec3,
        radians: f32,
        anchor_local: Vec3,
        math: &dyn DetMath,
        moved: &mut Vec<i32>,
    ) {
        if !radians.is_finite() || radians == 0.0 || !self.is_body_alive(id) {
            return;
        }
        let body = &self.bodies[id.index()];
        if body.body_type != BodyType::Dynamic || body.set_index != AWAKE_SET {
            return;
        }
        let (half_sin, half_cos) = DetMath::sin_cos(math, 0.5 * radians);
        let rot = Quaternion::from_axis_half_cos_sin(axis, half_cos, half_sin);
        let q = rot.mul_quat(body.transform.q).normalize();
        let anchor_world = body.transform.p + body.transform.q.rotate(anchor_local);
        let p = self.supported_rotation_origin(id, q, anchor_world - q.rotate(anchor_local));
        if !p.is_finite() || !q.v.is_finite() || !q.s.is_finite() {
            return;
        }
        let body = &mut self.bodies[id.index()];
        body.transform.q = q;
        body.transform.p = p;
        body.center = p + q.rotate(body.local_center);
        body.inv_inertia_world = body.world_inv_inertia_at(q);
        let aabb = body
            .shape
            .geometry
            .compute_aabb(body.transform)
            .inflate(SPECULATIVE_DISTANCE);
        body.shape.aabb = aabb;
        if !body.shape.fat_aabb.contains(aabb) {
            body.shape.fat_aabb = aabb.inflate(body.shape.aabb_margin);
            self.mark_proxy_dirty(id.0);
        }
        moved.push(id.raw());
    }

    /// Clamp joint `index` when it is an enabled six-dof joint with a rotation axis that is not free.
    fn close_rotation_limit_at(&mut self, index: usize, moved: &mut Vec<i32>) {
        let math = PinnedLibm;
        let Some((raw_a, raw_b, frame_a, frame_b, limits, swing_type)) = (|| {
            let joint = self.joints.joints.get(index)?.as_ref()?;
            if !joint.enabled || self.joint_is_parked(joint.body_a, joint.body_b) {
                return None;
            }
            let JointKind::SixDof(six) = &joint.kind else {
                return None;
            };
            let limits = [
                (six.limit_min[3], six.limit_max[3]),
                (six.limit_min[4], six.limit_max[4]),
                (six.limit_min[5], six.limit_max[5]),
            ];
            let all_free = limits.iter().all(|(min, max)| *min <= -PI && *max >= PI);
            if all_free {
                return None;
            }
            Some((
                joint.body_a,
                joint.body_b,
                joint.local_frame_a,
                joint.local_frame_b,
                limits,
                six.swing_twist.swing_type,
            ))
        })() else {
            return;
        };
        let id_a = BodyId::from_raw(raw_a);
        let id_b = BodyId::from_raw(raw_b);
        if !self.is_body_alive(id_a) || !self.is_body_alive(id_b) {
            return;
        }
        let quat_a = self.bodies[id_a.index()].transform.q.mul_quat(frame_a.q);
        let quat_b = self.bodies[id_b.index()].transform.q.mul_quat(frame_b.q);
        let rel = quat_a.inv_mul(quat_b);
        let mut part = SwingTwistPart::default();
        part.swing_type = swing_type;
        part.set_limits(limits[0], limits[1], limits[2], &math);
        let (swing, twist) = swing_twist_x(rel);
        let (clamped_swing, clamped_twist, flags) = part.clamp_swing_twist(swing, twist, &math);
        if flags == 0 {
            return;
        }
        let target = clamped_swing.mul_quat(clamped_twist).normalize();
        // World rotation that lands the relative pose on the limit if only body B turns.
        // Body A takes the opposite fraction of the same axis, so the relative angle changes
        // by the whole correction.
        let mut full = quat_a.mul_quat(target).mul_quat(quat_b.conjugate()).normalize();
        if full.s < 0.0 {
            full = Quaternion::new(-full.v, -full.s);
        }
        let (half_sin, axis) = full.v.length_and_normalize();
        if axis == Vec3::ZERO {
            return;
        }
        let angle = 2.0 * DetMath::atan2(&math, half_sin, full.s);
        // 0.001 rad. A settled limit sits closer than this and must not be snapped.
        const ANGULAR_SLOP: f32 = 1.0e-3;
        if !(angle.is_finite() && angle > ANGULAR_SLOP) {
            return;
        }
        let weight_a = self.angular_weight(id_a, axis);
        let weight_b = self.angular_weight(id_b, axis);
        let weight = weight_a + weight_b;
        if !(weight.is_finite() && weight > 0.0) {
            return;
        }
        let share_b = weight_b / weight;
        if weight_a > 0.0 {
            self.rotate_awake_about_anchor(id_a, axis, (share_b - 1.0) * angle, frame_a.p, &math, moved);
        }
        if weight_b > 0.0 {
            self.rotate_awake_about_anchor(id_b, axis, share_b * angle, frame_b.p, &math, moved);
        }
    }

    /// The body origin's world position.
    pub fn position(&self, id: BodyId) -> Vec3 {
        self.body(id).transform.p
    }

    /// The body's world rotation.
    pub fn rotation(&self, id: BodyId) -> Quaternion {
        self.body(id).transform.q
    }

    /// The body's world transform.
    pub fn transform(&self, id: BodyId) -> Transform {
        self.body(id).transform
    }

    /// The centre of mass in world coordinates.
    pub fn center_of_mass(&self, id: BodyId) -> Vec3 {
        self.body(id).center
    }

    /// The centre-of-mass velocity (zero while asleep).
    pub fn linear_velocity(&self, id: BodyId) -> Vec3 {
        self.body(id).linear_velocity
    }

    /// The angular velocity (zero while asleep).
    pub fn angular_velocity(&self, id: BodyId) -> Vec3 {
        self.body(id).angular_velocity
    }

    /// Reads a live body's type, world transform, linear velocity and angular velocity in one
    /// lookup. Returns `None` if `id` is out of bounds or destroyed.
    #[inline]
    #[must_use]
    pub fn body_kinematics(&self, id: BodyId) -> Option<(BodyType, Transform, Vec3, Vec3)> {
        if id.0 < 0 {
            return None;
        }
        let body = self.bodies.get(id.0 as usize)?;
        if !body.alive {
            return None;
        }
        Some((
            body.body_type,
            body.transform,
            body.linear_velocity,
            body.angular_velocity,
        ))
    }

    /// Reads a live, generation-matched body's center of mass, rotation, velocities, tight world
    /// AABB, and 32-bit filter category mask in one lookup. Returns `None` if `id` is out of
    /// bounds, destroyed, or its generation differs from `generation`.
    #[inline]
    #[must_use]
    pub fn body_obstacle_pose(&self, id: BodyId, generation: u32) -> Option<BodyObstaclePose> {
        if id.0 < 0 {
            return None;
        }
        let body = self.bodies.get(id.0 as usize)?;
        if !body.alive || u32::from(body.generation) != generation {
            return None;
        }
        Some(BodyObstaclePose {
            body_type: body.body_type,
            center_of_mass: body.center,
            rotation: body.transform.q,
            linear_velocity: body.linear_velocity,
            angular_velocity: body.angular_velocity,
            aabb: body.shape.aabb,
            category_mask: body.shape.filter.category_bits as u32,
        })
    }

    /// The body's mass (zero for a static body).
    pub fn mass(&self, id: BodyId) -> f32 {
        self.body(id).mass
    }

    /// The body's inverse mass (zero for static and kinematic bodies).
    pub fn inv_mass(&self, id: BodyId) -> f32 {
        self.body(id).inv_mass
    }

    /// The body's local-space center of mass.
    pub fn local_center(&self, id: BodyId) -> Vec3 {
        self.body(id).local_center
    }

    /// The body's local-space rotational inertia about its center of mass.
    pub fn local_inertia(&self, id: BodyId) -> Mat3 {
        self.body(id).inertia
    }

    /// The body's local-space inverse rotational inertia about its center of mass.
    pub fn inv_inertia_local(&self, id: BodyId) -> Mat3 {
        self.body(id).inv_inertia_local
    }

    /// The body's world-space inverse rotational inertia about its center of mass.
    pub fn inv_inertia_world(&self, id: BodyId) -> Mat3 {
        self.body(id).inv_inertia_world
    }

    /// The body's linear damping rate (1/s).
    pub fn linear_damping(&self, id: BodyId) -> f32 {
        self.body(id).linear_damping
    }

    /// The body's angular damping rate (1/s).
    pub fn angular_damping(&self, id: BodyId) -> f32 {
        self.body(id).angular_damping
    }

    /// The body's multiplier on world gravity.
    pub fn gravity_scale(&self, id: BodyId) -> f32 {
        self.body(id).gravity_scale
    }

    /// The body's sleep speed threshold (m/s).
    pub fn sleep_threshold(&self, id: BodyId) -> f32 {
        self.body(id).sleep_threshold
    }

    /// Whether sleeping is enabled on this body.
    pub fn is_sleep_enabled(&self, id: BodyId) -> bool {
        self.body(id).enable_sleep
    }

    /// Whether fast-rotation clamping is bypassed for this body.
    pub fn allow_fast_rotation(&self, id: BodyId) -> bool {
        self.body(id).allow_fast_rotation
    }

    /// The accumulated external force queued for the next step (N).
    pub fn accumulated_force(&self, id: BodyId) -> Vec3 {
        self.body(id).force
    }

    /// The accumulated external torque queued for the next step (N·m).
    pub fn accumulated_torque(&self, id: BodyId) -> Vec3 {
        self.body(id).torque
    }

    /// Zero the accumulated external force and torque on a live body.
    ///
    /// A core step applies those loads on every substep, then `finalize_body` zeroes them once.
    /// The GPU integrate shader reads the same words from a read-only buffer for every substep of
    /// one frame, so the tier calls this after that frame's dispatch returns. Velocity, damping,
    /// gravity scale, and the awake set stay as they are. A dead id is ignored.
    pub fn clear_accumulated_loads(&mut self, id: BodyId) {
        if !self.is_body_alive(id) {
            return;
        }
        let body = &mut self.bodies[id.0 as usize];
        body.force = Vec3::ZERO;
        body.torque = Vec3::ZERO;
    }

    /// Per-axis reach of the body's shape from its local center of mass.
    pub fn max_extent(&self, id: BodyId) -> Vec3 {
        self.body(id).max_extent
    }

    /// The body's tight world-space bounding box.
    pub fn body_aabb(&self, id: BodyId) -> Aabb {
        self.body(id).shape.aabb
    }

    /// The body's collision group id (`0` collides with everything; equal negative values disable
    /// pairwise collisions within the group).
    pub fn collision_group(&self, id: BodyId) -> i32 {
        self.body(id).collision_group
    }

    /// Set a body's collision group id (`0` collides with everything; equal negative values disable
    /// pairwise collisions within the group). Existing contacts with same-group bodies are removed.
    pub fn set_collision_group(&mut self, id: BodyId, group: i32) {
        let _span = tracing::trace_span!("phys_core.collision_group").entered();
        if self.body(id).collision_group == group {
            return;
        }
        self.bodies[id.index()].collision_group = group;
        self.step_scratch.pair_cache_synced = false;
        // A static body's filter can admit a sleeping overlap that has no contact edge yet.
        let bounds = self.body(id).shape.fat_aabb;
        let candidates: Vec<_> = self
            .bodies
            .iter()
            .enumerate()
            .filter_map(|(index, body)| {
                (body.alive && body.body_type != BodyType::Static && body.shape.fat_aabb.overlaps(bounds))
                    .then_some(BodyId(index as i32))
            })
            .collect();
        for candidate in candidates {
            self.wake_body(candidate);
        }
        if group < 0 {
            let mut to_destroy = Vec::new();
            let mut key = self.bodies[id.index()].head_contact_key;
            while key != NULL {
                let cid = key >> 1;
                let edge = (key & 1) as usize;
                let c = &self.contacts[cid as usize];
                key = c.edges[edge].next_key;
                let other = c.edges[edge ^ 1].body_id;
                if self.bodies[other as usize].collision_group == group {
                    to_destroy.push(cid);
                }
            }
            for cid in to_destroy {
                self.destroy_contact(cid, false);
            }
        }
    }

    /// The rotational inertia about the centre of mass in world axes.
    pub fn world_inertia(&self, id: BodyId) -> Mat3 {
        let b = self.body(id);
        b.inertia.rotate_tensor(b.transform.q.to_matrix())
    }

    /// Override a dynamic body's mass, local center of mass and body-space inertia tensor.
    /// Returns `false` if the body is not dynamic or `mass_data` is invalid. On success the body's
    /// [`MassSource`] becomes `Override { data: mass_data, rescale: false }`.
    pub fn set_body_mass_data(&mut self, id: BodyId, mass_data: MassData) -> bool {
        if self.def.planar.is_some() && mass_data.center.z != 0.0 {
            return false;
        }
        let body = &mut self.bodies[id.index()];
        let ok = body.set_mass_data(mass_data);
        if ok {
            body.set_mass_source(MassSource::Override {
                data: mass_data,
                rescale: false,
            });
        }
        ok
    }

    /// Instantly move a body to `transform` and update its world center of mass, inverse inertia,
    /// and broadphase boxes. If `wake` is true, wakes the body's sleeping island.
    ///
    /// The rotation is renormalized. A quaternion already within `NEAR_UNIT_SLACK` of unit
    /// length still changes its last bits under `1/sqrt(l2)`; [`Self::set_body_transform_preserved`]
    /// keeps those bits.
    pub fn set_body_transform(&mut self, id: BodyId, transform: Transform, wake: bool) {
        let Some(q) = accepted_rotation(transform, true) else {
            return;
        };
        self.write_body_transform(id, Transform::new(transform.p, q), wake);
    }

    /// [`Self::set_body_transform`], but a quaternion already within `NEAR_UNIT_SLACK` of unit length
    /// is stored unchanged.
    ///
    /// A facade pose is copied in so a later write-back can publish the same bits. Renormalizing
    /// that copy makes the next step diverge from a body that was never overwritten (ADR-15669).
    /// A rotation further from unit length is still normalized, and a non-finite pose is ignored.
    pub fn set_body_transform_preserved(&mut self, id: BodyId, transform: Transform, wake: bool) {
        let Some(q) = accepted_rotation(transform, false) else {
            return;
        };
        self.write_body_transform(id, Transform::new(transform.p, q), wake);
    }

    /// Re-derives a body's stored center of mass from its published transform (`p + R local_center`).
    ///
    /// The core integrator updates `center` directly and publishes `p = center - R local_center`.
    /// A facade that stores and restores only the published origin `p` (rebuilding `center` through
    /// [`Self::set_body_transform_preserved`]) calls this on write-back so a restored body stays on
    /// the path of one that was never overwritten (ADR-15669). A zero `local_center` is unchanged.
    pub fn canonicalize_body_center(&mut self, id: BodyId) {
        if id.0 < 0 || id.index() >= self.bodies.len() {
            return;
        }
        let body = &mut self.bodies[id.index()];
        if body.local_center != Vec3::ZERO {
            let previous = body.center;
            body.center = body.transform.apply(body.local_center);
            if body.center0 == previous {
                body.center0 = body.center;
            }
        }
    }

    /// Writes an already-accepted pose. `q` is the rotation that will be stored.
    fn write_body_transform(&mut self, id: BodyId, xf: Transform, wake: bool) {
        if wake {
            self.wake_body(id);
        }
        let xf = if self.def.planar.is_some() {
            project_planar_transform(xf)
        } else {
            xf
        };
        let q = xf.q;
        let body = &mut self.bodies[id.index()];
        body.transform = xf;
        body.center = xf.apply(body.local_center);
        body.center0 = body.center;
        body.rotation0 = q;
        let rot = q.to_matrix();
        if body.is_dynamic() {
            body.inv_inertia_world = body.world_inv_inertia_with_rot(rot);
        }
        let aabb = body
            .shape
            .compute_aabb_with_rot(xf, rot)
            .inflate(SPECULATIVE_DISTANCE);
        body.shape.aabb = aabb;
        if !body.shape.fat_aabb.contains(aabb) {
            body.shape.fat_aabb = aabb.inflate(body.shape.aabb_margin);
            self.mark_proxy_dirty(id.0);
        }
        self.bump_query_full_epoch();
    }

    /// Ids of every live joint with `id` at either end, in ascending order.
    fn attached_joints(&self, id: BodyId) -> Vec<JointId> {
        self.joints
            .joints
            .iter()
            .enumerate()
            .filter_map(|(index, joint)| {
                let joint = joint.as_ref()?;
                (joint.body_a == id.0 || joint.body_b == id.0).then_some(JointId(index as i32))
            })
            .collect()
    }

    /// Change a ragdoll part between dynamic and kinematic motion while preserving its mass data.
    /// Contacts must be recreated and joints recolored because kinematic bodies take no graph bit.
    pub(crate) fn set_ragdoll_motion_type(&mut self, id: BodyId, body_type: BodyType) {
        let previous = self.body(id).body_type;
        if previous == body_type || previous == BodyType::Static || body_type == BodyType::Static {
            return;
        }
        self.wake_body(id);
        let attached = self.attached_joints(id);
        for &jid in &attached {
            self.unlink_and_uncolor_joint(jid);
        }
        let mut key = self.bodies[id.index()].head_contact_key;
        while key != NULL {
            let cid = key >> 1;
            let edge = (key & 1) as usize;
            key = self.contacts[cid as usize].edges[edge].next_key;
            self.destroy_contact(cid, false);
        }
        let body = &mut self.bodies[id.index()];
        body.body_type = body_type;
        self.step_scratch.pair_cache_synced = false;
        self.step_scratch.proxies_synced = false;
        self.step_scratch.dirty_proxies.clear();
        if body_type == BodyType::Kinematic {
            body.inv_mass = 0.0;
            body.inv_inertia_local = Mat3::ZERO;
            body.inv_inertia_world = Mat3::ZERO;
        } else {
            body.inv_mass = 1.0 / body.mass;
            body.inv_inertia_local = body.inertia.inverse_t();
            body.inv_inertia_world = body.world_inv_inertia_at(body.transform.q);
        }
        self.bump_query_full_epoch();
        for jid in attached {
            self.link_and_color_joint(jid);
        }
    }

    /// Add `delta_v` (m/s) to a dynamic or kinematic body's linear velocity, waking it if non-zero.
    pub fn add_linear_velocity(&mut self, id: BodyId, delta_v: Vec3) {
        if self.body(id).body_type == BodyType::Static || !delta_v.is_finite() {
            return;
        }
        let mut delta_v = self.body(id).motion_locks.mask_linear(delta_v);
        if self.def.planar.is_some() {
            delta_v = project_planar_linear(delta_v);
        }
        if delta_v.length_squared() > 0.0 {
            self.wake_body(id);
        }
        if self.body(id).set_index == AWAKE_SET {
            self.bodies[id.index()].linear_velocity += delta_v;
        }
    }

    /// Apply a linear impulse `impulse` (kg·m/s) at the center of mass of a dynamic body.
    pub fn apply_linear_impulse(&mut self, id: BodyId, impulse: Vec3) {
        if !self.body(id).is_dynamic() || !impulse.is_finite() {
            return;
        }
        let inv_mass = self.body(id).inv_mass;
        if inv_mass <= 0.0 {
            return;
        }
        let mut impulse = self.body(id).motion_locks.mask_linear(impulse);
        if self.def.planar.is_some() {
            impulse = project_planar_linear(impulse);
        }
        if impulse.length_squared() > 0.0 {
            self.wake_body(id);
        }
        if self.body(id).set_index == AWAKE_SET {
            let next = self.bodies[id.index()].linear_velocity + impulse.scale(inv_mass);
            if next.is_finite() {
                self.bodies[id.index()].linear_velocity = next;
            }
        }
    }

    /// Whether the body is in the awake set.
    pub fn is_awake(&self, id: BodyId) -> bool {
        self.body(id).set_index == AWAKE_SET
    }

    /// How long the body has rested (s); it sleeps once its whole island passed [`TIME_TO_SLEEP`].
    pub fn sleep_time(&self, id: BodyId) -> f32 {
        self.body(id).sleep_time
    }

    /// Number of awake bodies.
    pub fn awake_body_count(&self) -> usize {
        self.sets[AWAKE_SET as usize].bodies.len()
    }

    /// Number of live sleeping sets.
    pub fn sleeping_set_count(&self) -> usize {
        self.sets
            .iter()
            .skip(FIRST_SLEEPING_SET as usize)
            .filter(|s| s.alive)
            .count()
    }

    /// Number of live islands.
    pub fn island_count(&self) -> usize {
        self.islands.iter().filter(|i| i.alive).count()
    }

    /// Fill `out` with every alive body belonging to `island_id`, sorted by [`BodyId`] (ADR-16727).
    pub fn island_bodies(&self, island_id: u32, out: &mut Vec<BodyId>) {
        out.clear();
        let Some(island) = self.islands.get(island_id as usize) else {
            return;
        };
        if !island.alive {
            return;
        }
        for &raw in &island.bodies {
            let id = BodyId(raw);
            if self.is_alive(id) {
                out.push(id);
            }
        }
        out.sort_unstable();
    }

    /// Fill `out` with every alive body in the same island as `id` (or `[id]` if `id` is alive with
    /// no island), sorted by [`BodyId`] (ADR-16727).
    pub fn body_island_members(&self, id: BodyId, out: &mut Vec<BodyId>) {
        if let Some(island_id) = self.body_island_id(id) {
            self.island_bodies(island_id, out);
        } else {
            out.clear();
            if self.is_alive(id) {
                out.push(id);
            }
        }
    }

    /// Number of live contacts, touching or not.
    pub fn contact_count(&self) -> usize {
        self.contacts.iter().filter(|c| c.alive).count()
    }

    /// Number of live touching contacts, awake or asleep.
    pub fn touching_contact_count(&self) -> usize {
        self.contacts.iter().filter(|c| c.alive && c.touching).count()
    }

    /// Iterate over every live contact without allocating.
    ///
    /// Awake touching contacts come first in exact solve order: the overflow color
    /// ([`OVERFLOW_INDEX`]), then colors `0..OVERFLOW_INDEX` in index order (matching the solver's
    /// prepare/warm-start/solve/relax order). Remaining live contacts (not-touching awake, disabled,
    /// and sleeping) follow in solver-set order.
    pub fn contacts(&self) -> Contacts<'_> {
        Contacts::new(self)
    }

    /// Every live touching contact, sorted by `(body_a, child_a, body_b, child_b)` with
    /// `(body_a, child_a) < (body_b, child_b)`, so the list does not depend on contact-slot reuse.
    /// `normal_impulse` sums `total_normal_impulse` over the contact's manifold points: the normal
    /// impulse the contact applied over the last step (N·s). `flipped` says whether the contact's
    /// shape A is on `body_b`, which orients the manifolds [`World::contacts_between`] returns.
    pub fn touching_pairs(&self) -> Vec<TouchingPair> {
        let mut out: Vec<TouchingPair> = self
            .contacts
            .iter()
            .filter(|c| c.alive && c.sim.touching())
            .map(|c| {
                let (body_a, child_a, body_b, child_b) =
                    pair_key(c.edges[0].body_id, c.child_a, c.edges[1].body_id, c.child_b);
                let flipped = (body_a, child_a) != (c.edges[0].body_id, c.child_a);
                let mut normal_impulse = 0.0f32;
                for manifold in c.sim.manifolds() {
                    for point in manifold.points() {
                        normal_impulse += point.total_normal_impulse;
                    }
                }
                TouchingPair {
                    body_a: BodyId(body_a),
                    child_a,
                    body_b: BodyId(body_b),
                    child_b,
                    normal_impulse,
                    flipped,
                }
            })
            .collect();
        out.sort_by_key(|p| (p.body_a, p.child_a, p.body_b, p.child_b));
        out
    }

    /// The next live touching contact at or after `index` in the contact array.
    ///
    /// Returns `(resume, slot)`: `slot` is the contact's index and `resume` is the index a
    /// following call passes. The filter matches [`World::touching_pairs`] (`alive` and the
    /// narrowphase touching flag) and the walk allocates nothing. Slots come out in array order,
    /// not the sorted pair-key order of [`World::touching_pairs`].
    pub fn touching_slot(&self, mut index: usize) -> Option<(usize, usize)> {
        while index < self.contacts.len() {
            let slot = index;
            index += 1;
            let c = &self.contacts[slot];
            if c.alive && c.sim.touching() {
                return Some((index, slot));
            }
        }
        None
    }

    /// The touching contact in `slot`, or `None` when that slot is empty or not touching.
    ///
    /// Body order is the sorted pair key of [`World::touching_pairs`]. `flipped` is set when that
    /// sort swapped the contact's own shape order: the manifolds stay in the contact's order, so
    /// their normals then point from `body_b` toward `body_a` and each point's `anchor_a` is
    /// relative to `body_b`'s center of mass.
    pub fn touching_contact(&self, slot: usize) -> Option<TouchingContact<'_>> {
        let c = self.contacts.get(slot)?;
        if !(c.alive && c.sim.touching()) {
            return None;
        }
        let (body_a, child_a, body_b, child_b) =
            pair_key(c.edges[0].body_id, c.child_a, c.edges[1].body_id, c.child_b);
        let flipped = (body_a, child_a) != (c.edges[0].body_id, c.child_a);
        let mut normal_impulse = 0.0f32;
        let manifolds = c.sim.manifolds();
        for manifold in manifolds {
            for point in manifold.points() {
                normal_impulse += point.total_normal_impulse;
            }
        }
        Some(TouchingContact {
            body_a: BodyId(body_a),
            child_a,
            body_b: BodyId(body_b),
            child_b,
            normal_impulse,
            flipped,
            manifolds,
        })
    }

    /// The constraint force (N) and torque (N·m) magnitudes a joint applied on the last substep of
    /// a step of `dt` seconds (Box3D's `b3Joint_GetConstraintForce` / `GetConstraintTorque`).
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_reaction(&self, id: JointId, dt: f32) -> Result<(f32, f32), JointError> {
        let joint = self.joints.get(id)?;
        // Integer clamp on its own line: the det-scan order rule reads `max` beside a float cast
        // as a float `max`.
        let substeps = self.def.substeps.max(1);
        let inv_h = if dt > 0.0 { substeps as f32 / dt } else { 0.0 };
        Ok(joint.reaction(inv_h))
    }

    /// The world-space linear and angular impulses (N·s, N·m·s) a joint applied on its last
    /// substep: the vectors behind [`World::joint_reaction`]'s magnitudes. A distance joint's
    /// impulse lies along its current anchor-to-anchor axis. Reading them does not change the
    /// simulation.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_reaction_impulses(&self, id: JointId) -> Result<(Vec3, Vec3), JointError> {
        let axis = self.joint_separation(id)?.normalize();
        let joint = self.joints.get(id)?;
        Ok(joint.reaction_impulses(axis))
    }

    /// The angular-motor torque magnitude (N·m) a joint applied on the last substep of a step of
    /// `dt` seconds. A joint that is not a six-dof joint reports `0`. Limit and lock rows are not
    /// included; [`World::joint_reaction`] reports those.
    ///
    /// # Errors
    /// [`JointError::InvalidJoint`] for an id that is not a live joint.
    pub fn joint_motor_torque(&self, id: JointId, dt: f32) -> Result<f32, JointError> {
        let joint = self.joints.get(id)?;
        // Integer clamp on its own line: the det-scan order rule reads `max` beside a float cast
        // as a float `max`.
        let substeps = self.def.substeps.max(1);
        let inv_h = if dt > 0.0 { substeps as f32 / dt } else { 0.0 };
        let torque = joint.motor_torque(inv_h).length();
        Ok(if torque.is_finite() { torque } else { 0.0 })
    }

    /// Replaces the world gravity (m/s²). A non-finite vector is ignored. Sleeping bodies stay
    /// asleep: a caller that changes gravity wakes the bodies that must feel it.
    pub fn set_gravity(&mut self, mut gravity: Vec3) {
        if gravity.is_finite() {
            if self.def.planar.is_some() {
                gravity.z = 0.0;
            }
            self.def.gravity = gravity;
        }
    }

    /// The first manifold of a contact between two bodies, if they have one.
    pub fn manifold(&self, a: BodyId, b: BodyId) -> Option<&Manifold> {
        let mut key = self.body(a).head_contact_key;
        while key != NULL {
            let c = &self.contacts[(key >> 1) as usize];
            let edge = (key & 1) as usize;
            if c.edges[edge ^ 1].body_id == b.0 {
                return c.sim.manifolds().first().or(Some(&c.sim.manifold));
            }
            key = c.edges[edge].next_key;
        }
        None
    }

    /// Every active manifold across all live contacts between two bodies (including multi-manifold
    /// mesh/height-field contacts and multiple child contacts of a compound shape).
    pub fn manifolds(&self, a: BodyId, b: BodyId) -> Vec<&Manifold> {
        let mut out = Vec::new();
        let mut key = self.body(a).head_contact_key;
        while key != NULL {
            let c = &self.contacts[(key >> 1) as usize];
            let edge = (key & 1) as usize;
            if c.edges[edge ^ 1].body_id == b.0 {
                out.extend(c.sim.manifolds().iter());
            }
            key = c.edges[edge].next_key;
        }
        out
    }

    /// Returns `(child_a, child_b, manifolds)` for every live contact between `a` and `b`, where
    /// `child_a` belongs to `a` and `child_b` belongs to `b` (`-1` when not a compound).
    pub fn contacts_between(&self, a: BodyId, b: BodyId) -> Vec<(i32, i32, &[Manifold])> {
        let mut out = Vec::new();
        let mut key = self.body(a).head_contact_key;
        while key != NULL {
            let c = &self.contacts[(key >> 1) as usize];
            let edge = (key & 1) as usize;
            if c.edges[edge ^ 1].body_id == b.0 {
                let (ca, cb) = if edge == 0 {
                    (c.child_a, c.child_b)
                } else {
                    (c.child_b, c.child_a)
                };
                out.push((ca, cb, c.sim.manifolds()));
            }
            key = c.edges[edge].next_key;
        }
        out
    }

    /// Visit the manifolds of every live contact between `a` and `b` with whether each normal points
    /// from `a` to `b` (`true`) or from `b` to `a` (`false`): a contact's normal runs from its own
    /// body A, which is whichever body the broad phase paired first. A contact with no active
    /// manifold visits its primary manifold, so a pair that stopped touching still reports its last
    /// normal. Returns whether any contact was found.
    pub(crate) fn visit_manifolds_oriented(
        &self,
        a: BodyId,
        b: BodyId,
        mut visit: impl FnMut(&Manifold, bool),
    ) -> bool {
        let mut found = false;
        let mut key = self.body(a).head_contact_key;
        while key != NULL {
            let c = &self.contacts[(key >> 1) as usize];
            let edge = (key & 1) as usize;
            if c.edges[edge ^ 1].body_id == b.0 {
                found = true;
                let manifolds = c.sim.manifolds();
                if manifolds.is_empty() {
                    visit(&c.sim.manifold, edge == 0);
                }
                for manifold in manifolds {
                    visit(manifold, edge == 0);
                }
            }
            key = c.edges[edge].next_key;
        }
        found
    }

    /// Awake touching contacts per graph color; the last entry is the overflow color.
    pub fn color_contact_counts(&self) -> [usize; GRAPH_COLOR_COUNT] {
        let mut out = [0; GRAPH_COLOR_COUNT];
        for (n, c) in out.iter_mut().zip(self.graph.colors.iter()) {
            *n = c.contacts.len();
        }
        out
    }

    /// Counters from the last step's solve.
    pub fn last_solve_stats(&self) -> SolveStats {
        self.last_stats
    }

    /// Counters from the last step's continuous collision pass.
    pub fn last_continuous_stats(&self) -> ContinuousStats {
        self.last_ccd_stats
    }

    /// Bodies the last finalize flagged as fast (motion over `safety_factor * min_extent`).
    pub fn fast_body_count(&self) -> usize {
        self.fast_bodies
    }

    /// Whether `id` has the bullet flag set (Box3D's `b3Body_IsBullet`).
    pub fn is_bullet(&self, id: BodyId) -> bool {
        self.body(id).is_bullet
    }

    /// Enable or disable bullet continuous collision on `id` (Box3D's `b3Body_SetBullet`).
    pub fn set_bullet(&mut self, id: BodyId, is_bullet: bool) {
        self.bodies[id.index()].is_bullet = is_bullet;
    }

    /// The continuous-collision safety factor on `id` (Box3D's `b3Body_GetSafetyFactor`).
    pub fn safety_factor(&self, id: BodyId) -> f32 {
        self.body(id).safety_factor
    }

    /// Set the continuous-collision safety factor on `id` (Box3D's `b3Body_SetSafetyFactor`).
    /// Non-finite or negative values are ignored.
    pub fn set_safety_factor(&mut self, id: BodyId, safety_factor: f32) {
        if safety_factor.is_finite() && safety_factor >= 0.0 {
            self.bodies[id.index()].safety_factor = safety_factor;
        }
    }

    /// Whether `id` was rewound by a time-of-impact hit during the last step.
    pub fn had_time_of_impact(&self, id: BodyId) -> bool {
        self.body(id).had_time_of_impact
    }

    /// Sensor crossings emitted by the last step's continuous pass, in ascending
    /// `(fraction, sensor_body, sensor_shape, visitor_body, visitor_shape)` order.
    pub fn continuous_sensor_hits(&self) -> &[ContinuousSensorHit] {
        &self.ccd_sensor_hits
    }

    /// Solid time-of-impact hits emitted by the last step's continuous pass, in ascending
    /// `(fraction, fast_body, fast_shape, target_body, target_shape)` order.
    pub fn continuous_hit_events(&self) -> &[ContinuousHitEvent] {
        &self.ccd_hit_events
    }

    /// Install or clear the custom pair-filter callback (Box3D's `b3World_SetCustomFilterCallback`).
    ///
    /// Called for both discrete broadphase pairs and continuous sweeps whenever either shape has
    /// `enable_custom_filtering` set. Return `false` to ignore the pair.
    pub fn set_custom_filter<F>(&mut self, filter: Option<F>)
    where
        F: Fn(BodyId, BodyId) -> bool + Send + Sync + 'static,
    {
        self.custom_filter = filter.map(|f| CustomFilterHook(Arc::new(f)));
        self.step_scratch.pair_cache_synced = false;
    }

    /// Install or clear the pre-solve callback (Box3D's `b3World_SetPreSolveCallback`).
    ///
    /// Called for both discrete touching contacts and continuous solid hits whenever either shape
    /// has `enable_pre_solve_events` set. Discrete contacts visit every point of every active
    /// manifold in stored order; the first veto rejects the entire child contact. Continuous hits
    /// supply their TOI point and normal. Return `false` to veto the contact or hit for this step.
    pub fn set_pre_solve<F>(&mut self, pre_solve: Option<F>)
    where
        F: Fn(BodyId, BodyId, Vec3, Vec3) -> bool + Send + Sync + 'static,
    {
        self.pre_solve = pre_solve.map(|f| PreSolveHook(Arc::new(f)));
    }

    /// Reverses the fast-body processing order inside the continuous pass to test order
    /// independence. Not part of [`DetState`](crate::state::DetState) or [`StateHash`].
    #[doc(hidden)]
    pub fn set_ccd_reverse_order(&mut self, reverse: bool) {
        self.reverse_ccd_order = reverse;
    }

    /// Keep a list of the solver world's events across steps, or stop with `None`.
    ///
    /// While on, every [`World::step`] appends its contact begin, end and hit events and its sensor
    /// begin and end events to the list, in the [`crate::event::TickEvents`] order, each stamped with
    /// [`crate::event::TickEvent::step`] (the [`World::step_count`] after that step). A host that runs
    /// several steps per frame reads [`World::frame_events`] once and calls
    /// [`World::clear_frame_events`]: every step's events are there in step order, and a pair that
    /// begins, ends and begins again inside the frame appears three times. `entity` maps a shape to
    /// the stream's entity id ([`crate::event::shape_entity`] uses the shape id).
    ///
    /// Local configuration, not simulation state: neither saved nor hashed. A restore keeps the
    /// setting and empties the list. Turning it off empties the list.
    pub fn set_frame_events(&mut self, entity: Option<crate::event::EntityMap>) {
        self.frame.set_map(entity);
    }

    /// Whether [`World::set_frame_events`] is on.
    pub fn frame_events_enabled(&self) -> bool {
        self.frame.is_enabled()
    }

    /// The events of every step since the last [`World::clear_frame_events`], in step order and
    /// stream order within a step. Empty unless [`World::set_frame_events`] is on.
    pub fn frame_events(&self) -> &[crate::event::TickEvent] {
        self.frame.events()
    }

    /// Empty the frame list, keeping its allocation.
    pub fn clear_frame_events(&mut self) {
        self.frame.clear();
    }

    /// The frame list's allocated capacity in events: steady once the scene's busiest frame has
    /// been seen.
    pub fn frame_events_capacity(&self) -> usize {
        self.frame.capacity()
    }

    /// Steps taken, saturating at `u64::MAX - 1`.
    pub fn step_count(&self) -> u64 {
        self.step_count
    }

    /// Per-instance runtime cache tag (derived; never saved or hashed).
    #[inline]
    pub(crate) fn query_world_id(&self) -> u64 {
        self.step_scratch.query_world_id
    }

    /// Monotonic epoch bumped on every simulation step and every body or shape mutation.
    ///
    /// Derived runtime metadata for synchronizing [`crate::bvh::WorldQueryBvh`] without copying
    /// poses; never saved in snapshots or folded into [`StateHash`]. Always non-zero.
    #[inline]
    pub fn query_epoch(&self) -> u64 {
        let v = self.step_scratch.query_epoch.wrapping_add(1);
        if v == 0 { 1 } else { v }
    }

    /// Monotonic epoch bumped on body creation, destruction, enable/disable, geometry/scale
    /// changes, height-field displacement, or out-of-step pose writes (everything except ordinary
    /// step integration). Always non-zero.
    #[inline]
    pub fn query_full_epoch(&self) -> u64 {
        let v = self.step_scratch.query_full_epoch.wrapping_add(1);
        if v == 0 { 1 } else { v }
    }

    #[inline]
    fn bump_query_epoch(&mut self) {
        self.step_scratch.query_epoch = self.step_scratch.query_epoch.wrapping_add(1);
    }

    #[inline]
    fn bump_query_full_epoch(&mut self) {
        self.step_scratch.query_epoch = self.step_scratch.query_epoch.wrapping_add(1);
        self.step_scratch.query_full_epoch = self.step_scratch.query_full_epoch.wrapping_add(1);
    }

    /// Update the substep count per step (at least 1).
    pub fn set_substeps(&mut self, substeps: usize) {
        self.def.substeps = substeps.max(1);
    }

    /// Transform a body-local point to world coordinates (Box3D's `b3Body_GetWorldPoint`).
    pub fn world_point(&self, id: BodyId, local_point: Vec3) -> Vec3 {
        self.body(id).transform.apply(local_point)
    }

    /// Transform a world point into body-local coordinates (Box3D's `b3Body_GetLocalPoint`).
    pub fn local_point(&self, id: BodyId, world_point: Vec3) -> Vec3 {
        let xf = self.body(id).transform;
        xf.q.inv_rotate(world_point - xf.p)
    }

    /// Velocity of a point attached to the body in world coordinates
    /// (Box3D's `b3Body_GetWorldPointVelocity`).
    pub fn world_point_velocity(&self, id: BodyId, world_point: Vec3) -> Vec3 {
        let b = self.body(id);
        b.linear_velocity + b.angular_velocity.cross(world_point - b.center)
    }

    /// Collision filter on `id`'s shape.
    pub fn body_filter(&self, id: BodyId) -> Filter {
        self.body(id).shape.filter
    }

    /// Surface material on `id`'s shape.
    pub fn body_material(&self, id: BodyId) -> Material {
        self.body(id).shape.material
    }

    /// Update the surface material on `id`'s shape.
    pub fn set_body_material(&mut self, id: BodyId, material: Material) {
        self.bodies[id.index()].shape.material = material;
        self.capture_mark_shape(id.index());
        self.invalidate_body_contacts(id);
        let mut key = self.body(id).head_contact_key;
        let mut others = Vec::new();
        while key != NULL {
            let contact = &self.contacts[(key >> 1) as usize];
            let edge = (key & 1) as usize;
            others.push(BodyId::from_raw(contact.edges[edge ^ 1].body_id));
            key = contact.edges[edge].next_key;
        }
        self.wake_body(id);
        for other in others {
            self.wake_body(other);
        }
    }

    fn invalidate_body_contacts(&mut self, id: BodyId) {
        let mut key = self.body(id).head_contact_key;
        while key != NULL {
            let contact = &mut self.contacts[(key >> 1) as usize];
            contact.sim.flags &= !RELATIVE_TRANSFORM_VALID;
            key = contact.edges[(key & 1) as usize].next_key;
        }
    }

    /// Collision shape attached to `id`.
    pub fn body_shape(&self, id: BodyId) -> &Shape {
        &self.body(id).shape.geometry
    }

    /// The role of `id`'s shape: solid, sensor or query-only.
    pub fn shape_role(&self, id: BodyId) -> ShapeRole {
        self.body(id).shape.role()
    }

    /// Whether `id`'s shape carries complex query geometry, so a
    /// [`QueryGeometry::Complex`](crate::body::QueryGeometry::Complex) query tests it instead of
    /// the simple geometry.
    pub fn has_query_geometry(&self, id: BodyId) -> bool {
        self.body(id).shape.query_geometry.is_some()
    }

    /// Live bodies whose shape is query-only.
    pub fn query_only_shape_count(&self) -> usize {
        self.bodies
            .iter()
            .filter(|b| b.alive && b.shape.query_only)
            .count()
    }

    /// Live bodies whose shape carries complex query geometry.
    pub fn complex_query_shape_count(&self) -> usize {
        self.bodies
            .iter()
            .filter(|b| b.alive && b.shape.query_geometry.is_some())
            .count()
    }

    /// Apply a world-space force at a world-space point on a dynamic body
    /// (Box3D's `b3Body_ApplyForce`).
    pub fn apply_force(&mut self, id: BodyId, force: Vec3, world_point: Vec3, wake: bool) {
        if !force.is_finite() || !world_point.is_finite() {
            return;
        }
        if self.body(id).body_type != BodyType::Dynamic {
            return;
        }
        let (force, world_point) = if self.def.planar.is_some() {
            (project_planar_linear(force), project_planar_linear(world_point))
        } else {
            (force, world_point)
        };
        if wake && self.body(id).set_index != AWAKE_SET {
            self.wake_body(id);
        }
        if self.body(id).set_index == AWAKE_SET {
            self.solver_scratch.no_applied_force = false;
            let planar = self.def.planar.is_some();
            let b = &mut self.bodies[id.index()];
            let mut next_force = b.force + force;
            let mut next_torque = b.torque + (world_point - b.center).cross(force);
            if planar {
                next_force.z = 0.0;
                next_torque = project_planar_angular(next_torque);
            }
            if next_force.is_finite() && next_torque.is_finite() {
                b.force = next_force;
                b.torque = next_torque;
            }
        }
    }

    /// Override a dynamic body's mass, center of mass, and central inertia tensor
    /// (Box3D's `b3Body_SetMassData`). Non-positive mass or non-finite inputs are ignored. An
    /// accepted override sets the body's [`MassSource`] to `Override { data: mass_data, rescale:
    /// false }`, so later shape, density and scale changes keep these values.
    pub fn set_mass_data(&mut self, id: BodyId, mass_data: MassData) {
        if self.write_mass_data(id, mass_data) {
            self.bodies[id.index()].set_mass_source(MassSource::Override {
                data: mass_data,
                rescale: false,
            });
        }
    }

    /// Set a dynamic body's [`MassSource`] to `Override { data, rescale }` and apply it.
    ///
    /// With `rescale`, `data` describes the body at unit scale and the body's current scale is
    /// applied at once (see [`World::set_body_scale`]); without it `data` is used exactly at every
    /// scale. Returns `false`, leaving the body unchanged, when the body is not a live dynamic body
    /// or the mass data is not positive and finite.
    pub fn set_mass_override(&mut self, id: BodyId, data: MassData, rescale: bool) -> bool {
        if !self.is_alive(id) || self.body(id).body_type != BodyType::Dynamic {
            return false;
        }
        let previous = self.body(id).mass_source();
        self.bodies[id.index()].set_mass_source(MassSource::Override { data, rescale });
        if self.apply_mass_source(id) {
            true
        } else {
            self.bodies[id.index()].set_mass_source(previous);
            false
        }
    }

    /// Return a body to [`MassSource::Derived`] and recompute its mass from its (scaled) shape
    /// and density. Returns `false` for a dead body.
    pub fn clear_mass_override(&mut self, id: BodyId) -> bool {
        if !self.is_alive(id) {
            return false;
        }
        self.bodies[id.index()].set_mass_source(MassSource::Derived);
        self.apply_mass_source(id)
    }

    /// The body's mass source.
    pub fn body_mass_source(&self, id: BodyId) -> MassSource {
        self.body(id).mass_source()
    }

    /// The body's per-axis scale; `(1, 1, 1)` unless [`World::set_body_scale`] changed it.
    pub fn body_scale(&self, id: BodyId) -> Vec3 {
        self.body(id).scale
    }

    /// The body's mass, local center of mass and central inertia as the solver uses them.
    pub fn body_mass_data(&self, id: BodyId) -> MassData {
        let body = self.body(id);
        MassData {
            mass: body.mass,
            center: body.local_center,
            inertia: body.inertia,
        }
    }

    /// Set the shape's density. A [`MassSource::Derived`] body recomputes its mass; an override
    /// body keeps its mass. Returns `false` for a dead body or a density that is not positive and
    /// finite.
    pub fn set_body_density(&mut self, id: BodyId, density: f32) -> bool {
        if !self.is_alive(id) || !(density.is_finite() && density > 0.0) {
            return false;
        }
        self.bodies[id.index()].shape.density = density;
        if self.body(id).mass_source() == MassSource::Derived {
            return self.apply_mass_source(id);
        }
        true
    }

    /// Replace the body's unscaled geometry. The body's current scale is applied to it, its
    /// contacts are rebuilt (waking touching partners), the body wakes, and a
    /// [`MassSource::Derived`] body recomputes its mass while an override body keeps its own.
    ///
    /// # Errors
    ///
    /// [`ScaleError::NotFound`] for a dead body; [`ScaleError::InvalidGeometry`] for a degenerate
    /// shape or a static-only shape on a dynamic body; the [`World::set_body_scale`] errors when
    /// the current scale cannot apply to the new shape.
    pub fn set_body_geometry(&mut self, id: BodyId, geometry: Shape) -> Result<(), ScaleError> {
        if !self.is_alive(id) {
            return Err(ScaleError::NotFound);
        }
        let scale = self.body(id).scale;
        self.install_geometry(id, geometry, scale)
    }

    /// Scale a body's shape per axis about the body origin.
    ///
    /// The body keeps its unscaled base geometry, so scales do not compound: each call scales the
    /// base. Spheres and capsules take only a uniform scale; hulls (boxes included) and meshes take
    /// any positive per-axis scale; half-spaces, height fields and compounds take none.
    ///
    /// Order of operations: validate the scale and build the scaled shape from the base; wake the
    /// body's island; destroy the body's contacts (waking touching partners) so the next step
    /// rebuilds them; install the shape and its bounding boxes; then apply the mass source:
    ///
    /// - [`MassSource::Derived`] recomputes mass, center of mass and inertia from the scaled shape
    ///   at the shape's density, so a 2x uniform scale gives 8x the mass.
    /// - `Override { rescale: true }` applies [`crate::body::scale_mass_data`] to the stored
    ///   unit-scale data: with `k = sx * sy * sz` the mass becomes `k * mass`, the center becomes
    ///   `(sx * cx, sy * cy, sz * cz)`, and the central inertia `I` is rebuilt through its second
    ///   moment `C = tr(I) / 2 * E - I` as `C'_ij = k * s_i * s_j * C_ij`,
    ///   `I' = tr(C') * E - C'` (a uniform scale `s` gives `s^5 * I`).
    /// - `Override { rescale: false }` keeps the caller's values exactly.
    ///
    /// # Errors
    ///
    /// [`ScaleError::NotFound`], [`ScaleError::InvalidScale`], [`ScaleError::NonUniformOnRound`],
    /// [`ScaleError::Unsupported`] or [`ScaleError::InvalidGeometry`]; the body is unchanged on
    /// error.
    pub fn set_body_scale(&mut self, id: BodyId, scale: Vec3) -> Result<(), ScaleError> {
        if !self.is_alive(id) {
            return Err(ScaleError::NotFound);
        }
        let body = self.body(id);
        let base = body
            .base_geometry
            .as_deref()
            .cloned()
            .unwrap_or_else(|| (*body.shape.geometry).clone());
        self.install_geometry(id, base, scale)
    }

    /// Install `base` at `scale` on a live body (the shared tail of [`World::set_body_scale`] and
    /// [`World::set_body_geometry`]).
    fn install_geometry(&mut self, id: BodyId, base: Shape, scale: Vec3) -> Result<(), ScaleError> {
        if !crate::body::scale_is_valid(scale) {
            return Err(ScaleError::InvalidScale);
        }
        let unit = crate::body::vec_bits_eq(scale, crate::body::UNIT_SCALE);
        let geometry = if unit {
            base.clone()
        } else {
            scaled_geometry(&base, scale)?
        };
        let dynamic = self.body(id).body_type == BodyType::Dynamic;
        let static_only = matches!(
            geometry,
            Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_)
        ) || matches!(&geometry, Shape::Compound(c) if c.has_static_only_child());
        if !geometry.is_valid()
            || (dynamic && static_only)
            || (self.def.planar.is_some() && !shape_is_planar(&geometry))
        {
            return Err(ScaleError::InvalidGeometry);
        }
        // A rescaling override must stay usable at the new scale (`k * mass` and the `s^5`
        // inertia overflow at extreme scales); checked before anything changes.
        if let MassSource::Override { data, rescale: true } = self.body(id).mass_source()
            && dynamic
            && !mass_data_is_usable(&crate::body::scale_mass_data(data, scale))
        {
            return Err(ScaleError::InvalidScale);
        }
        self.wake_body(id);
        self.destroy_body_contacts(id.0, true);
        let body = &mut self.bodies[id.index()];
        let xf = body.transform;
        let aabb = geometry.compute_aabb(xf).inflate(SPECULATIVE_DISTANCE);
        let aabb_margin = geometry.margin();
        let margin = if body.body_type == BodyType::Static {
            SPECULATIVE_DISTANCE
        } else {
            aabb_margin
        };
        match body.shape.geometry.as_ref() {
            Shape::HeightField(_) => {
                self.step_scratch.height_field_count = self.step_scratch.height_field_count.saturating_sub(1);
            }
            Shape::Compound(_) => {
                self.step_scratch.compound_body_count =
                    self.step_scratch.compound_body_count.saturating_sub(1);
            }
            _ => {}
        }
        match &geometry {
            Shape::HeightField(_) => self.step_scratch.height_field_count += 1,
            Shape::Compound(_) => self.step_scratch.compound_body_count += 1,
            _ => {}
        }
        body.shape.set_geometry(geometry);
        body.shape.aabb = aabb;
        body.shape.fat_aabb = aabb.inflate(margin);
        body.shape.aabb_margin = aabb_margin;
        body.scale = scale;
        body.base_geometry = (!unit).then(|| Box::new(base));
        self.step_scratch.pair_cache_synced = false;
        self.step_scratch.proxies_synced = false;
        self.step_scratch.dirty_proxies.clear();
        self.bump_query_full_epoch();
        self.apply_mass_source(id);
        Ok(())
    }

    /// Recompute the body's live mass from its [`MassSource`]. Returns `false` when an override's
    /// data is rejected.
    fn apply_mass_source(&mut self, id: BodyId) -> bool {
        match self.body(id).override_mass() {
            None => {
                if self.def.planar.is_some() {
                    let body = &self.bodies[id.index()];
                    if body.body_type == BodyType::Dynamic
                        && !body.shape.query_only
                        && body.shape.density > 0.0
                    {
                        let md = planar_shape_mass(&body.shape.geometry, body.shape.density);
                        return self.write_mass_data(id, md);
                    }
                }
                self.bodies[id.index()].refresh_derived_mass();
                self.invalidate_body_contacts(id);
                true
            }
            Some(data) => self.write_mass_data(id, data),
        }
    }

    /// Number of live bodies in sleeping sets.
    pub fn sleeping_body_count(&self) -> usize {
        self.sets
            .iter()
            .skip(FIRST_SLEEPING_SET as usize)
            .filter(|s| s.alive)
            .map(|s| s.bodies.len())
            .sum()
    }

    /// Write mass data into a dynamic body's live state (the body of [`World::set_mass_data`]
    /// without the mass-source change). Returns `false` and changes nothing for a non-dynamic body
    /// or invalid data.
    fn write_mass_data(&mut self, id: BodyId, mass_data: MassData) -> bool {
        if self.body(id).body_type != BodyType::Dynamic
            || !mass_data_is_usable(&mass_data)
            || (self.def.planar.is_some() && mass_data.center.z != 0.0)
        {
            return false;
        }
        let inv_inertia_local = mass_data.inertia.inverse();
        let b = &mut self.bodies[id.index()];
        let old_center = b.center;
        b.mass = mass_data.mass;
        b.inv_mass = 1.0 / mass_data.mass;
        b.local_center = mass_data.center;
        b.center = b.transform.apply(mass_data.center);
        b.center0 = b.center;
        b.linear_velocity += b
            .motion_locks
            .mask_linear(b.angular_velocity.cross(b.center - old_center));
        b.inertia = mass_data.inertia;
        b.inv_inertia_local = inv_inertia_local;
        b.inv_inertia_world = b.world_inv_inertia_at(b.transform.q);
        b.update_isotropic_inertia();
        let (min_extent, max_extent) = b.shape.geometry.extent(mass_data.center);
        b.min_extent = min_extent;
        b.max_extent = max_extent;
        self.invalidate_body_contacts(id);
        true
    }

    /// Set a body's gravity multiplier.
    pub fn set_gravity_scale(&mut self, id: BodyId, scale: f32) {
        if scale.is_finite() {
            self.bodies[id.index()].gravity_scale = scale;
        }
    }

    /// Dominance group of `id`, or `0` when `id` is not a live body.
    ///
    /// A contact does not move a dynamic body whose group is strictly higher than the other
    /// dynamic body's group. Equal groups both take part. A static or kinematic body outranks
    /// every dynamic group. Joints ignore the group and still use the body's mass.
    pub fn dominance(&self, id: BodyId) -> i8 {
        if !self.is_alive(id) {
            return 0;
        }
        self.body(id).dominance
    }

    /// Set the dominance group of a live body. A dead id is ignored.
    ///
    /// The body is not woken. A sleeping body uses the new group the next time a contact solves it.
    /// Group `0` is the default and does not change snapshot bytes or the state hash.
    pub fn set_dominance(&mut self, id: BodyId, dominance: i8) {
        if self.is_alive(id) {
            self.bodies[id.index()].dominance = dominance;
        }
    }

    /// Reset a body's sleep timer to zero (and wake it if sleeping).
    pub fn reset_sleep_timer(&mut self, id: BodyId) {
        if self.body(id).set_index >= FIRST_SLEEPING_SET {
            self.wake_body(id);
        }
        self.bodies[id.index()].sleep_time = 0.0;
    }

    /// Enable or disable sleeping on a live body. Disabling wakes a sleeping body and clears its
    /// sleep timer. Returns `false` for a dead id.
    pub fn set_body_enable_sleep(&mut self, id: BodyId, enabled: bool) -> bool {
        if !self.is_alive(id) {
            return false;
        }
        if !enabled && self.body(id).set_index >= FIRST_SLEEPING_SET {
            self.wake_body(id);
        }
        let body = &mut self.bodies[id.index()];
        body.enable_sleep = enabled;
        if !enabled {
            body.sleep_time = 0.0;
        }
        true
    }

    /// The per-axis linear and angular [`MotionLocks`] on `id` ([`MotionLocks::NONE`] for a dead id).
    pub fn motion_locks(&self, id: BodyId) -> MotionLocks {
        if !self.is_alive(id) {
            return MotionLocks::NONE;
        }
        self.body(id).motion_locks
    }

    /// Jolt's `MotionProperties::SetAllowedDOFs`: lock per-axis linear and angular motion of `id`.
    /// Locked velocity components are zeroed, the world inverse inertia drops the locked rows and
    /// columns, and gyroscopic integration turns off while any angular axis is locked. Later velocity
    /// writes (`set_linear_velocity`, `set_angular_velocity`, `add_linear_velocity`,
    /// `apply_linear_impulse`, `set_target_transform`) drop their locked components. A dead id is
    /// ignored; a change wakes the body.
    pub fn set_motion_locks(&mut self, id: BodyId, mut locks: MotionLocks) {
        if self.def.planar.is_some() {
            locks.linear_z = false;
            locks.angular_x = false;
            locks.angular_y = false;
        }
        if !self.is_alive(id) || self.body(id).motion_locks == locks {
            return;
        }
        self.wake_body(id);
        let b = &mut self.bodies[id.index()];
        b.motion_locks = locks;
        b.linear_velocity = locks.mask_linear(b.linear_velocity);
        b.angular_velocity = locks.mask_angular(b.angular_velocity);
        b.inv_inertia_world = b.world_inv_inertia_at(b.transform.q);
        b.update_isotropic_inertia();
        b.sleep_time = 0.0;
    }

    /// The host value stored on `id` (for example a game entity id); zero for a dead id.
    pub fn user_data(&self, id: BodyId) -> u64 {
        if !self.is_alive(id) {
            return 0;
        }
        self.body(id).user_data
    }

    /// Store a host value on `id`. The world never reads it; it is saved and hashed with the
    /// snapshot so a restored world carries it. A dead id is ignored.
    pub fn set_user_data(&mut self, id: BodyId, user_data: u64) {
        if !self.is_alive(id) {
            return;
        }
        self.bodies[id.index()].user_data = user_data;
    }

    /// Box3D's `b3WakeBody`: wake the body's sleeping set (every body in it).
    pub fn wake_body(&mut self, id: BodyId) {
        if !self.is_alive(id) {
            return;
        }
        let set = self.body(id).set_index;
        if set >= FIRST_SLEEPING_SET {
            self.wake_solver_set(set);
        }
    }

    /// Box3D's `b3Body_SetLinearVelocity`: a nonzero velocity wakes the body (and its sleeping island).
    /// Static bodies ignore it; dynamic and kinematic bodies take it.
    pub fn set_linear_velocity(&mut self, id: BodyId, v: Vec3) {
        if !self.is_alive(id) || self.body(id).body_type == BodyType::Static || !v.is_finite() {
            return;
        }
        let mut v = self.body(id).motion_locks.mask_linear(v);
        if self.def.planar.is_some() {
            v = project_planar_linear(v);
        }
        if v.length_squared() > 0.0 {
            self.wake_body(id);
        }
        if self.body(id).set_index == AWAKE_SET {
            self.bodies[id.index()].linear_velocity = v;
        }
    }

    /// Box3D's `b3Body_SetAngularVelocity` (rad/s): a nonzero velocity wakes the body (and its sleeping
    /// island). Static bodies ignore it; dynamic and kinematic bodies take it.
    pub fn set_angular_velocity(&mut self, id: BodyId, w: Vec3) {
        if !self.is_alive(id) || self.body(id).body_type == BodyType::Static || !w.is_finite() {
            return;
        }
        let mut w = self.body(id).motion_locks.mask_angular(w);
        if self.def.planar.is_some() {
            w = project_planar_angular(w);
        }
        if w.length_squared() != 0.0 {
            self.wake_body(id);
        }
        if self.body(id).set_index == AWAKE_SET {
            self.bodies[id.index()].angular_velocity = w;
        }
    }

    /// Box3D's `b3Body_SetTargetTransform`: set the velocities that carry the body to `target` over a
    /// step of `dt` seconds. Meant for kinematic bodies; a dynamic body takes the velocities too, and the
    /// solver changes them as usual.
    ///
    /// The angular velocity is the first-order quaternion difference `2 (q2 - q1) conj(q1) / dt` along
    /// the shortest arc, so a large turn arrives a little short in one step. A static body, a
    /// non-positive or non-finite `dt` and a non-finite target are ignored. A sleeping body stays asleep
    /// unless `wake` is set and the motion is above its sleep threshold.
    pub fn set_target_transform(&mut self, id: BodyId, target: Transform, dt: f32, wake: bool) {
        let Some(body) = self.bodies.get(id.index()) else {
            return;
        };
        if !body.alive || body.set_index == DISABLED_SET {
            return;
        }
        if body.body_type == BodyType::Static
            || !dt.is_finite()
            || dt <= 0.0
            || !target.p.is_finite()
            || !target.q.v.is_finite()
            || !target.q.s.is_finite()
        {
            return;
        }
        if body.set_index != AWAKE_SET && !wake {
            return;
        }

        let target = if self.def.planar.is_some() {
            project_planar_transform(target)
        } else {
            target
        };
        let center1 = body.center;
        let center2 = target.apply(body.local_center);
        let inv_dt = 1.0 / dt;
        let mut linear_velocity = body.motion_locks.mask_linear((center2 - center1).scale(inv_dt));

        // q' = 0.5 w q, so (q2 - q1) / dt ~ 0.5 w q1 and w = 2 (q2 - q1) conj(q1) / dt.
        let q1 = body.transform.q;
        let mut q2 = target.q;
        if quat_dot(q1, q2) < 0.0 {
            q2 = Quaternion::new(-q2.v, -q2.s);
        }
        let dq = Quaternion::new(q2.v - q1.v, q2.s - q1.s);
        let omega = dq.mul_quat(q1.conjugate());
        let mut angular_velocity = body.motion_locks.mask_angular(omega.v.scale(2.0 * inv_dt));
        if self.def.planar.is_some() {
            linear_velocity = project_planar_linear(linear_velocity);
            angular_velocity = project_planar_angular(angular_velocity);
        }

        if body.set_index != AWAKE_SET {
            let reach = component_mul(angular_velocity, body.max_extent);
            let max_velocity = linear_velocity.length() + reach.length();
            if max_velocity < body.sleep_threshold {
                return;
            }
            self.wake_body(id);
        }
        let body = &mut self.bodies[id.index()];
        body.linear_velocity = linear_velocity;
        body.angular_velocity = angular_velocity;
    }

    // ----- joints -----

    fn check_joint_bodies(&self, a: BodyId, b: BodyId) -> Result<(bool, bool), JointError> {
        let ba = self
            .bodies
            .get(a.index())
            .filter(|b| b.alive)
            .ok_or(JointError::InvalidBody)?;
        let bb = self
            .bodies
            .get(b.index())
            .filter(|b| b.alive)
            .ok_or(JointError::InvalidBody)?;
        if a == b {
            return Err(JointError::SameBody);
        }
        Ok((ba.is_dynamic(), bb.is_dynamic()))
    }

    fn add_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &JointDef,
        kind: JointKind,
    ) -> Result<JointId, JointError> {
        if !def.is_valid() {
            return Err(JointError::InvalidDef);
        }
        let (dyn_a, dyn_b) = self.check_joint_bodies(a, b)?;
        let is_filter = matches!(kind, JointKind::Filter);
        // Coloring and collision suppression both require sleeping endpoints to be reconsidered.
        self.wake_body(a);
        self.wake_body(b);
        let solves = !is_filter && !self.joint_is_parked(a.0, b.0);
        let color_dyn = if solves { (dyn_a, dyn_b) } else { (false, false) };
        let id = self
            .joints
            .create(&mut self.graph, a.0, b.0, color_dyn, def, kind);
        if id.0 as usize >= self.joint_islands.len() {
            self.joint_islands.resize(id.0 as usize + 1, (NULL, NULL));
        }
        if solves && (dyn_a || dyn_b) {
            self.link_joint(id.0, a.0, b.0);
        }
        if !def.collide_connected || is_filter {
            let pair = if a.0 < b.0 { (a.0, b.0) } else { (b.0, a.0) };
            self.no_collide_pairs.insert(pair);
            // Destroy any existing contacts between the two bodies.
            let mut to_destroy = Vec::new();
            let mut key = self.bodies[a.index()].head_contact_key;
            while key != NULL {
                let cid = key >> 1;
                let edge = (key & 1) as usize;
                let c = &self.contacts[cid as usize];
                key = c.edges[edge].next_key;
                if c.edges[edge ^ 1].body_id == b.0 {
                    to_destroy.push(cid);
                }
            }
            for cid in to_destroy {
                self.destroy_contact(cid, false);
            }
        }
        Ok(id)
    }

    fn rebuild_no_collide_pair(&mut self, a: i32, b: i32) {
        let pair = if a < b { (a, b) } else { (b, a) };
        let still_suppressed = self.joints.joints.iter().flatten().any(|j| {
            let p = if j.body_a < j.body_b {
                (j.body_a, j.body_b)
            } else {
                (j.body_b, j.body_a)
            };
            p == pair && (!j.collide_connected || matches!(j.kind, JointKind::Filter))
        });
        if !still_suppressed {
            self.no_collide_pairs.remove(&pair);
            self.step_scratch.pair_cache_synced = false;
        }
    }

    /// Create a swing-twist joint connecting `a` and `b`.
    pub fn create_swing_twist_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &SwingTwistJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_swing_twist(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a spherical joint connecting `a` and `b`.
    pub fn create_spherical_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &SphericalJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_spherical(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a revolute (hinge) joint connecting `a` and `b`.
    pub fn create_revolute_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &RevoluteJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_revolute(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a cone joint connecting `a` and `b`.
    pub fn create_cone_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &ConeJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_cone(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a six-DOF joint connecting `a` and `b`.
    pub fn create_six_dof_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &SixDofJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_six_dof(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a gear joint connecting `a` and `b`.
    pub fn create_gear_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &GearJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_gear(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a rack-and-pinion joint connecting pinion `a` and rack `b`.
    pub fn create_rack_and_pinion_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &RackAndPinionJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_rack_and_pinion(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a pulley joint connecting `a` and `b` over two fixed world points.
    pub fn create_pulley_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &PulleyJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_pulley(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a path joint constraining `b` along a cubic Hermite spline on `a`.
    pub fn create_path_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &PathJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_path(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Move a live [`JointType::Pulley`] joint's fixed world points without rebuilding it.
    ///
    /// The rope limits measured on the first step and the warm-start impulses stay, so a shift of
    /// the world origin leaves the rope as it was.
    ///
    /// # Errors
    ///
    /// [`JointError::InvalidJoint`] when `id` is not a live pulley joint, or
    /// [`JointError::InvalidDef`] when a point is not finite.
    pub fn set_pulley_fixed_points(
        &mut self,
        id: JointId,
        fixed_point_a: Vec3,
        fixed_point_b: Vec3,
    ) -> Result<(), JointError> {
        match &mut self.joints.get_mut(id)?.kind {
            JointKind::Pulley(j) => j.set_fixed_points(fixed_point_a, fixed_point_b),
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Read the current path fraction of a live [`JointType::Path`] joint.
    ///
    /// # Errors
    ///
    /// [`JointError::InvalidJoint`] when `id` is not a live path joint.
    pub fn path_joint_fraction(&self, id: JointId) -> Result<f32, JointError> {
        match &self.joints.get(id)?.kind {
            JointKind::Path(j) => Ok(j.path_fraction),
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Update a live [`JointType::Path`] joint's motor settings and targets without rebuilding it.
    ///
    /// # Errors
    ///
    /// [`JointError::InvalidJoint`] when `id` is not a live path joint, or
    /// [`JointError::InvalidDef`] when a motor parameter is invalid.
    pub fn update_path_joint_motor(
        &mut self,
        id: JointId,
        state: MotorState,
        settings: MotorSettings,
        target_velocity: f32,
        target_path_fraction: f32,
        max_friction_force: f32,
    ) -> Result<(), JointError> {
        match &mut self.joints.get_mut(id)?.kind {
            JointKind::Path(j) => j.update_motor(
                state,
                settings,
                target_velocity,
                target_path_fraction,
                max_friction_force,
            ),
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Replace a six-dof joint's motor settings, state and targets without rebuilding it.
    ///
    /// Only the motor fields of `def` are read. Limits, frames and locks on the live joint stay
    /// as they are. An axis whose [`MotorState`] does not change keeps its warm-start impulse. A
    /// change of state clears that axis.
    ///
    /// # Errors
    ///
    /// [`JointError::InvalidJoint`] when `id` is not a live six-dof joint.
    /// [`JointError::InvalidDef`] when a motor or a target is not finite, or the target
    /// orientation is not a unit quaternion.
    pub fn update_six_dof_motors(&mut self, id: JointId, def: &SixDofJointDef) -> Result<(), JointError> {
        let joint = self.joints.get_mut(id)?;
        match &mut joint.kind {
            JointKind::SixDof(j) => j.update_motors(
                &def.motor_settings,
                &def.motor_state,
                def.target_position,
                def.target_velocity,
                def.target_angular_velocity,
                def.target_orientation,
            ),
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Create a weld joint connecting `a` and `b`.
    pub fn create_weld_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &WeldJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_weld(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a motor joint connecting `a` and `b`.
    pub fn create_motor_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &MotorJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_motor(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a distance joint connecting `a` and `b`.
    pub fn create_distance_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &DistanceJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_distance(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a prismatic joint connecting `a` and `b`.
    pub fn create_prismatic_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &PrismaticJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_prismatic(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a wheel joint connecting `a` and `b`.
    pub fn create_wheel_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &WheelJointDef,
    ) -> Result<JointId, JointError> {
        let kind = JointKind::from_wheel(def)?;
        self.add_joint(a, b, &def.base, kind)
    }

    /// Create a filter joint that suppresses collisions between `a` and `b` without applying impulses.
    pub fn create_filter_joint(
        &mut self,
        a: BodyId,
        b: BodyId,
        def: &JointDef,
    ) -> Result<JointId, JointError> {
        let mut filter_def = *def;
        filter_def.collide_connected = false;
        self.add_joint(a, b, &filter_def, JointKind::Filter)
    }

    /// Destroy a live joint, releasing its graph color, island link, and pair-filter entry.
    pub fn destroy_joint(&mut self, id: JointId) -> Result<(), JointError> {
        let (body_a, body_b) = {
            let j = self.joints.get(id)?;
            (j.body_a, j.body_b)
        };
        self.wake_body(BodyId(body_a));
        self.wake_body(BodyId(body_b));
        // Remove from any sleeping solver set if the island is asleep.
        let island_id = self.joint_islands.get(id.0 as usize).map_or(NULL, |&(i, _)| i);
        if island_id != NULL {
            let set_id = self.islands[island_id as usize].set_index;
            if set_id >= FIRST_SLEEPING_SET {
                self.sets[set_id as usize].joints.retain(|&jid| jid != id.0);
            }
            self.unlink_joint(id.0);
        }
        self.joints.destroy(&mut self.graph, id)?;
        self.schedule.joints.remove(&id.0);
        self.rebuild_no_collide_pair(body_a, body_b);
        Ok(())
    }

    /// Enable or disable a joint.
    pub fn set_joint_enabled(&mut self, id: JointId, enabled: bool) -> Result<(), JointError> {
        let (body_a, body_b, is_filter, was_enabled) = {
            let j = self.joints.get(id)?;
            (j.body_a, j.body_b, matches!(j.kind, JointKind::Filter), j.enabled)
        };
        if was_enabled == enabled {
            return Ok(());
        }
        let dyn_a = self.bodies[body_a as usize].is_dynamic();
        let dyn_b = self.bodies[body_b as usize].is_dynamic();
        if !is_filter {
            self.wake_body(BodyId(body_a));
            self.wake_body(BodyId(body_b));
        }
        let solves = !is_filter && !self.joint_is_parked(body_a, body_b);
        let (cd_a, cd_b) = if solves { (dyn_a, dyn_b) } else { (false, false) };
        if !enabled && !is_filter {
            let island_id = self.joint_islands.get(id.0 as usize).map_or(NULL, |&(i, _)| i);
            if island_id != NULL {
                let set_id = self.islands[island_id as usize].set_index;
                if set_id >= FIRST_SLEEPING_SET {
                    self.sets[set_id as usize].joints.retain(|&jid| jid != id.0);
                }
            }
        }
        self.joints
            .set_enabled(&mut self.graph, id, enabled, cd_a, cd_b)?;
        if solves && (dyn_a || dyn_b) {
            if enabled {
                self.link_joint(id.0, body_a, body_b);
            } else {
                self.unlink_joint(id.0);
            }
        }
        Ok(())
    }

    /// Clear accumulated warm-start impulses on a joint.
    pub fn reset_joint_warm_start(&mut self, id: JointId) -> Result<(), JointError> {
        self.joints.get_mut(id)?.reset_warm_start();
        Ok(())
    }

    /// Joint reaction threshold events from the last step, in joint id order.
    pub fn joint_events(&self) -> &[JointEvent] {
        &self.joints.events
    }

    /// Number of live joints in the world.
    pub fn joint_count(&self) -> usize {
        self.joints.joints.iter().filter(|j| j.is_some()).count()
    }

    /// Set the swing and twist motor operating states on a swing-twist joint.
    pub fn set_swing_twist_motor_states(
        &mut self,
        id: JointId,
        swing_state: MotorState,
        twist_state: MotorState,
    ) -> Result<(), JointError> {
        let j = self.joints.get_mut(id)?;
        let JointKind::SwingTwist(st) = &mut j.kind else {
            return Err(JointError::InvalidJoint);
        };
        st.set_motor_states(swing_state, twist_state);
        Ok(())
    }

    /// Set the swing and twist motor settings on a swing-twist joint.
    pub fn set_swing_twist_motor_settings(
        &mut self,
        id: JointId,
        swing_settings: MotorSettings,
        twist_settings: MotorSettings,
    ) -> Result<(), JointError> {
        if !swing_settings.is_valid() || !twist_settings.is_valid() {
            return Err(JointError::InvalidDef);
        }
        let j = self.joints.get_mut(id)?;
        let JointKind::SwingTwist(st) = &mut j.kind else {
            return Err(JointError::InvalidJoint);
        };
        st.swing_motor_settings = swing_settings;
        st.twist_motor_settings = twist_settings;
        Ok(())
    }

    /// Set the target orientation (frame B relative to frame A) on a swing-twist joint.
    pub fn set_swing_twist_target_orientation(
        &mut self,
        id: JointId,
        target: Quaternion,
    ) -> Result<(), JointError> {
        if !valid_unit_quaternion(target) {
            return Err(JointError::InvalidDef);
        }
        let j = self.joints.get_mut(id)?;
        let JointKind::SwingTwist(st) = &mut j.kind else {
            return Err(JointError::InvalidJoint);
        };
        st.target_orientation = target;
        Ok(())
    }

    /// Set the target angular velocity (in body B constraint space) on a swing-twist joint.
    pub fn set_swing_twist_target_angular_velocity(
        &mut self,
        id: JointId,
        target_velocity: Vec3,
    ) -> Result<(), JointError> {
        if !target_velocity.is_finite() {
            return Err(JointError::InvalidDef);
        }
        let j = self.joints.get_mut(id)?;
        let JointKind::SwingTwist(st) = &mut j.kind else {
            return Err(JointError::InvalidJoint);
        };
        st.target_angular_velocity = target_velocity;
        Ok(())
    }

    /// Set the passive friction torque cap on a swing-twist joint.
    pub fn set_swing_twist_max_friction_torque(
        &mut self,
        id: JointId,
        max_friction_torque: f32,
    ) -> Result<(), JointError> {
        if !max_friction_torque.is_finite() || max_friction_torque < 0.0 {
            return Err(JointError::InvalidDef);
        }
        let j = self.joints.get_mut(id)?;
        let JointKind::SwingTwist(st) = &mut j.kind else {
            return Err(JointError::InvalidJoint);
        };
        st.max_friction_torque = max_friction_torque;
        Ok(())
    }

    /// World-space anchor separation `anchor_b - anchor_a` of a joint.
    pub fn joint_separation(&self, id: JointId) -> Result<Vec3, JointError> {
        let j = self.joints.get(id)?;
        let a = self.bodies[j.body_a as usize].transform;
        let b = self.bodies[j.body_b as usize].transform;
        Ok(b.apply(j.local_frame_b.p) - a.apply(j.local_frame_a.p))
    }

    /// Measure `(swing_angle, twist_angle)` in radians for a [`JointType::SwingTwist`] or
    /// [`JointType::Spherical`] joint.
    pub fn joint_swing_twist_angles(
        &self,
        id: JointId,
        math: &dyn DetMath,
    ) -> Result<(f32, f32), JointError> {
        let j = self.joints.get(id)?;
        let qa = self.bodies[j.body_a as usize]
            .transform
            .q
            .mul_quat(j.local_frame_a.q);
        let qb = self.bodies[j.body_b as usize]
            .transform
            .q
            .mul_quat(j.local_frame_b.q);
        let q_rel = qa.inv_mul(qb).normalize();
        match j.kind.joint_type() {
            JointType::SwingTwist => {
                let (q_swing, q_twist) = swing_twist_x(q_rel);
                let swing = 2.0 * DetMath::atan2(math, q_swing.v.length(), q_swing.s.abs());
                let twist = twist_angle_x(q_twist, math);
                Ok((swing, twist))
            }
            JointType::Spherical => Ok((swing_angle(q_rel, math), twist_angle(q_rel, math))),
            _ => Err(JointError::InvalidJoint),
        }
    }

    /// Measure the elliptical swing-limit exceedance and twist-limit exceedance (both in radians,
    /// `>= 0.0`, zero when inside limits) for a [`JointType::SwingTwist`] joint.
    pub fn swing_twist_limit_excess(
        &self,
        id: JointId,
        math: &dyn DetMath,
    ) -> Result<(f32, f32), JointError> {
        let j = self.joints.get(id)?;
        let JointKind::SwingTwist(st) = &j.kind else {
            return Err(JointError::InvalidJoint);
        };
        let qa = self.bodies[j.body_a as usize]
            .transform
            .q
            .mul_quat(j.local_frame_a.q);
        let qb = self.bodies[j.body_b as usize]
            .transform
            .q
            .mul_quat(j.local_frame_b.q);
        let q_rel = qa.inv_mul(qb).normalize();
        let (q_swing, q_twist) = swing_twist_x(q_rel);
        let twist = twist_angle_x(q_twist, math);
        let twist_excess = det_max(
            0.0,
            det_max(twist - st.twist_max_angle, st.twist_min_angle - twist),
        );
        // Compute swing excess relative to the elliptical cone (or pyramid) boundary.
        let mut part = st.swing_twist.clone();
        part.set_limits(
            (st.twist_min_angle, st.twist_max_angle),
            (-st.plane_half_cone_angle, st.plane_half_cone_angle),
            (-st.normal_half_cone_angle, st.normal_half_cone_angle),
            math,
        );
        let mut q_clamped_swing = q_swing;
        if q_clamped_swing.s < 0.0 {
            q_clamped_swing = Quaternion::new(-q_clamped_swing.v, -q_clamped_swing.s);
        }
        let clamped_target = part.clamp_target_orientation(q_clamped_swing, math);
        let dq = clamped_target.inv_mul(q_clamped_swing).normalize();
        let swing_excess = 2.0 * DetMath::atan2(math, dq.v.length(), dq.s.abs());
        Ok((swing_excess, twist_excess))
    }

    /// Measure the hinge angle (radians) of a [`JointType::Revolute`] joint.
    pub fn joint_angle(&self, id: JointId, math: &dyn DetMath) -> Result<f32, JointError> {
        let j = self.joints.get(id)?;
        let qa = self.bodies[j.body_a as usize]
            .transform
            .q
            .mul_quat(j.local_frame_a.q);
        let qb = self.bodies[j.body_b as usize]
            .transform
            .q
            .mul_quat(j.local_frame_b.q);
        Ok(twist_angle(qa.inv_mul(qb).normalize(), math))
    }

    /// Check the bookkeeping invariants: set and color membership and local indices, island membership,
    /// contact lists, and the coloring rules (no dynamic body twice in a color, non-dynamic bodies never
    /// in a color's body set, an empty overflow body set). Returns the first violation.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(planar) = self.def.planar {
            if !planar.is_valid() || self.def.gravity.z != 0.0 {
                return Err("invalid planar world settings".into());
            }
            for (id, body) in self.bodies.iter().enumerate().filter(|(_, body)| body.alive) {
                if !shape_is_planar(&body.shape.geometry)
                    || body
                        .shape
                        .query_geometry
                        .as_ref()
                        .is_some_and(|shape| !shape_is_planar(shape))
                    || body
                        .base_geometry
                        .as_ref()
                        .is_some_and(|shape| !shape_is_planar(shape))
                {
                    return Err(format!("planar body {id} has nonplanar geometry"));
                }
                if [
                    body.transform.p,
                    body.center,
                    body.center0,
                    body.local_center,
                    body.linear_velocity,
                    body.delta_position,
                    body.force,
                ]
                .iter()
                .any(|v| v.z != 0.0)
                    || [body.transform.q, body.rotation0, body.delta_rotation]
                        .iter()
                        .any(|q| q.v.x != 0.0 || q.v.y != 0.0)
                    || [body.angular_velocity, body.torque]
                        .iter()
                        .any(|v| v.x != 0.0 || v.y != 0.0)
                {
                    return Err(format!("planar body {id} has out-of-plane state"));
                }
            }
            for (id, contact) in self.contacts.iter().enumerate().filter(|(_, c)| c.alive) {
                if contact.sim.manifolds().iter().any(|m| {
                    m.normal.z != 0.0
                        || m.point_count > 2
                        || m.points()
                            .iter()
                            .any(|p| p.anchor_a.z != 0.0 || p.anchor_b.z != 0.0)
                }) {
                    return Err(format!("planar contact {id} has out-of-plane manifold"));
                }
            }
        }
        for (set_id, set) in self.sets.iter().enumerate() {
            if !set.alive {
                continue;
            }
            for (local, &b) in set.bodies.iter().enumerate() {
                let body = &self.bodies[b as usize];
                if !body.alive {
                    return Err(format!("dead body {b} still in set {set_id}"));
                }
                if body.set_index != set_id as i32 || body.local_index != local as i32 {
                    return Err(format!(
                        "body {b} in set {set_id} at {local} says set {} at {}",
                        body.set_index, body.local_index
                    ));
                }
                if set_id as i32 >= AWAKE_SET {
                    let island = self
                        .islands
                        .get(body.island_id as usize)
                        .ok_or_else(|| format!("body {b} has no island"))?;
                    if island.bodies.get(body.island_index as usize) != Some(&b)
                        || island.set_index != set_id as i32
                    {
                        return Err(format!("body {b} island link broken"));
                    }
                }
            }
            for (local, &c) in set.contacts.iter().enumerate() {
                let contact = &self.contacts[c as usize];
                if !contact.alive
                    || contact.set_index != set_id as i32
                    || contact.local_index != local as i32
                    || contact.color_index != NULL
                {
                    return Err(format!("contact {c} in set {set_id} at {local} is out of place"));
                }
                if set_id as i32 == AWAKE_SET && contact.touching {
                    return Err(format!(
                        "touching contact {c} in the awake set's non-touching list"
                    ));
                }
            }
            for (local, &i) in set.islands.iter().enumerate() {
                let island = &self.islands[i as usize];
                if !island.alive || island.set_index != set_id as i32 || island.local_index != local as i32 {
                    return Err(format!("island {i} in set {set_id} at {local} is out of place"));
                }
            }
        }
        for (color_id, color) in self.graph.colors.iter().enumerate() {
            let mut seen = BitSet::default();
            for (local, &c) in color.contacts.iter().enumerate() {
                let contact = &self.contacts[c as usize];
                if !contact.alive || !contact.touching || contact.set_index != AWAKE_SET {
                    return Err(format!(
                        "contact {c} in color {color_id} is not an awake touching contact"
                    ));
                }
                if contact.color_index != color_id as i32 || contact.local_index != local as i32 {
                    return Err(format!(
                        "contact {c} in color {color_id} at {local} says {} at {}",
                        contact.color_index, contact.local_index
                    ));
                }
                if color_id == OVERFLOW_INDEX {
                    continue;
                }
                for b in [contact.body_a(), contact.body_b()] {
                    let body = &self.bodies[b as usize];
                    if !body.is_dynamic() {
                        if color.body_set.get(b) {
                            return Err(format!("non-dynamic body {b} colored in color {color_id}"));
                        }
                        continue;
                    }
                    if seen.get(b) {
                        return Err(format!("dynamic body {b} twice in color {color_id}"));
                    }
                    seen.set(b);
                    if !color.body_set.get(b) {
                        return Err(format!("body {b} missing from color {color_id}'s body set"));
                    }
                }
            }
            if color_id != OVERFLOW_INDEX {
                for j in self.joints.joints.iter().flatten() {
                    if !j.enabled || j.color != color_id as i32 {
                        continue;
                    }
                    for b in [j.body_a, j.body_b] {
                        let body = &self.bodies[b as usize];
                        if !body.is_dynamic() {
                            if color.body_set.get(b) {
                                return Err(format!("non-dynamic body {b} colored in color {color_id}"));
                            }
                            continue;
                        }
                        if seen.get(b) {
                            return Err(format!("dynamic body {b} twice in color {color_id}"));
                        }
                        seen.set(b);
                        if !color.body_set.get(b) {
                            return Err(format!("body {b} missing from color {color_id}'s body set"));
                        }
                    }
                }
            }
            if color_id != OVERFLOW_INDEX && seen.state_hash() != color.body_set.state_hash() {
                return Err(format!("color {color_id}'s body set has extra bits"));
            }
            if color_id == OVERFLOW_INDEX && color.body_set.state_hash() != BitSet::default().state_hash() {
                return Err("the overflow color has body bits".to_string());
            }
        }
        for (id, c) in self.contacts.iter().enumerate() {
            if !c.alive {
                continue;
            }
            if c.touching != (c.island_id != NULL) {
                return Err(format!(
                    "contact {id}: touching {} but island {}",
                    c.touching, c.island_id
                ));
            }
            if c.touching && c.set_index == AWAKE_SET && c.color_index == NULL {
                return Err(format!("awake touching contact {id} is not in the graph"));
            }
            if !self
                .pairs
                .contains(&pair_key(c.body_a(), c.child_a, c.body_b(), c.child_b))
            {
                return Err(format!("contact {id} missing from the pair set"));
            }
        }
        if self.pairs.len() != self.contact_count() {
            return Err("pair set and live contacts differ".to_string());
        }
        let mut visited_edges = vec![[false; 2]; self.contacts.len()];
        for (b, body) in self.bodies.iter().enumerate() {
            if !body.alive {
                if body.head_contact_key != NULL
                    || body.contact_count != 0
                    || body.set_index != NULL
                    || body.island_id != NULL
                    || body.shape.sensor_index != NULL
                {
                    return Err(format!("dead body {b} still has live links"));
                }
                continue;
            }
            if body.set_index == DISABLED_SET && (body.island_id != NULL || body.contact_count != 0) {
                return Err(format!("disabled body {b} has an island or contacts"));
            }
            let mut n = 0;
            let mut previous = NULL;
            let mut key = body.head_contact_key;
            while key != NULL {
                if key < 0 || (key >> 1) as usize >= self.contacts.len() {
                    return Err(format!("body {b}'s contact key is out of range"));
                }
                let cid = (key >> 1) as usize;
                let edge = (key & 1) as usize;
                if visited_edges[cid][edge] {
                    return Err(format!("body {b}'s contact list has a cycle"));
                }
                visited_edges[cid][edge] = true;
                let c = &self.contacts[cid];
                if !c.alive || c.edges[edge].body_id != b as i32 || c.edges[edge].prev_key != previous {
                    return Err(format!("body {b}'s contact list is broken"));
                }
                if body.shape.is_sensor {
                    return Err(format!("sensor body {b} has a contact"));
                }
                n += 1;
                previous = key;
                key = c.edges[edge].next_key;
            }
            if n != body.contact_count {
                return Err(format!(
                    "body {b} counts {} contacts, lists {n}",
                    body.contact_count
                ));
            }
        }
        for (cid, c) in self.contacts.iter().enumerate() {
            if c.alive && visited_edges[cid] != [true; 2] {
                return Err(format!("contact {cid} has an unreachable body edge"));
            }
        }
        for (id, joint) in self.joints.joints.iter().enumerate() {
            let Some(joint) = joint else { continue };
            let a = self
                .bodies
                .get(joint.body_a as usize)
                .filter(|b| b.alive)
                .ok_or_else(|| format!("joint {id} has no body A"))?;
            let b = self
                .bodies
                .get(joint.body_b as usize)
                .filter(|b| b.alive)
                .ok_or_else(|| format!("joint {id} has no body B"))?;
            let participates = self.joint_participates(joint);
            let (island_id, local) = self.joint_islands.get(id).copied().unwrap_or((NULL, NULL));
            if !participates {
                if island_id != NULL || local != NULL || joint.color != NULL {
                    return Err(format!("inactive joint {id} has graph or island membership"));
                }
                continue;
            }
            let island = self
                .islands
                .get(island_id as usize)
                .filter(|i| i.alive)
                .ok_or_else(|| format!("joint {id} has no island"))?;
            if island
                .joints
                .get(local as usize)
                .map(|l| (l.joint_id, l.body_a, l.body_b))
                != Some((id as i32, joint.body_a, joint.body_b))
            {
                return Err(format!("joint {id} island mirror is broken"));
            }
            for body in [a, b] {
                if body.body_type != BodyType::Static && body.island_id != island_id {
                    return Err(format!("joint {id} endpoint is in another island"));
                }
            }
            if island.set_index == AWAKE_SET {
                if joint.color == NULL {
                    return Err(format!("awake joint {id} is not colored"));
                }
            } else if island.set_index >= FIRST_SLEEPING_SET {
                let set = &self.sets[island.set_index as usize];
                if joint.color != NULL || set.joints.iter().filter(|&&j| j == id as i32).count() != 1 {
                    return Err(format!("sleeping joint {id} is out of place"));
                }
            } else {
                return Err(format!("joint {id} is in an invalid solver set"));
            }
        }
        for (id, island) in self.islands.iter().enumerate().filter(|(_, i)| i.alive) {
            for (local, link) in island.joints.iter().enumerate() {
                if self.joints.get(JointId(link.joint_id)).is_err()
                    || self.joint_islands.get(link.joint_id as usize) != Some(&(id as i32, local as i32))
                {
                    return Err(format!("island {id} has an invalid joint link"));
                }
            }
        }
        for (set_id, set) in self.sets.iter().enumerate().filter(|(_, s)| s.alive) {
            for &id in &set.joints {
                let (island_id, _) = self
                    .joint_islands
                    .get(id as usize)
                    .copied()
                    .unwrap_or((NULL, NULL));
                let valid = set_id as i32 >= FIRST_SLEEPING_SET
                    && self.joints.get(JointId(id)).is_ok_and(|j| j.enabled)
                    && self
                        .islands
                        .get(island_id as usize)
                        .is_some_and(|i| i.alive && i.set_index == set_id as i32);
                if !valid {
                    return Err(format!("set {set_id} has an invalid joint {id}"));
                }
            }
        }
        for (idx, sensor) in self.sensors.iter().enumerate() {
            let b = sensor.sensor_body_id.index();
            let body = self
                .bodies
                .get(b)
                .ok_or_else(|| format!("sensor {idx} refers to out-of-range body {b}"))?;
            if !body.alive || !body.shape.is_sensor || body.shape.sensor_index != idx as i32 {
                return Err(format!("sensor {idx} body {b} index mismatch"));
            }
            for pair in sensor.overlaps2.windows(2) {
                if pair[0].shape_id >= pair[1].shape_id {
                    return Err(format!("sensor {idx} overlaps are not strictly sorted"));
                }
            }
        }
        Ok(())
    }

    /// The persistent island id of a live non-static body, or `None` when the body is static,
    /// disabled, removed, or not currently assigned to an island.
    pub fn body_island_id(&self, id: BodyId) -> Option<u32> {
        if !self.is_body_alive(id) {
            return None;
        }
        let body = &self.bodies[id.index()];
        if body.body_type == BodyType::Static || body.island_id < 0 {
            None
        } else {
            Some(body.island_id as u32)
        }
    }
}

/// Collect contact hit events from candidates flagged during impulse storage.
pub(crate) fn collect_hit_events_from(
    bodies: &[Body],
    contacts: &[Contact],
    hit_candidates: &mut Vec<i32>,
    threshold: f32,
    out: &mut Vec<ContactHitEvent>,
) {
    if hit_candidates.is_empty() {
        return;
    }
    let _span = tracing::trace_span!("phys_core.hit_events").entered();
    // The solver stores one candidate per manifold constraint, so a multi-manifold contact
    // can appear more than once; each contact reports at most one hit.
    hit_candidates.sort_unstable();
    hit_candidates.dedup();
    for &contact_id in hit_candidates.iter() {
        let contact = &contacts[contact_id as usize];
        let body_a_id = contact.body_a();
        let body_b_id = contact.body_b();
        let body_a = &bodies[body_a_id as usize];
        let body_b = &bodies[body_b_id as usize];
        let mid_center = body_a.center + (body_b.center - body_a.center).scale(0.5);

        let mut best_speed = threshold;
        let mut best_point = Vec3::ZERO;
        let mut best_normal = Vec3::ZERO;
        let mut found = false;

        for manifold in contact.sim.manifolds() {
            for mp in manifold.points() {
                let approach_speed = -mp.normal_velocity;
                if approach_speed > best_speed && mp.total_normal_impulse > 0.0 {
                    best_speed = approach_speed;
                    let mid_anchor = mp.anchor_a + (mp.anchor_b - mp.anchor_a).scale(0.5);
                    best_point = mid_center + mid_anchor;
                    best_normal = manifold.normal;
                    found = true;
                }
            }
        }

        if found {
            let event = ContactHitEvent::canonical(
                ShapeId::new(body_a_id as u32, body_a.shape.generation),
                BodyId(body_a_id),
                body_a.shape.user_data,
                ShapeId::new(body_b_id as u32, body_b.shape.generation),
                BodyId(body_b_id),
                body_b.shape.user_data,
                best_point,
                best_normal,
                best_speed,
            );
            out.push(event);
        }
    }
}

/// Box3D's `b3FinalizeBodiesTask` for one awake body, parameterized over serial or per-block sinks.
fn finalize_body_with(
    body: &mut Body,
    body_id: i32,
    move_index: i32,
    state: &BodyState,
    shared: &FinalizeShared<'_>,
    sink: &mut impl FinalizeSink,
) -> BodyMoveEvent {
    let enable_sleep = shared.enable_sleep;
    let enable_continuous = shared.enable_continuous;
    let ctx = shared.ctx;
    // Locked axes drop any velocity or translation a constraint pushed into them; unlocked bodies
    // read the solver state unchanged.
    let locks = body.motion_locks;
    let (mut v, mut w, mut dp) = if locks.is_empty() {
        (state.v, state.w, state.dp)
    } else {
        (
            locks.mask_linear(state.v),
            locks.mask_angular(state.w),
            locks.mask_linear(state.dp),
        )
    };
    if shared.planar {
        v = project_planar_linear(v);
        w = project_planar_angular(w);
        dp = project_planar_linear(dp);
    }
    body.linear_velocity = v;
    body.angular_velocity = w;
    body.delta_position = Vec3::ZERO;
    body.delta_rotation = Quaternion::IDENTITY;

    let q_old = body.transform.q;
    // A post-step projection publishes `center` and `transform.q` and leaves the sweep start
    // at the pre-projection pose. The next step has to sweep from the published pose. A start
    // that still touches the solid reports a fraction of 0, the rewind does not run, and the
    // step keeps a displacement that crosses the solid (ADR-15123). Bodies the projection did
    // not move already have the two poses equal, so this write does not change them.
    if body.is_dynamic() && (body.center0 != body.center || body.rotation0 != q_old) {
        body.center0 = body.center;
        body.rotation0 = q_old;
    }
    body.center += dp;
    let mut q = state.dq.mul_quat(q_old).normalize();
    if shared.planar {
        body.center.z = 0.0;
        q = project_planar_quat(q);
    }
    body.transform.q = q;
    let mut p = if body.local_center == Vec3::ZERO
        && body.center.x != 0.0
        && body.center.y != 0.0
        && body.center.z != 0.0
    {
        body.center
    } else {
        body.center - q.rotate(body.local_center)
    };
    if shared.planar {
        p.z = 0.0;
    }
    body.transform.p = p;
    body.force = Vec3::ZERO;
    body.torque = Vec3::ZERO;
    body.is_fast = false;
    body.had_time_of_impact = false;

    body.body_move_index = move_index;
    let move_event = BodyMoveEvent {
        body_id: BodyId(body_id),
        shape_id: ShapeId::new(body_id as u32, body.shape.generation),
        user_data: body.user_data,
        transform: body.transform,
        fell_asleep: false,
    };

    let check_sleep = enable_sleep && body.enable_sleep;
    let check_ccd = body.is_dynamic() && enable_continuous && body.continuous && !body.shape.query_only;
    let mut ccd_definitely_slow = false;
    if !check_sleep && check_ccd {
        let thresh = body.safety_factor * body.min_extent;
        let q_norm_sq = q_old.v.length_squared() + q_old.s * q_old.s;
        if thresh > 0.0 && q_norm_sq <= 1.01 {
            let lim = 0.25 * thresh;
            let lim_sq = lim * lim;
            let ext_sq = body.max_extent.length_squared();
            let dt_sq = ctx.dt * ctx.dt;
            if dp.length_squared() < lim_sq
                && 16.0 * state.dq.v.length_squared() * ext_sq < lim_sq
                && v.length_squared() * dt_sq < lim_sq
                && 4.0 * w.length_squared() * ext_sq * dt_sq < lim_sq
            {
                ccd_definitely_slow = true;
            }
        }
    }

    if check_sleep || (check_ccd && !ccd_definitely_slow) {
        let local_omega = q_old.inv_rotate(w);
        let local_dr = q_old.inv_rotate(state.dq.v);
        // The fastest point's speed and the step's largest point motion bound the sleep test and
        // the fast-body test.
        let velocity_arc = Vec3::modified_cross(local_omega.abs(), body.max_extent);
        let max_velocity = v.length() + velocity_arc.length();
        let rotation_arc = Vec3::modified_cross(local_dr.abs(), body.max_extent);
        let max_delta_position = dp.length() + 2.0 * rotation_arc.length();
        let sleep_velocity = det_max(max_velocity, 0.5 * ctx.inv_dt * max_delta_position);

        if !check_sleep || sleep_velocity > body.sleep_threshold {
            body.sleep_time = 0.0;
            if check_ccd
                && crate::ccd::is_fast(
                    max_delta_position,
                    max_velocity,
                    ctx.dt,
                    body.min_extent,
                    body.safety_factor,
                )
            {
                body.is_fast = true;
                sink.record_fast(body_id, body.is_bullet);
            } else {
                body.center0 = body.center;
                body.rotation0 = q;
            }
        } else {
            body.center0 = body.center;
            body.rotation0 = q;
            body.sleep_time += ctx.dt;
        }
    } else {
        #[cfg(debug_assertions)]
        if check_ccd {
            let local_omega = q_old.inv_rotate(w);
            let local_dr = q_old.inv_rotate(state.dq.v);
            let velocity_arc = Vec3::modified_cross(local_omega.abs(), body.max_extent);
            let max_velocity = v.length() + velocity_arc.length();
            let rotation_arc = Vec3::modified_cross(local_dr.abs(), body.max_extent);
            let max_delta_position = dp.length() + 2.0 * rotation_arc.length();
            debug_assert!(
                !crate::ccd::is_fast(
                    max_delta_position,
                    max_velocity,
                    ctx.dt,
                    body.min_extent,
                    body.safety_factor,
                ),
                "conservative CCD slow bound disagreed with ccd::is_fast"
            );
        }
        body.sleep_time = 0.0;
        body.center0 = body.center;
        body.rotation0 = q;
    }

    let rot = q.to_matrix();
    body.inv_inertia_world = body.world_inv_inertia_with_rot(rot);

    if enable_sleep {
        let island = &shared.islands[body.island_id as usize];
        if body.sleep_time < TIME_TO_SLEEP {
            sink.record_awake_island(island.local_index);
        } else if island.constraint_remove_count > 0 {
            sink.record_split(body.island_id, body.sleep_time);
        }
    }

    // Fast bodies update their AABBs at the end of `ccd::solve_continuous`.
    if !body.is_fast {
        let aabb = body
            .shape
            .compute_aabb_with_rot(body.transform, rot)
            .inflate(SPECULATIVE_DISTANCE);
        body.shape.aabb = aabb;
        if !body.shape.fat_aabb.contains(aabb) {
            body.shape.fat_aabb = aabb.inflate(body.shape.aabb_margin);
            if shared.proxies_synced {
                sink.record_dirty_proxy(body_id);
            }
        }
    }

    move_event
}

/// Parallel narrowphase over unique awake contact ids ([`Mode::Fast`], `workers > 1`).
///
/// Each contact id in `ids` appears once across the graph colors and the awake set, so concurrent
/// writes to `contacts[id]` are disjoint. Every contact's update reads only its own cache and the
/// two bodies, so the result matches the serial loop; the flagged ids are sorted by the caller.
#[allow(unsafe_code, clippy::too_many_arguments)]
fn parallel_collide(
    bodies: &[Body],
    contacts: &mut [Contact],
    ids: &[i32],
    settings: &CollideSettings,
    planar: bool,
    use_wide_sat: bool,
    executor: &dyn TaskExecutor,
    workers: usize,
) -> Vec<i32> {
    let contacts_sync = SyncSlice::from_slice(contacts);
    // Smaller worlds (200-500 contacts, e.g. vehicles on a heightfield) mix expensive
    // compound/heightfield manifolds with cheap box pairs, so finer blocks balance workers.
    let min_range = if ids.len() < 1024 { 16 } else { 64 };
    let (block_size, block_count, task_count) = block_partition_with_factor(ids.len(), min_range, workers, 4);
    let next_block = AtomicUsize::new(0);
    let collected: Mutex<Vec<(usize, Vec<i32>)>> = Mutex::new(Vec::with_capacity(task_count));

    executor.run_workers(task_count, &|worker_index| {
        let mut local = Vec::new();
        loop {
            let block = next_block.fetch_add(1, Ordering::Relaxed);
            if block >= block_count {
                break;
            }
            let start = block * block_size;
            let end = (start + block_size).min(ids.len());
            let block_ids = &ids[start..end];
            let n = block_ids.len();
            for (k, &id) in block_ids.iter().enumerate() {
                if k + 6 < n {
                    contacts_sync.prefetch_contact(block_ids[k + 6]);
                }
                // SAFETY: every contact id in `ids` is unique, so concurrent workers access
                // disjoint slots in `contacts`.
                let c = unsafe { contacts_sync.elem_mut(id as usize) };
                if !c.alive {
                    local.push(id);
                    continue;
                }
                let a = &bodies[c.body_a() as usize];
                let b = &bodies[c.body_b() as usize];
                let notify = if c.child_a == NULL && c.child_b == NULL {
                    if !a.shape.fat_aabb.overlaps(b.shape.fat_aabb) {
                        c.sim.flags |= SIM_DISJOINT;
                        c.sim.flags &= !SIM_TOUCHING;
                        true
                    } else {
                        c.sim.collide_deferred_shapes(
                            &contact_body(a),
                            &contact_body(b),
                            true,
                            settings,
                            use_wide_sat,
                            planar,
                            || DeferredShapes {
                                a: contact_shape(a),
                                local_xf_a: None,
                                world_xf_a: Some(a.transform),
                                b: contact_shape(b),
                                local_xf_b: None,
                                world_xf_b: Some(b.transform),
                                world_bounds_b: Some(speculative_bounds(b)),
                            },
                        )
                    }
                } else {
                    let (side_a, local_xf_a, world_xf_a, aabb_a, _) = if c.child_a == NULL {
                        (
                            contact_shape(a),
                            None,
                            Some(a.transform),
                            a.shape.fat_aabb,
                            a.shape.aabb,
                        )
                    } else {
                        resolve_contact_side_with_bounds(a, c.child_a)
                    };
                    let (side_b, local_xf_b, world_xf_b, aabb_b, world_bounds_b) = if c.child_b == NULL {
                        (
                            contact_shape(b),
                            None,
                            Some(b.transform),
                            b.shape.fat_aabb,
                            speculative_bounds(b),
                        )
                    } else {
                        resolve_contact_side_with_bounds(b, c.child_b)
                    };
                    let overlap = aabb_a.overlaps(aabb_b);
                    c.sim.collide_deferred_shapes(
                        &contact_body(a),
                        &contact_body(b),
                        overlap,
                        settings,
                        use_wide_sat,
                        planar,
                        || DeferredShapes {
                            a: side_a,
                            local_xf_a,
                            world_xf_a,
                            b: side_b,
                            local_xf_b,
                            world_xf_b,
                            world_bounds_b: Some(world_bounds_b),
                        },
                    )
                };
                if notify {
                    local.push(id);
                }
            }
        }
        if !local.is_empty() {
            let mut guard = collected.lock().unwrap_or_else(|e| e.into_inner());
            guard.push((worker_index, local));
        }
    });

    let mut batches = collected.into_inner().unwrap_or_else(|e| e.into_inner());
    batches.sort_unstable_by_key(|(w, _)| *w);
    let mut out = Vec::new();
    for (_, batch) in batches {
        out.extend_from_slice(&batch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body::ShapeDef;

    #[test]
    fn extreme_shapes_and_positions_are_rejected_at_create_body() {
        let mut world = World::new(WorldDef::default());
        let huge_sphere = BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 1.0e19)),
        );
        assert_eq!(world.create_body(&huge_sphere), Err(BodyError::InvalidDefinition));

        let max_sphere = BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, f32::MAX)),
        );
        assert_eq!(world.create_body(&max_sphere), Err(BodyError::InvalidDefinition));

        let max_pos = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(f32::MAX, 0.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 1.0)),
        );
        assert_eq!(world.create_body(&max_pos), Err(BodyError::InvalidDefinition));
    }

    #[test]
    fn subnormal_mass_override_is_ignored_without_infinite_inv_mass() {
        let mut world = World::new(WorldDef::default());
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.0, 1.0, 0.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
            ))
            .expect("valid sphere");
        let before = world.mass(id);
        world.set_mass_data(
            id,
            MassData {
                mass: f32::from_bits(1),
                center: Vec3::ZERO,
                inertia: Mat3::ZERO,
            },
        );
        assert_eq!(world.mass(id), before);
        assert!(world.bodies[id.index()].inv_mass.is_finite());
        for _ in 0..4 {
            world.step(1.0 / 60.0);
        }
        assert!(world.position(id).is_finite());
    }

    #[test]
    fn proxy_bit_eq_treats_identical_nan_payloads_as_equal() {
        let nan_box = Aabb {
            lower: Vec3::new(f32::NAN, f32::NAN, f32::NAN),
            upper: Vec3::new(f32::NAN, f32::NAN, f32::NAN),
        };
        let a = Proxy {
            fat_aabb: nan_box,
            awake: true,
            dynamic: true,
            query_only: false,
        };
        assert!(a.bit_eq(&a));
    }

    #[test]
    fn mesh_contacts_query_the_speculative_box_of_fast_bodies() {
        use crate::geom::mesh::{Mesh, MeshData};
        use std::sync::Arc;

        let bits = |b: Aabb| [b.lower, b.upper].map(|v| [v.x, v.y, v.z].map(f32::to_bits));
        let speculative = |b: &Body| {
            b.shape
                .geometry
                .compute_aabb(b.transform)
                .inflate(SPECULATIVE_DISTANCE)
        };

        for mode in [Mode::Strict, Mode::Fast] {
            let mut world = World::new(WorldDef {
                gravity: Vec3::ZERO,
                mode,
                ..WorldDef::default()
            });
            let ground = MeshData::create_grid(64, 16, 1.0, 1, true).expect("flat ground");
            world
                .create_body(&BodyDef::new(
                    BodyType::Static,
                    Vec3::ZERO,
                    ShapeDef::new(Shape::mesh(Mesh::from_data(Arc::new(ground)))),
                ))
                .expect("ground body");
            // Each body skims the ground at a small gap: the first row moves far more than its own
            // size per step without an impact, the second row stays slow.
            let mut ids = Vec::new();
            for (row, speed) in [(0.0f32, 80.0f32), (1.0, 0.5)] {
                for (i, shape) in [
                    Shape::cuboid(0.5, 0.5, 0.5),
                    Shape::sphere(Vec3::ZERO, 0.5),
                    Shape::capsule(Vec3::new(-0.3, 0.0, 0.0), Vec3::new(0.3, 0.0, 0.0), 0.5),
                ]
                .into_iter()
                .enumerate()
                {
                    let position = Vec3::new(-20.0, 0.53, -7.0 + 2.0 * i as f32 + 7.0 * row);
                    let mut def = BodyDef::new(BodyType::Dynamic, position, ShapeDef::new(shape));
                    def.linear_velocity = Vec3::new(speed, 0.0, 0.0);
                    ids.push(world.create_body(&def).expect("moving body"));
                }
            }

            let mut fast_queries = 0;
            for step in 0..20 {
                let before: Vec<(bool, Aabb)> = ids
                    .iter()
                    .map(|id| {
                        let body = &world.bodies[id.index()];
                        assert_eq!(
                            bits(speculative_bounds(body)),
                            bits(speculative(body)),
                            "{mode:?} step {step} body {id:?} fast {}",
                            body.is_fast
                        );
                        (body.is_fast, speculative(body))
                    })
                    .collect();
                world.step(1.0 / 60.0);
                for (id, (was_fast, bounds)) in ids.iter().zip(before) {
                    let radius = crate::constants::MAX_AABB_MARGIN + SPECULATIVE_DISTANCE;
                    for contact in world.contacts.iter().filter(|c| c.body_b() == id.0) {
                        let Some(cache) = contact.sim.mesh_cache.as_deref() else {
                            continue;
                        };
                        // A fast body leaves the cached query box every step, so the box is rebuilt
                        // around the pose the step started from.
                        if was_fast {
                            assert_eq!(bits(cache.query_bounds), bits(bounds.inflate(radius)));
                            fast_queries += 1;
                        }
                    }
                }
            }
            assert!(fast_queries >= 30, "{mode:?}: {fast_queries} fast mesh queries");
        }
    }
}
