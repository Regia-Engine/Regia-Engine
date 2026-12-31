// SPDX-License-Identifier: MPL-2.0
//! Lockstep bridge between [`HoverFleet`] (`regia_detsim::hover::host`) and
//! [`regia_phys_core::seam::Seam`] (ADR-14779, ADR-15574).
//!
//! [`HoverSeam`] runs every hover hull as a `regia_phys_core::seam` controller backed by real
//! per-part convex hulls ([`regia_phys_core::geom::CollisionModel`] → `Shape::Hull` /
//! `Shape::Compound` in the solver, and multi-part SAT in the controller pipeline), while preserving
//! the exact arithmetic of [`crate::hover::step_with`].
//!
//! # Tick order
//!
//! One [`HoverSeam::step_all_on_floor`] tick runs inside
//! [`regia_phys_core::seam::Seam::step_with_driver`]:
//! 1. **Re-filter** controller–body pairs (`Obstacle` vs `Push`).
//! 2. **Push reactions due** from the previous tick's solver step are applied to each hull's
//!    `HoverState::velocity` and `vertical_vel` (skipped without touching any float bits when zero).
//! 3. **Hover step + controller pipeline:** in ascending [`regia_phys_core::arena::EntityId`] order,
//!    each hull samples ground attitude and floor height through [`HoverFloor`]. A slot with a
//!    [`HoverSlotDrive`] then applies jump and hop. The hull steps [`step_with`], integrates XZ +
//!    altitude via [`integrate`], builds its deterministic 3D orientation
//!    ([`hover_state_rotation`]), and passes `(start, proposed_pos, rot, velocity)` to
//!    `step_contacts` against other controllers and `Obstacle` solver bodies using the real
//!    per-part convex hulls. Any contact-resolved pose or velocity delta is written back to the
//!    [`HoverBody`] (untouched hulls keep every bit identical to standalone [`HoverFleet::step_all`]).
//!    An empty slot slice never enters the jump or hop branches and passes the shared limits and
//!    climb by reference, so [`HoverSeam::step_all`] stays on the same float path.
//! 4. **Stand-ins + Solver:** each controller's stand-in (`Shape::Hull` / `Shape::Compound`) moves
//!    to the resolved 3D pose; `World::step` resolves `Push` contacts and Obstacle reactions.
//! 5. **Push events:** solver impulses become [`regia_phys_core::seam::SeamEvent`]s and queue the
//!    next tick's reactions.

use core::fmt;
use std::sync::Arc;

use regia_phys_core::arena::EntityId;
use regia_phys_core::body::{BodyDef, BodyType, ShapeDef};
use regia_phys_core::collide::step::{ContactStatics, NoStatics};
use regia_phys_core::det_math::{Mode, PinnedLibm};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::{Quaternion, Vec3};
use regia_phys_core::query::floor::{FloorQuery, GroundRule};
use regia_phys_core::seam::{
    Controller, ControllerDef, ControllerDriver, ControllerProposal, DefaultSeamHooks, EventKind, Seam,
    SeamError, SeamEvent, SeamHooks, SeamParams, SeamStepStats, StandIn, collider_to_shape_with_model,
    hull_collider_shape,
};
use regia_phys_core::state::{DetReader, DetState, DetStateError, DetWriter};
use regia_phys_core::types::ColliderShape;
use regia_phys_core::world::{BodyId, WorldDef};

use crate::float::canonical;
use crate::hover::integrator::{hash_hull, load_hull, save_hull};
use crate::hover::{
    ClimbTuning, HoverLimits, HoverState, WorldPhysics, apply_hull_hop_with, apply_jump, step_with,
};
use crate::math;

use super::{
    FleetHull, FleetInput, FleetReport, FloorSampler, HoverBody, HoverFleet, HullCollider, ground_attitude,
    integrate,
};

/// How a hover hull's [`HoverState`] angles map to a 3D [`Quaternion`] for the seam.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HoverRotationMode {
    /// Full deterministic 3D attitude: `Ry(yaw) * Rx(-cushion_pitch) * Rz(-roll)`.
    #[default]
    FullAttitude,
    /// Horizontal heading only: `Ry(yaw)`.
    YawOnly,
}

/// Deterministic 3D orientation of a hover hull from its [`HoverState`].
///
/// Exact operation order (using [`PinnedLibm`] through [`Quaternion::from_axis_angle`]):
/// - [`HoverRotationMode::YawOnly`]: `Quaternion::from_axis_angle(Vec3::Y, state.yaw, &PinnedLibm).normalize()`
/// - [`HoverRotationMode::FullAttitude`]:
///   1. `qy = from_axis_angle(Vec3::Y, state.yaw)`
///   2. `qx = from_axis_angle(Vec3::X, -state.cushion_pitch)`
///   3. `qz = from_axis_angle(Vec3::Z, -state.roll)`
///   4. `qy.mul_quat(qx).mul_quat(qz).normalize()`
///
/// Matches the hover coordinate convention (`+Z` forward at yaw 0, `+X` right, `+Y` up; positive
/// `cushion_pitch` tilts nose up; positive `roll` drops the right side down).
#[must_use]
pub fn hover_state_rotation(state: &HoverState, mode: HoverRotationMode) -> Quaternion {
    let qy = Quaternion::from_axis_angle(Vec3::Y, state.yaw, &PinnedLibm);
    match mode {
        HoverRotationMode::YawOnly => qy.normalize(),
        HoverRotationMode::FullAttitude => {
            let qx = Quaternion::from_axis_angle(Vec3::X, -state.cushion_pitch, &PinnedLibm);
            let qz = Quaternion::from_axis_angle(Vec3::Z, -state.roll, &PinnedLibm);
            qy.mul_quat(qx).mul_quat(qz).normalize()
        }
    }
}

/// Collision geometry for a hover hull type in [`HoverSeam`].
#[derive(Clone, Debug, PartialEq)]
pub enum HoverHullGeometry {
    /// Real per-part convex hulls ([`CollisionModel`]) used in both the solver stand-in
    /// (`Shape::Hull` or `Shape::Compound`) and the controller contact pipeline (`step_contacts`).
    Model {
        /// Per-part convex collision model in the hull's local frame (`+X` right, `+Y` up, `+Z` forward).
        model: Arc<CollisionModel>,
        /// Sphere-wall fallback radius for `ColliderShape::Hull::wall`.
        wall_radius: f32,
    },
    /// Oriented box in the hull's local frame.
    Box {
        /// Local box center `[x, y, z]`.
        centre: [f32; 3],
        /// Half extents `[half_width, half_height, half_length]`.
        half: [f32; 3],
    },
    /// Sphere around the hull origin.
    Sphere {
        /// Radius in metres.
        radius: f32,
    },
}

impl HoverHullGeometry {
    /// Real per-part convex hull geometry from `model`, using `model.radius` as `wall_radius`.
    #[must_use]
    pub fn from_model(model: CollisionModel) -> Self {
        let wall_radius = model.radius;
        Self::Model {
            model: Arc::new(model),
            wall_radius,
        }
    }

    /// Real per-part convex hull geometry from `model` with an explicit `wall_radius`.
    #[must_use]
    pub fn from_model_with_wall(model: CollisionModel, wall_radius: f32) -> Self {
        Self::Model {
            model: Arc::new(model),
            wall_radius,
        }
    }

    /// Build a multi-part [`CollisionModel`] deterministically from named point clouds.
    ///
    /// # Errors
    ///
    /// Returns [`HoverSeamError::BadHullShape`] when `parts` is empty, any part fails convex hull
    /// construction, or the resulting model cannot build solver hulls.
    pub fn from_parts(parts: &[(&str, &[[f32; 3]])], params: &HullParams) -> Result<Self, HoverSeamError> {
        if parts.is_empty() {
            return Err(HoverSeamError::BadHullShape(
                "hull must contain at least one convex part".into(),
            ));
        }
        let mut built = Vec::with_capacity(parts.len());
        for &(name, points) in parts {
            let part = ConvexPart::from_points(name, points, params)
                .ok_or_else(|| HoverSeamError::BadHullShape(format!("convex part `{name}` is degenerate")))?;
            built.push(part);
        }
        let model = CollisionModel::from_parts(built)
            .ok_or_else(|| HoverSeamError::BadHullShape("collision model has no parts".into()))?;
        let geom = Self::from_model(model);
        geom.validate()?;
        Ok(geom)
    }

    /// Build a multi-part [`CollisionModel`] from named local boxes `(name, center, half_extents)`.
    ///
    /// # Errors
    ///
    /// Returns [`HoverSeamError::BadHullShape`] if `parts` is empty or any box has non-finite or
    /// non-positive half extents.
    pub fn from_boxes(parts: &[(&str, [f32; 3], [f32; 3])]) -> Result<Self, HoverSeamError> {
        if parts.is_empty() {
            return Err(HoverSeamError::BadHullShape(
                "hull must contain at least one box part".into(),
            ));
        }
        let hp = HullParams::default();
        let mut built = Vec::with_capacity(parts.len());
        for &(name, center, half) in parts {
            if !(center.iter().all(|c| c.is_finite()) && half.iter().all(|h| h.is_finite() && *h > 0.0)) {
                return Err(HoverSeamError::BadHullShape(format!(
                    "box part `{name}` has non-finite or non-positive extents"
                )));
            }
            let mut pts = [[0.0f32; 3]; 8];
            let mut k = 0usize;
            for sx in [-1.0f32, 1.0] {
                for sy in [-1.0f32, 1.0] {
                    for sz in [-1.0f32, 1.0] {
                        pts[k] = [
                            center[0] + sx * half[0],
                            center[1] + sy * half[1],
                            center[2] + sz * half[2],
                        ];
                        k += 1;
                    }
                }
            }
            let part = ConvexPart::from_points(name, &pts, &hp).ok_or_else(|| {
                HoverSeamError::BadHullShape(format!("box part `{name}` failed convex hull build"))
            })?;
            built.push(part);
        }
        let model = CollisionModel::from_parts(built)
            .ok_or_else(|| HoverSeamError::BadHullShape("collision model has no parts".into()))?;
        let geom = Self::from_model(model);
        geom.validate()?;
        Ok(geom)
    }

    /// Box geometry matching a [`FleetHull`]'s XZ footprint (`half_width` along X, `half_length`
    /// along Z) and vertical `half_height_m` along Y.
    #[must_use]
    pub const fn from_fleet_hull(hull: &FleetHull, half_height_m: f32) -> Self {
        Self::Box {
            centre: [0.0, 0.0, 0.0],
            half: [hull.half_width, half_height_m, hull.half_length],
        }
    }

    /// Pipeline [`ColliderShape`] corresponding to this geometry.
    #[must_use]
    pub fn collider_shape(&self) -> ColliderShape {
        match self {
            Self::Model { model, wall_radius } => hull_collider_shape(model, *wall_radius),
            Self::Box { centre, half } => ColliderShape::Box {
                centre: *centre,
                half: *half,
            },
            Self::Sphere { radius } => ColliderShape::Sphere { radius: *radius },
        }
    }

    /// Attached per-part [`CollisionModel`], when this geometry is [`Self::Model`].
    #[must_use]
    pub fn collision_model(&self) -> Option<Arc<CollisionModel>> {
        match self {
            Self::Model { model, .. } => Some(Arc::clone(model)),
            Self::Box { .. } | Self::Sphere { .. } => None,
        }
    }

    /// Validate that this geometry maps cleanly to a solver shape and canonical snapshot encoding.
    pub fn validate(&self) -> Result<(), HoverSeamError> {
        if let Self::Model { wall_radius, .. } = self
            && !(wall_radius.is_finite() && *wall_radius >= 0.0)
        {
            return Err(HoverSeamError::BadHullShape(format!(
                "wall_radius {wall_radius} must be finite and non-negative"
            )));
        }
        let shape = self.collider_shape();
        let model = self.collision_model();
        collider_to_shape_with_model(shape, model.as_deref()).map_err(HoverSeamError::Seam)?;
        Ok(())
    }
}

/// Per-hull-type physics setup for [`HoverSeam`]: geometry, mass and stand-in mode.
#[derive(Clone, Debug, PartialEq)]
pub struct HoverHullShape {
    /// Collision geometry (real per-part [`CollisionModel`], box or sphere).
    pub geometry: HoverHullGeometry,
    /// Mass in kg (finite and positive).
    pub mass_kg: f32,
    /// Stand-in coupling mode (`StandIn::Kinematic` or `StandIn::Driven`).
    pub stand_in: StandIn,
}

impl HoverHullShape {
    /// Multi-part convex hull shape with a kinematic stand-in.
    #[must_use]
    pub fn from_model(model: CollisionModel, mass_kg: f32) -> Self {
        Self {
            geometry: HoverHullGeometry::from_model(model),
            mass_kg,
            stand_in: StandIn::Kinematic,
        }
    }

    /// Oriented box shape derived from a [`FleetHull`] and [`HullCollider`] with a kinematic
    /// stand-in.
    #[must_use]
    pub const fn from_fleet_hull(hull: &FleetHull, collider: &HullCollider) -> Self {
        Self {
            geometry: HoverHullGeometry::from_fleet_hull(hull, collider.half_height_m),
            mass_kg: collider.mass_kg,
            stand_in: StandIn::Kinematic,
        }
    }

    /// Replace the stand-in mode (`Kinematic` or `Driven`).
    #[must_use]
    pub const fn with_stand_in(mut self, stand_in: StandIn) -> Self {
        self.stand_in = stand_in;
        self
    }

    /// Validate mass, stand-in parameters and hull geometry.
    pub fn validate(&self) -> Result<(), HoverSeamError> {
        if !(self.mass_kg.is_finite() && self.mass_kg > 0.0) {
            return Err(HoverSeamError::BadMass(self.mass_kg));
        }
        if let StandIn::Driven {
            hertz,
            damping_ratio,
            max_force,
        } = self.stand_in
            && !(hertz.is_finite()
                && hertz >= 0.0
                && damping_ratio.is_finite()
                && damping_ratio >= 0.0
                && max_force.is_finite()
                && max_force >= 0.0)
        {
            return Err(HoverSeamError::BadHullShape(
                "driven stand-in parameters must be finite and non-negative".into(),
            ));
        }
        self.geometry.validate()
    }
}

/// 3D floor lookup for [`HoverSeam`], unifying 2D [`FloorSampler`]s and multi-level
/// [`FloorQuery`]s (such as `LayeredGround` over bridges and tunnels).
pub trait HoverFloor {
    /// Floor elevation (metres) under world position `pos = [x, y, z]`. Non-finite answers trigger
    /// the hover step's previous-floor fallback.
    fn floor_at(&self, pos: [f32; 3]) -> f32;

    /// Ground pitch and roll (radians) under a hull at `pos` facing `yaw`.
    ///
    /// Default implementation performs the exact four-sample central difference of
    /// [`ground_attitude`] at `pos[1]`.
    fn ground_attitude_at(&self, pos: [f32; 3], yaw: f32, half_length: f32, half_width: f32) -> (f32, f32) {
        let (x, y, z) = (pos[0], pos[1], pos[2]);
        let (s, c) = (math::sin(yaw), math::cos(yaw));
        let mut center: Option<f32> = None;
        let mut read = |sx: f32, sz: f32| -> f32 {
            let v = self.floor_at([sx, y, sz]);
            if v.is_finite() {
                return v;
            }
            *center.get_or_insert_with(|| {
                let mid = self.floor_at([x, y, z]);
                if mid.is_finite() { mid } else { 0.0 }
            })
        };
        let pitch = if half_length.is_finite() && half_length > 0.0 {
            let (dx, dz) = (s * half_length, c * half_length);
            let nose = read(x + dx, z + dz);
            let tail = read(x - dx, z - dz);
            math::atan2(canonical(nose - tail), half_length + half_length)
        } else {
            0.0
        };
        let roll = if half_width.is_finite() && half_width > 0.0 {
            let (dx, dz) = (c * half_width, -s * half_width);
            let right = read(x + dx, z + dz);
            let left = read(x - dx, z - dz);
            math::atan2(canonical(right - left), half_width + half_width)
        } else {
            0.0
        };
        (canonical(pitch), canonical(roll))
    }
}

/// Adapts any 2D [`FloorSampler`] into a [`HoverFloor`] without changing any bits.
#[derive(Clone, Copy, Debug)]
pub struct SamplerFloor<'a, S: FloorSampler + ?Sized>(pub &'a S);

impl<S: FloorSampler + ?Sized> HoverFloor for SamplerFloor<'_, S> {
    fn floor_at(&self, pos: [f32; 3]) -> f32 {
        self.0.floor(pos[0], pos[2])
    }

    fn ground_attitude_at(&self, pos: [f32; 3], yaw: f32, half_length: f32, half_width: f32) -> (f32, f32) {
        ground_attitude(self.0, pos, yaw, half_length, half_width)
    }
}

/// Adapts any multi-level [`FloorQuery`] (such as `LayeredGround`) into a [`HoverFloor`] using
/// `rule`. Missing floors return `f32::NAN` so [`step_with`] applies its previous-floor fallback.
#[derive(Clone, Copy, Debug)]
pub struct QueryFloor<'a, Q: FloorQuery + ?Sized> {
    /// Underlying floor query.
    pub query: &'a Q,
    /// Floor lookup rule (`Layered` or `RawGrid`).
    pub rule: GroundRule,
}

impl<'a, Q: FloorQuery + ?Sized> QueryFloor<'a, Q> {
    /// Wrap `query` with [`GroundRule::Layered`].
    #[must_use]
    pub const fn layered(query: &'a Q) -> Self {
        Self {
            query,
            rule: GroundRule::Layered,
        }
    }

    /// Wrap `query` with an explicit [`GroundRule`].
    #[must_use]
    pub const fn with_rule(query: &'a Q, rule: GroundRule) -> Self {
        Self { query, rule }
    }
}

impl<Q: FloorQuery + ?Sized> HoverFloor for QueryFloor<'_, Q> {
    fn floor_at(&self, pos: [f32; 3]) -> f32 {
        self.query
            .floor_with_rule([pos[0], pos[2]], pos[1], self.rule)
            .map_or(f32::NAN, |sample| sample.y)
    }
}

/// Errors returned by [`HoverSeam`] construction and registration.
#[derive(Clone, Debug, PartialEq)]
pub enum HoverSeamError {
    /// Hull mass is not finite and positive (`bad_mass`).
    BadMass(f32),
    /// Hull geometry or stand-in configuration is invalid (`bad_hull_shape`).
    BadHullShape(String),
    /// Hull type index is out of range (`bad_hull_type`).
    BadHullType(u32),
    /// Underlying [`Seam`] error (`seam_error`).
    Seam(SeamError),
}

impl HoverSeamError {
    /// Stable lowercase ASCII error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::BadMass(_) => "bad_mass",
            Self::BadHullShape(_) => "bad_hull_shape",
            Self::BadHullType(_) => "bad_hull_type",
            Self::Seam(_) => "seam_error",
        }
    }
}

impl fmt::Display for HoverSeamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMass(m) => write!(f, "bad_mass: hull mass {m} is not finite and positive"),
            Self::BadHullShape(msg) => write!(f, "bad_hull_shape: {msg}"),
            Self::BadHullType(t) => write!(f, "bad_hull_type: hull type {t} does not exist"),
            Self::Seam(e) => write!(f, "seam_error: {e}"),
        }
    }
}

impl std::error::Error for HoverSeamError {}

/// Per-slot limits, climb, jump and hop for one [`HoverSeam`] tick.
///
/// Indexed by fleet slot. A slot with no entry uses the shared [`HoverLimits`] and [`ClimbTuning`]
/// of the step and does not jump or hop. An empty slice is the same float path as
/// [`HoverSeam::step_all`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HoverSlotDrive {
    /// Limits passed to [`step_with`] and [`apply_hull_hop_with`] for this slot.
    pub limits: HoverLimits,
    /// Climb rules passed to [`step_with`] for this slot.
    pub climb: ClimbTuning,
    /// Fire [`apply_jump`] when the hull is not airborne. A no-op while airborne.
    pub jump: bool,
    /// Launch speed for [`apply_hull_hop_with`], metres per second. Zero skips the hop.
    pub hop_speed: f32,
}

/// Inputs and shared rules for one [`HoverSeam::step_driven`] tick.
#[derive(Clone, Copy, Debug)]
pub struct HoverDrivePlan<'a> {
    /// Per-slot axes. A slot with no entry, or more than one, reads neutral axes.
    pub inputs: &'a [FleetInput],
    /// Gravity, air and vacuum the hover step reads.
    pub world: &'a WorldPhysics,
    /// Limits used by every slot that has no [`HoverSlotDrive`].
    pub limits: &'a HoverLimits,
    /// Climb rules used by every slot that has no [`HoverSlotDrive`].
    pub climb: &'a ClimbTuning,
    /// Optional per-slot jump, hop, limits and climb. Empty keeps the shared path.
    pub slots: &'a [HoverSlotDrive],
    /// Fixed step, seconds. A value that is not finite and above 0 skips the tick.
    pub dt: f32,
}

/// Which pipeline produced a [`HoverContactEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HoverContactKind {
    /// A hover hull met a static, kinematic or heavy solver body in the controller pipeline.
    Obstacle,
    /// A stand-in pushed a lighter dynamic body. The velocity reaction is queued for the next tick.
    Push,
    /// Two hover hulls met in the controller pipeline.
    Controller,
}

/// One contact of a tick, with seam entity indexes instead of solver ids.
///
/// Hull slots pushed with [`HoverSeam::push_hull_at`] use the index passed there. A static box from
/// [`HoverSeam::add_static_box`] uses that call's index. Events stay ordered by `(kind, a, b)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HoverContactEvent {
    /// Which pipeline and pair kind produced the event.
    pub kind: HoverContactKind,
    /// Seam entity index of the lower id of the pair.
    pub a: u32,
    /// Seam entity index of the higher id of the pair.
    pub b: u32,
    /// Impulse along the contact normal, kg·m/s.
    pub normal_impulse: f32,
    /// Closing speed (m/s) when the pair first touched in its current run of touching ticks.
    pub closing_speed: f32,
    /// A world point of the contact, metres.
    pub point: [f32; 3],
    /// Contact normal from `a` toward `b`.
    pub normal: [f32; 3],
}

/// `(kind, a, b)` sort key. Obstacle, then push, then a controller pair.
fn kind_order(kind: HoverContactKind) -> u8 {
    match kind {
        HoverContactKind::Obstacle => 0,
        HoverContactKind::Push => 1,
        HoverContactKind::Controller => 2,
    }
}

impl HoverContactEvent {
    fn from_seam(event: &SeamEvent) -> Self {
        let kind = match event.kind {
            EventKind::Obstacle => HoverContactKind::Obstacle,
            EventKind::Push => HoverContactKind::Push,
            EventKind::ControllerPair => HoverContactKind::Controller,
        };
        Self {
            kind,
            a: event.a.index,
            b: event.b.index,
            normal_impulse: event.normal_impulse,
            closing_speed: event.closing_speed,
            point: [event.point.x, event.point.y, event.point.z],
            normal: [event.normal.x, event.normal.y, event.normal.z],
        }
    }
}

/// Per-tick summary of [`HoverSeam::step_all`] and its siblings.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HoverSeamReport {
    /// Hover fleet step counters (`stepped`, `recovered`, `unknown_slots`, `duplicate_slots`, `skipped`).
    pub fleet: FleetReport,
    /// Seam contact and solver counters.
    pub seam: SeamStepStats,
    /// Number of hover hulls whose pose or velocity was modified by controller-pipeline contacts
    /// this tick.
    pub contacts_applied: usize,
    /// Hops that fired this tick.
    pub hops: u32,
    /// Jumps that fired this tick (a request while the hull was still on the ground).
    pub jumps: u32,
}

/// Hover fleet coupled to a [`Seam`] so every hover hull runs as a seam controller with real
/// per-part convex hulls (ADR-15574).
pub struct HoverSeam {
    fleet: HoverFleet,
    hull_shapes: Vec<HoverHullShape>,
    seam: Seam,
    /// Entity id assigned to each dense fleet slot (`0..fleet.len()`).
    slot_entities: Vec<EntityId>,
    /// Next auto-allocated entity index (generation 1) for [`Self::push_hull`].
    next_entity_index: u32,
    mode: Mode,
    rotation_mode: HoverRotationMode,
    /// Per-slot input scratch so stepping allocates nothing for the fleet gather.
    axes: Vec<[f32; 3]>,
    hits: Vec<u8>,
}

impl fmt::Debug for HoverSeam {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HoverSeam")
            .field("hulls", &self.fleet.len())
            .field("hull_types", &self.hull_shapes.len())
            .field("mode", &self.mode)
            .field("rotation_mode", &self.rotation_mode)
            .field("seam", &self.seam)
            .finish_non_exhaustive()
    }
}

impl HoverSeam {
    /// Construct an empty [`HoverSeam`] with the given hull types, solver `world_def` and
    /// `seam_params`.
    ///
    /// If `hulls` is empty, registers one default hull type (`FleetHull` 2 m x 1 m with
    /// `HullCollider::DEFAULT`). Every provided [`HoverHullShape`] is validated up front.
    pub fn new(
        hulls: Vec<(FleetHull, HoverHullShape)>,
        world_def: WorldDef,
        seam_params: SeamParams,
    ) -> Result<Self, HoverSeamError> {
        let mut fleet_hulls = Vec::with_capacity(hulls.len().max(1));
        let mut shapes = Vec::with_capacity(hulls.len().max(1));
        if hulls.is_empty() {
            let default_hull = FleetHull::new(crate::hover::HoverParams::DEFAULT_HULL, 2.0, 1.0);
            let default_shape = HoverHullShape::from_fleet_hull(&default_hull, &HullCollider::DEFAULT);
            fleet_hulls.push(default_hull);
            shapes.push(default_shape);
        } else {
            for (fh, hs) in hulls {
                hs.validate()?;
                fleet_hulls.push(fh);
                shapes.push(hs);
            }
        }
        let mode = world_def.mode;
        let seam = Seam::new(world_def, seam_params);
        Ok(Self {
            fleet: HoverFleet::new(fleet_hulls),
            hull_shapes: shapes,
            seam,
            slot_entities: Vec::new(),
            next_entity_index: 1,
            mode,
            rotation_mode: HoverRotationMode::FullAttitude,
            axes: Vec::new(),
            hits: Vec::new(),
        })
    }

    /// A seam in [`Mode::Strict`] with zero gravity and sleep disabled, using [`SeamParams::default`].
    ///
    /// The same world the hover seam tests step. Hulls with no contact stay on the hover float path.
    pub fn strict(hulls: Vec<(FleetHull, HoverHullShape)>) -> Result<Self, HoverSeamError> {
        Self::with_mode(false, hulls)
    }

    /// [`Self::strict`] when `fast` is false, otherwise the same world in [`Mode::Fast`].
    ///
    /// `Mode` is excluded from [`Self::state_hash_bits`], so a Strict seam and a Fast seam of the
    /// same scene hash the same bits when the step agrees.
    pub fn with_mode(fast: bool, hulls: Vec<(FleetHull, HoverHullShape)>) -> Result<Self, HoverSeamError> {
        let mode = if fast { Mode::Fast } else { Mode::Strict };
        let world_def = WorldDef {
            mode,
            gravity: Vec3::ZERO,
            enable_sleep: false,
            ..WorldDef::default()
        };
        Self::new(hulls, world_def, SeamParams::default())
    }

    /// Select how hover attitude maps to the 3D seam rotation (`FullAttitude` or `YawOnly`).
    #[must_use]
    pub const fn with_rotation_mode(mut self, rotation_mode: HoverRotationMode) -> Self {
        self.rotation_mode = rotation_mode;
        self
    }

    /// Execution mode (`Strict` or `Fast`, matching the inner solver world).
    #[must_use]
    pub const fn mode(&self) -> Mode {
        self.mode
    }

    /// Rotation projection mode used when syncing hover state into the seam.
    #[must_use]
    pub const fn rotation_mode(&self) -> HoverRotationMode {
        self.rotation_mode
    }

    /// Underlying [`HoverFleet`].
    #[must_use]
    pub fn fleet(&self) -> &HoverFleet {
        &self.fleet
    }

    /// Mutable access to the underlying [`HoverFleet`] (call [`Self::sync_hull_to_seam`] after
    /// external position or velocity edits such as a respawn or hop).
    pub fn fleet_mut(&mut self) -> &mut HoverFleet {
        &mut self.fleet
    }

    /// Underlying [`Seam`].
    #[must_use]
    pub fn seam(&self) -> &Seam {
        &self.seam
    }

    /// Mutable access to the underlying [`Seam`] (for solver bodies, joints, extra controllers or
    /// parameter edits).
    pub fn seam_mut(&mut self) -> &mut Seam {
        &mut self.seam
    }

    /// Last tick's seam events, ordered by `(kind, a, b)`.
    #[must_use]
    pub fn events(&self) -> &[SeamEvent] {
        self.seam.events()
    }

    /// Hull shapes registered for each hull type index.
    #[must_use]
    pub fn hull_shapes(&self) -> &[HoverHullShape] {
        &self.hull_shapes
    }

    /// Seam [`EntityId`] assigned to fleet `slot`.
    #[must_use]
    pub fn entity_of(&self, slot: u32) -> Option<EntityId> {
        self.slot_entities.get(slot as usize).copied()
    }

    /// Fleet slot corresponding to seam `entity`.
    #[must_use]
    pub fn slot_of(&self, entity: EntityId) -> Option<u32> {
        self.slot_entities
            .iter()
            .position(|&e| e == entity)
            .map(|i| i as u32)
    }

    /// Add a hover hull of type `hull_type`, allocating its next deterministic [`EntityId`], and
    /// register it as a seam controller with its real per-part hull shape. Once index `u32::MAX` is
    /// taken there is no next id and the push is refused with the seam's error for it.
    pub fn push_hull(&mut self, body: HoverBody, hull_type: u32) -> Result<(u32, EntityId), HoverSeamError> {
        while self
            .seam
            .controller(EntityId {
                index: self.next_entity_index,
                generation: 1,
            })
            .is_some()
            || self
                .seam
                .body_of(EntityId {
                    index: self.next_entity_index,
                    generation: 1,
                })
                .is_some()
        {
            // At the last index the seam below refuses the entity it already holds.
            let Some(next) = self.next_entity_index.checked_add(1) else {
                break;
            };
            self.next_entity_index = next;
        }
        let entity = EntityId {
            index: self.next_entity_index,
            generation: 1,
        };
        let slot = self.push_hull_with_entity(entity, body, hull_type)?;
        self.next_entity_index = self.next_entity_index.saturating_add(1);
        Ok((slot, entity))
    }

    /// Add a hover hull of type `hull_type` under an explicit [`EntityId`] (for hosts that assign
    /// their own entity ids, such as ECS plugins).
    pub fn push_hull_with_entity(
        &mut self,
        entity: EntityId,
        body: HoverBody,
        hull_type: u32,
    ) -> Result<u32, HoverSeamError> {
        let Some(hs) = self.hull_shapes.get(hull_type as usize) else {
            return Err(HoverSeamError::BadHullType(hull_type));
        };
        let def = ControllerDef {
            entity,
            position: Vec3::new(body.pos[0], body.pos[1], body.pos[2]),
            rotation: hover_state_rotation(&body.state, self.rotation_mode),
            velocity: Vec3::new(
                body.state.velocity[0],
                body.state.vertical_vel,
                body.state.velocity[2],
            ),
            shape: hs.geometry.collider_shape(),
            mass: hs.mass_kg,
            stand_in: hs.stand_in,
        };
        let model = hs.geometry.collision_model();
        self.seam
            .add_controller_with_hull(&def, model)
            .map_err(HoverSeamError::Seam)?;
        let slot = self.fleet.push(body, hull_type);
        self.slot_entities.push(entity);
        self.axes.push([0.0; 3]);
        self.hits.push(0);
        Ok(slot)
    }

    /// Create a solver body in the seam (with an optional per-part [`CollisionModel`]).
    pub fn create_body(
        &mut self,
        entity: EntityId,
        def: &BodyDef,
        shape: ColliderShape,
        hull: Option<Arc<CollisionModel>>,
    ) -> Result<BodyId, HoverSeamError> {
        self.seam
            .create_body_with_hull(entity, def, shape, hull)
            .map_err(HoverSeamError::Seam)
    }

    /// Remove a solver body from the seam.
    pub fn remove_body(&mut self, entity: EntityId) -> bool {
        self.seam.remove_body(entity)
    }

    /// Sync fleet `slot`'s pose and velocity to its seam controller (use after direct writes to
    /// [`Self::fleet_mut`] such as a respawn, hop or teleport).
    pub fn sync_hull_to_seam(&mut self, slot: u32) -> bool {
        let (Some(&entity), Some(body)) = (self.slot_entities.get(slot as usize), self.fleet.get(slot))
        else {
            return false;
        };
        let pos = Vec3::new(body.pos[0], body.pos[1], body.pos[2]);
        let rot = hover_state_rotation(&body.state, self.rotation_mode);
        let vel = Vec3::new(
            body.state.velocity[0],
            body.state.vertical_vel,
            body.state.velocity[2],
        );
        self.seam.set_controller_pose(entity, pos, rot) && self.seam.set_controller_velocity(entity, vel)
    }

    /// Replace the attached [`CollisionModel`] on fleet `slot`'s seam controller.
    pub fn set_hull_model(
        &mut self,
        slot: u32,
        hull: Option<Arc<CollisionModel>>,
    ) -> Result<(), HoverSeamError> {
        let Some(&entity) = self.slot_entities.get(slot as usize) else {
            return Err(HoverSeamError::BadHullType(slot));
        };
        self.seam
            .set_controller_hull(entity, hull)
            .map_err(HoverSeamError::Seam)
    }

    /// Add a hover hull of type `hull_type` at seam entity index `index` (generation 1).
    ///
    /// Hosts that order hulls themselves (an ECS plugin stepping in sim-id order) use this so the
    /// seam's ascending entity order matches that order. `index` must not already name a controller
    /// or a solver body.
    pub fn push_hull_at(
        &mut self,
        index: u32,
        body: HoverBody,
        hull_type: u32,
    ) -> Result<u32, HoverSeamError> {
        self.push_hull_with_entity(EntityId { index, generation: 1 }, body, hull_type)
    }

    /// Add an axis-aligned static box. The collider is centered on the body origin; `centre` is the
    /// world position of that origin and `half` is `[half_x, half_y, half_z]` in metres.
    ///
    /// `index` is the seam entity index (generation 1). A centre that is not finite, or a half
    /// extent that is not finite and positive, is [`HoverSeamError::BadHullShape`]. Sleep is off so
    /// the box stays an obstacle every tick.
    pub fn add_static_box(
        &mut self,
        index: u32,
        centre: [f32; 3],
        half: [f32; 3],
    ) -> Result<(), HoverSeamError> {
        if !centre.iter().all(|v| v.is_finite()) || !half.iter().all(|v| v.is_finite() && *v > 0.0) {
            return Err(HoverSeamError::BadHullShape(
                "static box centre must be finite and half extents must be finite and positive".into(),
            ));
        }
        let shape = ColliderShape::Box {
            centre: [0.0; 3],
            half,
        };
        let mut def = BodyDef::new(
            BodyType::Static,
            Vec3::new(centre[0], centre[1], centre[2]),
            ShapeDef::new(Shape::cuboid(half[0], half[1], half[2])),
        );
        def.enable_sleep = false;
        self.create_body(EntityId { index, generation: 1 }, &def, shape, None)
            .map(|_| ())
    }

    /// Last tick's contacts as [`HoverContactEvent`]s, in `(kind, a, b)` order.
    ///
    /// [`Self::events`] omits a touch whose impulse length is not above the seam threshold. A
    /// positional separation (two hulls pushed apart, or a hull held against a static box, with a
    /// normal impulse of 0) is still listed here, from
    /// [`regia_phys_core::seam::Seam::pipeline_records`].
    #[must_use]
    pub fn contact_events(&self) -> Vec<HoverContactEvent> {
        let mut out: Vec<HoverContactEvent> =
            self.events().iter().map(HoverContactEvent::from_seam).collect();
        for record in self.seam.pipeline_records() {
            if self
                .events()
                .iter()
                .any(|event| event.a == record.a && event.b == record.b)
            {
                continue;
            }
            let a_controller = self.seam.controller(record.a).is_some();
            let b_controller = self.seam.controller(record.b).is_some();
            let kind = match (a_controller, b_controller) {
                (true, true) => HoverContactKind::Controller,
                (true, false) | (false, true) => HoverContactKind::Obstacle,
                (false, false) => continue,
            };
            out.push(HoverContactEvent {
                kind,
                a: record.a.index,
                b: record.b.index,
                normal_impulse: record.normal_impulse,
                closing_speed: record.closing_speed,
                point: [record.point.x, record.point.y, record.point.z],
                normal: [record.normal.x, record.normal.y, record.normal.z],
            });
        }
        out.sort_by(|left, right| {
            (kind_order(left.kind), left.a, left.b).cmp(&(kind_order(right.kind), right.a, right.b))
        });
        out
    }

    /// [`StateHash::state_hash`] of this seam. Local execution [`Mode`] is not part of the hash.
    #[must_use]
    pub fn state_hash_bits(&self) -> u64 {
        StateHash::state_hash(self)
    }

    /// One hover tick on a 2D [`FloorSampler`] with per-slot jump, hop, limits and climb.
    ///
    /// `plan.slots` is indexed by fleet slot. A missing entry uses `plan.limits` and `plan.climb`
    /// and does not jump or hop. An empty slice is the same float path as [`Self::step_all`].
    /// Static boxes already added with [`Self::add_static_box`] are obstacles in this tick. The
    /// call does not take a separate static heightfield: those boxes live on the seam.
    pub fn step_driven<S: FloorSampler + ?Sized>(
        &mut self,
        sampler: &S,
        plan: &HoverDrivePlan<'_>,
    ) -> HoverSeamReport {
        let floor = SamplerFloor(sampler);
        self.step_on_floor_slots(
            plan.inputs,
            &floor,
            &NoStatics,
            &mut DefaultSeamHooks,
            plan.world,
            plan.limits,
            plan.climb,
            plan.dt,
            plan.slots,
        )
    }

    /// Step all hover hulls and the solver world by `dt` on a 2D [`FloorSampler`] with
    /// [`DefaultSeamHooks`].
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors HoverFleet::step_all plus the seam's static world; ADR-15574"
    )]
    pub fn step_all<S, St>(
        &mut self,
        inputs: &[FleetInput],
        sampler: &S,
        statics: &St,
        world: &WorldPhysics,
        limits: &HoverLimits,
        climb: &ClimbTuning,
        dt: f32,
    ) -> HoverSeamReport
    where
        S: FloorSampler + ?Sized,
        St: ContactStatics + ?Sized,
    {
        self.step_all_with_hooks(
            inputs,
            sampler,
            statics,
            &mut DefaultSeamHooks,
            world,
            limits,
            climb,
            dt,
        )
    }

    /// Step all hover hulls and the solver world by `dt` on a 2D [`FloorSampler`] with custom
    /// [`SeamHooks`].
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors HoverFleet::step_all plus the seam's statics and hooks; ADR-15574"
    )]
    pub fn step_all_with_hooks<S, St, H>(
        &mut self,
        inputs: &[FleetInput],
        sampler: &S,
        statics: &St,
        hooks: &mut H,
        world: &WorldPhysics,
        limits: &HoverLimits,
        climb: &ClimbTuning,
        dt: f32,
    ) -> HoverSeamReport
    where
        S: FloorSampler + ?Sized,
        St: ContactStatics + ?Sized,
        H: SeamHooks + ?Sized,
    {
        let floor = SamplerFloor(sampler);
        self.step_all_on_floor(inputs, &floor, statics, hooks, world, limits, climb, dt)
    }

    /// Step all hover hulls and the solver world by `dt` on a multi-level [`FloorQuery`] (such as
    /// `LayeredGround`) with `ground_rule` and custom [`SeamHooks`].
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors HoverFleet::step_all plus floor query, ground rule, statics and hooks; ADR-15574"
    )]
    pub fn step_all_on_floor_query<Q, St, H>(
        &mut self,
        inputs: &[FleetInput],
        query: &Q,
        ground_rule: GroundRule,
        statics: &St,
        hooks: &mut H,
        world: &WorldPhysics,
        limits: &HoverLimits,
        climb: &ClimbTuning,
        dt: f32,
    ) -> HoverSeamReport
    where
        Q: FloorQuery + ?Sized,
        St: ContactStatics + ?Sized,
        H: SeamHooks + ?Sized,
    {
        let floor = QueryFloor::with_rule(query, ground_rule);
        self.step_all_on_floor(inputs, &floor, statics, hooks, world, limits, climb, dt)
    }

    /// Step all hover hulls and the solver world by `dt` on any [`HoverFloor`] with custom
    /// [`SeamHooks`].
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors HoverFleet::step_all plus floor, statics and hooks; ADR-15574"
    )]
    pub fn step_all_on_floor<F, St, H>(
        &mut self,
        inputs: &[FleetInput],
        floor: &F,
        statics: &St,
        hooks: &mut H,
        world: &WorldPhysics,
        limits: &HoverLimits,
        climb: &ClimbTuning,
        dt: f32,
    ) -> HoverSeamReport
    where
        F: HoverFloor + ?Sized,
        St: ContactStatics + ?Sized,
        H: SeamHooks + ?Sized,
    {
        // Empty slot slice: jump and hop stay off, and `step_with` receives these references.
        self.step_on_floor_slots(inputs, floor, statics, hooks, world, limits, climb, dt, &[])
    }

    /// [`Self::step_all_on_floor`] plus an optional per-slot drive.
    ///
    /// `slots` is indexed by fleet slot. Empty means the shared `limits` and `climb` references
    /// are passed straight into [`step_with`].
    #[allow(
        clippy::too_many_arguments,
        reason = "private path under step_all_on_floor; the extra slice is the per-slot drive, ADR-15613"
    )]
    fn step_on_floor_slots<F, St, H>(
        &mut self,
        inputs: &[FleetInput],
        floor: &F,
        statics: &St,
        hooks: &mut H,
        world: &WorldPhysics,
        limits: &HoverLimits,
        climb: &ClimbTuning,
        dt: f32,
        slots: &[HoverSlotDrive],
    ) -> HoverSeamReport
    where
        F: HoverFloor + ?Sized,
        St: ContactStatics + ?Sized,
        H: SeamHooks + ?Sized,
    {
        let _span = tracing::trace_span!("detsim_hover_seam_step", hulls = self.fleet.len()).entered();
        let _fp = self.mode.enter_step();
        let mut report = HoverSeamReport::default();
        if !(dt.is_finite() && dt > 0.0) {
            report.fleet.skipped = true;
            return report;
        }
        // Gather inputs by slot: order-independent, identical to HoverFleet::step_all.
        self.hits.fill(0);
        for entry in inputs {
            let Some(hits) = self.hits.get_mut(entry.slot as usize) else {
                report.fleet.unknown_slots += 1;
                continue;
            };
            *hits = hits.saturating_add(1);
            if *hits == 1 {
                self.axes[entry.slot as usize] = entry.axes;
            } else if *hits == 2 {
                report.fleet.duplicate_slots += 1;
            }
        }

        let mut driver = HoverFleetDriver {
            fleet: &mut self.fleet,
            slot_entities: &self.slot_entities,
            axes: &self.axes,
            hits: &self.hits,
            floor,
            world,
            limits,
            climb,
            slots,
            rotation_mode: self.rotation_mode,
            fleet_report: &mut report.fleet,
            contacts_applied: &mut report.contacts_applied,
            hops: &mut report.hops,
            jumps: &mut report.jumps,
            proposed: Vec::with_capacity(self.slot_entities.len()),
        };
        report.seam = self.seam.step_with_driver(dt, statics, hooks, &mut driver);
        report
    }
}

struct HoverFleetDriver<'a, F: HoverFloor + ?Sized> {
    fleet: &'a mut HoverFleet,
    slot_entities: &'a [EntityId],
    axes: &'a [[f32; 3]],
    hits: &'a [u8],
    floor: &'a F,
    world: &'a WorldPhysics,
    limits: &'a HoverLimits,
    climb: &'a ClimbTuning,
    slots: &'a [HoverSlotDrive],
    rotation_mode: HoverRotationMode,
    fleet_report: &'a mut FleetReport,
    contacts_applied: &'a mut usize,
    hops: &'a mut u32,
    jumps: &'a mut u32,
    proposed: Vec<(usize, Vec3, Vec3)>,
}

impl<F: HoverFloor + ?Sized> ControllerDriver for HoverFleetDriver<'_, F> {
    fn drive_controller(
        &mut self,
        controller: &Controller,
        reaction_dv: Vec3,
        dt: f32,
    ) -> Option<ControllerProposal> {
        let entity = controller.entity();
        let slot = self.slot_entities.iter().position(|&e| e == entity)?;
        // Copy the slot before the fleet borrow. `None` keeps the shared references below.
        let drive = self.slots.get(slot).copied();
        let hull_idx = self.fleet.hull_of(slot as u32)? as usize;
        let hull = self.fleet.hulls()[hull_idx];
        let body = self.fleet.get_mut(slot as u32)?;
        if reaction_dv != Vec3::ZERO {
            body.state.velocity[0] += reaction_dv.x;
            body.state.velocity[1] += reaction_dv.y;
            body.state.velocity[2] += reaction_dv.z;
            body.state.vertical_vel += reaction_dv.y;
        }
        let axes = if self.hits[slot] == 1 {
            self.axes[slot]
        } else {
            [0.0; 3]
        };
        let (pitch, roll) =
            self.floor
                .ground_attitude_at(body.pos, body.state.yaw, hull.half_length, hull.half_width);
        body.state.ground_pitch = pitch;
        body.state.ground_roll = roll;
        let floor_y = self.floor.floor_at(body.pos);
        // A present slot applies jump and hop after the ground pass and before `step_with`,
        // matching `tick_hull`. An absent slot passes the shared references and adds no float ops.
        let step = if let Some(drive) = drive {
            if drive.jump && !body.state.airborne {
                apply_jump(&mut body.state, &hull.params);
                *self.jumps = self.jumps.saturating_add(1);
            }
            if drive.hop_speed > 0.0 && apply_hull_hop_with(&drive.limits, &mut body.state, drive.hop_speed) {
                *self.hops = self.hops.saturating_add(1);
            }
            step_with(
                &hull.params,
                &drive.limits,
                &drive.climb,
                self.world,
                &mut body.state,
                &axes,
                floor_y,
                dt,
            )
        } else {
            step_with(
                &hull.params,
                self.limits,
                self.climb,
                self.world,
                &mut body.state,
                &axes,
                floor_y,
                dt,
            )
        };
        self.fleet_report.stepped += 1;
        if step.recovered {
            self.fleet_report.recovered += 1;
        }
        let used = if floor_y.is_finite() {
            floor_y
        } else {
            body.state.prev_terrain.unwrap_or(0.0)
        };
        integrate(body, dt, used);
        let prop_pos = Vec3::new(body.pos[0], body.pos[1], body.pos[2]);
        let prop_vel = Vec3::new(
            body.state.velocity[0],
            body.state.vertical_vel,
            body.state.velocity[2],
        );
        let prop_rot = hover_state_rotation(&body.state, self.rotation_mode);
        self.proposed.push((slot, prop_pos, prop_vel));
        Some(ControllerProposal {
            position: prop_pos,
            rotation: prop_rot,
            velocity: prop_vel,
        })
    }

    fn after_controller_contacts(
        &mut self,
        controller: &Controller,
        resolved_position: Vec3,
        resolved_velocity: Vec3,
    ) {
        let entity = controller.entity();
        let Some(slot) = self.slot_entities.iter().position(|&e| e == entity) else {
            return;
        };
        let Some(&(_, prop_pos, prop_vel)) = self.proposed.iter().find(|&&(s, _, _)| s == slot) else {
            return;
        };
        let pos_changed =
            resolved_position.to_array().map(f32::to_bits) != prop_pos.to_array().map(f32::to_bits);
        let vel_changed =
            resolved_velocity.to_array().map(f32::to_bits) != prop_vel.to_array().map(f32::to_bits);
        if !(pos_changed || vel_changed) {
            return;
        }
        *self.contacts_applied += 1;
        let Some(body) = self.fleet.get_mut(slot as u32) else {
            return;
        };
        if pos_changed {
            body.pos = [resolved_position.x, resolved_position.y, resolved_position.z];
            let new_floor = self.floor.floor_at(body.pos);
            if new_floor.is_finite() {
                body.state.altitude = body.pos[1] - new_floor;
            } else {
                body.state.altitude += resolved_position.y - prop_pos.y;
            }
        }
        if vel_changed {
            body.state.velocity = [resolved_velocity.x, resolved_velocity.y, resolved_velocity.z];
            body.state.vertical_vel = resolved_velocity.y;
        }
    }
}

fn save_geometry(g: &HoverHullGeometry, w: &mut DetWriter) {
    match g {
        HoverHullGeometry::Model { model, wall_radius } => {
            w.u8(0);
            match model.encode() {
                Ok(bytes) => w.bytes(&bytes),
                Err(err) => {
                    w.fail(DetStateError::bad_value(err.to_string()));
                    w.bytes(&[]);
                }
            }
            w.f32(*wall_radius);
        }
        HoverHullGeometry::Box { centre, half } => {
            w.u8(1);
            for v in centre.iter().chain(half.iter()) {
                w.f32(*v);
            }
        }
        HoverHullGeometry::Sphere { radius } => {
            w.u8(2);
            w.f32(*radius);
        }
    }
}

fn load_geometry(r: &mut DetReader<'_>) -> Result<HoverHullGeometry, DetStateError> {
    match r.u8()? {
        0 => {
            let bytes = r.bytes()?;
            let model = CollisionModel::decode(bytes)
                .map_err(|e| DetStateError::bad_value(format!("hover hull collision model: {e}")))?;
            let wall_radius = r.f32()?;
            Ok(HoverHullGeometry::Model {
                model: Arc::new(model),
                wall_radius,
            })
        }
        1 => Ok(HoverHullGeometry::Box {
            centre: [r.f32()?, r.f32()?, r.f32()?],
            half: [r.f32()?, r.f32()?, r.f32()?],
        }),
        2 => Ok(HoverHullGeometry::Sphere { radius: r.f32()? }),
        _ => Err(DetStateError::bad_value("unknown hover hull geometry tag")),
    }
}

fn hash_geometry(g: &HoverHullGeometry, mix: &mut Mix) {
    match g {
        HoverHullGeometry::Model { model, wall_radius } => {
            mix.u64(0);
            mix.u64(model.parts.len() as u64);
            for p in &model.parts {
                p.name.as_bytes().hash_into(mix);
                mix.u64(p.vertices.len() as u64);
                for v in &p.vertices {
                    v.hash_into(mix);
                }
                mix.u64(p.planes.len() as u64);
                for pl in &p.planes {
                    pl.hash_into(mix);
                }
                mix.u64(p.edges.len() as u64);
                for e in &p.edges {
                    e.hash_into(mix);
                }
                p.centre.hash_into(mix);
                p.radius.hash_into(mix);
            }
            model.centre.hash_into(mix);
            model.radius.hash_into(mix);
            model.lo.hash_into(mix);
            model.hi.hash_into(mix);
            wall_radius.hash_into(mix);
        }
        HoverHullGeometry::Box { centre, half } => {
            mix.u64(1);
            centre.hash_into(mix);
            half.hash_into(mix);
        }
        HoverHullGeometry::Sphere { radius } => {
            mix.u64(2);
            radius.hash_into(mix);
        }
    }
}

fn save_stand_in(s: StandIn, w: &mut DetWriter) {
    match s {
        StandIn::Kinematic => w.u8(0),
        StandIn::Driven {
            hertz,
            damping_ratio,
            max_force,
        } => {
            w.u8(1);
            w.f32(hertz);
            w.f32(damping_ratio);
            w.f32(max_force);
        }
    }
}

fn load_stand_in(r: &mut DetReader<'_>) -> Result<StandIn, DetStateError> {
    match r.u8()? {
        0 => Ok(StandIn::Kinematic),
        1 => Ok(StandIn::Driven {
            hertz: r.f32()?,
            damping_ratio: r.f32()?,
            max_force: r.f32()?,
        }),
        _ => Err(DetStateError::bad_value("unknown stand-in tag")),
    }
}

fn hash_stand_in(s: StandIn, mix: &mut Mix) {
    match s {
        StandIn::Kinematic => mix.u64(0),
        StandIn::Driven {
            hertz,
            damping_ratio,
            max_force,
        } => {
            mix.u64(1);
            mix.f32(hertz);
            mix.f32(damping_ratio);
            mix.f32(max_force);
        }
    }
}

impl StateHash for HoverSeam {
    /// Every piece of deterministic state a step reads: rotation mode, entity counter, hull types,
    /// hover fleet bodies, and the underlying [`Seam`]. Local execution `Mode` is excluded (matching
    /// [`regia_phys_core::world::World`]) so [`Mode::Strict`] and [`Mode::Fast`] hash identically.
    fn hash_into(&self, mix: &mut Mix) {
        let _span = tracing::trace_span!("detsim_hover_seam.hash").entered();
        mix.u64(match self.rotation_mode {
            HoverRotationMode::FullAttitude => 0,
            HoverRotationMode::YawOnly => 1,
        });
        mix.u64(u64::from(self.next_entity_index));
        mix.u64(self.fleet.hulls().len() as u64);
        for (fh, hs) in self.fleet.hulls().iter().zip(&self.hull_shapes) {
            hash_hull(&fh.params, mix);
            mix.f32(fh.half_length);
            mix.f32(fh.half_width);
            hash_geometry(&hs.geometry, mix);
            mix.f32(hs.mass_kg);
            hash_stand_in(hs.stand_in, mix);
        }
        mix.u64(self.fleet.len() as u64);
        for (slot, body) in self.fleet.bodies().iter().enumerate() {
            let e = self.slot_entities[slot];
            mix.u64(u64::from(e.index));
            mix.u64(u64::from(e.generation));
            mix.u64(u64::from(self.fleet.hull_of(slot as u32).unwrap_or(0)));
            body.pos.hash_into(mix);
            body.state.hash_into(mix);
        }
        self.seam.hash_into(mix);
    }
}

impl DetState for HoverSeam {
    const STATE_TAG: [u8; 8] = *b"hovseam\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let _span = tracing::trace_span!("detsim_hover_seam.save").entered();
        w.u8(match self.mode {
            Mode::Strict => 0,
            Mode::Fast => 1,
        });
        w.u8(match self.rotation_mode {
            HoverRotationMode::FullAttitude => 0,
            HoverRotationMode::YawOnly => 1,
        });
        w.u32(self.next_entity_index);
        w.length(self.fleet.hulls().len());
        for (fh, hs) in self.fleet.hulls().iter().zip(&self.hull_shapes) {
            save_hull(&fh.params, w);
            w.f32(fh.half_length);
            w.f32(fh.half_width);
            save_geometry(&hs.geometry, w);
            w.f32(hs.mass_kg);
            save_stand_in(hs.stand_in, w);
        }
        w.length(self.fleet.len());
        for (slot, body) in self.fleet.bodies().iter().enumerate() {
            let e = self.slot_entities[slot];
            w.u32(e.index);
            w.u32(e.generation);
            w.u32(self.fleet.hull_of(slot as u32).unwrap_or(0));
            for c in body.pos {
                w.f32(c);
            }
            body.state.save(w);
        }
        w.state(&self.seam);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let mode = match r.u8()? {
            0 => Mode::Strict,
            1 => Mode::Fast,
            _ => return Err(DetStateError::bad_value("unknown hover seam mode")),
        };
        let rotation_mode = match r.u8()? {
            0 => HoverRotationMode::FullAttitude,
            1 => HoverRotationMode::YawOnly,
            _ => return Err(DetStateError::bad_value("unknown hover rotation mode")),
        };
        let next_entity_index = r.u32()?;
        let n_types = r.length()?;
        if n_types == 0 {
            return Err(DetStateError::bad_value("hover seam has zero hull types"));
        }
        let mut fleet_hulls = Vec::with_capacity(n_types.min(64));
        let mut hull_shapes = Vec::with_capacity(n_types.min(64));
        for _ in 0..n_types {
            let params = load_hull(r)?;
            let half_length = r.f32()?;
            let half_width = r.f32()?;
            let geometry = load_geometry(r)?;
            let mass_kg = r.f32()?;
            let stand_in = load_stand_in(r)?;
            fleet_hulls.push(FleetHull::new(params, half_length, half_width));
            hull_shapes.push(HoverHullShape {
                geometry,
                mass_kg,
                stand_in,
            });
        }
        let n_bodies = r.length()?;
        let mut fleet = HoverFleet::new(fleet_hulls);
        let mut slot_entities = Vec::with_capacity(n_bodies.min(64));
        let mut axes = Vec::with_capacity(n_bodies.min(64));
        let mut hits = Vec::with_capacity(n_bodies.min(64));
        for _ in 0..n_bodies {
            let entity = EntityId {
                index: r.u32()?,
                generation: r.u32()?,
            };
            let hull_type = r.u32()?;
            if hull_type as usize >= hull_shapes.len() {
                return Err(DetStateError::bad_value("hover seam hull type out of range"));
            }
            let pos = [r.f32()?, r.f32()?, r.f32()?];
            let state = HoverState::load(r)?;
            fleet.push(HoverBody { pos, state }, hull_type);
            slot_entities.push(entity);
            axes.push([0.0; 3]);
            hits.push(0);
        }
        let seam: Seam = r.state()?;
        for &e in &slot_entities {
            if seam.controller(e).is_none() {
                return Err(DetStateError::bad_value(
                    "hover seam slot names a missing seam controller",
                ));
            }
        }
        Ok(Self {
            fleet,
            hull_shapes,
            seam,
            slot_entities,
            next_entity_index,
            mode,
            rotation_mode,
            axes,
            hits,
        })
    }
}

#[cfg(test)]
mod slot_drive_tests {
    use super::{FleetHull, FleetInput, HoverDrivePlan, HoverHullShape, HoverSeam, HullCollider, NoStatics};
    use crate::hover::host::{FlatFloor, HoverBody};
    use crate::hover::{ClimbTuning, HoverLimits, HoverParams, WorldPhysics};
    use crate::tick::tick_dt;

    fn one_hull() -> HoverSeam {
        let fleet = FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.0);
        let shape = HoverHullShape::from_fleet_hull(&fleet, &HullCollider::DEFAULT);
        let mut seam = HoverSeam::strict(vec![(fleet, shape)]).expect("strict seam");
        let body = HoverBody::at_rest([0.0, 0.0, 0.0], 0.0, &HoverParams::DEFAULT_HULL);
        seam.push_hull_at(1, body, 0).expect("hull");
        seam
    }

    /// An empty slot slice is the same float path as `step_all`.
    #[test]
    fn empty_slot_drive_matches_step_all_bit_for_bit() {
        let floor = FlatFloor(0.0);
        let world = WorldPhysics::EARTH;
        let limits = HoverLimits::DEFAULT;
        let climb = ClimbTuning::AIR_TIME;
        let dt = tick_dt();
        let inputs = [FleetInput::new(0, [1.0, 0.0, 0.25])];
        let mut via_step = one_hull();
        let mut via_drive = one_hull();
        let plan = HoverDrivePlan {
            inputs: &inputs,
            world: &world,
            limits: &limits,
            climb: &climb,
            slots: &[],
            dt,
        };
        for _ in 0..30 {
            let a = via_step.step_all(&inputs, &floor, &NoStatics, &world, &limits, &climb, dt);
            let b = via_drive.step_driven(&floor, &plan);
            assert_eq!(a.hops, 0);
            assert_eq!(a.jumps, 0);
            assert_eq!(b.hops, 0);
            assert_eq!(b.jumps, 0);
            assert_eq!(
                format!("{:?}", via_step.fleet().bodies()),
                format!("{:?}", via_drive.fleet().bodies())
            );
            assert_eq!(via_step.state_hash_bits(), via_drive.state_hash_bits());
        }
    }

    fn earth_plan<'a>(
        inputs: &'a [FleetInput],
        world: &'a WorldPhysics,
        limits: &'a HoverLimits,
        climb: &'a ClimbTuning,
        dt: f32,
    ) -> HoverDrivePlan<'a> {
        HoverDrivePlan {
            inputs,
            world,
            limits,
            climb,
            slots: &[],
            dt,
        }
    }

    /// Equal throttle on a 1 m overlap separates the hulls and still records the touch.
    #[test]
    fn overlapping_hulls_separate_and_record_a_contact() {
        let fleet = FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.0);
        let shape = HoverHullShape::from_fleet_hull(&fleet, &HullCollider::DEFAULT);
        let mut seam = HoverSeam::strict(vec![(fleet, shape)]).expect("strict seam");
        let a = HoverBody::at_rest([0.0, 0.0, 0.0], 0.0, &HoverParams::DEFAULT_HULL);
        let b = HoverBody::at_rest([0.0, 0.0, 3.0], 0.0, &HoverParams::DEFAULT_HULL);
        let slot_a = seam.push_hull_at(1, a, 0).expect("hull a");
        let slot_b = seam.push_hull_at(2, b, 0).expect("hull b");
        let floor = FlatFloor(0.0);
        let world = WorldPhysics::EARTH;
        let limits = HoverLimits::DEFAULT;
        let climb = ClimbTuning::AIR_TIME;
        let dt = tick_dt();
        let inputs = [
            FleetInput::new(slot_a, [1.0, 0.0, 0.0]),
            FleetInput::new(slot_b, [1.0, 0.0, 0.0]),
        ];
        let plan = earth_plan(&inputs, &world, &limits, &climb, dt);
        let mut saw = false;
        for _ in 0..60 {
            seam.step_driven(&floor, &plan);
            if !seam.contact_events().is_empty() {
                saw = true;
            }
        }
        let gap = seam.fleet().body(slot_b).pos[2] - seam.fleet().body(slot_a).pos[2];
        assert!(gap >= 3.5, "centres closed to {gap}");
        assert!(saw, "no contact events");
    }

    /// Throttle only: the hull meets the static box on the ground and stops short of its face.
    #[test]
    fn throttle_hull_stops_at_a_static_box() {
        let mut seam = one_hull();
        seam.add_static_box(0x8000_0001, [0.0, 1.0, 6.0], [4.0, 2.0, 0.5])
            .expect("wall");
        let floor = FlatFloor(0.0);
        let world = WorldPhysics::EARTH;
        let limits = HoverLimits::DEFAULT;
        let climb = ClimbTuning::AIR_TIME;
        let dt = tick_dt();
        let inputs = [FleetInput::new(0, [1.0, 0.0, 0.0])];
        let plan = earth_plan(&inputs, &world, &limits, &climb, dt);
        let mut saw = false;
        for _ in 0..180 {
            seam.step_driven(&floor, &plan);
            if !seam.contact_events().is_empty() {
                saw = true;
            }
        }
        let z = seam.fleet().body(0).pos[2];
        assert!(z < 5.0, "hull reached z={z} through the wall");
        assert!(saw, "the wall produced no contact events");
    }

    fn reloaded(seam: &HoverSeam) -> Result<HoverSeam, crate::state::DetStateError> {
        let bytes = crate::state::to_bytes(seam).expect("save");
        crate::state::from_bytes(&bytes, crate::state::DetReadLimits::DEFAULT)
    }

    /// A state whose entity counter is at its end: the last id is handed out once, then a push
    /// answers the seam's error instead of searching for a free id forever.
    #[test]
    fn a_push_past_the_last_entity_index_is_refused() {
        let mut seam = one_hull();
        seam.next_entity_index = u32::MAX;
        let mut seam = reloaded(&seam).expect("load");
        let body = HoverBody::at_rest([20.0, 0.0, 0.0], 0.0, &HoverParams::DEFAULT_HULL);
        let (_, entity) = seam.push_hull(body, 0).expect("the last id");
        assert_eq!(entity.index, u32::MAX);
        let err = seam.push_hull(body, 0).expect_err("no id left");
        assert_eq!(err.code(), "seam_error");
        assert_eq!(seam.fleet().len(), 2);
    }
}
