// SPDX-License-Identifier: MPL-2.0
//! Client-side contact prediction for pushed replicated rigid bodies (spec 73 § 6.5, ADR-16963).
//!
//! Opt-in per [`ReplicatedBody`] (`predict == true`). Props touched or pre-swept by the client's
//! locally controlled character or vehicle, plus contacting opt-in neighbors up to
//! [`BodyPredictionPolicy::depth`] (capped at [`BodyPredictionPolicy::cap`]), enter a client-side
//! `PhysicsPrediction` world (`Mode::Strict`) stepped selectively via `World::step_body_subset`.
//! Props outside the set remain kinematic proxies (`BodyType::Kinematic`) moved with
//! `set_target_transform`. Authoritative server snapshots reconcile the set through bit-exact
//! checkpoints and replay, and `CorrectionSmoother` blends entry, reconcile and exit transitions
//! so drawn poses never snap.
//!
//! A networked character pushes an opt-in prop by the same rule on both sides
//! (`character_contacts`, `joint_push_impulse`): one impulse along the horizontal contact normal at
//! the prop's center of mass that gives the prop at most the character's speed. All characters that push
//! a prop in one tick are solved together, so the result does not depend on their order. The server
//! therefore takes these props out of rapier's own character push, which spreads one impulse per
//! contact point and can send a light prop off at more than twice the character's speed.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::math::{Mat3, Quat, Vec3};
use regia_net::interp::NetSnapshotBuffer;
use regia_net::predict::{PredictionState, add_predicted_systems, tick_step_seconds_of};
use regia_net::replication::NetVelocity;
use regia_net::{
    BodyPredictionCandidate, BodyPredictionPolicy, BodyPredictionPolicyError, BodyPredictionRefusal,
    BodySetMember, NetMode, NetRole, NetSet, select_body_prediction_set,
};
use regia_physics::contact_query::shape_closest_points;
use regia_physics::prediction::{
    PhysicsPrediction, PredictedBodySpec, SmoothingSettings, WorldCheckpoint, phys_shape_from_collider,
};
use regia_physics::{
    BodyKind, Collider, ColliderShape, PhysicsSettings, PhysicsStep, PhysicsWorld, RigidBody,
    RigidBodyHandle, ShapeAxis,
};
use regia_scene::Transform;

use crate::character::{CharacterInput, CharacterMovement, CharacterState, MoveResult};
use crate::net_character::{NetCharacter, NetCharacterPredictSet};
use crate::net_vehicle::{NetVehicle, NetVehicleSeatSet, NetVehicleState};

use super::{ReplicatedBody, is_server};

/// A world position and rotation.
type Pose = (Vec3, Quat);

/// One body's authoritative pose, and its velocity when the server replicates one.
type ServerBodyState = (Vec3, Quat, Option<Vec3>);

/// Maximum ticks of checkpoint + input history kept for rollback and exact replay.
const HISTORY_CAP: usize = 64;
/// Position disagreement threshold against server state before rolling back, meters.
const RECONCILE_POS_TOL_M: f32 = 0.008;
/// Rotation disagreement threshold against server state before rolling back, radians.
const RECONCILE_ROT_TOL_RAD: f32 = 0.008;
/// Linear velocity disagreement threshold against server state before rolling back, m/s.
const RECONCILE_VEL_TOL_MPS: f32 = 0.08;
/// Smoothing residual below which an exiting prop hands full control back to proxy interpolation.
const SMOOTH_DONE_EPS_M: f32 = 1e-5;
/// Speed towards a prop below which a character does not push it, m/s.
const PUSH_SPEED_MIN_MPS: f32 = 0.05;
/// Distance past the character's skin width that still counts as touching, meters.
const PUSH_CONTACT_SLACK_M: f32 = 0.005;
/// Smallest horizontal part of a unit contact normal that pushes: a steeper contact is the ground
/// under the character or something above its head.
const PUSH_NORMAL_HORIZONTAL_MIN: f32 = 0.5;
/// Offset between the drawn and the simulated pose at which a prop that moves towards its drawn pose
/// spends all of that motion on closing the offset, meters. Below it the share is proportional.
const OFFSET_ABSORB_FULL_M: f32 = 0.05;
/// A large offset closes by at least this share of its length per tick, about the pace of the default
/// blend time, up to [`OFFSET_CLOSE_MAX_M`].
const OFFSET_CLOSE_SHARE: f32 = 0.08;
/// Most a large offset closes per tick for its length alone, meters: a brisk walk at 60 Hz. Without it
/// an offset of half a meter would close in visible jumps.
const OFFSET_CLOSE_MAX_M: f32 = 0.025;
/// External-motion threshold for pre-entry server snapshots, meters.
const PRE_ENTRY_MOVE_TOL_M: f32 = 0.02;

/// System set in [`regia_net::predict::PredictedUpdate`] containing the pushed-prop prediction
/// step, ordered after character and vehicle prediction steps.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NetBodyPredictSet;

/// Client pushed-prop prediction tuning (`net.set_body_prediction`, ADR-16963).
#[derive(Resource, Debug, Clone, Copy, PartialEq)]
pub struct NetBodyPredictionSettings {
    /// Core cap, contact-graph hop depth and quiet-tick exit threshold.
    pub policy: BodyPredictionPolicy,
    /// Pre-contact sweep lookahead margin in meters.
    pub sweep_margin_m: f32,
    /// Contact-graph neighbor expansion margin in meters.
    pub neighbor_margin_m: f32,
    /// Linear speed below which a prop counts as quiet, m/s.
    pub quiet_linear_speed: f32,
    /// Angular speed below which a prop counts as quiet, rad/s.
    pub quiet_angular_speed: f32,
    /// Base correction per fixed step in meters. Larger offsets also use a proportional drain (ADR-17083).
    pub max_visual_step_m: f32,
    /// Base blend duration in seconds for `CorrectionSmoother`.
    pub smooth_blend_seconds: f32,
    /// Distance above which the smoother snaps, meters.
    pub snap_distance_m: f32,
}

impl Default for NetBodyPredictionSettings {
    fn default() -> Self {
        Self {
            policy: BodyPredictionPolicy::default(),
            sweep_margin_m: 0.15,
            neighbor_margin_m: 0.08,
            quiet_linear_speed: 0.05,
            quiet_angular_speed: 0.05,
            max_visual_step_m: 0.004,
            smooth_blend_seconds: 0.20,
            snap_distance_m: 2.0,
        }
    }
}

/// Cumulative client pushed-prop prediction telemetry (agent `net.bodies`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetBodyPredictionStats {
    /// Props admitted into the prediction set.
    pub entries: u64,
    /// Props returned from the prediction set to kinematic proxies.
    pub exits: u64,
    /// Reconcile rollbacks run over the prediction set.
    pub rollbacks: u64,
    /// Total subset ticks replayed across rollbacks.
    pub replayed_ticks: u64,
    /// Cumulative per-tick prop refusals.
    pub refusals_total: u64,
    /// Peak simultaneously predicted prop count.
    pub max_set_size: u32,
    /// Props refused on the latest tick.
    pub last_refused: u32,
}

/// One pusher-to-prop contact or pre-contact sweep event for the current predicted tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PusherContact {
    /// Locally controlled character or vehicle pushing.
    pub pusher: Entity,
    /// Touched or pre-swept replicated prop.
    pub prop: Entity,
    /// Pusher world position, meters.
    pub pusher_pos: Vec3,
    /// Pusher desired/actual velocity, m/s.
    pub pusher_vel: Vec3,
    /// Pusher mass, kg.
    pub pusher_mass: f32,
    /// Contact point in world space, meters.
    pub contact_point: Vec3,
    /// Push direction unit vector pointing toward the prop.
    pub push_normal: Vec3,
    /// `true` on actual collision contact; `false` on pre-contact sweep lookahead only.
    pub direct_contact: bool,
}

/// Per-tick contact feed populated by locally predicted characters and vehicles.
#[derive(Resource, Debug, Clone, Default)]
pub struct NetBodyContactFeed {
    /// Predicted tick these contacts belong to.
    pub tick: u32,
    /// Locally controlled pushers and their world positions.
    pub pushers: Vec<(Entity, Vec3)>,
    /// Deterministic list of pusher contacts on this tick.
    pub contacts: Vec<PusherContact>,
}

/// Per-prop telemetry returned to [`super::net_body_report`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BodyTelemetry {
    /// Whether the prop is currently simulated dynamically in the prediction set.
    pub in_set: bool,
    /// Consecutive ticks in the prediction set (0 when not predicted).
    pub ticks_in_set: u32,
    /// Last reconciliation or transition correction distance, meters.
    pub last_correction_m: f32,
    /// Predicted linear velocity while in the set.
    pub predicted_velocity: Option<Vec3>,
    /// Refusal reason when not admitted or evicted.
    pub refused: Option<BodyPredictionRefusal>,
}

/// Direct push contact recorded inside one [`TickRecord`] for deterministic replay.
#[derive(Debug, Clone, Copy)]
struct DirectPushInput {
    prop: Entity,
    push_normal: Vec3,
    pusher_mass: f32,
    pusher_vel: Vec3,
}

impl From<PusherContact> for DirectPushInput {
    fn from(contact: PusherContact) -> Self {
        Self {
            prop: contact.prop,
            push_normal: contact.push_normal,
            pusher_mass: contact.pusher_mass,
            pusher_vel: contact.pusher_vel,
        }
    }
}

/// Recorded simulated pose and velocity of one active body at the end of a tick.
#[derive(Debug, Clone, Copy)]
struct RecordedBodyState {
    position: Vec3,
    rotation: Quat,
    linear_velocity: Vec3,
}

/// One tick's recorded inputs and bit-exact checkpoints for rollback and exact replay.
struct TickRecord {
    dt: f32,
    checkpoint_before: WorldCheckpoint,
    /// Corrections are inputs to this tick. A longer rewind can cross this checkpoint later.
    authority: BTreeMap<Entity, ServerBodyState>,
    entered_specs: Vec<(Entity, PredictedBodySpec)>,
    left_specs: Vec<(Entity, PredictedBodySpec)>,
    spawned_proxies: Vec<(Entity, PredictedBodySpec)>,
    proxy_targets: Vec<(Entity, Vec3, Quat)>,
    pushes: Vec<DirectPushInput>,
    active_set: Vec<Entity>,
    poses_after: BTreeMap<Entity, RecordedBodyState>,
}

/// Per-member bookkeeping kept while an entity is inside the active prediction set.
#[derive(Debug, Clone, Copy)]
struct MemberMeta {
    entered_tick: u32,
    entry_pose: (Vec3, Quat),
}

/// Client pushed-prop prediction state resource.
#[derive(Resource, Default)]
pub struct NetBodyPrediction {
    sim: Option<PhysicsPrediction>,
    synced_statics: BTreeSet<Entity>,
    known_proxies: BTreeSet<Entity>,
    members: BTreeMap<u64, BodySetMember>,
    member_meta: BTreeMap<Entity, MemberMeta>,
    refused: BTreeMap<u64, BodyPredictionRefusal>,
    last_correction_m: BTreeMap<Entity, f32>,
    last_drawn: BTreeMap<Entity, (Vec3, Quat)>,
    pending_exit_smooth: BTreeMap<Entity, (Vec3, Quat)>,
    exiting_smoothed: BTreeSet<Entity>,
    history: BTreeMap<u32, TickRecord>,
    last_stepped_tick: Option<u32>,
    last_reconciled_server_tick: BTreeMap<Entity, u64>,
    resim_dirty_from_tick: Option<u32>,
    stats: NetBodyPredictionStats,
}

impl NetBodyPrediction {
    /// Cumulative counters.
    #[must_use]
    pub fn stats(&self) -> NetBodyPredictionStats {
        self.stats
    }

    /// Per-entity telemetry for `net.bodies`.
    #[must_use]
    pub fn body_telemetry(&self, entity: Entity) -> Option<BodyTelemetry> {
        let id = entity.to_bits();
        let member = self.members.get(&id).copied();
        let refused = self.refused.get(&id).copied();
        let last_corr = self.last_correction_m.get(&entity).copied().unwrap_or(0.0);
        if member.is_none() && refused.is_none() && last_corr == 0.0 {
            return None;
        }
        let predicted_velocity = member
            .and_then(|_| self.sim.as_ref()?.entity_kinematics(entity))
            .map(|(_, _, linvel, _)| linvel);
        Some(BodyTelemetry {
            in_set: member.is_some(),
            ticks_in_set: member.map_or(0, |m| m.ticks_in_set),
            last_correction_m: last_corr,
            predicted_velocity,
            refused,
        })
    }

    /// Number of props refused on the latest tick.
    #[must_use]
    pub fn refused_count(&self) -> usize {
        self.stats.last_refused as usize
    }

    /// The recorded pose of a prop at the start of predicted `tick`: where the tick before left it, or
    /// where it entered the set. `None` when it was not in the set at that tick.
    fn pose_before(&self, entity: Entity, tick: u32) -> Option<(Vec3, Quat)> {
        if let Some(&(position, rotation, _)) = self.history.get(&tick)?.authority.get(&entity) {
            return Some((position, rotation));
        }
        let after = tick
            .checked_sub(1)
            .and_then(|before| self.history.get(&before))
            .and_then(|record| record.poses_after.get(&entity))
            .map(|state| (state.position, state.rotation));
        after.or_else(|| {
            let (_, spec) = self
                .history
                .get(&tick)?
                .entered_specs
                .iter()
                .find(|(entered, _)| *entered == entity)?;
            Some((spec.position, spec.rotation))
        })
    }

    fn is_idle(&self) -> bool {
        self.members.is_empty() && self.pending_exit_smooth.is_empty() && self.exiting_smoothed.is_empty()
    }
}

/// Bit-exact kinematic state of one predicted body for replay verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PredictedBodyPoseBits {
    /// Local ECS entity.
    pub entity: Entity,
    /// Position float bits `[x, y, z]`.
    pub position: [u32; 3],
    /// Orientation quaternion float bits `[x, y, z, w]`.
    pub rotation: [u32; 4],
    /// Linear velocity float bits `[x, y, z]`.
    pub linear_velocity: [u32; 3],
    /// Angular velocity float bits `[x, y, z]`.
    pub angular_velocity: [u32; 3],
}

/// Bit-exact snapshot of the client's predicted prop set at one tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyPredictionReplaySnapshot {
    /// Predicted tick represented.
    pub tick: u32,
    /// Deterministic `regia_phys_core::World::state_hash`.
    pub state_hash: u64,
    /// Sorted per-body kinematic bits.
    pub bodies: Vec<PredictedBodyPoseBits>,
}

/// Returns the active [`BodyPredictionPolicy`] on `world`.
#[must_use]
pub fn body_prediction_policy(world: &World) -> BodyPredictionPolicy {
    world
        .get_resource::<NetBodyPredictionSettings>()
        .map_or_else(BodyPredictionPolicy::default, |s| s.policy)
}

/// Validates and updates the active [`BodyPredictionPolicy`] (`net.set_body_prediction`).
pub fn set_body_prediction(
    world: &mut World,
    policy: BodyPredictionPolicy,
) -> Result<BodyPredictionPolicy, BodyPredictionPolicyError> {
    policy.validate()?;
    world.init_resource::<NetBodyPredictionSettings>();
    world.resource_mut::<NetBodyPredictionSettings>().policy = policy;
    Ok(policy)
}

/// Returns `true` when `entity` is an opt-in client-predicted [`ReplicatedBody`] under an active
/// policy (used by `step_character` so pushing a predicted prop keeps the character's push speed
/// matching the server, while opt-out props remain bit-identical).
#[must_use]
pub(crate) fn is_opt_in_predicted_body(world: &World, entity: Entity) -> bool {
    if is_server(world.get_resource::<NetMode>()) {
        return false;
    }
    if body_prediction_policy(world).cap == 0 {
        return false;
    }
    world.get::<ReplicatedBody>(entity).is_some_and(|rb| rb.predict)
}

/// Returns `true` when any [`ReplicatedBody`] in `world` has `predict == true`.
fn any_opt_in_prop(world: &mut World) -> bool {
    let mut q = world.query::<&ReplicatedBody>();
    q.iter(world).any(|rb| rb.predict)
}

/// Computes world-space `(min, max)` AABB for a shape at `(pos, rot)`.
fn shape_world_aabb(shape: &ColliderShape, pos: Vec3, rot: Quat) -> Option<(Vec3, Vec3)> {
    let half = match *shape {
        ColliderShape::Box { half_extents } => half_extents.abs(),
        ColliderShape::Sphere { radius } => Vec3::splat(radius.abs()),
        ColliderShape::Capsule {
            half_height,
            radius,
            axis,
        } => {
            let r = radius.abs();
            let h = half_height.abs() + r;
            match axis {
                ShapeAxis::X => Vec3::new(h, r, r),
                ShapeAxis::Y => Vec3::new(r, h, r),
                ShapeAxis::Z => Vec3::new(r, r, h),
            }
        }
        ColliderShape::Cylinder {
            half_height,
            radius,
            axis,
        } => {
            let r = radius.abs();
            let h = half_height.abs();
            match axis {
                ShapeAxis::X => Vec3::new(h, r, r),
                ShapeAxis::Y => Vec3::new(r, h, r),
                ShapeAxis::Z => Vec3::new(r, r, h),
            }
        }
        _ => return None,
    };
    let rx = (rot * Vec3::X).abs();
    let ry = (rot * Vec3::Y).abs();
    let rz = (rot * Vec3::Z).abs();
    let world_half = Vec3::new(
        rx.x * half.x + ry.x * half.y + rz.x * half.z,
        rx.y * half.x + ry.y * half.y + rz.y * half.z,
        rx.z * half.x + ry.z * half.y + rz.z * half.z,
    );
    Some((pos - world_half, pos + world_half))
}

fn aabbs_overlap(a: (Vec3, Vec3), b: (Vec3, Vec3), margin: f32) -> bool {
    a.0.x - margin <= b.1.x
        && a.1.x + margin >= b.0.x
        && a.0.y - margin <= b.1.y
        && a.1.y + margin >= b.0.y
        && a.0.z - margin <= b.1.z
        && a.1.z + margin >= b.0.z
}

/// Shortest Euclidean separation between two AABBs (`0.0` when overlapping).
fn aabb_distance(a: (Vec3, Vec3), b: (Vec3, Vec3)) -> f32 {
    let dx = (a.0.x - b.1.x).max(b.0.x - a.1.x).max(0.0);
    let dy = (a.0.y - b.1.y).max(b.0.y - a.1.y).max(0.0);
    let dz = (a.0.z - b.1.z).max(b.0.z - a.1.z).max(0.0);
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn entity_collider_shape(world: &World, entity: Entity) -> Option<ColliderShape> {
    if let Some(col) = world.get::<Collider>(entity) {
        return Some(col.shape.clone());
    }
    world
        .get::<ReplicatedBody>(entity)
        .and_then(|rb| rb.shape.collider_shape())
}

fn build_body_spec(
    world: &World,
    entity: Entity,
    dynamic: bool,
    position: Vec3,
    rotation: Quat,
    linear_velocity: Vec3,
    angular_velocity: Vec3,
) -> Option<PredictedBodySpec> {
    let shape = entity_collider_shape(world, entity)?;
    phys_shape_from_collider(&shape)?;
    let col = world.get::<Collider>(entity);
    let rb = world.get::<RigidBody>(entity);
    Some(PredictedBodySpec {
        shape,
        dynamic,
        position,
        rotation,
        linear_velocity,
        angular_velocity,
        friction: col.map_or(0.5, |c| c.friction),
        restitution: col.map_or(0.0, |c| c.restitution),
        density: col.map_or(1.0, |c| c.density),
        linear_damping: rb.map_or(0.0, |b| b.linear_damping),
        angular_damping: rb.map_or(0.0, |b| b.angular_damping),
        gravity_scale: rb.map_or(1.0, |b| b.gravity_scale),
        can_sleep: rb.is_none_or(|b| b.can_sleep),
    })
}

/// The impulse that brings a prop of `body_mass` moving at `body_vel` up to the pusher's speed along
/// `push_normal`, scaled by the pair's reduced mass. `None` when the prop is already that fast or an
/// input is unusable.
fn push_impulse(
    push_normal: Vec3,
    pusher_mass: f32,
    pusher_vel: Vec3,
    body_vel: Vec3,
    body_mass: f32,
) -> Option<Vec3> {
    let normal = push_normal.normalize_or_zero();
    let usable = |mass: f32| mass.is_finite() && mass > 0.0;
    if normal.length_squared() < 1e-6 || !usable(pusher_mass) || !usable(body_mass) {
        return None;
    }
    let dv = pusher_vel.dot(normal) - body_vel.dot(normal);
    if dv <= 1e-4 {
        return None;
    }
    let m_eff = (pusher_mass * body_mass) / (pusher_mass + body_mass);
    Some(normal * (m_eff * dv))
}

/// Newton steps of [`joint_push_impulse`]. Each step solves one set of pushing characters exactly, and a
/// prop has few of them.
const JOINT_PUSH_STEPS: u32 = 16;

/// The impulse all `pushes` of one tick give one prop of `body_mass` moving at `body_vel`, solved as one
/// perfectly inelastic contact: the new velocity `v` satisfies
/// `body_mass * (v - body_vel) = sum(M_i * max(0, u_i.n_i - v.n_i) * n_i)`.
///
/// One push gives [`push_impulse`]. Pushes the same way never exceed the fastest character, and equal
/// opposite pushes hold the prop still. Applied one after another instead, the last push would decide:
/// a character is much heavier than a light prop.
///
/// The equation is the minimum of a strictly convex function, so `v` is unique; a damped Newton
/// iteration over the set of characters still faster than the prop finds it.
fn joint_push_impulse(pushes: &[DirectPushInput], body_vel: Vec3, body_mass: f32) -> Option<Vec3> {
    if let [only] = pushes {
        return push_impulse(
            only.push_normal,
            only.pusher_mass,
            only.pusher_vel,
            body_vel,
            body_mass,
        );
    }
    let usable = |mass: f32| mass.is_finite() && mass > 0.0;
    if !usable(body_mass) {
        return None;
    }
    // (normal, speed along it, mass) of every usable push.
    let rows: Vec<(Vec3, f32, f32)> = pushes
        .iter()
        .filter(|push| usable(push.pusher_mass))
        .map(|push| {
            let normal = push.push_normal.normalize_or_zero();
            (normal, push.pusher_vel.dot(normal), push.pusher_mass)
        })
        .filter(|(normal, _, _)| normal.length_squared() > 0.5)
        .collect();
    let cost = |v: Vec3| {
        rows.iter()
            .map(|&(normal, speed, mass)| {
                let gap = (speed - v.dot(normal)).max(0.0);
                mass * gap * gap
            })
            .sum::<f32>()
            + body_mass * v.distance_squared(body_vel)
    };
    let mut v = body_vel;
    for _ in 0..JOINT_PUSH_STEPS {
        let mut lhs = Mat3::from_diagonal(Vec3::splat(body_mass));
        let mut rhs = body_mass * (body_vel - v);
        for &(normal, speed, mass) in &rows {
            let gap = speed - v.dot(normal);
            if gap > 0.0 {
                let weighted = normal * mass;
                lhs += Mat3::from_cols(weighted * normal.x, weighted * normal.y, weighted * normal.z);
                rhs += weighted * gap;
            }
        }
        let mut step = lhs.inverse() * rhs;
        if !step.is_finite() {
            return None;
        }
        if step.length_squared() <= 1e-10 {
            break;
        }
        let before = cost(v);
        for _ in 0..8 {
            if cost(v + step) <= before {
                break;
            }
            step *= 0.5;
        }
        v += step;
    }
    let change = v - body_vel;
    (change.length_squared() > 1e-8).then_some(change * body_mass)
}

/// Executes one recorded tick deterministically on `sim` (shared by live stepping, server
/// reconciliation replay, and exact rollback verification).
fn execute_tick_record(sim: &mut PhysicsPrediction, record: &TickRecord) {
    for (entity, spec) in &record.entered_specs {
        let _ = sim.upsert_entity_body(*entity, spec);
    }
    for (entity, spec) in &record.left_specs {
        let _ = sim.upsert_entity_body(*entity, spec);
    }
    for (entity, spec) in &record.spawned_proxies {
        let _ = sim.upsert_entity_body(*entity, spec);
    }
    for &(entity, pos, rot) in &record.proxy_targets {
        let _ = sim.set_kinematic_target(entity, pos, rot, record.dt);
    }
    for (&entity, &state) in &record.authority {
        apply_authority(sim, entity, state);
    }
    for pushes in record.pushes.chunk_by(|a, b| a.prop == b.prop) {
        let prop = pushes[0].prop;
        let impulse = sim
            .entity_kinematics(prop)
            .zip(sim.entity_mass(prop))
            .and_then(|((_, _, velocity, _), mass)| joint_push_impulse(pushes, velocity, mass));
        if let Some(impulse) = impulse {
            let _ = sim.apply_entity_impulse(prop, impulse);
        }
    }
    if !record.active_set.is_empty() {
        sim.step_active_subset(record.dt, &record.active_set);
    }
}

/// Ensures `PhysicsPrediction` exists and holds every static level collider from `world`.
fn ensure_sim_and_statics(world: &mut World, settings: NetBodyPredictionSettings, dt: f32) -> bool {
    let gravity = world
        .get_resource::<PhysicsSettings>()
        .map_or(Vec3::new(0.0, -9.81, 0.0), |s| s.gravity);
    let need_init = world
        .get_resource::<NetBodyPrediction>()
        .is_some_and(|p| p.sim.is_none());
    if need_init {
        let smoothing = SmoothingSettings {
            snap_distance: settings.snap_distance_m.max(0.1),
            blend_seconds: settings.smooth_blend_seconds.max(dt),
            ..SmoothingSettings::default()
        };
        let Ok(sim) = PhysicsPrediction::new_strict(gravity, dt, HISTORY_CAP as u32, smoothing) else {
            return false;
        };
        if let Some(mut pred) = world.get_resource_mut::<NetBodyPrediction>() {
            pred.sim = Some(sim);
            pred.synced_statics.clear();
            pred.known_proxies.clear();
        }
    }
    let already_synced: BTreeSet<Entity> = world
        .get_resource::<NetBodyPrediction>()
        .map(|p| p.synced_statics.clone())
        .unwrap_or_default();
    let mut new_statics: Vec<(Entity, ColliderShape, Vec3, Quat, f32, f32)> = {
        let mut q =
            world.query_filtered::<(Entity, &RigidBody, &Collider, &Transform), Without<ReplicatedBody>>();
        q.iter(world)
            .filter(|(e, rb, _, _)| rb.kind == BodyKind::Static && !already_synced.contains(e))
            .map(|(e, _, col, tf)| {
                (
                    e,
                    col.shape.clone(),
                    tf.translation,
                    tf.rotation,
                    col.friction,
                    col.restitution,
                )
            })
            .collect()
    };
    new_statics.sort_unstable_by_key(|(e, _, _, _, _, _)| e.to_bits());
    if !new_statics.is_empty()
        && let Some(mut pred) = world.get_resource_mut::<NetBodyPrediction>()
    {
        let mut added = Vec::new();
        if let Some(sim) = pred.sim.as_mut() {
            for (e, shape, pos, rot, friction, restitution) in new_statics {
                if sim
                    .spawn_static_collider(&shape, pos, rot, friction, restitution)
                    .is_some()
                {
                    added.push(e);
                }
            }
        }
        if !added.is_empty() {
            // Earlier checkpoints lack these static obstacles.
            pred.history.clear();
            pred.synced_statics.extend(added);
        }
    }
    world
        .get_resource::<NetBodyPrediction>()
        .is_some_and(|p| p.sim.is_some())
}

/// Writes an active predicted prop's simulated pose onto ECS `Transform` and updates its kinematic
/// body in `PhysicsWorld` so character sweeps immediately meet it where predicted.
fn sync_simulated_pose_to_world(world: &mut World, entity: Entity, pos: Vec3, rot: Quat) {
    if let Some(mut tf) = world.get_mut::<Transform>(entity) {
        tf.translation = pos;
        tf.rotation = rot;
    }
    if let Some(handle) = world.get::<RigidBodyHandle>(entity).copied()
        && let Some(mut physics) = world.get_resource_mut::<PhysicsWorld>()
        && let Some(rb) = physics.bodies.get_mut(handle.to_handle())
        && rb.is_kinematic()
    {
        rb.set_next_kinematic_position(regia_physics::convert::to_rapier_pose(pos, rot));
    }
}

/// A character as a pusher, after its step of this tick.
struct CharacterPusher {
    entity: Entity,
    /// Where the character stands: the center of its standing capsule.
    position: Vec3,
    /// The faster of how it moves and how it wants to move, horizontal: a character held back by
    /// the prop still pushes at full speed.
    velocity: Vec3,
    mass: f32,
    /// The capsule it swept with, and that capsule's center.
    capsule: ColliderShape,
    center: Vec3,
    radius: f32,
    /// Largest gap that counts as touching, meters.
    touch_gap: f32,
}

impl CharacterPusher {
    fn new(world: &World, entity: Entity, input: &CharacterInput, result: &MoveResult) -> Self {
        let movement = world
            .get::<CharacterMovement>(entity)
            .map(CharacterMovement::sanitized)
            .unwrap_or_default();
        let (crouched, velocity) = world
            .get::<CharacterState>(entity)
            .map_or((false, Vec3::ZERO), |s| (s.crouched, s.velocity));
        let body = world.get::<regia_physics::CharacterBody>(entity);
        let max_speed = if crouched || input.crouch {
            movement.max_walk_speed * movement.crouch_speed_multiplier
        } else if input.sprint {
            movement.max_walk_speed * movement.sprint_speed_multiplier
        } else {
            movement.max_walk_speed
        };
        let wanted = input.move_dir.clamp_length_max(1.0) * max_speed;
        let moving = Vec3::new(velocity.x, 0.0, velocity.z);
        let half_height = if crouched {
            movement.crouch_half_height.clamp(0.0, movement.half_height)
        } else {
            movement.half_height
        };
        let skin = body.map_or_else(|| regia_physics::CharacterBody::default().offset, |b| b.offset);
        Self {
            entity,
            position: result.position,
            velocity: if moving.length_squared() >= wanted.length_squared() {
                moving
            } else {
                wanted
            },
            mass: body.map_or(movement.mass, |b| b.mass),
            capsule: ColliderShape::Capsule {
                half_height,
                radius: movement.radius,
                axis: ShapeAxis::Y,
            },
            // A crouched capsule keeps its feet where the standing one's are.
            center: result.position - Vec3::Y * (movement.half_height - half_height),
            radius: movement.radius,
            touch_gap: skin.max(0.0) + PUSH_CONTACT_SLACK_M,
        }
    }

    /// The horizontal direction this character pushes `prop` in when it touches it. `reported`
    /// marks a prop the sweep hit, which the rest of the move may have left behind by up to `travel`.
    fn push_direction(&self, prop: &PushableProp, reported: bool, travel: f32) -> Option<Vec3> {
        let to_center = Vec3::new(
            prop.position.x - self.position.x,
            0.0,
            prop.position.z - self.position.z,
        )
        .normalize_or_zero();
        let max_gap = self.touch_gap + if reported { travel } else { 0.0 };
        let points = prop.shape.as_ref().and_then(|shape| {
            shape_closest_points(
                &self.capsule,
                (self.center, Quat::IDENTITY),
                shape,
                prop.collider_pose(),
                max_gap,
            )
        });
        let direction = match points {
            Some((on_pusher, on_prop)) => match (on_prop - on_pusher).try_normalize() {
                Some(normal) => {
                    let horizontal = Vec3::new(normal.x, 0.0, normal.z);
                    if horizontal.length() < PUSH_NORMAL_HORIZONTAL_MIN {
                        return None;
                    }
                    horizontal.normalize_or_zero()
                }
                // Overlapping shapes have no gap to take a direction from.
                None => to_center,
            },
            // The sweep hit a shape the point query cannot answer for.
            None if reported && prop.shape.is_none() => to_center,
            None => return None,
        };
        (self.velocity.dot(direction) > PUSH_SPEED_MIN_MPS).then_some(direction)
    }
}

/// A replicated body as [`character_contacts`] sees it.
struct PushableProp {
    entity: Entity,
    position: Vec3,
    rotation: Quat,
    shape: Option<ColliderShape>,
    /// The collider's pose in the body's frame.
    offset: (Vec3, Quat),
}

impl PushableProp {
    fn new(entity: Entity, body: &ReplicatedBody, at: &Transform, collider: Option<&Collider>) -> Self {
        Self {
            entity,
            position: at.translation,
            rotation: at.rotation,
            shape: collider
                .map(|c| c.shape.clone())
                .or_else(|| body.shape.collider_shape()),
            offset: collider.map_or((Vec3::ZERO, Quat::IDENTITY), |c| {
                (c.offset.translation, c.offset.rotation)
            }),
        }
    }

    fn collider_pose(&self) -> (Vec3, Quat) {
        (
            self.position + self.rotation * self.offset.0,
            self.rotation * self.offset.1,
        )
    }
}

/// The contacts of one character with `props`, in the order of `props`: those it touches after its
/// step (`direct_contact`) and those within `sweep_margin` or one step's travel ahead of it.
fn character_contacts(
    pusher: &CharacterPusher,
    props: &[PushableProp],
    result: &MoveResult,
    sweep_margin: f32,
    dt: f32,
) -> Vec<PusherContact> {
    let mut contacts = Vec::new();
    if pusher.velocity.length_squared() <= PUSH_SPEED_MIN_MPS * PUSH_SPEED_MIN_MPS {
        return contacts;
    }
    let ColliderShape::Capsule { half_height, .. } = pusher.capsule else {
        return contacts;
    };
    let half = Vec3::new(pusher.radius, half_height + pusher.radius, pusher.radius);
    let around = (pusher.center - half, pusher.center + half);
    let travel = pusher.velocity.length() * dt;
    for prop in props {
        // The ground under a character is not something it walks into.
        if prop.entity == pusher.entity || result.ground_entity == Some(prop.entity) {
            continue;
        }
        let reported = result.hits.contains(&prop.entity);
        // The boxes are never further apart than the shapes in them.
        let gap = prop.shape.as_ref().and_then(|shape| {
            let (at, rotation) = prop.collider_pose();
            shape_world_aabb(shape, at, rotation).map(|bounds| aabb_distance(around, bounds))
        });
        let near = |limit: f32| gap.is_some_and(|gap| gap <= limit);
        let touching = if reported || near(pusher.touch_gap) {
            pusher.push_direction(prop, reported, travel)
        } else {
            None
        };
        let to_center = Vec3::new(
            prop.position.x - pusher.position.x,
            0.0,
            prop.position.z - pusher.position.z,
        )
        .normalize_or_zero();
        let toward = pusher.velocity.dot(to_center);
        let ahead = toward > PUSH_SPEED_MIN_MPS && near(sweep_margin.max(toward * dt));
        if touching.is_none() && !ahead {
            continue;
        }
        let push_normal = touching.unwrap_or(to_center);
        contacts.push(PusherContact {
            pusher: pusher.entity,
            prop: prop.entity,
            pusher_pos: pusher.position,
            pusher_vel: pusher.velocity,
            pusher_mass: pusher.mass,
            contact_point: pusher.position + push_normal * pusher.radius,
            push_normal,
            direct_contact: touching.is_some(),
        });
    }
    contacts
}

/// Records contacts from a predicted character step into [`NetBodyContactFeed`].
pub fn record_character_contacts(
    world: &mut World,
    entity: Entity,
    input: &CharacterInput,
    result: &MoveResult,
    dt: f32,
) {
    if is_server(world.get_resource::<NetMode>()) {
        return;
    }
    if !world.contains_resource::<NetBodyContactFeed>() {
        return;
    }
    // Fast path: do nothing when no prop has opted into prediction.
    if !any_opt_in_prop(world) {
        return;
    }
    let sweep_margin = world
        .get_resource::<NetBodyPredictionSettings>()
        .copied()
        .unwrap_or_default()
        .sweep_margin_m
        .max(0.0);

    // Collect every replicated body deterministically so both direct hits and pre-contact sweeps
    // are emitted in ascending entity order.
    let mut props: Vec<PushableProp> = {
        let mut q = world.query::<(Entity, &ReplicatedBody, &Transform, Option<&Collider>)>();
        q.iter(world)
            .map(|(e, body, at, collider)| PushableProp::new(e, body, at, collider))
            .collect()
    };
    // Prefer the prediction world's pose for props already in the active set. The prediction world
    // holds the present tick; a character that steps an older tick again met the prop where it was
    // then.
    let replayed = world
        .get_resource::<PredictionState>()
        .filter(|s| s.resimulating)
        .map(|s| s.tick.0);
    if let Some(pred) = world.get_resource::<NetBodyPrediction>() {
        for prop in &mut props {
            let pose = match replayed {
                Some(tick) => pred.pose_before(prop.entity, tick),
                None if pred.members.contains_key(&prop.entity.to_bits()) => pred
                    .sim
                    .as_ref()
                    .and_then(|sim| sim.entity_kinematics(prop.entity))
                    .map(|(position, rotation, _, _)| (position, rotation)),
                None => None,
            };
            if let Some((position, rotation)) = pose {
                prop.position = position;
                prop.rotation = rotation;
            }
        }
    }
    props.sort_unstable_by_key(|p| p.entity.to_bits());

    let pusher = CharacterPusher::new(world, entity, input, result);
    let contacts = character_contacts(&pusher, &props, result, sweep_margin, dt);
    if let Some(mut feed) = world.get_resource_mut::<NetBodyContactFeed>() {
        feed.pushers.push((entity, pusher.position));
        feed.contacts.extend(contacts);
    }
}

/// The bodies of opt-in props on the server while networked characters step: rapier's character
/// push leaves them out, and [`end_server_pushes`] pushes them instead. Empty outside that step.
#[derive(Resource, Debug, Clone, Default)]
pub(crate) struct ServerPushedProps {
    entities: Vec<Entity>,
    bodies: Arc<Vec<RigidBodyHandle>>,
    /// The pushes of the characters stepped so far, in step order.
    pushes: Vec<DirectPushInput>,
}

/// The bodies `character`'s sweep must not push (see [`ServerPushedProps`]).
pub(crate) fn bodies_pushed_by_rule(world: &World, character: Entity) -> Option<Arc<Vec<RigidBodyHandle>>> {
    let props = world.get_resource::<ServerPushedProps>()?;
    (!props.bodies.is_empty() && world.get::<NetCharacter>(character).is_some())
        .then(|| Arc::clone(&props.bodies))
}

/// Fills [`ServerPushedProps`] before the networked characters step.
pub(crate) fn begin_server_pushes(world: &mut World) {
    if !world.contains_resource::<ServerPushedProps>() || !is_server(world.get_resource::<NetMode>()) {
        return;
    }
    let mut rows: Vec<(Entity, RigidBodyHandle)> = {
        let mut q = world.query::<(Entity, &ReplicatedBody, &RigidBody, &RigidBodyHandle)>();
        q.iter(world)
            .filter(|(_, replicated, body, _)| replicated.predict && body.kind == BodyKind::Dynamic)
            .map(|(e, _, _, handle)| (e, *handle))
            .collect()
    };
    if rows.is_empty() {
        return;
    }
    rows.sort_unstable_by_key(|(e, _)| e.to_bits());
    if let Some(mut props) = world.get_resource_mut::<ServerPushedProps>() {
        props.entities = rows.iter().map(|(e, _)| *e).collect();
        props.bodies = Arc::new(rows.iter().map(|(_, handle)| *handle).collect());
    }
}

/// Pushes the opt-in props after the networked characters stepped, by the rule the clients predict
/// with, and empties [`ServerPushedProps`].
pub(crate) fn end_server_pushes(world: &mut World) {
    let mut pushes = match world.get_resource_mut::<ServerPushedProps>() {
        Some(mut props) if !props.entities.is_empty() => std::mem::take(&mut *props).pushes,
        _ => return,
    };
    pushes.sort_by_key(|push| push.prop.to_bits());
    for pushes in pushes.chunk_by(|a, b| a.prop == b.prop) {
        let Some(handle) = world.get::<RigidBodyHandle>(pushes[0].prop).copied() else {
            continue;
        };
        let Some(mut physics) = world.get_resource_mut::<PhysicsWorld>() else {
            return;
        };
        let Some(body) = physics.bodies.get_mut(handle.to_handle()) else {
            continue;
        };
        let moving = regia_physics::convert::from_rapier_vec3(body.linvel());
        if let Some(impulse) = joint_push_impulse(pushes, moving, body.mass()) {
            body.apply_impulse(regia_physics::convert::to_rapier_vec3(impulse), true);
        }
    }
}

/// Records which opt-in props `entity` pushes after its step on the server;
/// [`end_server_pushes`] applies them.
pub(crate) fn push_opt_in_props(
    world: &mut World,
    entity: Entity,
    input: &CharacterInput,
    result: &MoveResult,
    dt: f32,
) {
    let Some(opt_in) = world.get_resource::<ServerPushedProps>() else {
        return;
    };
    let props: Vec<PushableProp> = opt_in
        .entities
        .iter()
        .filter_map(|&e| {
            let body = world.get::<ReplicatedBody>(e)?;
            Some(PushableProp::new(
                e,
                body,
                world.get::<Transform>(e)?,
                world.get::<Collider>(e),
            ))
        })
        .collect();
    if props.is_empty() {
        return;
    }
    let pusher = CharacterPusher::new(world, entity, input, result);
    let pushes = character_contacts(&pusher, &props, result, 0.0, dt)
        .into_iter()
        .filter(|contact| contact.direct_contact)
        .map(DirectPushInput::from);
    if let Some(mut opt_in) = world.get_resource_mut::<ServerPushedProps>() {
        opt_in.pushes.extend(pushes);
    }
}

/// Appends contacts from any locally predicted [`NetVehicle`] pushing an opt-in prop.
fn collect_vehicle_contacts(world: &mut World, settings: NetBodyPredictionSettings, dt: f32) {
    let mut vehicles: Vec<(Entity, Vec3, Quat, Vec3, Option<ColliderShape>)> = {
        let mut q = world.query_filtered::<(
            Entity,
            &NetRole,
            &Transform,
            &NetVehicleState,
            Option<&Collider>,
        ), With<NetVehicle>>();
        q.iter(world)
            .filter(|(_, role, _, _, _)| **role == NetRole::Predicted)
            .map(|(e, _, tf, st, col)| {
                (
                    e,
                    tf.translation,
                    tf.rotation,
                    st.linear_velocity,
                    col.map(|c| c.shape.clone()),
                )
            })
            .collect()
    };
    if vehicles.is_empty() {
        return;
    }
    vehicles.sort_unstable_by_key(|(e, _, _, _, _)| e.to_bits());

    let mut props: Vec<(Entity, Vec3, Quat, Option<ColliderShape>)> = {
        let mut q = world.query::<(Entity, &ReplicatedBody, &Transform, Option<&Collider>)>();
        q.iter(world)
            .map(|(e, rb, tf, col)| {
                let shape = col.map(|c| c.shape.clone()).or_else(|| rb.shape.collider_shape());
                (e, tf.translation, tf.rotation, shape)
            })
            .collect()
    };
    props.sort_unstable_by_key(|(e, _, _, _)| e.to_bits());

    let sweep_margin = settings.sweep_margin_m.max(0.0);
    let mut pushers_out = Vec::new();
    let mut contacts_out = Vec::new();
    for (veh, vpos, vrot, vvel, vshape) in vehicles {
        pushers_out.push((veh, vpos));
        let v_aabb = vshape
            .as_ref()
            .and_then(|s| shape_world_aabb(s, vpos, vrot))
            .unwrap_or((vpos - Vec3::new(1.0, 0.75, 2.2), vpos + Vec3::new(1.0, 0.75, 2.2)));
        let speed = vvel.length();
        if speed <= 0.05 {
            continue;
        }
        for (prop, ppos, prot, pshape) in &props {
            let Some(p_aabb) = pshape.as_ref().and_then(|s| shape_world_aabb(s, *ppos, *prot)) else {
                continue;
            };
            let to_prop = (*ppos - vpos).normalize_or_zero();
            let v_toward = vvel.dot(to_prop);
            if v_toward <= 0.05 {
                continue;
            }
            let gap = aabb_distance(v_aabb, p_aabb);
            let lookahead = sweep_margin.max(v_toward * dt);
            if gap <= lookahead {
                let direct = gap <= (v_toward * dt).clamp(0.02, 0.08);
                contacts_out.push(PusherContact {
                    pusher: veh,
                    prop: *prop,
                    pusher_pos: vpos,
                    pusher_vel: vvel,
                    pusher_mass: 1200.0,
                    contact_point: *ppos,
                    push_normal: to_prop,
                    direct_contact: direct,
                });
            }
        }
    }
    if let Some(mut feed) = world.get_resource_mut::<NetBodyContactFeed>() {
        feed.pushers.extend(pushers_out);
        feed.contacts.extend(contacts_out);
    }
}

/// Puts a prop of the prediction world into a server snapshot's state. The snapshot carries no spin:
/// a prop at rest gets none, a moving one keeps its predicted spin.
fn apply_authority(sim: &mut PhysicsPrediction, entity: Entity, state: ServerBodyState) {
    let (position, rotation, velocity) = state;
    let (linear, angular) = sim
        .entity_kinematics(entity)
        .map_or((Vec3::ZERO, Vec3::ZERO), |(_, _, linear, angular)| {
            (linear, angular)
        });
    let linear = velocity.unwrap_or(linear);
    let angular = if linear.length_squared() < 1e-4 {
        Vec3::ZERO
    } else {
        angular
    };
    let _ = sim.set_entity_kinematics(entity, position, rotation, linear, angular);
}

/// `FixedUpdate` `.after(NetSet::Apply).before(PhysicsStep)`: reconciles active predicted props
/// against authoritative server snapshots, advances smoother presentation, and writes simulated
/// poses onto `Transform` before `PhysicsStep` updates kinematic colliders.
fn reconcile_predicted_bodies(world: &mut World) {
    let _span = tracing::trace_span!(target: "regia_framework", "net_body_reconcile").entered();
    if is_server(world.get_resource::<NetMode>()) {
        return;
    }
    let Some(pred) = world.get_resource::<NetBodyPrediction>() else {
        return;
    };
    // A proxy remains a collision obstacle in the prediction world even while
    // another prop is the only active member.
    let despawned: Vec<Entity> = pred
        .members
        .keys()
        .map(|bits| Entity::from_bits(*bits))
        .chain(pred.known_proxies.iter().copied())
        .filter(|&e| world.get::<ReplicatedBody>(e).is_none())
        .collect();
    let is_idle = pred.is_idle();
    let mut removed_history = None;
    if !despawned.is_empty()
        && let Some(mut pred) = world.get_resource_mut::<NetBodyPrediction>()
    {
        // A snapshot in this update can still match a saved pose. Keep those poses
        // for comparison, but never restore a checkpoint containing a removed collider.
        removed_history = Some(std::mem::take(&mut pred.history));
        pred.resim_dirty_from_tick = None;
        for e in despawned {
            pred.members.remove(&e.to_bits());
            pred.member_meta.remove(&e);
            pred.known_proxies.remove(&e);
            pred.last_drawn.remove(&e);
            pred.last_correction_m.remove(&e);
            pred.pending_exit_smooth.remove(&e);
            pred.exiting_smoothed.remove(&e);
            pred.last_reconciled_server_tick.remove(&e);
            pred.refused.remove(&e.to_bits());
            if let Some(sim) = pred.sim.as_mut() {
                sim.clear_smoother_entity(e);
                sim.remove_entity_body(e);
            }
        }
    }
    if is_idle {
        return;
    }
    let dt = tick_step_seconds_of(world);
    let settings = world
        .get_resource::<NetBodyPredictionSettings>()
        .copied()
        .unwrap_or_default();

    // Collect newest authoritative server snapshots for active predicted props.
    let mut server_states_by_tick: BTreeMap<u32, BTreeMap<Entity, ServerBodyState>> = BTreeMap::new();
    let mut earliest_mismatch_tick: Option<u32> = None;

    {
        let Some(pred) = world.get_resource::<NetBodyPrediction>() else {
            return;
        };
        if let Some(dirty) = pred.resim_dirty_from_tick {
            earliest_mismatch_tick = Some(dirty);
        }
        let history = removed_history.as_ref().unwrap_or(&pred.history);
        let mut active_sorted: Vec<Entity> =
            pred.members.keys().map(|bits| Entity::from_bits(*bits)).collect();
        active_sorted.sort_unstable_by_key(|e| e.to_bits());

        for entity in active_sorted {
            let Some(buf) = world.get::<NetSnapshotBuffer>(entity) else {
                continue;
            };
            let Some(newest) = buf.0.newest() else {
                continue;
            };
            let prev_seen = pred.last_reconciled_server_tick.get(&entity).copied();
            if prev_seen.is_some_and(|t| newest.tick <= t) {
                continue;
            }
            let Ok(server_tick) = u32::try_from(newest.tick) else {
                continue;
            };
            // Server tick `S` holds the state after tick `S - 1`'s impulse stepped in server
            // `PhysicsStep`, which corresponds to client history at tick `S - 1`.
            let meta = pred.member_meta.get(&entity).copied();
            if let Some(m) = meta
                && server_tick <= m.entered_tick
            {
                // Pre-entry server snapshot during the first RTT: ignore unless the server moved
                // the prop externally away from its entry pose.
                if newest.translation.distance(m.entry_pose.0) <= PRE_ENTRY_MOVE_TOL_M {
                    continue;
                }
            }
            let compare_tick = server_tick.saturating_sub(1);
            let mut mismatch = false;
            if let Some(rec) = history.get(&compare_tick)
                && let Some(recorded) = rec.poses_after.get(&entity)
            {
                let pos_err = recorded.position.distance(newest.translation);
                let rot_err = recorded.rotation.angle_between(newest.rotation);
                let vel_err = newest
                    .velocity
                    .map_or(0.0, |v| recorded.linear_velocity.distance(v));
                if pos_err > RECONCILE_POS_TOL_M
                    || rot_err > RECONCILE_ROT_TOL_RAD
                    || vel_err > RECONCILE_VEL_TOL_MPS
                {
                    mismatch = true;
                }
            } else if pred.last_stepped_tick.is_some_and(|cur| server_tick >= cur)
                && let Some(sim) = pred.sim.as_ref()
                && let Some((cur_pos, cur_rot, cur_vel, _)) = sim.entity_kinematics(entity)
            {
                let pos_err = cur_pos.distance(newest.translation);
                let rot_err = cur_rot.angle_between(newest.rotation);
                let vel_err = newest.velocity.map_or(0.0, |v| cur_vel.distance(v));
                if pos_err > RECONCILE_POS_TOL_M
                    || rot_err > RECONCILE_ROT_TOL_RAD
                    || vel_err > RECONCILE_VEL_TOL_MPS
                {
                    mismatch = true;
                }
            }
            if mismatch {
                earliest_mismatch_tick = Some(match earliest_mismatch_tick {
                    Some(prev) => prev.min(server_tick),
                    None => server_tick,
                });
                server_states_by_tick
                    .entry(server_tick)
                    .or_default()
                    .insert(entity, (newest.translation, newest.rotation, newest.velocity));
            }
        }
    }

    // Record the latest observed server tick on each active prop.
    let latest_seen_ticks: Vec<(Entity, u64)> = {
        let active_ids: Vec<Entity> = world
            .get_resource::<NetBodyPrediction>()
            .map(|p| p.members.keys().map(|b| Entity::from_bits(*b)).collect())
            .unwrap_or_default();
        active_ids
            .into_iter()
            .filter_map(|e| {
                let tick = world.get::<NetSnapshotBuffer>(e)?.0.newest()?.tick;
                Some((e, tick))
            })
            .collect()
    };

    // Perform rollback & replay from `earliest_mismatch_tick` if any active prop disagreed.
    if let Some(rollback_tick) = earliest_mismatch_tick {
        // Also collect every active prop's server snapshot matching `rollback_tick` so all active
        // props receive consistent authority at the rewind anchor.
        let anchor_authority = server_states_by_tick.entry(rollback_tick).or_default();
        let active_ids: Vec<Entity> = world
            .get_resource::<NetBodyPrediction>()
            .map(|p| p.members.keys().map(|b| Entity::from_bits(*b)).collect())
            .unwrap_or_default();
        for e in active_ids {
            if anchor_authority.contains_key(&e) {
                continue;
            }
            if let Some(buf) = world.get::<NetSnapshotBuffer>(e)
                && let Some(st) = buf.0.states().find(|s| s.tick == u64::from(rollback_tick))
            {
                anchor_authority.insert(e, (st.translation, st.rotation, st.velocity));
            }
        }

        if let Some(mut pred) = world.get_resource_mut::<NetBodyPrediction>() {
            pred.resim_dirty_from_tick = None;
            let current_tick = pred.last_stepped_tick;
            // Capture shown poses BEFORE mutating `sim`.
            let mut shown_before: BTreeMap<Entity, (Vec3, Quat)> = BTreeMap::new();
            if let Some(sim) = pred.sim.as_ref() {
                for &id in pred.members.keys() {
                    let e = Entity::from_bits(id);
                    if let Some((pos, rot, _, _)) = sim.entity_kinematics(e) {
                        shown_before.insert(e, sim.display_for(e, (pos, rot)));
                    }
                }
            }

            let mut did_rollback = false;
            let mut replayed: u64 = 0;

            let pred = &mut *pred;
            if let (Some(cur), Some(sim)) = (current_tick, pred.sim.as_mut()) {
                if rollback_tick <= cur
                    && let Some(start) = pred.history.get(&rollback_tick)
                    && sim.restore_checkpoint(&start.checkpoint_before).is_ok()
                {
                    let mut complete = true;
                    for (&t, record) in pred.history.range_mut(rollback_tick..=cur) {
                        // Keep authority with the inputs so later rewinds from an earlier
                        // character tick also cross the same corrections.
                        if let Some(states) = server_states_by_tick.remove(&t) {
                            record.authority.extend(
                                states
                                    .into_iter()
                                    .filter(|(e, _)| record.poses_after.contains_key(e)),
                            );
                        }
                        if t != rollback_tick {
                            match sim.capture_checkpoint(u64::from(t.saturating_sub(1))) {
                                Ok(checkpoint) => record.checkpoint_before = checkpoint,
                                Err(_) => complete = false,
                            }
                        }
                        execute_tick_record(sim, record);
                        for (&e, state) in &mut record.poses_after {
                            if let Some((position, rotation, linear_velocity, _)) = sim.entity_kinematics(e) {
                                *state = RecordedBodyState {
                                    position,
                                    rotation,
                                    linear_velocity,
                                };
                            } else {
                                complete = false;
                            }
                        }
                        replayed += 1;
                    }
                    if !complete {
                        pred.history.clear();
                    }
                    did_rollback = true;
                }
                // A correction outside the checkpoint window cannot be reproduced by
                // replaying old inputs. Start a new contiguous window from that state.
                for states in server_states_by_tick.values() {
                    for (&entity, &state) in states {
                        apply_authority(sim, entity, state);
                        pred.history.clear();
                        did_rollback = true;
                    }
                }
            }

            if did_rollback {
                pred.stats.rollbacks += 1;
                pred.stats.replayed_ticks += replayed;
                let mut corrections: Vec<(Entity, f32)> = Vec::new();
                if let Some(sim) = pred.sim.as_mut() {
                    for (&e, &before_pose) in &shown_before {
                        if let Some((after_pos, after_rot, _, _)) = sim.entity_kinematics(e) {
                            let (_, err_m) = sim.smooth_entity_transition(
                                e,
                                before_pose,
                                (after_pos, after_rot),
                                settings.max_visual_step_m,
                                dt,
                            );
                            corrections.push((e, err_m));
                        }
                    }
                }
                for (e, err_m) in corrections {
                    pred.last_correction_m.insert(e, err_m);
                    // Wake quiet counter if server moved the prop noticeably.
                    if err_m > RECONCILE_POS_TOL_M
                        && let Some(member) = pred.members.get_mut(&e.to_bits())
                    {
                        member.quiet_ticks = 0;
                    }
                }
            }
        }
    }

    // Update last seen server ticks, advance smoother by one fixed step, and collect simulated
    // poses to sync onto ECS `Transform` + `PhysicsWorld` kinematic bodies before `PhysicsStep`.
    let mut poses_to_sync: Vec<(Entity, Vec3, Quat)> = Vec::new();
    if let Some(mut pred) = world.get_resource_mut::<NetBodyPrediction>() {
        let pred = &mut *pred;
        for (e, tick) in latest_seen_ticks {
            pred.last_reconciled_server_tick
                .entry(e)
                .and_modify(|prev| *prev = (*prev).max(tick))
                .or_insert(tick);
        }
        if let Some(sim) = pred.sim.as_mut() {
            sim.advance_presentation(dt);
            // Members shorten theirs in the prediction step, where their motion is known. A prop that
            // left the set was quiet, so its offset closes as that of a resting one.
            for &e in &pred.exiting_smoothed {
                let meters =
                    offset_shortening_m(sim.smoother_offset(e), Vec3::ZERO, settings.max_visual_step_m);
                sim.shorten_smoother_offset(e, meters);
            }
            for &id in pred.members.keys() {
                let e = Entity::from_bits(id);
                if let Some((pos, rot, _, _)) = sim.entity_kinematics(e) {
                    poses_to_sync.push((e, pos, rot));
                }
            }
        }
    }
    for (e, pos, rot) in poses_to_sync {
        sync_simulated_pose_to_world(world, e, pos, rot);
    }
}

/// Meters to take off a prop's drawn `offset` (drawn minus simulated position) in a tick in which its
/// simulated pose moved by `motion`, on top of the smoother's own drain of at most `cap` per tick.
///
/// A prop whose prediction is wrong for many ticks, such as one another player blocks, is pulled back
/// by every snapshot and moves forward again in between. Each correction keeps the drawn pose, so with
/// the capped drain alone the drawn pose would run away from the simulated one. Therefore motion
/// towards the drawn pose closes the offset instead of moving the drawn pose, and a large offset
/// closes in proportion to its length, up to [`OFFSET_CLOSE_MAX_M`]. Along the offset the drawn step
/// stays at most the larger of `motion` plus `cap` and that limit.
fn offset_shortening_m(offset: Vec3, motion: Vec3, cap: f32) -> f32 {
    let length = offset.length();
    if !(length > SMOOTH_DONE_EPS_M && motion.is_finite()) {
        return 0.0;
    }
    let towards = motion.dot(offset) / length;
    let share = (length * OFFSET_CLOSE_SHARE).min(OFFSET_CLOSE_MAX_M);
    if towards >= 0.0 {
        (share - cap).max(0.0) + towards * (length / OFFSET_ABSORB_FULL_M).min(1.0)
    } else {
        (share + towards - cap).max(0.0)
    }
}

/// `PredictedUpdate` (after character and vehicle steps): maintains the client's pushed-prop
/// prediction set, applies push impulses, steps active dynamic props via
/// `PhysicsPrediction::step_active_subset`, and saves bit-exact checkpoints.
fn net_body_predict_step(world: &mut World) {
    let _span = tracing::trace_span!(target: "regia_framework", "net_body_predict_step").entered();
    let Some(state) = world.get_resource::<PredictionState>().copied() else {
        return;
    };
    if state.server || is_server(world.get_resource::<NetMode>()) {
        return;
    }
    let is_idle = world
        .get_resource::<NetBodyPrediction>()
        .is_none_or(NetBodyPrediction::is_idle);
    if is_idle && !any_opt_in_prop(world) {
        return;
    }

    let dt = tick_step_seconds_of(world);
    let settings = world
        .get_resource::<NetBodyPredictionSettings>()
        .copied()
        .unwrap_or_default();

    // Scan locally predicted vehicles in addition to characters.
    collect_vehicle_contacts(world, settings, dt);

    // During character-triggered resimulation inside `NetSet::Apply`, update stored push contacts
    // for the replayed tick and defer prop rollback to `reconcile_predicted_bodies`.
    if state.resimulating {
        let feed_contacts = world
            .get_resource::<NetBodyContactFeed>()
            .map(|f| f.contacts.clone())
            .unwrap_or_default();
        if let Some(mut pred) = world.get_resource_mut::<NetBodyPrediction>() {
            let pred = &mut *pred;
            if let Some(rec) = pred.history.get_mut(&state.tick.0) {
                let mut new_pushes: Vec<DirectPushInput> = feed_contacts
                    .iter()
                    .filter(|c| c.direct_contact && rec.poses_after.contains_key(&c.prop))
                    .map(|c| DirectPushInput::from(*c))
                    .collect();
                new_pushes.sort_by_key(|p| p.prop.to_bits());
                let changed = rec.pushes.len() != new_pushes.len()
                    || rec.pushes.iter().zip(&new_pushes).any(|(a, b)| {
                        a.prop != b.prop
                            || a.push_normal.distance(b.push_normal) > 1e-3
                            || a.pusher_vel.distance(b.pusher_vel) > 1e-2
                    });
                if changed {
                    rec.pushes = new_pushes;
                    pred.resim_dirty_from_tick = Some(match pred.resim_dirty_from_tick {
                        Some(prev) => prev.min(state.tick.0),
                        None => state.tick.0,
                    });
                }
            }
        }
        return;
    }

    let tick = state.tick.0;
    let (pushers, contacts) = world
        .get_resource::<NetBodyContactFeed>()
        .map(|f| (f.pushers.clone(), f.contacts.clone()))
        .unwrap_or_default();

    // Gather every replicated prop deterministically.
    struct PropInfo {
        entity: Entity,
        predict: bool,
        pos: Vec3,
        rot: Quat,
        vel: Vec3,
        shape: Option<ColliderShape>,
        supported: bool,
    }
    let mut all_props: Vec<PropInfo> = {
        let mut q = world.query::<(
            Entity,
            &ReplicatedBody,
            &Transform,
            Option<&Collider>,
            Option<&NetVelocity>,
        )>();
        q.iter(world)
            .map(|(entity, rb, tf, col, nv)| {
                let shape = col.map(|c| c.shape.clone()).or_else(|| rb.shape.collider_shape());
                let supported = shape.as_ref().and_then(phys_shape_from_collider).is_some();
                PropInfo {
                    entity,
                    predict: rb.predict,
                    pos: tf.translation,
                    rot: tf.rotation,
                    vel: nv.map_or(Vec3::ZERO, |v| v.0),
                    shape,
                    supported,
                }
            })
            .collect()
    };
    all_props.sort_unstable_by_key(|p| p.entity.to_bits());

    // Read existing set membership and simulated kinematics for props already in the set.
    let existing_members: BTreeMap<u64, BodySetMember> = world
        .get_resource::<NetBodyPrediction>()
        .map(|p| p.members.clone())
        .unwrap_or_default();
    let mut sim_kinematics: BTreeMap<Entity, (Vec3, Quat, Vec3, Vec3)> = BTreeMap::new();
    let mut island_edges: Vec<(u64, u64)> = Vec::new();
    if let Some(pred) = world.get_resource::<NetBodyPrediction>()
        && let Some(sim) = pred.sim.as_ref()
    {
        for &id in existing_members.keys() {
            let e = Entity::from_bits(id);
            if let Some(k) = sim.entity_kinematics(e) {
                sim_kinematics.insert(e, k);
            }
            for neighbor in sim.entity_island_neighbors(e) {
                island_edges.push((id, neighbor.to_bits()));
            }
        }
    }

    // Override position/rotation with simulated pose for props already in the active set.
    for p in &mut all_props {
        if let Some(&(spos, srot, _, _)) = sim_kinematics.get(&p.entity) {
            p.pos = spos;
            p.rot = srot;
        }
    }

    let mut touched_set: BTreeSet<Entity> = BTreeSet::new();
    for c in &contacts {
        touched_set.insert(c.prop);
    }

    // Build candidates, opt-out touched, no-shape touched, and contact-graph edges.
    let mut candidates: Vec<BodyPredictionCandidate> = Vec::new();
    let mut opt_out_touched: Vec<u64> = Vec::new();
    let mut no_shape_touched: Vec<u64> = Vec::new();
    let mut aabbs: Vec<(u64, (Vec3, Vec3))> = Vec::new();
    let mut prop_by_id: BTreeMap<u64, usize> = BTreeMap::new();

    for (idx, p) in all_props.iter().enumerate() {
        let id = p.entity.to_bits();
        prop_by_id.insert(id, idx);
        let direct_touched = touched_set.contains(&p.entity);
        if !p.predict {
            if direct_touched {
                opt_out_touched.push(id);
            }
            continue;
        }
        if !p.supported {
            if direct_touched {
                no_shape_touched.push(id);
            }
            continue;
        }
        let dist_sq = pushers
            .iter()
            .map(|(_, ppos)| p.pos.distance_squared(*ppos))
            .fold(f32::MAX, f32::min);
        let is_quiet = if let Some(&(_, _, lv, av)) = sim_kinematics.get(&p.entity) {
            lv.length() <= settings.quiet_linear_speed && av.length() <= settings.quiet_angular_speed
        } else {
            p.vel.length() <= settings.quiet_linear_speed
        };
        candidates.push(BodyPredictionCandidate {
            id,
            dist_sq,
            direct_touched,
            is_quiet,
        });
        if let Some(ref shape) = p.shape
            && let Some(aabb) = shape_world_aabb(shape, p.pos, p.rot)
        {
            aabbs.push((id, aabb));
        }
    }

    let mut edges = island_edges;
    let margin = settings.neighbor_margin_m.max(0.0);
    for i in 0..aabbs.len() {
        for j in (i + 1)..aabbs.len() {
            if aabbs_overlap(aabbs[i].1, aabbs[j].1, margin) {
                edges.push((aabbs[i].0, aabbs[j].0));
            }
        }
    }

    let selection = select_body_prediction_set(
        &settings.policy,
        &existing_members,
        &candidates,
        &edges,
        &opt_out_touched,
        &no_shape_touched,
    );

    // If nothing is in the set and nothing left, just record refusals and skip stepping.
    if selection.members.is_empty() && selection.left.is_empty() {
        if let Some(mut pred) = world.get_resource_mut::<NetBodyPrediction>() {
            let refused_now = selection.refused.len() as u32;
            pred.stats.last_refused = refused_now;
            pred.stats.refusals_total += u64::from(refused_now);
            pred.refused = selection.refused;
            pred.last_stepped_tick = Some(tick);
        }
        return;
    }

    if !ensure_sim_and_statics(world, settings, dt) {
        return;
    }

    // Build entered, left, spawned proxy, and proxy target lists before mutating `sim`.
    let mut entered_specs: Vec<(Entity, PredictedBodySpec)> = Vec::new();
    let mut entered_meta: Vec<(Entity, (Vec3, Quat))> = Vec::new();
    for &id in &selection.entered {
        let e = Entity::from_bits(id);
        let Some(&idx) = prop_by_id.get(&id) else {
            continue;
        };
        let p = &all_props[idx];
        // Use the exact pose currently drawn so entering never pops.
        let entry_pose = (p.pos, p.rot);
        if let Some(spec) = build_body_spec(world, e, true, p.pos, p.rot, p.vel, Vec3::ZERO) {
            entered_specs.push((e, spec));
            entered_meta.push((e, entry_pose));
        }
    }

    let mut left_specs: Vec<(Entity, PredictedBodySpec)> = Vec::new();
    let mut leaving_shown: Vec<(Entity, (Vec3, Quat))> = Vec::new();
    for &id in &selection.left {
        let e = Entity::from_bits(id);
        let shown = world
            .get_resource::<NetBodyPrediction>()
            .and_then(|pred| {
                pred.last_drawn.get(&e).copied().or_else(|| {
                    let (pos, rot, _, _) = pred.sim.as_ref()?.entity_kinematics(e)?;
                    Some(pred.sim.as_ref()?.display_for(e, (pos, rot)))
                })
            })
            .or_else(|| world.get::<Transform>(e).map(|tf| (tf.translation, tf.rotation)));
        if let Some(shown_pose) = shown {
            leaving_shown.push((e, shown_pose));
        }
        if let Some(tf) = world.get::<Transform>(e).copied()
            && let Some(spec) = build_body_spec(
                world,
                e,
                false,
                tf.translation,
                tf.rotation,
                Vec3::ZERO,
                Vec3::ZERO,
            )
        {
            left_specs.push((e, spec));
        }
    }

    // Mirror non-set proxy props into `sim` as moving kinematic bodies so active props collide
    // against them accurately.
    let known_proxies: BTreeSet<Entity> = world
        .get_resource::<NetBodyPrediction>()
        .map(|p| p.known_proxies.clone())
        .unwrap_or_default();
    let mut spawned_proxies: Vec<(Entity, PredictedBodySpec)> = Vec::new();
    let mut proxy_targets: Vec<(Entity, Vec3, Quat)> = Vec::new();
    if !selection.members.is_empty() {
        for p in &all_props {
            let id = p.entity.to_bits();
            if selection.members.contains_key(&id) || !p.supported {
                continue;
            }
            if !known_proxies.contains(&p.entity)
                && !selection.left.contains(&id)
                && let Some(spec) =
                    build_body_spec(world, p.entity, false, p.pos, p.rot, Vec3::ZERO, Vec3::ZERO)
            {
                spawned_proxies.push((p.entity, spec));
            }
            proxy_targets.push((p.entity, p.pos, p.rot));
        }
    }

    // Build deterministic sorted push inputs for direct contacts targeting active members.
    let mut pushes: Vec<DirectPushInput> = contacts
        .iter()
        .filter(|c| c.direct_contact && selection.members.contains_key(&c.prop.to_bits()))
        .map(|c| DirectPushInput::from(*c))
        .collect();
    pushes.sort_by_key(|p| p.prop.to_bits());

    let active_set: Vec<Entity> = selection
        .members
        .keys()
        .map(|id| Entity::from_bits(*id))
        .collect();

    // Capture checkpoint before stepping, execute the tick, and store `TickRecord`.
    let mut stepped_poses: Vec<(Entity, Vec3, Quat)> = Vec::new();
    if let Some(mut pred) = world.get_resource_mut::<NetBodyPrediction>() {
        // Clear pending exit smooths if a prop re-entered before finishing exit.
        for &(e, entry_pose) in &entered_meta {
            pred.pending_exit_smooth.remove(&e);
            pred.exiting_smoothed.remove(&e);
            pred.known_proxies.remove(&e);
            pred.member_meta.insert(
                e,
                MemberMeta {
                    entered_tick: tick,
                    entry_pose,
                },
            );
        }
        for &(e, shown_pose) in &leaving_shown {
            pred.member_meta.remove(&e);
            pred.pending_exit_smooth.insert(e, shown_pose);
            pred.known_proxies.insert(e);
        }
        for &(e, _) in &spawned_proxies {
            pred.known_proxies.insert(e);
        }

        let checkpoint_before = pred
            .sim
            .as_ref()
            .and_then(|sim| sim.capture_checkpoint(u64::from(tick.saturating_sub(1))).ok());
        if let Some(cp) = checkpoint_before {
            let mut record = TickRecord {
                dt,
                checkpoint_before: cp,
                authority: BTreeMap::new(),
                entered_specs,
                left_specs,
                spawned_proxies,
                proxy_targets,
                pushes,
                active_set: active_set.clone(),
                poses_after: BTreeMap::new(),
            };
            if let Some(sim) = pred.sim.as_mut() {
                execute_tick_record(sim, &record);
                for &e in &active_set {
                    if let Some((pos, rot, linvel, _)) = sim.entity_kinematics(e) {
                        if let Some(&(from, ..)) = sim_kinematics.get(&e) {
                            let meters = offset_shortening_m(
                                sim.smoother_offset(e),
                                pos - from,
                                settings.max_visual_step_m,
                            );
                            sim.shorten_smoother_offset(e, meters);
                        }
                        record.poses_after.insert(
                            e,
                            RecordedBodyState {
                                position: pos,
                                rotation: rot,
                                linear_velocity: linvel,
                            },
                        );
                        stepped_poses.push((e, pos, rot));
                    }
                }
            }
            pred.history.insert(tick, record);
            while pred.history.len() > HISTORY_CAP {
                pred.history.pop_first();
            }
        }

        pred.stats.entries += selection.entered.len() as u64;
        pred.stats.exits += selection.left.len() as u64;
        let refused_now = selection.refused.len() as u32;
        pred.stats.last_refused = refused_now;
        pred.stats.refusals_total += u64::from(refused_now);
        pred.stats.max_set_size = pred.stats.max_set_size.max(selection.members.len() as u32);
        pred.members = selection.members;
        pred.refused = selection.refused;
        pred.last_stepped_tick = Some(tick);
    }

    for (e, pos, rot) in stepped_poses {
        sync_simulated_pose_to_world(world, e, pos, rot);
    }
}

/// `PostUpdate` `.after(NetSet::Interpolate)`: writes visually smoothed poses onto `Transform`
/// for active predicted props and props still blending back to proxy interpolation. Non-set
/// props keep what `net_interpolate` wrote untouched.
fn present_predicted_bodies(world: &mut World) {
    let _span = tracing::trace_span!(target: "regia_framework", "net_body_present").entered();
    if is_server(world.get_resource::<NetMode>()) {
        return;
    }
    let is_idle = world
        .get_resource::<NetBodyPrediction>()
        .is_none_or(NetBodyPrediction::is_idle);
    if is_idle {
        return;
    }
    let dt = tick_step_seconds_of(world);
    let settings = world
        .get_resource::<NetBodyPredictionSettings>()
        .copied()
        .unwrap_or_default();

    // Start exit smoothers using the proxy pose `net_interpolate` just wrote onto `Transform`.
    let pending_exits: Vec<(Entity, Pose)> = world
        .get_resource_mut::<NetBodyPrediction>()
        .map(|mut p| std::mem::take(&mut p.pending_exit_smooth).into_iter().collect())
        .unwrap_or_default();
    let mut exit_targets: Vec<(Entity, Pose, Pose)> = Vec::with_capacity(pending_exits.len());
    for (e, shown_before) in pending_exits {
        if let Some(tf) = world.get::<Transform>(e).copied() {
            exit_targets.push((e, shown_before, (tf.translation, tf.rotation)));
        }
    }

    let mut writes: Vec<(Entity, Vec3, Quat)> = Vec::new();
    let exiting_entities: Vec<Entity> = world
        .get_resource::<NetBodyPrediction>()
        .map(|p| p.exiting_smoothed.iter().copied().collect())
        .unwrap_or_default();
    let mut exiting_proxy_poses: BTreeMap<Entity, (Vec3, Quat)> = BTreeMap::new();
    for e in exiting_entities {
        if let Some(tf) = world.get::<Transform>(e).copied() {
            exiting_proxy_poses.insert(e, (tf.translation, tf.rotation));
        }
    }

    if let Some(mut pred) = world.get_resource_mut::<NetBodyPrediction>() {
        let mut newly_exiting = Vec::new();
        let mut exit_corrections = Vec::new();
        if let Some(sim) = pred.sim.as_mut() {
            for (e, shown_before, proxy_pose) in exit_targets {
                let (_, err_m) =
                    sim.smooth_entity_transition(e, shown_before, proxy_pose, settings.max_visual_step_m, dt);
                exit_corrections.push((e, err_m));
                if sim.smoother_offset_m(e) > SMOOTH_DONE_EPS_M {
                    newly_exiting.push((e, proxy_pose));
                } else {
                    sim.clear_smoother_entity(e);
                }
            }
        }
        for (e, err_m) in exit_corrections {
            pred.last_correction_m.insert(e, err_m);
        }
        for (e, proxy_pose) in newly_exiting {
            pred.exiting_smoothed.insert(e);
            exiting_proxy_poses.insert(e, proxy_pose);
        }

        // Compute displayed poses for all active predicted props.
        let pred = &mut *pred;
        let mut finished_exiting = Vec::new();
        let mut drawn_records: Vec<(Entity, (Vec3, Quat))> = Vec::new();
        if let Some(sim) = pred.sim.as_mut() {
            for &id in pred.members.keys() {
                let e = Entity::from_bits(id);
                if let Some((sim_pos, sim_rot, _, _)) = sim.entity_kinematics(e) {
                    let shown = sim.display_for(e, (sim_pos, sim_rot));
                    writes.push((e, shown.0, shown.1));
                    drawn_records.push((e, shown));
                }
            }
            for &e in &pred.exiting_smoothed {
                let Some(&proxy_pose) = exiting_proxy_poses.get(&e) else {
                    finished_exiting.push(e);
                    continue;
                };
                if sim.smoother_offset_m(e) <= SMOOTH_DONE_EPS_M {
                    sim.clear_smoother_entity(e);
                    finished_exiting.push(e);
                } else {
                    let shown = sim.display_for(e, proxy_pose);
                    writes.push((e, shown.0, shown.1));
                    drawn_records.push((e, shown));
                }
            }
        }
        for e in finished_exiting {
            pred.exiting_smoothed.remove(&e);
            pred.last_drawn.remove(&e);
        }
        for (e, pose) in drawn_records {
            pred.last_drawn.insert(e, pose);
        }
    }

    for (e, pos, rot) in writes {
        if let Some(mut tf) = world.get_mut::<Transform>(e) {
            tf.translation = pos;
            tf.rotation = rot;
        }
    }
}

fn snapshot_from_prediction(pred: &NetBodyPrediction) -> Option<BodyPredictionReplaySnapshot> {
    let sim = pred.sim.as_ref()?;
    let tick = pred.last_stepped_tick?;
    let mut bodies: Vec<PredictedBodyPoseBits> = Vec::with_capacity(pred.members.len());
    for &id in pred.members.keys() {
        let entity = Entity::from_bits(id);
        let (pos, rot, linvel, angvel) = sim.entity_kinematics(entity)?;
        bodies.push(PredictedBodyPoseBits {
            entity,
            position: [pos.x.to_bits(), pos.y.to_bits(), pos.z.to_bits()],
            rotation: [rot.x.to_bits(), rot.y.to_bits(), rot.z.to_bits(), rot.w.to_bits()],
            linear_velocity: [linvel.x.to_bits(), linvel.y.to_bits(), linvel.z.to_bits()],
            angular_velocity: [angvel.x.to_bits(), angvel.y.to_bits(), angvel.z.to_bits()],
        });
    }
    bodies.sort_unstable_by_key(|b| b.entity.to_bits());
    Some(BodyPredictionReplaySnapshot {
        tick,
        state_hash: sim.state_hash(),
        bodies,
    })
}

/// Captures the current bit-exact state of the client's predicted prop world.
#[must_use]
pub fn predicted_body_snapshot(world: &World) -> Option<BodyPredictionReplaySnapshot> {
    let pred = world.get_resource::<NetBodyPrediction>()?;
    snapshot_from_prediction(pred)
}

/// Rolls back the client's predicted prop world by `back_ticks` ticks and replays the exact stored
/// inputs back to the present tick, returning the resulting bit-exact snapshot.
pub fn replay_body_prediction_from(
    world: &mut World,
    back_ticks: u32,
) -> Option<BodyPredictionReplaySnapshot> {
    let mut pred = world.get_resource_mut::<NetBodyPrediction>()?;
    let current_tick = pred.last_stepped_tick?;
    if back_ticks == 0 {
        return snapshot_from_prediction(&pred);
    }
    let first_replay_tick = current_tick.checked_sub(back_ticks)?.checked_add(1)?;
    let pred = &mut *pred;
    let checkpoint = &pred.history.get(&first_replay_tick)?.checkpoint_before;
    let replay_records = pred.history.range(first_replay_tick..=current_tick);
    if replay_records.clone().count() != back_ticks as usize {
        return None;
    }
    let sim = pred.sim.as_mut()?;
    sim.restore_checkpoint(checkpoint).ok()?;
    for (_, record) in replay_records {
        execute_tick_record(sim, record);
    }
    snapshot_from_prediction(pred)
}

/// Reset even when only vehicles run, including a replay of the same tick.
fn begin_body_contacts(state: Res<PredictionState>, mut feed: ResMut<NetBodyContactFeed>) {
    if !state.server {
        feed.tick = state.tick.0;
        feed.pushers.clear();
        feed.contacts.clear();
    }
}

/// Installs the pushed-prop prediction systems onto `app`.
pub(crate) fn install_body_prediction_systems(app: &mut App) {
    app.add_systems(
        FixedUpdate,
        reconcile_predicted_bodies
            .after(NetSet::Apply)
            .before(PhysicsStep),
    )
    .add_systems(PostUpdate, present_predicted_bodies.after(NetSet::Interpolate));
    add_predicted_systems(
        app.world_mut(),
        (
            begin_body_contacts
                .before(NetCharacterPredictSet)
                .before(NetBodyPredictSet),
            net_body_predict_step
                .in_set(NetBodyPredictSet)
                .after(NetCharacterPredictSet)
                .after(NetVehicleSeatSet),
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vehicle_only_tick_discards_previous_contacts() {
        let mut app = App::new();
        install_body_prediction_systems(&mut app);
        let world = app.world_mut();
        world.init_resource::<NetBodyPrediction>();
        world.init_resource::<NetBodyContactFeed>();
        let vehicle = world
            .spawn((
                NetRole::Predicted,
                NetVehicle::default(),
                NetVehicleState::default(),
                Transform::default(),
            ))
            .id();
        world.spawn((
            ReplicatedBody::default().with_prediction(true),
            Transform::default(),
        ));
        for tick in [12, 13, 13] {
            world.resource_mut::<PredictionState>().tick.0 = tick;
            world.run_schedule(regia_net::predict::PredictedUpdate);
            let feed = world.resource::<NetBodyContactFeed>();
            assert_eq!(feed.tick, tick);
            assert_eq!(feed.pushers, [(vehicle, Vec3::ZERO)]);
            assert!(feed.contacts.is_empty());
        }
    }

    #[test]
    fn removed_proxy_leaves_no_obstacle_or_display_state() {
        let mut world = World::new();
        let proxy = world.spawn_empty().id();
        let mut pred = NetBodyPrediction::default();
        pred.known_proxies.insert(proxy);
        pred.last_drawn.insert(proxy, (Vec3::X, Quat::IDENTITY));
        pred.last_correction_m.insert(proxy, 0.03);
        pred.exiting_smoothed.insert(proxy);
        world.insert_resource(pred);
        world.despawn(proxy);
        reconcile_predicted_bodies(&mut world);
        let pred = world.resource::<NetBodyPrediction>();
        assert!(!pred.known_proxies.contains(&proxy));
        assert!(!pred.exiting_smoothed.contains(&proxy));
        assert!(!pred.last_drawn.contains_key(&proxy));
        assert!(!pred.last_correction_m.contains_key(&proxy));
    }

    #[test]
    fn despawning_a_proxy_keeps_the_correction_for_a_surviving_prop() {
        check_snapshot_on_proxy_removal(true);
    }

    #[test]
    fn despawning_a_proxy_preserves_motion_since_a_matching_snapshot() {
        check_snapshot_on_proxy_removal(false);
    }

    fn check_snapshot_on_proxy_removal(mismatch: bool) {
        use crate::net_body::NetBodyShape;
        use regia_net::interp::ProxyState;

        let mut app = App::new();
        install_body_prediction_systems(&mut app);
        let world = app.world_mut();
        world.init_resource::<NetBodyPrediction>();
        world.init_resource::<NetBodyContactFeed>();
        world.spawn((
            NetRole::Predicted,
            NetVehicle::default(),
            NetVehicleState {
                linear_velocity: Vec3::X,
                ..NetVehicleState::default()
            },
            Transform::default(),
        ));
        let ball = ReplicatedBody::with_shape(NetBodyShape::Ball { radius: 0.25 });
        let proxy = world
            .spawn((ball.clone(), Transform::from_translation(Vec3::Z * 5.0)))
            .id();
        let prop = world
            .spawn((ball.with_prediction(true), Transform::from_translation(Vec3::X)))
            .id();
        for tick in 1..=5 {
            world.resource_mut::<PredictionState>().tick.0 = tick;
            world.run_schedule(regia_net::predict::PredictedUpdate);
        }
        let pred = world.resource::<NetBodyPrediction>();
        let sim = pred.sim.as_ref().expect("prediction world");
        assert!(sim.entity_kinematics(proxy).is_some());
        assert!(pred.history[&2].poses_after.contains_key(&prop));

        // The snapshot and despawn arrive in the same packet. Compare against the
        // end of tick 2, even though restoring that checkpoint would revive the proxy.
        let recorded = pred.history[&2].poses_after[&prop];
        let current = sim.entity_kinematics(prop).expect("prop").0;
        assert!(current.distance(recorded.position) > RECONCILE_POS_TOL_M);
        let (translation, rotation, velocity) = if mismatch {
            (Vec3::X + Vec3::Z * 0.25, Quat::IDENTITY, Vec3::ZERO)
        } else {
            (recorded.position, recorded.rotation, recorded.linear_velocity)
        };
        let mut buffer = NetSnapshotBuffer::default();
        buffer.0.push(ProxyState {
            tick: 3,
            translation,
            rotation,
            scale: Vec3::ONE,
            velocity: Some(velocity),
            teleport: false,
            steady: false,
        });
        world.entity_mut(prop).insert(buffer);
        world.despawn(proxy);
        reconcile_predicted_bodies(world);
        let pred = world.resource::<NetBodyPrediction>();
        let sim = pred.sim.as_ref().expect("surviving prediction world");
        assert!(sim.entity_kinematics(proxy).is_none());
        assert!(pred.history.is_empty());
        let expected = if mismatch { translation } else { current };
        assert_eq!(sim.entity_kinematics(prop).expect("prop").0, expected);
        let corrections = u64::from(mismatch);
        assert_eq!(pred.stats.rollbacks, corrections);
        assert_eq!(pred.stats.replayed_ticks, 0);
        reconcile_predicted_bodies(world);
        assert_eq!(world.resource::<NetBodyPrediction>().stats.rollbacks, corrections);
    }

    fn push(normal: Vec3, speed: f32, mass: f32) -> DirectPushInput {
        DirectPushInput {
            prop: Entity::PLACEHOLDER,
            push_normal: normal,
            pusher_mass: mass,
            pusher_vel: normal * speed,
        }
    }

    /// The prop's velocity after `pushes`.
    fn after(pushes: &[DirectPushInput], velocity: Vec3, mass: f32) -> Vec3 {
        velocity + joint_push_impulse(pushes, velocity, mass).unwrap_or(Vec3::ZERO) / mass
    }

    /// Two characters of one mass and speed walk into a crate from opposite sides: it stands still,
    /// whoever is solved first, and however light it is.
    #[test]
    fn equal_opposite_pushes_hold_a_prop() {
        for mass in [0.125, 20.0, 400.0] {
            let (left, right) = (push(Vec3::X, 1.8, 70.0), push(Vec3::NEG_X, 1.8, 70.0));
            for pushes in [[left, right], [right, left]] {
                let still = after(&pushes, Vec3::ZERO, mass);
                assert!(still.length() < 1e-4, "{mass} kg moves at {still}");
                let stopped = after(&pushes, Vec3::X * 1.8, mass);
                let expected = 1.8 * mass / (mass + 140.0);
                assert!(
                    (stopped.x - expected).abs() < 1e-3,
                    "{mass} kg slows to {stopped}, not {expected}"
                );
            }
        }
    }

    /// Several characters on one side bring a prop to the speed of the fastest at most.
    #[test]
    fn pushes_the_same_way_never_exceed_the_fastest() {
        let pushes = [
            push(Vec3::X, 1.0, 70.0),
            push(Vec3::X, 3.0, 70.0),
            push(Vec3::X, 2.0, 70.0),
        ];
        let light = after(&pushes, Vec3::ZERO, 0.125);
        assert!(light.x > 2.9 && light.x <= 3.0, "{light}");
        // 400 kg after one tick is slower than each of them, so all three share the work.
        let heavy = after(&pushes, Vec3::ZERO, 400.0);
        assert!((heavy.x - 70.0 * 6.0 / 610.0).abs() < 1e-3, "{heavy}");
    }

    /// The solved velocity satisfies the contact equation for pushes from any side, in any order.
    #[test]
    fn joint_pushes_solve_the_contact_equation_in_any_order() {
        let side = |x: f32, z: f32| Vec3::new(x, 0.0, z).normalize();
        let mut pushes = vec![
            push(side(1.0, 0.2), 6.0, 70.0),
            push(side(-0.4, 1.0), 2.5, 90.0),
            push(side(0.3, -1.0), 4.0, 50.0),
            push(side(-1.0, -0.1), 1.0, 70.0),
        ];
        for mass in [0.125, 5.0, 300.0] {
            let velocity = Vec3::new(0.5, -1.0, 0.25);
            let first = after(&pushes, velocity, mass);
            let mut momentum = mass * (first - velocity);
            for p in &pushes {
                let gap = (p.pusher_vel - first).dot(p.push_normal).max(0.0);
                momentum -= p.pusher_mass * gap * p.push_normal;
            }
            assert!(momentum.length() < 0.05, "{mass} kg leaves {momentum}");
            assert!((first.y - velocity.y).abs() < 1e-3, "a level push lifts: {first}");
            pushes.reverse();
            let second = after(&pushes, velocity, mass);
            assert!(first.distance(second) < 1e-3, "{first} against {second}");
        }
    }

    /// One push is the plain two-body rule, bit for bit, and a prop that is already as fast gets none.
    #[test]
    fn one_push_is_the_two_body_rule() {
        let one = push(Vec3::X, 1.8, 70.0);
        let impulse = joint_push_impulse(&[one], Vec3::X * 0.3, 20.0);
        assert_eq!(
            impulse,
            push_impulse(one.push_normal, 70.0, one.pusher_vel, Vec3::X * 0.3, 20.0)
        );
        assert_eq!(joint_push_impulse(&[one], Vec3::X * 2.0, 20.0), None);
        assert_eq!(joint_push_impulse(&[one, one], Vec3::X * 2.0, 20.0), None);
        assert_eq!(joint_push_impulse(&[], Vec3::X, 20.0), None);
    }

    /// A prop the server holds still while the client pushes it: every second tick a snapshot takes
    /// back what the client predicted beyond the unacknowledged pushes. The drawn pose neither runs
    /// away nor jumps, and after the push it is back within a second.
    #[test]
    fn drawn_pose_stays_near_a_prop_the_server_holds() {
        const PUSH_TICKS: u32 = 370;
        const LEAD_TICKS: u32 = 10;
        const STEP_M: f32 = 0.025;
        let dt = 1.0 / 60.0;
        let settings = NetBodyPredictionSettings::default();
        let cap = settings.max_visual_step_m;
        let mut sim = PhysicsPrediction::new_strict(
            Vec3::ZERO,
            dt,
            16,
            SmoothingSettings {
                snap_distance: settings.snap_distance_m,
                blend_seconds: settings.smooth_blend_seconds,
                ..SmoothingSettings::default()
            },
        )
        .expect("strict prediction world");
        let prop = Entity::from_bits(7);
        let at = |x: f32| (Vec3::X * x, Quat::IDENTITY);
        let mut x = 0.0f32;
        let mut last = 0.0f32;
        for t in 0..PUSH_TICKS + 60 {
            if t.is_multiple_of(2) {
                let unacknowledged = (t.saturating_sub(LEAD_TICKS)..t).filter(|k| *k < PUSH_TICKS);
                let shown = sim.display_for(prop, at(x));
                x = unacknowledged.count() as f32 * STEP_M;
                let (correction, _) = sim.smooth_entity_transition(prop, shown, at(x), cap, dt);
                assert_ne!(
                    correction,
                    regia_physics::prediction::Correction::Snapped,
                    "tick {t}"
                );
            }
            sim.advance_presentation(dt);
            let motion = if t < PUSH_TICKS { STEP_M } else { 0.0 };
            x += motion;
            let meters = offset_shortening_m(sim.smoother_offset(prop), Vec3::X * motion, cap);
            sim.shorten_smoother_offset(prop, meters);
            let drawn = sim.display_for(prop, at(x)).0.x;
            assert!(
                (drawn - last).abs() <= STEP_M + cap + 1e-4,
                "tick {t}: {last} to {drawn}"
            );
            assert!(
                drawn.abs() < 0.5,
                "tick {t}: drawn {drawn} m from the server's prop"
            );
            last = drawn;
        }
        assert!(last.abs() < 0.01, "{last} m off 1 s after the push");
    }

    /// Motion away from the drawn pose adds nothing to the capped drain while the offset is small, and
    /// a resting prop's small offset keeps the plain drain.
    #[test]
    fn small_offsets_keep_the_capped_drain() {
        let cap = NetBodyPredictionSettings::default().max_visual_step_m;
        let offset = Vec3::X * 0.04;
        assert_eq!(offset_shortening_m(offset, Vec3::ZERO, cap), 0.0);
        assert_eq!(offset_shortening_m(offset, Vec3::X * -0.025, cap), 0.0);
        assert_eq!(offset_shortening_m(Vec3::ZERO, Vec3::X, cap), 0.0);
        let towards = offset_shortening_m(offset, Vec3::X * 0.025, cap);
        assert!((towards - 0.02).abs() < 1e-6, "{towards}");
    }

    /// However long the offset, a resting prop's drawn pose moves by at most the closing limit in a
    /// tick, the smoother's own drain included, and motion towards the drawn pose adds none of its own.
    #[test]
    fn large_offsets_close_at_a_limited_pace() {
        let cap = NetBodyPredictionSettings::default().max_visual_step_m;
        for length in [0.4, 0.8, 1.9] {
            let offset = Vec3::X * length;
            let resting = offset_shortening_m(offset, Vec3::ZERO, cap) + cap;
            assert!((resting - OFFSET_CLOSE_MAX_M).abs() < 1e-6, "{resting}");
            let towards = offset_shortening_m(offset, Vec3::X * 0.03, cap) + cap - 0.03;
            assert!((towards - OFFSET_CLOSE_MAX_M).abs() < 1e-6, "{towards}");
        }
    }
}
