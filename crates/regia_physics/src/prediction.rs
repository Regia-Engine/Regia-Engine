// SPDX-License-Identifier: MPL-2.0
//! Client-side prediction with rewind on a Physics v2 world (`regia_phys_core::predict`,
//! `book/agents/physics-prediction.md`, ADR-14720).
//!
//! [`PhysicsPrediction`] is an ECS [`Resource`] that owns a `regia_phys_core` [`World`], a
//! [`Predictor`] over it and a [`CorrectionSmoother`] for the drawn poses. The host steps it once per
//! fixed tick with that tick's commands, hands it authoritative states as they arrive, and draws the
//! bound entities through [`PhysicsPrediction::display`] so a correction blends in instead of
//! popping.
//!
//! Prediction needs a backend that can save and restore its whole state bit for bit. The Physics v2
//! core can; the legacy `rapier3d` [`PhysicsWorld`](crate::PhysicsWorld) cannot, so asking for it
//! answers [`PredictionFacadeError::UnsupportedBackend`] (`unsupported_backend`).

use regia_ecs::prelude::*;
use regia_phys_core::StateHash;
use regia_phys_core::body::{BodyDef, BodyType, Material, ShapeDef};
use regia_phys_core::det_math::{DetMath, Mode, PinnedLibm};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::linalg::{Quaternion, Transform, Vec3};
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::predict::{
    Authority, BodyState, PredictError, PredictionStats, Predictor, ReconcileReport,
};
pub use regia_phys_core::predict::{
    ErrorThresholds, PredictionSettings, PredictionTier, TieredPredictionConfig,
};
pub use regia_phys_core::smoothing::{Correction, SmoothingSettings};
use regia_phys_core::smoothing::{CorrectionSmoother, SmoothingStats};
use regia_phys_core::state;
use regia_phys_core::world::{BodyId, World, WorldDef};
use regia_phys_core::world_snapshot::WorldCommand;

use crate::components::{ColliderShape, ShapeAxis};

/// The physics backend a prediction would run on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PredictionBackend {
    /// The Physics v2 core (`regia_phys_core`): supported.
    PhysCore,
    /// The legacy `rapier3d` world: its state cannot be saved and restored bit for bit, so it cannot
    /// be rewound.
    Rapier,
}

impl PredictionBackend {
    /// Stable name for logs and the agent protocol.
    pub const fn name(self) -> &'static str {
        match self {
            PredictionBackend::PhysCore => "phys_core",
            PredictionBackend::Rapier => "rapier",
        }
    }
}

/// Why a [`PhysicsPrediction`] call failed.
#[derive(Clone, Debug, PartialEq)]
pub enum PredictionFacadeError {
    /// The backend cannot be predicted.
    UnsupportedBackend(PredictionBackend),
    /// The smoothing settings were rejected.
    InvalidSmoothing,
    /// The entity has no bound body.
    UnboundEntity(Entity),
    /// The body is already bound to another entity.
    BodyAlreadyBound(BodyId),
    /// No recorded state for the entity's body `ticks_ago` ticks back.
    NoRecordedState {
        /// The tick asked for.
        tick: u64,
    },
    /// The collider shape cannot be converted into a deterministic core shape.
    UnsupportedShape,
    /// Saving or restoring a world checkpoint failed.
    SnapshotFailed(String),
    /// The core predictor refused.
    Predict(PredictError),
}

impl PredictionFacadeError {
    /// Stable machine code.
    pub const fn code(&self) -> &'static str {
        match self {
            PredictionFacadeError::UnsupportedBackend(_) => "unsupported_backend",
            PredictionFacadeError::InvalidSmoothing => "invalid_smoothing",
            PredictionFacadeError::UnboundEntity(_) => "unbound_entity",
            PredictionFacadeError::BodyAlreadyBound(_) => "body_already_bound",
            PredictionFacadeError::NoRecordedState { .. } => "no_recorded_state",
            PredictionFacadeError::UnsupportedShape => "unsupported_shape",
            PredictionFacadeError::SnapshotFailed(_) => "snapshot_failed",
            PredictionFacadeError::Predict(e) => e.code(),
        }
    }
}

impl std::fmt::Display for PredictionFacadeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PredictionFacadeError::UnsupportedBackend(b) => write!(
                f,
                "the {} backend cannot be predicted: it cannot save and restore its state bit for bit",
                b.name()
            ),
            PredictionFacadeError::InvalidSmoothing => write!(f, "invalid smoothing settings"),
            PredictionFacadeError::UnboundEntity(e) => write!(f, "entity {e:?} has no predicted body"),
            PredictionFacadeError::BodyAlreadyBound(b) => {
                write!(f, "body {} is already bound to an entity", b.index())
            }
            PredictionFacadeError::NoRecordedState { tick } => {
                write!(f, "no recorded state at tick {tick}")
            }
            PredictionFacadeError::UnsupportedShape => {
                write!(f, "collider shape is not supported in the prediction world")
            }
            PredictionFacadeError::SnapshotFailed(msg) => {
                write!(f, "prediction world checkpoint failed: {msg}")
            }
            PredictionFacadeError::Predict(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PredictionFacadeError {}

impl From<PredictError> for PredictionFacadeError {
    fn from(e: PredictError) -> Self {
        PredictionFacadeError::Predict(e)
    }
}

/// Specification for spawning or updating a body in [`PhysicsPrediction`] (ADR-16963).
#[derive(Clone, Debug)]
pub struct PredictedBodySpec {
    /// Collision geometry.
    pub shape: ColliderShape,
    /// `true` for a dynamically stepped body in the active prediction set; `false` for a moving
    /// kinematic proxy obstacle.
    pub dynamic: bool,
    /// World position, meters.
    pub position: glam::Vec3,
    /// World orientation.
    pub rotation: glam::Quat,
    /// Linear velocity, m/s.
    pub linear_velocity: glam::Vec3,
    /// Angular velocity, rad/s.
    pub angular_velocity: glam::Vec3,
    /// Surface friction coefficient.
    pub friction: f32,
    /// Surface restitution coefficient.
    pub restitution: f32,
    /// Material density, kg/m³.
    pub density: f32,
    /// Linear damping, 1/s.
    pub linear_damping: f32,
    /// Angular damping, 1/s.
    pub angular_damping: f32,
    /// Gravity multiplier.
    pub gravity_scale: f32,
    /// Whether the body may sleep.
    pub can_sleep: bool,
}

/// Bit-exact checkpoint of a [`PhysicsPrediction`] world and its entity-to-body bindings
/// (ADR-16963).
#[derive(Clone, Debug)]
pub struct WorldCheckpoint {
    /// Tick captured.
    pub tick: u64,
    /// Framed `regia_phys_core::state` snapshot bytes of the deterministic world.
    pub world_bytes: Vec<u8>,
    /// Entity-to-body bindings at the checkpoint tick (sorted by entity bits).
    pub bindings: Vec<(Entity, BodyId)>,
}

fn glam_to_core_vec(v: glam::Vec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

fn core_to_glam_vec(v: Vec3) -> glam::Vec3 {
    glam::Vec3::new(v.x, v.y, v.z)
}

fn glam_to_core_quat(q: glam::Quat) -> Quaternion {
    Quaternion::new(Vec3::new(q.x, q.y, q.z), q.w).normalize()
}

fn core_to_glam_quat(q: Quaternion) -> glam::Quat {
    glam::Quat::from_xyzw(q.v.x, q.v.y, q.v.z, q.s)
}

fn axis_vec(axis: ShapeAxis, length: f32) -> Vec3 {
    match axis {
        ShapeAxis::X => Vec3::new(length, 0.0, 0.0),
        ShapeAxis::Y => Vec3::new(0.0, length, 0.0),
        ShapeAxis::Z => Vec3::new(0.0, 0.0, length),
    }
}

fn build_prism_cylinder(half_height: f32, radius: f32, axis: ShapeAxis) -> Option<Shape> {
    const SIDES: usize = 16;
    let mut points = Vec::with_capacity(SIDES * 2 + 2);
    let mut tris = Vec::with_capacity(SIDES * 4);
    for ring in 0..2 {
        let h = if ring == 0 { -half_height } else { half_height };
        for i in 0..SIDES {
            let angle = (i as f32) * (core::f32::consts::TAU / SIDES as f32);
            let c = DetMath::cos(&PinnedLibm, angle) * radius;
            let s = DetMath::sin(&PinnedLibm, angle) * radius;
            let p = match axis {
                ShapeAxis::X => Vec3::new(h, c, s),
                ShapeAxis::Y => Vec3::new(s, h, c),
                ShapeAxis::Z => Vec3::new(c, s, h),
            };
            points.push(p);
        }
    }
    let bottom_center = points.len() as u32;
    points.push(axis_vec(axis, -half_height));
    let top_center = points.len() as u32;
    points.push(axis_vec(axis, half_height));

    for i in 0..SIDES {
        let next = (i + 1) % SIDES;
        let b0 = i as u32;
        let b1 = next as u32;
        let t0 = (SIDES + i) as u32;
        let t1 = (SIDES + next) as u32;
        tris.push([b0, b1, t1]);
        tris.push([b0, t1, t0]);
        tris.push([bottom_center, b1, b0]);
        tris.push([top_center, t0, t1]);
    }
    Hull::from_triangles(&points, &tris).ok().map(Shape::Hull)
}

/// Converts a facade [`ColliderShape`] into a deterministic [`regia_phys_core::geom::shape::Shape`]
/// for subset prediction (`None` for degenerate or unsupported shapes).
pub fn phys_shape_from_collider(shape: &ColliderShape) -> Option<Shape> {
    let ok = |v: f32| v.is_finite() && v > 0.0;
    match shape {
        ColliderShape::Box { half_extents } => {
            (ok(half_extents.x) && ok(half_extents.y) && ok(half_extents.z))
                .then(|| Shape::cuboid(half_extents.x, half_extents.y, half_extents.z))
        }
        ColliderShape::Sphere { radius } => ok(*radius).then(|| Shape::sphere(Vec3::ZERO, *radius)),
        ColliderShape::Capsule {
            half_height,
            radius,
            axis,
        } => (ok(*half_height) && ok(*radius)).then(|| {
            let offset = axis_vec(*axis, *half_height);
            Shape::capsule(-offset, offset, *radius)
        }),
        ColliderShape::Cylinder {
            half_height,
            radius,
            axis,
        } => {
            if !(ok(*half_height) && ok(*radius)) {
                return None;
            }
            build_prism_cylinder(*half_height, *radius, *axis)
        }
        _ => None,
    }
}

/// Counters for overlays, logs and `physics.prediction_stats`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PredictionFacadeStats {
    /// Rewind window in ticks.
    pub window_ticks: u32,
    /// The core predictor's counters.
    pub core: PredictionStats,
    /// Largest position error the last reconcile found, meters.
    pub max_error_last: f32,
    /// The smoother's counters (snaps, whether the snap budget is exceeded).
    pub smoothing: SmoothingStats,
}

/// A predicted Physics v2 world for the ECS; see the [module docs](self).
#[derive(Resource)]
pub struct PhysicsPrediction {
    /// The predicted world. Step it only through [`PhysicsPrediction::step`]; other changes between
    /// steps are not recorded and a rewind would lose them.
    pub world: World,
    predictor: Predictor,
    smoother: CorrectionSmoother,
    /// Entity to body bindings, sorted by entity bits.
    bindings: Vec<(Entity, BodyId)>,
    last_report: Option<ReconcileReport>,
}

impl PhysicsPrediction {
    /// A prediction over `world` on `backend`. Only [`PredictionBackend::PhysCore`] is supported.
    pub fn new(
        backend: PredictionBackend,
        world: World,
        settings: PredictionSettings,
        smoothing: SmoothingSettings,
    ) -> Result<Self, PredictionFacadeError> {
        if backend != PredictionBackend::PhysCore {
            return Err(PredictionFacadeError::UnsupportedBackend(backend));
        }
        let predictor = Predictor::new(settings)?;
        let smoother = CorrectionSmoother::new(smoothing).ok_or(PredictionFacadeError::InvalidSmoothing)?;
        Ok(Self {
            world,
            predictor,
            smoother,
            bindings: Vec::new(),
            last_report: None,
        })
    }

    /// Creates a [`Mode::Strict`] prediction world configured for deterministic subset stepping
    /// (ADR-16963).
    pub fn new_strict(
        gravity: glam::Vec3,
        dt: f32,
        window_ticks: u32,
        smoothing: SmoothingSettings,
    ) -> Result<Self, PredictionFacadeError> {
        let def = WorldDef {
            gravity: glam_to_core_vec(gravity),
            mode: Mode::Strict,
            ..WorldDef::default()
        };
        let settings = PredictionSettings {
            dt,
            window_ticks: window_ticks.max(1),
            ..PredictionSettings::default()
        };
        Self::new(PredictionBackend::PhysCore, World::new(def), settings, smoothing)
    }

    /// Spawns a static collision obstacle in the prediction world (not bound to an ECS entity).
    pub fn spawn_static_collider(
        &mut self,
        shape: &ColliderShape,
        position: glam::Vec3,
        rotation: glam::Quat,
        friction: f32,
        restitution: f32,
    ) -> Option<BodyId> {
        let geom = phys_shape_from_collider(shape)?;
        let mut shape_def = ShapeDef::new(geom);
        shape_def.material = Material {
            friction: if friction.is_finite() {
                friction.max(0.0)
            } else {
                0.5
            },
            restitution: if restitution.is_finite() {
                restitution.clamp(0.0, 1.0)
            } else {
                0.0
            },
            ..Material::default()
        };
        let mut def = BodyDef::new(BodyType::Static, glam_to_core_vec(position), shape_def);
        def.rotation = glam_to_core_quat(rotation);
        self.world.create_body(&def).ok()
    }

    /// Creates or updates `entity`'s body in the prediction world, switching between
    /// [`BodyType::Dynamic`] (in the prediction set) and [`BodyType::Kinematic`] (proxy obstacle)
    /// as requested by `spec.dynamic`.
    pub fn upsert_entity_body(
        &mut self,
        entity: Entity,
        spec: &PredictedBodySpec,
    ) -> Result<BodyId, PredictionFacadeError> {
        let wanted_type = if spec.dynamic {
            BodyType::Dynamic
        } else {
            BodyType::Kinematic
        };
        if let Some(existing) = self.body_of(entity)
            && self.world.is_alive(existing)
            && self.world.body_type(existing) == wanted_type
        {
            return Ok(existing);
        }
        if let Some(old) = self.body_of(entity) {
            if self.world.is_alive(old) {
                self.world.destroy_body(old);
            }
            if let Ok(at) = self
                .bindings
                .binary_search_by_key(&entity.to_bits(), |(e, _)| e.to_bits())
            {
                self.bindings.remove(at);
            }
        }
        let geom = phys_shape_from_collider(&spec.shape).ok_or(PredictionFacadeError::UnsupportedShape)?;
        let mut shape_def = ShapeDef::new(geom);
        shape_def.density = if spec.density.is_finite() && spec.density > 0.0 {
            spec.density
        } else {
            1.0
        };
        shape_def.material = Material {
            friction: if spec.friction.is_finite() {
                spec.friction.max(0.0)
            } else {
                0.5
            },
            restitution: if spec.restitution.is_finite() {
                spec.restitution.clamp(0.0, 1.0)
            } else {
                0.0
            },
            ..Material::default()
        };
        let mut def = BodyDef::new(wanted_type, glam_to_core_vec(spec.position), shape_def);
        def.rotation = glam_to_core_quat(spec.rotation);
        def.linear_velocity = glam_to_core_vec(spec.linear_velocity);
        def.angular_velocity = glam_to_core_vec(spec.angular_velocity);
        def.linear_damping = if spec.linear_damping.is_finite() {
            spec.linear_damping.max(0.0)
        } else {
            0.0
        };
        def.angular_damping = if spec.angular_damping.is_finite() {
            spec.angular_damping.max(0.0)
        } else {
            0.0
        };
        def.gravity_scale = if spec.gravity_scale.is_finite() {
            spec.gravity_scale
        } else {
            1.0
        };
        def.enable_sleep = spec.can_sleep;
        def.user_data = entity.to_bits();
        let body = self
            .world
            .create_body(&def)
            .map_err(|_| PredictionFacadeError::UnsupportedShape)?;
        match self
            .bindings
            .binary_search_by_key(&entity.to_bits(), |(e, _)| e.to_bits())
        {
            Ok(at) => self.bindings[at].1 = body,
            Err(at) => self.bindings.insert(at, (entity, body)),
        }
        Ok(body)
    }

    /// Unbinds and destroys `entity`'s body in the prediction world.
    pub fn remove_entity_body(&mut self, entity: Entity) -> bool {
        let Some(body) = self.unbind(entity) else {
            return false;
        };
        if self.world.is_alive(body) {
            self.world.destroy_body(body)
        } else {
            false
        }
    }

    /// Moves a kinematic proxy body toward `(position, rotation)` over `dt` so it interacts with
    /// active dynamic bodies as a moving kinematic obstacle.
    pub fn set_kinematic_target(
        &mut self,
        entity: Entity,
        position: glam::Vec3,
        rotation: glam::Quat,
        dt: f32,
    ) -> bool {
        let Some(body) = self.body_of(entity) else {
            return false;
        };
        if !self.world.is_alive(body) {
            return false;
        }
        let tf = Transform::new(glam_to_core_vec(position), glam_to_core_quat(rotation));
        self.world.set_target_transform(body, tf, dt, true);
        true
    }

    /// Directly writes pose and velocities onto `entity`'s body (used when applying authoritative
    /// server state at a rollback tick).
    pub fn set_entity_kinematics(
        &mut self,
        entity: Entity,
        position: glam::Vec3,
        rotation: glam::Quat,
        linear_velocity: glam::Vec3,
        angular_velocity: glam::Vec3,
    ) -> bool {
        let Some(body) = self.body_of(entity) else {
            return false;
        };
        if !self.world.is_alive(body) {
            return false;
        }
        let tf = Transform::new(glam_to_core_vec(position), glam_to_core_quat(rotation));
        self.world.wake_body(body);
        self.world.set_body_transform(body, tf, true);
        self.world
            .set_linear_velocity(body, glam_to_core_vec(linear_velocity));
        self.world
            .set_angular_velocity(body, glam_to_core_vec(angular_velocity));
        true
    }

    /// Applies a world-space linear impulse to `entity`'s dynamic body, waking it.
    pub fn apply_entity_impulse(&mut self, entity: Entity, impulse: glam::Vec3) -> bool {
        let Some(body) = self.body_of(entity) else {
            return false;
        };
        if !self.world.is_alive(body) || self.world.body_type(body) != BodyType::Dynamic {
            return false;
        }
        self.world.wake_body(body);
        self.world.apply_linear_impulse(body, glam_to_core_vec(impulse));
        true
    }

    /// Reads `(position, rotation, linear_velocity, angular_velocity)` of `entity`'s body.
    #[must_use]
    pub fn entity_kinematics(
        &self,
        entity: Entity,
    ) -> Option<(glam::Vec3, glam::Quat, glam::Vec3, glam::Vec3)> {
        let body = self.body_of(entity)?;
        if !self.world.is_alive(body) {
            return None;
        }
        Some((
            core_to_glam_vec(self.world.position(body)),
            core_to_glam_quat(self.world.rotation(body)),
            core_to_glam_vec(self.world.linear_velocity(body)),
            core_to_glam_vec(self.world.angular_velocity(body)),
        ))
    }

    /// Reads the mass (kg) of `entity`'s body.
    #[must_use]
    pub fn entity_mass(&self, entity: Entity) -> Option<f32> {
        let body = self.body_of(entity)?;
        if !self.world.is_alive(body) {
            return None;
        }
        Some(self.world.mass(body))
    }

    /// Steps only the active dynamic entities in `active_entities` via [`World::step_body_subset`],
    /// keeping static geometry and kinematic proxies as collision obstacles.
    pub fn step_active_subset(&mut self, dt: f32, active_entities: &[Entity]) {
        let mut mask = vec![false; self.world.body_count()];
        for &entity in active_entities {
            if let Some(body) = self.body_of(entity)
                && self.world.is_alive(body)
                && let Some(slot) = mask.get_mut(body.index())
            {
                *slot = true;
            }
        }
        self.world.step_body_subset(dt, &mask);
    }

    /// Captures a bit-exact [`WorldCheckpoint`] of the prediction world and its bindings at `tick`.
    pub fn capture_checkpoint(&self, tick: u64) -> Result<WorldCheckpoint, PredictionFacadeError> {
        let mut world_bytes = Vec::new();
        state::snapshot_into(&self.world, tick, &mut world_bytes)
            .map_err(|e| PredictionFacadeError::SnapshotFailed(e.to_string()))?;
        Ok(WorldCheckpoint {
            tick,
            world_bytes,
            bindings: self.bindings.clone(),
        })
    }

    /// Restores the prediction world and its bindings bit-for-bit from `checkpoint`.
    pub fn restore_checkpoint(&mut self, checkpoint: &WorldCheckpoint) -> Result<(), PredictionFacadeError> {
        let (_tick, world): (u64, World) = state::restore(&checkpoint.world_bytes)
            .map_err(|e| PredictionFacadeError::SnapshotFailed(e.to_string()))?;
        self.world = world;
        self.bindings = checkpoint.bindings.clone();
        Ok(())
    }

    /// Deterministic state hash of the underlying Physics v2 world.
    #[must_use]
    pub fn state_hash(&self) -> u64 {
        self.world.state_hash()
    }

    /// Records a smooth visual transition for `entity` from `shown` to `target`, widening the
    /// blend duration so one fixed step never closes more than `max_step_m` meters (ADR-16963).
    pub fn smooth_entity_transition(
        &mut self,
        entity: Entity,
        shown: (glam::Vec3, glam::Quat),
        target: (glam::Vec3, glam::Quat),
        max_step_m: f32,
        dt: f32,
    ) -> (Correction, f32) {
        let err_m = shown.0.distance(target.0);
        let base_blend = self.smoother.settings().blend_seconds;
        let min_blend = if max_step_m.is_finite() && max_step_m > 0.0 && dt.is_finite() && dt > 0.0 {
            (err_m / max_step_m) * dt
        } else {
            0.0
        };
        let blend = base_blend.max(min_blend);
        let shown_tf = Transform::new(glam_to_core_vec(shown.0), glam_to_core_quat(shown.1));
        let target_tf = Transform::new(glam_to_core_vec(target.0), glam_to_core_quat(target.1));
        let correction = self
            .smoother
            .correct_with_blend(entity.to_bits(), shown_tf, target_tf, blend);
        (correction, err_m)
    }

    /// Applies any active smoothing offset for `entity` on top of `sim`.
    #[must_use]
    pub fn display_for(&self, entity: Entity, sim: (glam::Vec3, glam::Quat)) -> (glam::Vec3, glam::Quat) {
        let sim_tf = Transform::new(glam_to_core_vec(sim.0), glam_to_core_quat(sim.1));
        let shown = self.smoother.display(entity.to_bits(), sim_tf);
        (core_to_glam_vec(shown.p), core_to_glam_quat(shown.q))
    }

    /// Remaining position offset length in the smoother for `entity`, meters.
    #[must_use]
    pub fn smoother_offset_m(&self, entity: Entity) -> f32 {
        self.smoother.offset(entity.to_bits()).length()
    }

    /// Remaining position offset in the smoother for `entity`: the drawn position minus the
    /// simulated one, meters.
    #[must_use]
    pub fn smoother_offset(&self, entity: Entity) -> glam::Vec3 {
        core_to_glam_vec(self.smoother.offset(entity.to_bits()))
    }

    /// Shortens the position offset of `entity` by up to `meters` at once, on top of what
    /// [`PhysicsPrediction::advance_presentation`] bleeds off.
    pub fn shorten_smoother_offset(&mut self, entity: Entity, meters: f32) {
        self.smoother.shorten(entity.to_bits(), meters);
    }

    /// Drops any smoothing offset for `entity`.
    pub fn clear_smoother_entity(&mut self, entity: Entity) {
        self.smoother.remove(entity.to_bits());
    }

    /// Replaces smoothing settings when valid.
    pub fn set_smoothing_settings(
        &mut self,
        settings: SmoothingSettings,
    ) -> Result<(), PredictionFacadeError> {
        let next = CorrectionSmoother::new(settings).ok_or(PredictionFacadeError::InvalidSmoothing)?;
        self.smoother = next;
        Ok(())
    }

    /// Returns bound entities sharing a contact island with `entity`, in ascending entity order.
    #[must_use]
    pub fn entity_island_neighbors(&self, entity: Entity) -> Vec<Entity> {
        let Some(body) = self.body_of(entity) else {
            return Vec::new();
        };
        if !self.world.is_alive(body) {
            return Vec::new();
        }
        let mut members = Vec::new();
        self.world.body_island_members(body, &mut members);
        let mut out: Vec<Entity> = members
            .into_iter()
            .filter(|b| *b != body)
            .filter_map(|b| self.entity_of(b))
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The core predictor (settings, history, corrections and replayed events of the last reconcile).
    pub fn predictor(&self) -> &Predictor {
        &self.predictor
    }

    /// Current distance-tiered prediction settings (ADR-16727).
    pub fn tiered_config(&self) -> TieredPredictionConfig {
        self.predictor.settings().tiered
    }

    /// Update distance-tiered prediction settings without resetting the history (ADR-16727).
    pub fn set_tiered_config(&mut self, tiered: TieredPredictionConfig) -> Result<(), PredictionFacadeError> {
        let mut settings = self.predictor.settings().clone();
        settings.tiered = tiered;
        self.predictor.set_settings(settings)?;
        Ok(())
    }

    /// Set a single world-space focus position for tiered prediction (ADR-16727).
    pub fn set_focus_position(&mut self, pos: Vec3) {
        self.predictor.set_focus_position(pos);
    }

    /// Set bound entities whose bodies act as focus points and pin their islands to Near (ADR-16727).
    pub fn set_focus_entities(&mut self, entities: &[Entity]) -> Result<(), PredictionFacadeError> {
        let mut bodies = Vec::with_capacity(entities.len());
        for &entity in entities {
            let body = self
                .body_of(entity)
                .ok_or(PredictionFacadeError::UnboundEntity(entity))?;
            bodies.push(body);
        }
        self.predictor.set_focus_bodies(&bodies);
        Ok(())
    }

    /// Reclassify every tracked body's prediction tier from the current world and focus (ADR-16727).
    pub fn classify_tiers(&mut self) {
        self.predictor.classify_tiers(&self.world);
    }

    /// Last classified [`PredictionTier`] of a bound entity, or `None` if unbound.
    pub fn entity_tier(&self, entity: Entity) -> Option<PredictionTier> {
        let body = self.body_of(entity)?;
        self.predictor.body_tier(body)
    }

    /// Bind `entity` to `body` and track the body. Rebinding an entity moves it to the new body.
    pub fn bind(&mut self, entity: Entity, body: BodyId) -> Result<(), PredictionFacadeError> {
        if self.bindings.iter().any(|(e, b)| *b == body && *e != entity) {
            return Err(PredictionFacadeError::BodyAlreadyBound(body));
        }
        let mut tracked: Vec<BodyId> = self.predictor.tracked().to_vec();
        if let Err(at) = tracked.binary_search(&body) {
            tracked.insert(at, body);
        }
        self.predictor.track_bodies(&self.world, &tracked)?;
        match self
            .bindings
            .binary_search_by_key(&entity.to_bits(), |(e, _)| e.to_bits())
        {
            Ok(at) => self.bindings[at].1 = body,
            Err(at) => self.bindings.insert(at, (entity, body)),
        }
        Ok(())
    }

    /// Remove `entity`'s binding; its body stays tracked. Returns the body it was bound to.
    pub fn unbind(&mut self, entity: Entity) -> Option<BodyId> {
        let at = self
            .bindings
            .binary_search_by_key(&entity.to_bits(), |(e, _)| e.to_bits())
            .ok()?;
        let (_, body) = self.bindings.remove(at);
        self.smoother.remove(entity.to_bits());
        Some(body)
    }

    /// The body bound to `entity`.
    pub fn body_of(&self, entity: Entity) -> Option<BodyId> {
        self.bindings
            .binary_search_by_key(&entity.to_bits(), |(e, _)| e.to_bits())
            .ok()
            .map(|at| self.bindings[at].1)
    }

    /// The entity bound to `body`.
    pub fn entity_of(&self, body: BodyId) -> Option<Entity> {
        self.bindings.iter().find(|(_, b)| *b == body).map(|(e, _)| *e)
    }

    /// The bindings, sorted by entity bits.
    pub fn bindings(&self) -> &[(Entity, BodyId)] {
        &self.bindings
    }

    /// Apply `commands` and step the world one tick, recording it for rewinds.
    pub fn step(&mut self, commands: &[WorldCommand]) -> Result<(), PredictionFacadeError> {
        let tick = self.world.step_count();
        self.predictor.step(&mut self.world, tick, commands)?;
        Ok(())
    }

    /// Reconcile an authoritative state for `tick`; every bound body the reconcile moved hands its
    /// error to the smoother.
    pub fn reconcile(
        &mut self,
        tick: u64,
        authority: Authority<'_>,
    ) -> Result<ReconcileReport, PredictionFacadeError> {
        let report = self.predictor.reconcile(&mut self.world, tick, authority)?;
        let base_blend = self.smoother.settings().blend_seconds;
        let mid_blend = base_blend * self.predictor.settings().tiered.mid_blend_scale;
        for c in self.predictor.corrections() {
            let Some(entity) = self.bindings.iter().find(|(_, b)| *b == c.id).map(|(e, _)| *e) else {
                continue;
            };
            let id = entity.to_bits();
            let shown = self.smoother.display(id, c.shown_before);
            let _: Correction = if c.tier == PredictionTier::Mid {
                self.smoother
                    .correct_with_blend(id, shown, c.corrected_after, mid_blend)
            } else {
                self.smoother.correct(id, shown, c.corrected_after)
            };
        }
        self.last_report = Some(report);
        Ok(report)
    }

    /// Development hook: reconcile a fabricated authority that moves `entity`'s body by `offset` at
    /// the tick `ticks_ago` before the present, as if the server had disagreed by that much.
    pub fn inject_error(
        &mut self,
        entity: Entity,
        ticks_ago: u64,
        offset: Vec3,
    ) -> Result<ReconcileReport, PredictionFacadeError> {
        let body = self
            .body_of(entity)
            .ok_or(PredictionFacadeError::UnboundEntity(entity))?;
        let present = self.world.step_count();
        let tick = present.saturating_sub(ticks_ago);
        let mut state: BodyState = self
            .predictor
            .recorded(tick, body)
            .ok_or(PredictionFacadeError::NoRecordedState { tick })?;
        state.position += offset;
        self.reconcile(tick, Authority::Bodies(&[(body, state)]))
    }

    /// Advance the presentation clock by a frame's `dt` seconds so smoothed errors bleed off.
    pub fn advance_presentation(&mut self, dt: f32) {
        self.smoother.advance(dt);
    }

    /// The pose to draw for `entity`: the simulated pose plus the remaining smoothed error. `None` for
    /// an unbound entity.
    pub fn display(&self, entity: Entity) -> Option<Transform> {
        let body = self.body_of(entity)?;
        if !self.world.is_alive(body) {
            return None;
        }
        Some(
            self.smoother
                .display(entity.to_bits(), self.world.transform(body)),
        )
    }

    /// The last reconcile's report.
    pub fn last_report(&self) -> Option<ReconcileReport> {
        self.last_report
    }

    /// Counters for overlays, logs and the agent protocol.
    pub fn stats(&self) -> PredictionFacadeStats {
        PredictionFacadeStats {
            window_ticks: self.predictor.settings().window_ticks,
            core: self.predictor.stats(),
            max_error_last: self.predictor.last_error().position,
            smoothing: self.smoother.stats(),
        }
    }
}
