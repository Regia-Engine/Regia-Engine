// SPDX-License-Identifier: MPL-2.0
//! The controller seam: one owner for the solver [`World`], a pool of controllers stepped on the
//! hookable contact pipeline ([`step_contacts`]), and the kinematic stand-ins that carry each
//! controller into the solver (ADR-14779).
//!
//! # One pipeline per pair
//!
//! Every (controller, solver body) pair is resolved by exactly one of the two pipelines, chosen at
//! the start of each tick by [`SeamHooks::pair_kind`] from saved state only:
//!
//! - [`PairKind::Obstacle`]: the body is static, kinematic, or its mass is at least
//!   [`SeamParams::obstacle_mass_ratio`] times the controller's ([`mass_ratio_kind`]). The
//!   controller pipeline resolves the pair as if the body were a wall; the body's stand-in contact
//!   is vetoed in the solver.
//! - [`PairKind::Push`]: every other dynamic body. The solver resolves the pair: the stand-in, a
//!   kinematic body that follows the controller, pushes the body; the controller hears about it on
//!   the next tick. The controller pipeline never pairs the two.
//!
//! # Tick order ([`Seam::step_with_hooks`])
//!
//! 1. **Re-filter.** [`SeamHooks::pair_kind`] for every (controller, body) pair; the solver's
//!    pre-solve veto table is rebuilt from the result.
//! 2. **Reactions due.** Each controller's pending push reaction `R` (from the previous tick) is
//!    applied: `v += R / m`.
//! 3. **Controller pipeline.** Controllers move `p' = p + v·dt` and run [`step_contacts`] against
//!    the [`ContactStatics`], each other and their Obstacle bodies at start-of-tick pose and
//!    velocity. An Obstacle contact uses the wall law of [`Seam`]'s custom response (below), and
//!    [`SeamHooks::obstacle_reaction`] gives the body the opposite impulse at the contact point,
//!    through the [`World`], before the solver runs.
//! 4. **Stand-ins.** Each stand-in is moved from the controller's old pose to its new pose with
//!    [`World::set_target_transform`] (velocity = pose difference / `dt`).
//! 5. **Solver.** [`World::step`]. The pre-solve veto leaves a stand-in only the contacts of its
//!    Push pairs: never another stand-in, a static or kinematic body, an Obstacle body, or a body
//!    the seam does not know.
//! 6. **Push events.** The impulse each stand-in applied to each body, summed over the substeps, is
//!    turned into one [`SeamEvent`]; [`SeamHooks::push_reaction`] returns what the controller takes
//!    at step 2 of the next tick.
//! 7. **Events.** Pipeline and solver events form one list ordered by
//!    `(kind, lower entity id, higher entity id)`.
//!
//! # Wall law (Obstacle pairs)
//!
//! With `dir` the pipeline's contact direction from the pair's first body to its second, `rel` the
//! first body's velocity minus the second's and `closing = rel · dir > 0`, the controller (mass
//! `m`) takes `Δv = s · dir · (1 + e)·closing`, `s = -1` when it is the first body and `+1` when it
//! is the second; `e` is [`SeamParams::obstacle_restitution`] when `closing` exceeds the pipeline's
//! `rest_speed`, else `0`. A side contact also takes friction: `t` = the part of
//! `rel - dir·closing` across the pipeline's up axis, seen from the controller, `jt =
//! min(f · m(1+e)closing, (1 - keep)·|t|·m)` with `f` = [`SeamParams::obstacle_friction`], and
//! `Δv -= t/|t| · jt/m`. The body is given exactly `-m·Δv` at the contact point.
//!
//! # Momentum
//!
//! Both default reactions are equal and opposite: an Obstacle body receives `-J` for the `J` the
//! wall law gave the controller, and a controller receives `-J` for the `J` its stand-in gave a
//! Push body ([`DefaultSeamHooks`]). With [`StandIn::Kinematic`] stand-ins, momentum summed over
//! controllers and solver bodies is therefore unchanged by the seam, apart from the
//! [`ContactStatics`] clamps and static bodies. A [`StandIn::Driven`] stand-in is a dynamic body of
//! its own: it also takes `-J` in the solver, and its motor joint exchanges momentum with a
//! kinematic anchor, so that sum is not conserved under Driven stand-ins.
//!
//! # Energy
//!
//! In both pipelines the light side of a pair (mass `m`) treats the heavy side (mass `M`) as
//! immovable, and the heavy side receives the opposite impulse. In the frame where the heavy side
//! rests, with `μ = m/M`, closing speed `c` and restitution `e`:
//!
//! - impulse `= m(1+e)c`, and the heavy side's speed after `= μ(1+e)c`;
//! - kinetic energy before `= ½mc²`, after `= ½mc²(e² + μ(1+e)²)`;
//! - so there is no gain if and only if `μ ≤ (1-e)/(1+e)`. With `e = 0` that is "the heavy side is
//!   at least as heavy" (`μ ≤ 1`), which [`mass_ratio_kind`] guarantees for both kinds when
//!   `obstacle_mass_ratio = 1`; with `e = 0.5` the bound is `μ ≤ 1/3`.
//! - Several bodies pushed from rest in one tick (`e = 0`, `σ = Σm/M`): in the frame where they
//!   rest, kinetic energy after / before `= 1 - σ + σ²`, above 1 when `σ > 1`.
//!
//! The kinetic energy change is the same in every inertial frame because momentum is conserved, so
//! the bounds hold in the world frame.
//!
//! **Limit.** The mass rule looks at one pair. A [`StandIn::Kinematic`] stand-in that pushes more
//! total mass than its controller in one tick (`σ > 1`) can add energy. [`StandIn::Driven`]
//! replaces the infinite-mass stand-in by a dynamic body of the controller's mass pulled toward the
//! controller by a force-limited spring.
//!
//! # Why the Push reaction is one tick late
//!
//! The controller pipeline runs before the solver (step 3 before step 5) so that Obstacle bodies
//! receive their impulse inside the same solver step. The stand-in impulses only exist after the
//! solver, when the controller has already moved, so they are delivered at the start of the next
//! tick. The delay costs one tick of interpenetration-free overshoot, never momentum.
//!
//! # Shapes
//!
//! [`collider_to_shape_with_model`] maps the pipeline's [`ColliderShape`] and optional per-part
//! [`CollisionModel`] to the solver's [`Shape`]: spheres stay spheres, boxes become box hulls, and
//! [`ColliderShape::Hull`] with a [`CollisionModel`] becomes a [`Shape::Hull`] (one part) or a
//! [`Shape::Compound`] of per-part convex [`Shape::Hull`] children (multi-part, ADR-15574). The
//! same [`CollisionModel`] is supplied to the controller pipeline's [`ContactHooks::hull`] so both
//! pipelines collide against the real per-part convex hulls. Without a model, [`collider_to_shape`]
//! falls back to the bounding sphere.

mod state;
mod wreck;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use crate::arena::EntityId;
use crate::body::{BodyDef, BodyType, Filter, Material, ShapeDef};
use crate::collide::response::{ContactHooks, ContactPolicy, PairResponse};
use crate::collide::shape::basis_from_mat3;
use crate::collide::step::{ContactScratch, ContactStatics, step_contacts};
use crate::collide::{CollideBody, CollisionStats, ContactRecord, PairContact, StepParams};
use crate::contact::sim::Manifold;
use crate::float::{det_max, det_min};
use crate::geom::shape::{CollisionModelShapeError, MassData, Shape};
use crate::geom::{CollisionModel, EncodeError};
use crate::joint::{JointId, MotorJointDef};
use crate::linalg::{Quaternion, Transform, Vec3, sqrt};
use crate::narrow::hull::Hull;
use crate::types::ColliderShape;
use crate::world::{BodyId, ScaleError, World, WorldDef};

/// How a pair of a controller and a solver body is resolved this tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PairKind {
    /// The controller pipeline treats the body as a wall; the body takes the opposite impulse.
    Obstacle,
    /// The solver resolves the pair through the controller's stand-in; the controller takes the
    /// opposite impulse on the next tick.
    Push,
}

/// How a controller is carried into the solver.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StandIn {
    /// A kinematic body with the controller's shape, moved to the controller's pose every tick. Its
    /// velocity is never changed by the solver.
    Kinematic,
    /// A dynamic body of the controller's mass and shape, pulled toward a kinematic anchor at the
    /// controller's pose by a motor joint whose linear and angular springs have stiffness `hertz`,
    /// damping ratio `damping_ratio` and largest force `max_force` (newtons; the torque limit is
    /// `max_force` times the shape's bounding radius).
    Driven {
        /// Spring stiffness, hertz.
        hertz: f32,
        /// Spring damping ratio (non-dimensional).
        damping_ratio: f32,
        /// Largest spring force, newtons.
        max_force: f32,
    },
}

/// The kind of a [`SeamEvent`]; the discriminant is the first sort key of [`Seam::events`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventKind {
    /// A controller met an Obstacle body in the controller pipeline.
    Obstacle = 0,
    /// A stand-in pushed a body in the solver.
    Push = 1,
    /// Two controllers met in the controller pipeline.
    ControllerPair = 2,
}

/// One contact of a tick, from either pipeline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SeamEvent {
    /// Which pipeline and pair kind produced the event.
    pub kind: EventKind,
    /// The lower entity id of the pair.
    pub a: EntityId,
    /// The higher entity id of the pair.
    pub b: EntityId,
    /// The impulse `a` applied to `b` over the tick (kg·m/s, world axes).
    pub impulse: Vec3,
    /// The part of [`Self::impulse`] along [`Self::normal`].
    pub normal_impulse: f32,
    /// The part of [`Self::impulse`] across [`Self::normal`].
    pub friction_impulse: Vec3,
    /// A world point of the contact.
    pub point: Vec3,
    /// The contact normal from `a` toward `b`.
    pub normal: Vec3,
    /// The closing speed (m/s) when the pair first touched in its current run of touching ticks.
    pub closing_speed: f32,
}

impl SeamEvent {
    /// The impulse the event gave `entity`: [`Self::impulse`] for `b`, its negation for `a`, zero
    /// for any other entity.
    #[must_use]
    pub fn impulse_on(&self, entity: EntityId) -> Vec3 {
        if entity == self.b {
            self.impulse
        } else if entity == self.a {
            -self.impulse
        } else {
            Vec3::ZERO
        }
    }
}

/// Tunable numbers of a [`Seam`]. Every constant of the seam's rules lives here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SeamParams {
    /// A dynamic body at least this many times the controller's mass is an Obstacle (default `1`).
    pub obstacle_mass_ratio: f32,
    /// Restitution of the stand-in material (default `0`; the solver mixes by maximum).
    pub stand_in_restitution: f32,
    /// Friction of the stand-in material (default `0`; the solver mixes by geometric mean, so `0`
    /// makes every stand-in contact frictionless and the reported impulse exact). Above `0`, the
    /// friction part of a Push event is the solver's last-substep friction impulse times the
    /// substep count: exact while friction is steady over the step, an estimate on the step a
    /// touch starts, ends or changes between sticking and sliding.
    pub stand_in_friction: f32,
    /// Restitution of the wall law of Obstacle pairs (default `0`).
    pub obstacle_restitution: f32,
    /// Friction coefficient of the wall law of Obstacle pairs (default `0.5`).
    pub obstacle_friction: f32,
    /// An event is listed only when its impulse length exceeds this (kg·m/s, default `0`). The
    /// reactions are applied whatever the threshold.
    pub event_threshold: f32,
    /// The controller pipeline's settings.
    pub pipeline: StepParams,
}

impl Default for SeamParams {
    fn default() -> Self {
        Self {
            obstacle_mass_ratio: 1.0,
            stand_in_restitution: 0.0,
            stand_in_friction: 0.0,
            obstacle_restitution: 0.0,
            obstacle_friction: 0.5,
            event_threshold: 0.0,
            pipeline: StepParams::default(),
        }
    }
}

/// A controller of the seam: a body moved by game code on the controller pipeline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Controller {
    entity: EntityId,
    position: Vec3,
    rotation: Quaternion,
    velocity: Vec3,
    shape: ColliderShape,
    mass: f32,
    stand_in: StandIn,
    stand_in_body: BodyId,
    anchor: Option<(BodyId, JointId)>,
    pending: Vec3,
}

impl Controller {
    /// The controller's entity id.
    #[must_use]
    pub fn entity(&self) -> EntityId {
        self.entity
    }

    /// World position of the controller's origin.
    #[must_use]
    pub fn position(&self) -> Vec3 {
        self.position
    }

    /// World rotation.
    #[must_use]
    pub fn rotation(&self) -> Quaternion {
        self.rotation
    }

    /// Linear velocity, m/s.
    #[must_use]
    pub fn velocity(&self) -> Vec3 {
        self.velocity
    }

    /// The pipeline shape (the stand-in carries [`collider_to_shape`] of it).
    #[must_use]
    pub fn shape(&self) -> ColliderShape {
        self.shape
    }

    /// Mass, kg.
    #[must_use]
    pub fn mass(&self) -> f32 {
        self.mass
    }

    /// How the controller is carried into the solver.
    #[must_use]
    pub fn stand_in(&self) -> StandIn {
        self.stand_in
    }

    /// The stand-in body in the solver world.
    #[must_use]
    pub fn stand_in_body(&self) -> BodyId {
        self.stand_in_body
    }

    /// The push reaction (kg·m/s) the controller takes at the start of the next tick.
    #[must_use]
    pub fn pending_reaction(&self) -> Vec3 {
        self.pending
    }

    /// The velocity the controller will have once its pending reaction is applied.
    #[must_use]
    pub fn velocity_after_reaction(&self) -> Vec3 {
        if self.mass > 0.0 {
            self.velocity + self.pending.scale(1.0 / self.mass)
        } else {
            self.velocity
        }
    }
}

/// What [`Seam::add_controller`] needs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControllerDef {
    /// Entity id, unique among the seam's controllers and bodies.
    pub entity: EntityId,
    /// World position.
    pub position: Vec3,
    /// World rotation.
    pub rotation: Quaternion,
    /// Linear velocity, m/s.
    pub velocity: Vec3,
    /// Pipeline shape.
    pub shape: ColliderShape,
    /// Mass, kg (finite and positive).
    pub mass: f32,
    /// How the controller is carried into the solver.
    pub stand_in: StandIn,
}

/// A solver body known to the seam, as handed to [`SeamHooks::pair_kind`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SeamBody {
    /// Entity id.
    pub entity: EntityId,
    /// The body in the solver world.
    pub body: BodyId,
    /// The pipeline shape the body was created from.
    pub shape: ColliderShape,
}

/// What a solver body looks like to [`SeamHooks::pair_kind`] at the start of a tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BodyInfo {
    /// The seam's record of the body.
    pub body: SeamBody,
    /// Its solver body type.
    pub body_type: BodyType,
    /// Its solver mass, kg.
    pub mass: f32,
}

/// Errors of the seam's registration and shape-update calls.
#[derive(Clone, Debug, PartialEq)]
pub enum SeamError {
    /// The entity id is already a controller or body of the seam.
    DuplicateEntity(EntityId),
    /// [`ColliderShape::None`], or a non-finite or non-positive size, has no solver shape.
    NoShape,
    /// A [`CollisionModel`] was supplied for a non-[`ColliderShape::Hull`] collider shape.
    HullShapeMismatch,
    /// A supplied [`CollisionModel`] has no parts or failed half-edge/compound construction.
    BadHullModel(CollisionModelShapeError),
    /// A supplied [`CollisionModel`] cannot be canonically encoded for snapshots.
    UnencodableHullModel(EncodeError),
    /// Updating an existing solver body's geometry failed.
    Geometry(ScaleError),
    /// The controller mass is not finite and positive.
    BadMass(f32),
    /// The solver refused the body.
    Body(crate::world::BodyError),
    /// The solver refused the [`StandIn::Driven`] joint.
    Joint(crate::joint::JointError),
}

impl fmt::Display for SeamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateEntity(e) => {
                write!(f, "entity {}:{} is already in the seam", e.index, e.generation)
            }
            Self::NoShape => f.write_str("the collider shape has no solver shape"),
            Self::HullShapeMismatch => f.write_str("a collision model requires ColliderShape::Hull"),
            Self::BadHullModel(e) => write!(f, "collision model refused: {e}"),
            Self::UnencodableHullModel(e) => write!(f, "collision model cannot be encoded: {e}"),
            Self::Geometry(e) => write!(f, "solver geometry update refused: {e:?}"),
            Self::BadMass(m) => write!(f, "controller mass {m} is not finite and positive"),
            Self::Body(e) => write!(f, "solver body refused: {e:?}"),
            Self::Joint(e) => write!(f, "stand-in joint refused: {e:?}"),
        }
    }
}

impl std::error::Error for SeamError {}

/// Read-only collision geometry view of one controller stand-in or solver body in a [`Seam`],
/// for ray/segment queries and inspection (ADR-15574).
#[derive(Clone, Copy, Debug)]
pub struct SeamGeometry<'a> {
    /// Entity id in the seam.
    pub entity: EntityId,
    /// `true` for a controller stand-in, `false` for a seam solver body.
    pub is_controller: bool,
    /// Solver body id (the stand-in body when `is_controller` is `true`).
    pub body: BodyId,
    /// Current world transform of the shape.
    pub transform: Transform,
    /// Pipeline collider descriptor.
    pub collider: ColliderShape,
    /// Solver collision shape (`Shape::Hull`, `Shape::Compound`, `Shape::Sphere`, ...).
    pub shape: &'a Shape,
    /// Per-part convex collision model attached to this entity, if any.
    pub hull: Option<&'a Arc<CollisionModel>>,
}

/// One controller's proposed world pose and velocity for the current tick inside
/// [`Seam::step_with_driver`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControllerProposal {
    /// Proposed world position after this tick's movement law.
    pub position: Vec3,
    /// Proposed world orientation after this tick's movement law.
    pub rotation: Quaternion,
    /// Proposed linear velocity (m/s) entering the controller contact pipeline.
    pub velocity: Vec3,
}

/// Drives custom controller movement laws (such as hover controllers) inside
/// [`Seam::step_with_driver`].
pub trait ControllerDriver {
    /// Step `controller` by `dt` after step 2 has applied `reaction_dv` (the previous tick's Push
    /// reaction divided by mass) to `controller.velocity()`.
    ///
    /// Returning `Some(proposal)` sets the controller's swept target pose and velocity for step 3
    /// while keeping `controller.position()` as the swept `start`. Returning `None` uses the
    /// seam's default linear advance `position + velocity * dt`.
    fn drive_controller(
        &mut self,
        controller: &Controller,
        reaction_dv: Vec3,
        dt: f32,
    ) -> Option<ControllerProposal>;

    /// Called once per controller in ascending entity id order right after step 3 resolves
    /// controller-pipeline contacts, with the contact-resolved pose and velocity.
    fn after_controller_contacts(
        &mut self,
        controller: &Controller,
        resolved_position: Vec3,
        resolved_velocity: Vec3,
    ) {
        let _ = (controller, resolved_position, resolved_velocity);
    }
}

/// Default driver for [`Seam::step_with_hooks`]: every controller advances linearly (`p + v * dt`).
struct LinearDriver;

impl ControllerDriver for LinearDriver {
    fn drive_controller(
        &mut self,
        _controller: &Controller,
        _reaction_dv: Vec3,
        _dt: f32,
    ) -> Option<ControllerProposal> {
        None
    }
}

/// The default [`SeamHooks::pair_kind`]: an Obstacle when the body is not dynamic or
/// `body_mass >= ratio · controller_mass`, else Push.
#[must_use]
pub fn mass_ratio_kind(controller_mass: f32, body_type: BodyType, body_mass: f32, ratio: f32) -> PairKind {
    if body_type != BodyType::Dynamic || body_mass >= ratio * controller_mass {
        PairKind::Obstacle
    } else {
        PairKind::Push
    }
}

/// Give a dynamic body `impulse` at world `point`: `Δv = J / m`, `Δω = I⁻¹ (r × J)` with `r` from
/// the body's center of mass and `I⁻¹` its current world inverse inertia. Static and kinematic
/// bodies are unchanged.
pub fn apply_impulse_at_point(world: &mut World, body: BodyId, impulse: Vec3, point: Vec3) {
    if !world.is_alive(body) || world.body_type(body) != BodyType::Dynamic || !impulse.is_finite() {
        return;
    }
    world.apply_linear_impulse(body, impulse);
    let r = point - world.center_of_mass(body);
    let dw = world.bodies[body.index()]
        .inv_inertia_world
        .mul_v(r.cross(impulse));
    if dw.is_finite() && dw.length_squared() > 0.0 {
        let w = world.angular_velocity(body);
        world.set_angular_velocity(body, w + dw);
    }
}

/// The game's rules of the seam. Every method has the default described in the module docs.
pub trait SeamHooks {
    /// The kind of the pair of `controller` and `body` for this tick. Must depend on saved state
    /// only (the arguments and the hook's own saved data). Default: [`mass_ratio_kind`] with
    /// [`SeamParams::obstacle_mass_ratio`].
    fn pair_kind(&mut self, controller: &Controller, body: &BodyInfo, params: &SeamParams) -> PairKind {
        mass_ratio_kind(
            controller.mass,
            body.body_type,
            body.mass,
            params.obstacle_mass_ratio,
        )
    }

    /// Give an Obstacle body the reaction `impulse` of a wall-law contact at world `point`, before
    /// the solver step. Default: [`apply_impulse_at_point`].
    fn obstacle_reaction(&mut self, world: &mut World, body: BodyId, impulse: Vec3, point: Vec3) {
        apply_impulse_at_point(world, body, impulse, point);
    }

    /// The impulse `controller` takes at the start of the next tick for the Push contact `event`
    /// (listed or not). Default: the exact opposite of what its stand-in gave the body,
    /// `event.impulse_on(controller.entity())`.
    fn push_reaction(&mut self, controller: &Controller, event: &SeamEvent) -> Vec3 {
        event.impulse_on(controller.entity)
    }
}

/// The seam's default rules.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultSeamHooks;

impl SeamHooks for DefaultSeamHooks {}

/// Numbers of one [`Seam::step_with_hooks`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SeamStepStats {
    /// The controller pipeline's counters.
    pub pipeline: CollisionStats,
    /// Push pairs this tick.
    pub push_pairs: usize,
    /// Obstacle pairs this tick.
    pub obstacle_pairs: usize,
    /// Push pairs whose stand-in contact carried impulse.
    pub push_contacts: usize,
    /// Deepest stand-in overlap the solver saw this step (`-separation`, meters, `0` if none).
    pub max_push_depth: f32,
    /// Largest change the solver made to a kinematic stand-in's linear velocity (m/s; `0` when the
    /// stand-ins are untouched, as they should be).
    pub max_stand_in_drift: f32,
}

/// Build a [`ColliderShape::Hull`] from `model`'s bounding sphere and an explicit sphere-wall
/// radius `wall`.
#[must_use]
pub const fn hull_collider_shape(model: &CollisionModel, wall: f32) -> ColliderShape {
    ColliderShape::Hull {
        centre: model.centre,
        radius: model.radius,
        wall,
    }
}

/// Build a [`ColliderShape::Hull`] from `model`, using `model.radius` as the sphere-wall radius.
#[must_use]
pub const fn hull_shape_from_model(model: &CollisionModel) -> ColliderShape {
    hull_collider_shape(model, model.radius)
}

/// Map a pipeline [`ColliderShape`] to the solver [`Shape`] in the body's frame without a
/// [`CollisionModel`]:
///
/// - `Sphere { radius }` → a sphere of `radius` at the origin;
/// - `Box { centre, half }` → a box hull of half sizes `half` centered at `centre`;
/// - `Hull { centre, radius, .. }` → the bounding sphere (`radius` at `centre`); pass a
///   [`CollisionModel`] to [`collider_to_shape_with_model`] to build real per-part convex hulls;
/// - `None`, or a non-finite or non-positive size → [`SeamError::NoShape`].
pub fn collider_to_shape(shape: ColliderShape) -> Result<Shape, SeamError> {
    collider_to_shape_with_model(shape, None)
}

/// Map a pipeline [`ColliderShape`] and optional per-part [`CollisionModel`] to the solver
/// [`Shape`] in the body's frame (ADR-15574):
///
/// - `Hull { .. }` with `Some(model)` → [`Shape::from_collision_model`] (`Shape::Hull` for a
///   single-part model, `Shape::Compound` of per-part convex `Shape::Hull` children for a
///   multi-part model); also validates canonical encoding for snapshots;
/// - `Hull { centre, radius, .. }` with `None` → bounding sphere fallback (`radius` at `centre`);
/// - `Sphere` or `Box` with `None` → sphere or transformed box hull;
/// - `Some(model)` paired with a non-`Hull` shape → [`SeamError::HullShapeMismatch`].
pub fn collider_to_shape_with_model(
    shape: ColliderShape,
    model: Option<&CollisionModel>,
) -> Result<Shape, SeamError> {
    let ok = |v: f32| v.is_finite() && v > 0.0;
    let at = |c: [f32; 3]| Vec3::new(c[0], c[1], c[2]);
    match (shape, model) {
        (ColliderShape::None, _) => Err(SeamError::NoShape),
        (ColliderShape::Hull { .. }, Some(model)) => {
            model.encode().map_err(SeamError::UnencodableHullModel)?;
            Shape::from_collision_model(model).map_err(SeamError::BadHullModel)
        }
        (_, Some(_)) => Err(SeamError::HullShapeMismatch),
        (ColliderShape::Sphere { radius }, None) if ok(radius) => Ok(Shape::sphere(Vec3::ZERO, radius)),
        (ColliderShape::Box { centre, half }, None)
            if half.iter().all(|&h| ok(h)) && at(centre).is_finite() =>
        {
            let xf = Transform::new(at(centre), Quaternion::IDENTITY);
            Ok(Shape::Hull(Hull::make_transformed_box(
                half[0], half[1], half[2], xf,
            )))
        }
        (ColliderShape::Hull { centre, radius, .. }, None) if ok(radius) && at(centre).is_finite() => {
            Ok(Shape::sphere(at(centre), radius))
        }
        _ => Err(SeamError::NoShape),
    }
}

/// The mass data of `geometry` at total mass `mass` (center from the shape, inertia scaled with the
/// mass); `None` for a shape without volume.
fn scaled_mass_data(geometry: &Shape, mass: f32) -> Option<MassData> {
    let unit = geometry.mass_data(1.0);
    (unit.mass > 0.0).then(|| MassData {
        mass,
        center: unit.center,
        inertia: unit.inertia.scale(mass / unit.mass),
    })
}

/// The radius of a sphere around the body origin that holds `shape` (using `model` bounds when
/// attached).
fn bounding_radius(shape: ColliderShape, model: Option<&CollisionModel>) -> f32 {
    if let Some(model) = model {
        return Vec3::new(model.centre[0], model.centre[1], model.centre[2]).length() + model.radius;
    }
    match shape {
        ColliderShape::None => 0.0,
        ColliderShape::Sphere { radius } => radius,
        ColliderShape::Box { centre, half } => {
            let c = Vec3::new(centre[0], centre[1], centre[2]);
            let h = Vec3::new(half[0], half[1], half[2]);
            c.length() + h.length()
        }
        ColliderShape::Hull { centre, radius, .. } => {
            Vec3::new(centre[0], centre[1], centre[2]).length() + radius
        }
    }
}

/// The payload of a body in the controller pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tag {
    /// Index into the seam's controllers.
    Controller(usize),
    /// Index into the seam's bodies.
    Body(usize),
}

/// The pre-solve veto table: which solver bodies are stand-ins, and which stand-in pairs are Push.
#[derive(Debug, Default)]
struct VetoTable {
    /// Per solver body index: the controller slot of a stand-in, or `-1`.
    stand_in: Vec<i32>,
    /// Per solver body index: the seam body slot, or `-1`.
    body: Vec<i32>,
    /// Push flags, `controller slot × body count + body slot`.
    push: Vec<bool>,
    /// Number of seam bodies.
    bodies: usize,
}

impl VetoTable {
    fn slot(list: &[i32], id: BodyId) -> Option<usize> {
        list.get(id.index())
            .copied()
            .filter(|&s| s >= 0)
            .map(|s| s as usize)
    }

    /// Whether the solver may solve a contact of `a` and `b`.
    fn allow(&self, a: BodyId, b: BodyId) -> bool {
        let (sa, sb) = (Self::slot(&self.stand_in, a), Self::slot(&self.stand_in, b));
        let (c, other) = match (sa, sb) {
            (None, None) => return true,
            (Some(_), Some(_)) => return false,
            (Some(c), None) => (c, b),
            (None, Some(c)) => (c, a),
        };
        match Self::slot(&self.body, other) {
            Some(j) => self.push.get(c * self.bodies + j).copied().unwrap_or(false),
            None => false,
        }
    }
}

/// The controller pipeline's hooks for one tick.
struct PipelineHooks<'a> {
    kinds: &'a [PairKind],
    bodies: usize,
    params: &'a SeamParams,
    controller_hulls: &'a [Option<Arc<CollisionModel>>],
    body_hulls: &'a [Option<Arc<CollisionModel>>],
    /// Impulse given to the controller per (controller slot, body slot), summed over passes.
    wall: BTreeMap<(usize, usize), Vec3>,
}

impl PipelineHooks<'_> {
    fn kind(&self, c: usize, j: usize) -> PairKind {
        self.kinds
            .get(c * self.bodies + j)
            .copied()
            .unwrap_or(PairKind::Obstacle)
    }

    /// The (controller, body) slots of a controller–body pair, with whether the controller is first.
    fn split(a: Tag, b: Tag) -> Option<(usize, usize, bool)> {
        match (a, b) {
            (Tag::Controller(c), Tag::Body(j)) => Some((c, j, true)),
            (Tag::Body(j), Tag::Controller(c)) => Some((c, j, false)),
            _ => None,
        }
    }
}

impl ContactPolicy<Tag> for PipelineHooks<'_> {}

impl ContactHooks<Tag> for PipelineHooks<'_> {
    fn hull(&self, body: &CollideBody<Tag>) -> Option<Arc<CollisionModel>> {
        match body.user {
            Tag::Controller(c) => self.controller_hulls.get(c).and_then(Option::clone),
            Tag::Body(j) => self.body_hulls.get(j).and_then(Option::clone),
        }
    }

    fn allow_pair(&mut self, a: &CollideBody<Tag>, b: &CollideBody<Tag>) -> bool {
        match (a.user, b.user) {
            (Tag::Body(_), Tag::Body(_)) => false,
            (Tag::Controller(_), Tag::Controller(_)) => true,
            (x, y) => Self::split(x, y).is_some_and(|(c, j, _)| self.kind(c, j) == PairKind::Obstacle),
        }
    }

    fn pair_response(
        &mut self,
        a: &CollideBody<Tag>,
        b: &CollideBody<Tag>,
        base: PairResponse,
    ) -> PairResponse {
        match Self::split(a.user, b.user) {
            Some((_, _, first)) => PairResponse {
                share: [first, !first],
                custom: true,
                ..base
            },
            None => base,
        }
    }

    fn custom_response(
        &mut self,
        a: &mut CollideBody<Tag>,
        b: &mut CollideBody<Tag>,
        contact: PairContact,
        closing: f32,
    ) -> (f32, f32) {
        let Some((c, j, first)) = Self::split(a.user, b.user) else {
            return (0.0, det_max(closing, 0.0));
        };
        if closing <= 0.0 {
            return (0.0, 0.0);
        }
        let rp = &self.params.pipeline.response;
        let rel = a.velocity - b.velocity;
        let ctrl = if first { a } else { b };
        let m = ctrl.mass;
        let e = if closing > rp.rest_speed {
            self.params.obstacle_restitution
        } else {
            0.0
        };
        let sign = if first { -1.0 } else { 1.0 };
        let dvn = (1.0 + e) * closing;
        let mut dv = contact.dir.scale(sign * dvn);
        if !contact.vertical {
            let up = self.params.pipeline.contact.up;
            let t = rel - contact.dir.scale(closing);
            let t = t - up.scale(t.dot(up));
            // The tangential velocity of the controller relative to the body.
            let t = if first { t } else { -t };
            let speed = sqrt(t.dot(t));
            if speed > 1e-6 && m > 0.0 {
                let jt = det_min(
                    self.params.obstacle_friction * m * dvn,
                    (1.0 - rp.keep) * speed * m,
                );
                dv -= t.scale(jt / (speed * m));
            }
        }
        ctrl.velocity += dv;
        let jc = dv.scale(m);
        let sum = self.wall.entry((c, j)).or_insert(Vec3::ZERO);
        *sum += jc;
        (m * dvn, closing)
    }
}

/// Every manifold between `a` and `b`, each with its normal turned to point from `a` toward `b`.
fn oriented_manifolds(world: &World, a: BodyId, b: BodyId) -> Vec<(Vec3, &Manifold, bool)> {
    let mut out = Vec::new();
    if !world.is_alive(a) || !world.is_alive(b) {
        return out;
    }
    let mut key = world.bodies[a.index()].head_contact_key;
    while key >= 0 {
        let Some(c) = world.contacts.get((key >> 1) as usize) else {
            break;
        };
        let edge = (key & 1) as usize;
        if c.edges[edge ^ 1].body_id == b.raw() {
            // Edge 0 is the contact's shape A, whose manifold normals point from A toward B.
            let a_is_first = edge == 0;
            for m in c.sim.manifolds() {
                let n = if a_is_first { m.normal } else { -m.normal };
                out.push((n, m, a_is_first));
            }
        }
        key = c.edges[edge].next_key;
    }
    out
}

/// A seam body's motion before the solver step.
#[derive(Clone, Copy)]
struct PreMotion {
    linear: Vec3,
    angular: Vec3,
    center: Vec3,
}

/// One owner for the solver world, the controller pool and the controller → stand-in links.
pub struct Seam {
    world: World,
    params: SeamParams,
    /// Sorted by entity id.
    controllers: Vec<Controller>,
    /// Optional per-part convex hull model aligned 1-to-1 with `controllers`.
    controller_hulls: Vec<Option<Arc<CollisionModel>>>,
    /// Sorted by entity id.
    bodies: Vec<SeamBody>,
    /// Optional per-part convex hull model aligned 1-to-1 with `bodies`.
    body_hulls: Vec<Option<Arc<CollisionModel>>>,
    /// Closing speed at first touch per touching (controller, other entity) pair.
    touches: BTreeMap<(EntityId, EntityId), f32>,
    /// Derived each tick from saved state; never saved.
    kinds: Vec<PairKind>,
    events: Vec<SeamEvent>,
    scratch: ContactScratch,
}

impl fmt::Debug for Seam {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Seam")
            .field("controllers", &self.controllers.len())
            .field("bodies", &self.bodies.len())
            .field("events", &self.events.len())
            .finish_non_exhaustive()
    }
}

impl Seam {
    /// An empty seam over a new solver world.
    #[must_use]
    pub fn new(def: WorldDef, params: SeamParams) -> Self {
        Self::from_parts(World::new(def), params)
    }

    fn from_parts(world: World, params: SeamParams) -> Self {
        Self {
            world,
            params,
            controllers: Vec::new(),
            controller_hulls: Vec::new(),
            bodies: Vec::new(),
            body_hulls: Vec::new(),
            touches: BTreeMap::new(),
            kinds: Vec::new(),
            events: Vec::new(),
            scratch: ContactScratch::new(),
        }
    }

    /// The solver world.
    #[must_use]
    pub fn world(&self) -> &World {
        &self.world
    }

    /// The solver world, for edits (masses, impulses, bodies the controllers never see). Call
    /// [`Self::refilter`] after a change that should re-classify pairs before the next step. The
    /// seam owns the world's pre-solve callback: every re-filter replaces it with the stand-in
    /// veto, so one set through [`World::set_pre_solve`] does not survive the next step.
    pub fn world_mut(&mut self) -> &mut World {
        &mut self.world
    }

    /// The seam's parameters.
    #[must_use]
    pub fn params(&self) -> &SeamParams {
        &self.params
    }

    /// Replace the parameters, update the stand-in materials and re-filter with the default rules.
    pub fn set_params(&mut self, params: SeamParams) {
        self.params = params;
        let material = self.stand_in_material();
        for c in &self.controllers {
            self.world.set_body_material(c.stand_in_body, material);
        }
        self.refilter(&mut DefaultSeamHooks);
    }

    /// The controllers, sorted by entity id.
    #[must_use]
    pub fn controllers(&self) -> &[Controller] {
        &self.controllers
    }

    /// The solver bodies the controllers see, sorted by entity id.
    #[must_use]
    pub fn bodies(&self) -> &[SeamBody] {
        &self.bodies
    }

    /// The controller of `entity`.
    #[must_use]
    pub fn controller(&self, entity: EntityId) -> Option<&Controller> {
        self.controller_slot(entity).map(|i| &self.controllers[i])
    }

    /// The solver body of the seam body `entity`.
    #[must_use]
    pub fn body_of(&self, entity: EntityId) -> Option<BodyId> {
        self.body_slot(entity).map(|j| self.bodies[j].body)
    }

    /// The per-part [`CollisionModel`] attached to controller `entity`, if any.
    #[must_use]
    pub fn controller_hull(&self, entity: EntityId) -> Option<&Arc<CollisionModel>> {
        let i = self.controller_slot(entity)?;
        self.controller_hulls.get(i).and_then(Option::as_ref)
    }

    /// The per-part [`CollisionModel`] attached to seam body `entity`, if any.
    #[must_use]
    pub fn body_hull(&self, entity: EntityId) -> Option<&Arc<CollisionModel>> {
        let j = self.body_slot(entity)?;
        self.body_hulls.get(j).and_then(Option::as_ref)
    }

    /// The solver [`Shape`] currently mounted on controller `entity`'s stand-in body.
    #[must_use]
    pub fn controller_shape(&self, entity: EntityId) -> Option<&Shape> {
        let c = self.controller(entity)?;
        self.world
            .is_alive(c.stand_in_body)
            .then(|| self.world.shape(c.stand_in_body))
    }

    /// The solver [`Shape`] currently mounted on seam body `entity`.
    #[must_use]
    pub fn body_shape(&self, entity: EntityId) -> Option<&Shape> {
        let b = self.body_of(entity)?;
        self.world.is_alive(b).then(|| self.world.shape(b))
    }

    /// Read-only geometry view of controller `entity`, for segment queries and inspection.
    #[must_use]
    pub fn controller_geometry(&self, entity: EntityId) -> Option<SeamGeometry<'_>> {
        let i = self.controller_slot(entity)?;
        let c = &self.controllers[i];
        if !self.world.is_alive(c.stand_in_body) {
            return None;
        }
        Some(SeamGeometry {
            entity: c.entity,
            is_controller: true,
            body: c.stand_in_body,
            transform: Transform::new(c.position, c.rotation),
            collider: c.shape,
            shape: self.world.shape(c.stand_in_body),
            hull: self.controller_hulls[i].as_ref(),
        })
    }

    /// Read-only geometry view of seam body `entity`, for segment queries and inspection.
    #[must_use]
    pub fn body_geometry(&self, entity: EntityId) -> Option<SeamGeometry<'_>> {
        let j = self.body_slot(entity)?;
        let b = &self.bodies[j];
        if !self.world.is_alive(b.body) {
            return None;
        }
        Some(SeamGeometry {
            entity: b.entity,
            is_controller: false,
            body: b.body,
            transform: self.world.transform(b.body),
            collider: b.shape,
            shape: self.world.shape(b.body),
            hull: self.body_hulls[j].as_ref(),
        })
    }

    /// Iterate over every live controller stand-in (ascending entity id) followed by every live
    /// seam body (ascending entity id), for deterministic segment and overlap queries.
    pub fn geometries(&self) -> impl Iterator<Item = SeamGeometry<'_>> {
        let controllers = self
            .controllers
            .iter()
            .enumerate()
            .filter(|&(_, c)| self.world.is_alive(c.stand_in_body))
            .map(|(i, c)| SeamGeometry {
                entity: c.entity,
                is_controller: true,
                body: c.stand_in_body,
                transform: Transform::new(c.position, c.rotation),
                collider: c.shape,
                shape: self.world.shape(c.stand_in_body),
                hull: self.controller_hulls[i].as_ref(),
            });
        let bodies = self
            .bodies
            .iter()
            .enumerate()
            .filter(|&(_, b)| self.world.is_alive(b.body))
            .map(|(j, b)| SeamGeometry {
                entity: b.entity,
                is_controller: false,
                body: b.body,
                transform: self.world.transform(b.body),
                collider: b.shape,
                shape: self.world.shape(b.body),
                hull: self.body_hulls[j].as_ref(),
            });
        controllers.chain(bodies)
    }

    /// This tick's events, ordered by `(kind, a, b)`.
    ///
    /// A controller pair is listed only when its normal impulse length is above
    /// [`SeamParams::event_threshold`]. A positional separation with a zero impulse stays out of
    /// this slice; [`Self::pipeline_records`] still has that touch.
    #[must_use]
    pub fn events(&self) -> &[SeamEvent] {
        &self.events
    }

    /// Controller-pipeline records from the last step, including touches that exchanged no impulse.
    ///
    /// Order is `(a, b)` entity id. [`Self::events`] is unchanged: the golden contact list still
    /// drops a record whose impulse length is not above [`SeamParams::event_threshold`].
    #[must_use]
    pub fn pipeline_records(&self) -> &[ContactRecord] {
        self.scratch.records()
    }

    /// The kind of the pair `(controller, body)` from the last re-filter, if both are known.
    #[must_use]
    pub fn pair_kind(&self, controller: EntityId, body: EntityId) -> Option<PairKind> {
        let c = self.controller_slot(controller)?;
        let j = self.body_slot(body)?;
        self.kinds.get(c * self.bodies.len() + j).copied()
    }

    fn controller_slot(&self, entity: EntityId) -> Option<usize> {
        self.controllers.binary_search_by(|c| c.entity.cmp(&entity)).ok()
    }

    fn body_slot(&self, entity: EntityId) -> Option<usize> {
        self.bodies.binary_search_by(|b| b.entity.cmp(&entity)).ok()
    }

    fn check_new(&self, entity: EntityId) -> Result<(), SeamError> {
        if self.controller_slot(entity).is_some() || self.body_slot(entity).is_some() {
            return Err(SeamError::DuplicateEntity(entity));
        }
        Ok(())
    }

    fn stand_in_material(&self) -> Material {
        Material {
            friction: self.params.stand_in_friction,
            restitution: self.params.stand_in_restitution,
            rolling_resistance: 0.0,
            ..Material::default()
        }
    }

    /// Create a solver body the controllers see. `def.shape.geometry` is replaced by
    /// [`collider_to_shape`] of `shape`; everything else of `def` is kept.
    pub fn create_body(
        &mut self,
        entity: EntityId,
        def: &BodyDef,
        shape: ColliderShape,
    ) -> Result<BodyId, SeamError> {
        self.create_body_with_hull(entity, def, shape, None)
    }

    /// Create a solver body with an optional per-part [`CollisionModel`] (ADR-15574).
    ///
    /// When `shape` is [`ColliderShape::Hull`] and `hull` is `Some(model)`, both the solver body
    /// (`Shape::Hull` or `Shape::Compound`) and the controller pipeline (`ContactHooks::hull`) use
    /// the real per-part convex hulls instead of the bounding sphere.
    pub fn create_body_with_hull(
        &mut self,
        entity: EntityId,
        def: &BodyDef,
        shape: ColliderShape,
        hull: Option<Arc<CollisionModel>>,
    ) -> Result<BodyId, SeamError> {
        self.check_new(entity)?;
        let mut def = def.clone();
        def.shape.geometry = collider_to_shape_with_model(shape, hull.as_deref())?;
        let body = self.world.create_body(&def).map_err(SeamError::Body)?;
        let at = self.bodies.partition_point(|b| b.entity < entity);
        self.bodies.insert(at, SeamBody { entity, body, shape });
        self.body_hulls.insert(at, hull);
        self.kinds.clear();
        Ok(body)
    }

    /// Add a controller and create its stand-in. Returns the stand-in body.
    pub fn add_controller(&mut self, def: &ControllerDef) -> Result<BodyId, SeamError> {
        self.add_controller_with_hull(def, None)
    }

    /// Add a controller with an optional per-part [`CollisionModel`] and create its stand-in
    /// (ADR-15574).
    ///
    /// When `def.shape` is [`ColliderShape::Hull`] and `hull` is `Some(model)`, the stand-in
    /// carries the real per-part convex hull (`Shape::Hull` for one part, `Shape::Compound` for
    /// multi-part) and the controller pipeline resolves contacts against the same parts.
    pub fn add_controller_with_hull(
        &mut self,
        def: &ControllerDef,
        hull: Option<Arc<CollisionModel>>,
    ) -> Result<BodyId, SeamError> {
        self.check_new(def.entity)?;
        if !(def.mass.is_finite() && def.mass > 0.0) {
            return Err(SeamError::BadMass(def.mass));
        }
        let geometry = collider_to_shape_with_model(def.shape, hull.as_deref())?;
        let rotation = def.rotation.normalize();
        let mut sdef = ShapeDef::new(geometry.clone());
        sdef.material = self.stand_in_material();
        sdef.enable_pre_solve_events = true;
        let (stand_in_body, anchor) = match def.stand_in {
            StandIn::Kinematic => {
                let mut bdef = BodyDef::new(BodyType::Kinematic, def.position, sdef);
                bdef.rotation = rotation;
                bdef.linear_velocity = def.velocity;
                bdef.enable_sleep = false;
                (self.world.create_body(&bdef).map_err(SeamError::Body)?, None)
            }
            StandIn::Driven {
                hertz,
                damping_ratio,
                max_force,
            } => {
                let mut bdef = BodyDef::new(BodyType::Dynamic, def.position, sdef);
                bdef.rotation = rotation;
                bdef.linear_velocity = def.velocity;
                bdef.gravity_scale = 0.0;
                bdef.enable_sleep = false;
                let body = self.world.create_body(&bdef).map_err(SeamError::Body)?;
                if let Some(data) = scaled_mass_data(&geometry, def.mass) {
                    self.world.set_mass_data(body, data);
                }
                let mut adef_shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.01));
                adef_shape.filter = Filter {
                    category_bits: 0,
                    mask_bits: 0,
                    group_index: 0,
                };
                let mut adef = BodyDef::new(BodyType::Kinematic, def.position, adef_shape);
                adef.rotation = rotation;
                adef.linear_velocity = def.velocity;
                adef.enable_sleep = false;
                let anchor = self.world.create_body(&adef).map_err(SeamError::Body)?;
                let mut jdef = MotorJointDef::default();
                jdef.base.collide_connected = false;
                jdef.linear_hertz = hertz;
                jdef.linear_damping_ratio = damping_ratio;
                jdef.max_spring_force = max_force;
                jdef.angular_hertz = hertz;
                jdef.angular_damping_ratio = damping_ratio;
                jdef.max_spring_torque = max_force * bounding_radius(def.shape, hull.as_deref());
                let joint = self
                    .world
                    .create_motor_joint(anchor, body, &jdef)
                    .map_err(SeamError::Joint)?;
                (body, Some((anchor, joint)))
            }
        };
        let at = self.controllers.partition_point(|c| c.entity < def.entity);
        self.controllers.insert(
            at,
            Controller {
                entity: def.entity,
                position: def.position,
                rotation,
                velocity: def.velocity,
                shape: def.shape,
                mass: def.mass,
                stand_in: def.stand_in,
                stand_in_body,
                anchor,
                pending: Vec3::ZERO,
            },
        );
        self.controller_hulls.insert(at, hull);
        self.kinds.clear();
        Ok(stand_in_body)
    }

    /// Replace controller `entity`'s attached [`CollisionModel`] and rebuild its stand-in solver
    /// geometry. Passing `Some(model)` sets `shape` to [`ColliderShape::Hull`] with `model`'s
    /// bounds (keeping any previous `wall` radius, else `model.radius`). Passing `None` clears the
    /// model and rebuilds the stand-in from the controller's [`ColliderShape`].
    ///
    /// Returns `Ok(())` without side effects if `entity` is not a controller.
    pub fn set_controller_hull(
        &mut self,
        entity: EntityId,
        hull: Option<Arc<CollisionModel>>,
    ) -> Result<(), SeamError> {
        let Some(i) = self.controller_slot(entity) else {
            return Ok(());
        };
        let next_shape = match hull.as_deref() {
            Some(model) => {
                let wall = match self.controllers[i].shape {
                    ColliderShape::Hull { wall, .. } => wall,
                    _ => model.radius,
                };
                hull_collider_shape(model, wall)
            }
            None => self.controllers[i].shape,
        };
        let geometry = collider_to_shape_with_model(next_shape, hull.as_deref())?;
        let stand_in_body = self.controllers[i].stand_in_body;
        let mass = self.controllers[i].mass;
        let is_driven = matches!(self.controllers[i].stand_in, StandIn::Driven { .. });
        self.world
            .set_body_geometry(stand_in_body, geometry.clone())
            .map_err(SeamError::Geometry)?;
        if is_driven && let Some(data) = scaled_mass_data(&geometry, mass) {
            self.world.set_mass_data(stand_in_body, data);
        }
        self.controllers[i].shape = next_shape;
        self.controller_hulls[i] = hull;
        Ok(())
    }

    /// Remove controller `entity`, destroying its stand-in (and Driven anchor/joint) in the solver
    /// world. Returns `false` if `entity` is not a controller.
    pub fn remove_controller(&mut self, entity: EntityId) -> bool {
        let Some(i) = self.controller_slot(entity) else {
            return false;
        };
        let c = self.controllers.remove(i);
        self.controller_hulls.remove(i);
        if let Some((anchor, joint)) = c.anchor {
            let _ = self.world.destroy_joint(joint);
            self.world.destroy_body(anchor);
        }
        self.world.destroy_body(c.stand_in_body);
        self.touches.retain(|&(a, b), _| a != entity && b != entity);
        self.kinds.clear();
        self.install_veto();
        true
    }

    /// Remove seam body `entity` and destroy it in the solver world. Returns `false` if `entity`
    /// is not a registered seam body.
    pub fn remove_body(&mut self, entity: EntityId) -> bool {
        let Some(j) = self.body_slot(entity) else {
            return false;
        };
        let b = self.bodies.remove(j);
        self.body_hulls.remove(j);
        self.world.destroy_body(b.body);
        self.touches
            .retain(|&(a, other), _| a != entity && other != entity);
        self.kinds.clear();
        self.install_veto();
        true
    }

    /// Set a controller's velocity (m/s). Returns `false` for an unknown entity.
    pub fn set_controller_velocity(&mut self, entity: EntityId, velocity: Vec3) -> bool {
        self.controller_slot(entity)
            .map(|i| self.controllers[i].velocity = velocity)
            .is_some()
    }

    /// Set a controller's mass (kg, finite and positive); a [`StandIn::Driven`] stand-in takes the
    /// same mass. Call [`Self::refilter`] to re-classify its pairs before the next step (the step
    /// re-filters at its start anyway).
    pub fn set_controller_mass(&mut self, entity: EntityId, mass: f32) -> Result<(), SeamError> {
        if !(mass.is_finite() && mass > 0.0) {
            return Err(SeamError::BadMass(mass));
        }
        if let Some(i) = self.controller_slot(entity) {
            let c = &mut self.controllers[i];
            c.mass = mass;
            let hull = self.controller_hulls[i].as_deref();
            if matches!(c.stand_in, StandIn::Driven { .. })
                && let Ok(geometry) = collider_to_shape_with_model(c.shape, hull)
                && let Some(data) = scaled_mass_data(&geometry, mass)
            {
                self.world.set_mass_data(c.stand_in_body, data);
            }
        }
        Ok(())
    }

    /// Teleport a controller (its stand-in follows on the next step without a velocity).
    pub fn set_controller_pose(&mut self, entity: EntityId, position: Vec3, rotation: Quaternion) -> bool {
        let Some(i) = self.controller_slot(entity) else {
            return false;
        };
        let rotation = rotation.normalize();
        let c = &mut self.controllers[i];
        c.position = position;
        c.rotation = rotation;
        let xf = Transform::new(position, rotation);
        let (stand_in, anchor) = (c.stand_in_body, c.anchor);
        self.world.set_body_transform(stand_in, xf, true);
        if let Some((a, _)) = anchor {
            self.world.set_body_transform(a, xf, true);
        }
        true
    }

    /// Re-classify every (controller, body) pair with `hooks` and rebuild the solver's veto table
    /// in one call, waking the bodies whose kind changed. [`Self::step_with_hooks`] runs this at
    /// its start, so it is only needed for a change that must take effect before the next step.
    pub fn refilter<H: SeamHooks + ?Sized>(&mut self, hooks: &mut H) {
        let _span = tracing::trace_span!("phys_seam.refilter").entered();
        let nb = self.bodies.len();
        let mut kinds = Vec::with_capacity(self.controllers.len() * nb);
        for c in &self.controllers {
            for b in &self.bodies {
                let kind = if self.world.is_alive(b.body) {
                    let info = BodyInfo {
                        body: *b,
                        body_type: self.world.body_type(b.body),
                        mass: self.world.mass(b.body),
                    };
                    hooks.pair_kind(c, &info, &self.params)
                } else {
                    PairKind::Obstacle
                };
                kinds.push(kind);
            }
        }
        if self.kinds.len() == kinds.len() {
            for (k, (old, new)) in self.kinds.iter().zip(&kinds).enumerate() {
                let body = self.bodies[k % nb.max(1)].body;
                if old != new && self.world.is_alive(body) && self.world.body_type(body) == BodyType::Dynamic
                {
                    self.world.wake_body(body);
                }
            }
        }
        self.kinds = kinds;
        self.install_veto();
    }

    fn install_veto(&mut self) {
        let n = self.world.body_count();
        let mut table = VetoTable {
            stand_in: vec![-1; n],
            body: vec![-1; n],
            push: Vec::with_capacity(self.kinds.len()),
            bodies: self.bodies.len(),
        };
        for (i, c) in self.controllers.iter().enumerate() {
            if let Some(s) = table.stand_in.get_mut(c.stand_in_body.index()) {
                *s = i as i32;
            }
        }
        for (j, b) in self.bodies.iter().enumerate() {
            if let Some(s) = table.body.get_mut(b.body.index()) {
                *s = j as i32;
            }
        }
        table.push.extend(self.kinds.iter().map(|&k| k == PairKind::Push));
        let table = Arc::new(table);
        self.world
            .set_pre_solve(Some(move |a: BodyId, b: BodyId, _p: Vec3, _n: Vec3| {
                table.allow(a, b)
            }));
    }

    /// [`Self::step_with_hooks`] with [`DefaultSeamHooks`].
    pub fn step<S: ContactStatics + ?Sized>(&mut self, dt: f32, statics: &S) -> SeamStepStats {
        self.step_with_hooks(dt, statics, &mut DefaultSeamHooks)
    }

    /// Advance controllers and solver by `dt` seconds in the tick order of the module docs.
    pub fn step_with_hooks<S, H>(&mut self, dt: f32, statics: &S, hooks: &mut H) -> SeamStepStats
    where
        S: ContactStatics + ?Sized,
        H: SeamHooks + ?Sized,
    {
        self.step_with_driver(dt, statics, hooks, &mut LinearDriver)
    }

    /// Advance controllers and solver by `dt` seconds, delegating each controller's movement step
    /// between step 2 (pending push reaction) and step 3 (controller contact pipeline) to `driver`
    /// (ADR-15574).
    pub fn step_with_driver<S, H, D>(
        &mut self,
        dt: f32,
        statics: &S,
        hooks: &mut H,
        driver: &mut D,
    ) -> SeamStepStats
    where
        S: ContactStatics + ?Sized,
        H: SeamHooks + ?Sized,
        D: ControllerDriver + ?Sized,
    {
        let _span = tracing::trace_span!("phys_seam.step", controllers = self.controllers.len()).entered();
        let mut stats = SeamStepStats::default();
        self.events.clear();
        if !(dt.is_finite() && dt > 0.0) {
            return stats;
        }

        // 1. Re-filter.
        self.refilter(hooks);
        stats.push_pairs = self.kinds.iter().filter(|&&k| k == PairKind::Push).count();
        stats.obstacle_pairs = self.kinds.len() - stats.push_pairs;

        // 2. Reactions due.
        let mut reactions = Vec::with_capacity(self.controllers.len());
        for c in &mut self.controllers {
            let dv = if c.mass > 0.0 && c.pending != Vec3::ZERO {
                c.pending.scale(1.0 / c.mass)
            } else {
                Vec3::ZERO
            };
            c.velocity = c.velocity_after_reaction();
            c.pending = Vec3::ZERO;
            reactions.push(dv);
        }

        // 3. Controller motion driver + controller pipeline.
        let mut touched: BTreeMap<(EntityId, EntityId), f32> = BTreeMap::new();
        stats.pipeline = self.run_pipeline_with_driver(dt, statics, hooks, driver, &reactions, &mut touched);

        // 4. Stand-ins.
        let mut stand_in_motion = Vec::with_capacity(self.controllers.len());
        for c in &self.controllers {
            let target = Transform::new(c.position, c.rotation);
            let driven = c.anchor.map_or(c.stand_in_body, |(a, _)| a);
            self.world.set_target_transform(driven, target, dt, true);
            stand_in_motion.push(PreMotion {
                linear: self.world.linear_velocity(c.stand_in_body),
                angular: self.world.angular_velocity(c.stand_in_body),
                center: self.world.center_of_mass(c.stand_in_body),
            });
        }
        // Pre-solve body motion for Push closing speeds: the solver keeps the pre-solve normal
        // velocity only for contacts with restitution, so the seam measures it itself.
        let pre_motion: Vec<PreMotion> = self
            .bodies
            .iter()
            .map(|b| PreMotion {
                linear: self.world.linear_velocity(b.body),
                angular: self.world.angular_velocity(b.body),
                center: self.world.center_of_mass(b.body),
            })
            .collect();

        // 5. Solver.
        self.world.step(dt);

        // 6. Push events.
        for (i, c) in self.controllers.iter().enumerate() {
            if c.stand_in == StandIn::Kinematic {
                let drift =
                    (self.world.linear_velocity(c.stand_in_body) - stand_in_motion[i].linear).length();
                stats.max_stand_in_drift = det_max(stats.max_stand_in_drift, drift);
                let xf = Transform::new(c.position, c.rotation);
                if self.world.transform(c.stand_in_body) != xf {
                    self.world.set_body_transform(c.stand_in_body, xf, false);
                }
            }
        }
        self.read_push_contacts(hooks, &stand_in_motion, &pre_motion, &mut stats, &mut touched);

        // Touch streaks end for pairs that did not touch this tick.
        self.touches.retain(|k, _| touched.contains_key(k));
        for (k, v) in touched {
            self.touches.entry(k).or_insert(v);
        }
        for e in &mut self.events {
            let key = Self::touch_key(&self.controllers, e);
            if let Some(&c) = self.touches.get(&key) {
                e.closing_speed = c;
            }
        }
        let threshold = self.params.event_threshold;
        self.events.retain(|e| e.impulse.length() > threshold);
        self.events.sort_by_key(|e| (e.kind, e.a, e.b));
        stats
    }

    /// The touch-streak key of an event: (controller, other) with the controller first.
    fn touch_key(controllers: &[Controller], e: &SeamEvent) -> (EntityId, EntityId) {
        if controllers.binary_search_by(|c| c.entity.cmp(&e.a)).is_ok() {
            (e.a, e.b)
        } else {
            (e.b, e.a)
        }
    }

    fn run_pipeline_with_driver<S, H, D>(
        &mut self,
        dt: f32,
        statics: &S,
        hooks: &mut H,
        driver: &mut D,
        reactions: &[Vec3],
        touched: &mut BTreeMap<(EntityId, EntityId), f32>,
    ) -> CollisionStats
    where
        S: ContactStatics + ?Sized,
        H: SeamHooks + ?Sized,
        D: ControllerDriver + ?Sized,
    {
        let nb = self.bodies.len();
        let mut list: Vec<CollideBody<Tag>> = Vec::with_capacity(self.controllers.len() + nb);
        let mut target_rotations = Vec::with_capacity(self.controllers.len());
        for (i, c) in self.controllers.iter().enumerate() {
            let proposal = driver.drive_controller(c, reactions[i], dt);
            let (target_pos, target_rot, velocity) = match proposal {
                Some(p) => (p.position, p.rotation.normalize(), p.velocity),
                None => (c.position + c.velocity.scale(dt), c.rotation, c.velocity),
            };
            target_rotations.push(target_rot);
            let basis = basis_from_mat3(target_rot.to_matrix());
            let mut body = CollideBody::new(
                c.entity,
                c.position,
                basis,
                c.shape,
                c.mass,
                true,
                Tag::Controller(i),
            );
            body.velocity = velocity;
            body.position = target_pos;
            body.update_bounds();
            list.push(body);
        }
        for (j, b) in self.bodies.iter().enumerate() {
            let obstacle =
                (0..self.controllers.len()).any(|i| self.kinds.get(i * nb + j) == Some(&PairKind::Obstacle));
            if !obstacle || !self.world.is_alive(b.body) {
                continue;
            }
            let basis = basis_from_mat3(self.world.rotation(b.body).to_matrix());
            let mass = self.world.mass(b.body);
            let mut body = CollideBody::new(
                b.entity,
                self.world.position(b.body),
                basis,
                b.shape,
                mass,
                false,
                Tag::Body(j),
            );
            body.velocity = self.world.linear_velocity(b.body);
            list.push(body);
        }
        let mut ph = PipelineHooks {
            kinds: &self.kinds,
            bodies: nb,
            params: &self.params,
            controller_hulls: &self.controller_hulls,
            body_hulls: &self.body_hulls,
            wall: BTreeMap::new(),
        };
        let stats = step_contacts(
            &mut list,
            statics,
            &self.params.pipeline,
            &mut ph,
            &mut self.scratch,
        );
        let wall = ph.wall;
        for body in &list {
            if let Tag::Controller(i) = body.user {
                let c = &mut self.controllers[i];
                c.position = body.position;
                c.rotation = target_rotations[i];
                c.velocity = body.velocity;
                driver.after_controller_contacts(c, c.position, c.velocity);
            }
        }

        // Records name (lower, higher) entity ids; find each pair's tags back by entity.
        let tag_of = |e: EntityId| -> Option<Tag> {
            if let Ok(i) = self.controllers.binary_search_by(|c| c.entity.cmp(&e)) {
                Some(Tag::Controller(i))
            } else {
                self.bodies
                    .binary_search_by(|b| b.entity.cmp(&e))
                    .ok()
                    .map(Tag::Body)
            }
        };
        let mut done: BTreeMap<(usize, usize), ()> = BTreeMap::new();
        for r in self.scratch.records() {
            let (Some(ta), Some(tb)) = (tag_of(r.a), tag_of(r.b)) else {
                continue;
            };
            match PipelineHooks::split(ta, tb) {
                Some((c, j, ctrl_is_a)) => {
                    let Some(&jc) = wall.get(&(c, j)) else {
                        continue;
                    };
                    done.insert((c, j), ());
                    hooks.obstacle_reaction(&mut self.world, self.bodies[j].body, -jc, r.point);
                    let impulse = if ctrl_is_a { -jc } else { jc };
                    let normal_impulse = impulse.dot(r.normal);
                    self.events.push(SeamEvent {
                        kind: EventKind::Obstacle,
                        a: r.a,
                        b: r.b,
                        impulse,
                        normal_impulse,
                        friction_impulse: impulse - r.normal.scale(normal_impulse),
                        point: r.point,
                        normal: r.normal,
                        closing_speed: r.closing_speed,
                    });
                    let ce = self.controllers[c].entity;
                    touched.insert((ce, self.bodies[j].entity), r.closing_speed);
                }
                None => {
                    if r.normal_impulse <= 0.0 {
                        continue;
                    }
                    let impulse = r.normal.scale(r.normal_impulse);
                    self.events.push(SeamEvent {
                        kind: EventKind::ControllerPair,
                        a: r.a,
                        b: r.b,
                        impulse,
                        normal_impulse: r.normal_impulse,
                        friction_impulse: Vec3::ZERO,
                        point: r.point,
                        normal: r.normal,
                        closing_speed: r.closing_speed,
                    });
                    touched.insert((r.a, r.b), r.closing_speed);
                }
            }
        }
        // A wall impulse without a record still owes its body the reaction, at the center of mass.
        for (&(c, j), &jc) in &wall {
            if done.contains_key(&(c, j)) {
                continue;
            }
            let body = self.bodies[j].body;
            let at = self.world.center_of_mass(body);
            hooks.obstacle_reaction(&mut self.world, body, -jc, at);
        }
        stats
    }

    fn read_push_contacts<H: SeamHooks + ?Sized>(
        &mut self,
        hooks: &mut H,
        stand_in_motion: &[PreMotion],
        pre_motion: &[PreMotion],
        stats: &mut SeamStepStats,
        touched: &mut BTreeMap<(EntityId, EntityId), f32>,
    ) {
        let nb = self.bodies.len();
        // Integer clamp first, cast on its own line: the det-scan order rule reads `max` beside a
        // float cast as a float `max`.
        let substep_count = self.world.def().substeps.max(1);
        let substeps = substep_count as f32;
        let mut reactions = Vec::new();
        for (i, c) in self.controllers.iter().enumerate() {
            for (j, b) in self.bodies.iter().enumerate() {
                if self.kinds.get(i * nb + j) != Some(&PairKind::Push) {
                    continue;
                }
                let mut normal_sum = Vec3::ZERO;
                let mut friction_sum = Vec3::ZERO;
                let mut weighted = Vec3::ZERO;
                let mut weight = 0.0f32;
                let mut first_point = None;
                let mut closing = 0.0f32;
                let mut depth = 0.0f32;
                let pre_s = stand_in_motion.get(i).copied();
                let pre = pre_motion.get(j).copied();
                for (n, m, stand_in_first) in oriented_manifolds(&self.world, c.stand_in_body, b.body) {
                    let owner = if stand_in_first { c.stand_in_body } else { b.body };
                    let origin = self.world.center_of_mass(owner);
                    for p in m.points() {
                        depth = det_max(depth, -p.separation);
                        normal_sum += n.scale(p.total_normal_impulse);
                        let at = origin + p.anchor_a;
                        if let Some(pre) = pre {
                            // `n` points from the stand-in toward the body: closing is the body's
                            // pre-solve point velocity relative to the stand-in, into the stand-in.
                            let v_body = pre.linear + pre.angular.cross(at - pre.center);
                            let v_stand_in = match pre_s {
                                Some(ps) if ps.angular != Vec3::ZERO => {
                                    ps.linear + ps.angular.cross(at - ps.center)
                                }
                                Some(ps) => ps.linear,
                                None => Vec3::ZERO,
                            };
                            closing = det_max(closing, -n.dot(v_body - v_stand_in));
                        }
                        first_point.get_or_insert(at);
                        if p.total_normal_impulse > 0.0 {
                            weighted += at.scale(p.total_normal_impulse);
                            weight += p.total_normal_impulse;
                        }
                    }
                    // The friction accumulator holds the last substep only; zero with the default
                    // frictionless stand-in, an estimate otherwise.
                    let f = if stand_in_first {
                        m.friction_impulse
                    } else {
                        -m.friction_impulse
                    };
                    friction_sum += f.scale(substeps);
                }
                stats.max_push_depth = det_max(stats.max_push_depth, depth);
                let impulse = normal_sum + friction_sum;
                // A NaN impulse also fails `> 0.0` and is skipped.
                if impulse.length_squared().partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
                    continue;
                }
                stats.push_contacts += 1;
                let point = if weight > 0.0 {
                    weighted.scale(1.0 / weight)
                } else {
                    first_point.unwrap_or_else(|| self.world.center_of_mass(b.body))
                };
                let nlen = normal_sum.length();
                let normal = if nlen > 0.0 {
                    normal_sum.scale(1.0 / nlen)
                } else {
                    Vec3::ZERO
                };
                // `impulse` is what the stand-in (controller) gave the body.
                let (a, bb, on_b, nrm) = if c.entity < b.entity {
                    (c.entity, b.entity, impulse, normal)
                } else {
                    (b.entity, c.entity, -impulse, -normal)
                };
                let normal_impulse = on_b.dot(nrm);
                let event = SeamEvent {
                    kind: EventKind::Push,
                    a,
                    b: bb,
                    impulse: on_b,
                    normal_impulse,
                    friction_impulse: on_b - nrm.scale(normal_impulse),
                    point,
                    normal: nrm,
                    closing_speed: closing,
                };
                touched.insert((c.entity, b.entity), closing);
                reactions.push((i, event));
            }
        }
        for (i, event) in reactions {
            let r = hooks.push_reaction(&self.controllers[i], &event);
            if r.is_finite() {
                self.controllers[i].pending += r;
            }
            self.events.push(event);
        }
    }
}
