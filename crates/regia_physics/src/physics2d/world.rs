// SPDX-License-Identifier: MPL-2.0
//! `PhysicsWorld2d` backed by `regia_phys_core::World` in planar (2D XY) mode (ADR-15433,
//! ADR-15739), with deterministic generational handles, zero `rapier2d` runtime calls, and thin
//! compatibility views behind the existing `physics2d` API.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Index;

use regia_core::math::{Quat, Vec2};
use regia_ecs::prelude::*;
use regia_phys_core::float::det_max;
use regia_phys_core::geom::planar::{DEFAULT_PLANAR_SLAB, PlanarDef};
use regia_phys_core::hash::StateHash;
use regia_phys_core::joint::JointId;
use regia_phys_core::linalg::{
    Quaternion as CoreQuat, Transform as CoreTransform, Vec3 as CoreVec3, sqrt as core_sqrt,
};
use regia_phys_core::state::DetStateError;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Filter, Material, Mode, MotionLocks, Shape, ShapeDef, World as CoreWorld,
    WorldDef,
};
use regia_scene::Transform;

use crate::components::BodyKind;

use super::joints::{Joint2d, Joint2dKind, RawJoint2dHandle, create_core_joint};
use super::queries::{
    ClosestPoint2d, QueryFilter2d, RaycastHit2d, ShapeCastHit2d, aabb_overlaps_in, closest_point_in,
    point_overlaps_in, raycast_all_in, raycast_in, shape_cast_all_in, shape_cast_in, shape_overlaps_in,
};
use super::shapes::{ColliderShape2d, build_planar_shape, clamp_length_unit};
use super::tilemap::{TileCell2d, TilemapCollider2d, build_tilemap_chunk_shape};
use super::{Collider2d, Collision2d, RigidBody2d, Trigger2d, Velocity2d};

/// Query layer bit for solid (non-sensor) 2D colliders and tilemap chunks.
pub(crate) const LAYER_SOLID: u32 = 1 << 0;
/// Query layer bit for sensor 2D colliders.
pub(crate) const LAYER_SENSOR: u32 = 1 << 1;

/// Raw generational handle identifying a 2D rigid body in [`PhysicsWorld2d`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RawBody2dHandle {
    index: u32,
    generation: u32,
}

impl RawBody2dHandle {
    /// Constructs a handle from raw `(index, generation)` parts.
    #[must_use]
    pub const fn from_raw_parts(index: u32, generation: u32) -> Self {
        Self { index, generation }
    }

    /// Splits the handle into `(index, generation)` parts.
    #[must_use]
    pub const fn into_raw_parts(self) -> (u32, u32) {
        (self.index, self.generation)
    }
}

/// Raw generational handle identifying a 2D collider in [`PhysicsWorld2d`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RawCollider2dHandle {
    index: u32,
    generation: u32,
}

impl RawCollider2dHandle {
    /// Constructs a handle from raw `(index, generation)` parts.
    #[must_use]
    pub const fn from_raw_parts(index: u32, generation: u32) -> Self {
        Self { index, generation }
    }

    /// Splits the handle into `(index, generation)` parts.
    #[must_use]
    pub const fn into_raw_parts(self) -> (u32, u32) {
        (self.index, self.generation)
    }
}

#[inline]
pub(crate) fn pack_collider_handle(handle: RawCollider2dHandle) -> u64 {
    let (idx, generation) = handle.into_raw_parts();
    (u64::from(idx) << 32) | u64::from(generation)
}

#[inline]
pub(crate) fn unpack_collider_handle(packed: u64) -> RawCollider2dHandle {
    RawCollider2dHandle::from_raw_parts((packed >> 32) as u32, packed as u32)
}

/// Deterministic lowest-free-slot generational handle allocator.
#[derive(Default)]
struct HandlePool {
    generations: Vec<u32>,
    free: BTreeSet<u32>,
}

impl HandlePool {
    fn alloc(&mut self) -> (u32, u32) {
        if let Some(&idx) = self.free.iter().next() {
            self.free.remove(&idx);
            let generation = self.generations[idx as usize];
            (idx, generation)
        } else {
            let idx = self.generations.len() as u32;
            self.generations.push(0);
            (idx, 0)
        }
    }

    fn free(&mut self, index: u32) {
        if let Some(slot) = self.generations.get_mut(index as usize) {
            *slot = slot.wrapping_add(1);
            self.free.insert(index);
        }
    }
}

/// 2D complex unit rotation `(re = cos(angle), im = sin(angle))` exposed by compatibility views.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rotation2dView {
    /// Cosine of the Z rotation angle.
    pub re: f32,
    /// Sine of the Z rotation angle.
    pub im: f32,
}

impl Default for Rotation2dView {
    fn default() -> Self {
        Self { re: 1.0, im: 0.0 }
    }
}

impl Rotation2dView {
    /// Builds a normalized 2D rotation from `angle` radians using deterministic sine/cosine.
    #[must_use]
    pub fn from_angle(angle: f32) -> Self {
        let (sin, cos) = regia_core::math::det_sin_cos(angle);
        let n = core_sqrt(sin * sin + cos * cos);
        if n > 0.0 {
            Self {
                re: cos / n,
                im: sin / n,
            }
        } else {
            Self::default()
        }
    }

    /// Sine of the angle.
    #[must_use]
    pub const fn sin(self) -> f32 {
        self.im
    }

    /// Cosine of the angle.
    #[must_use]
    pub const fn cos(self) -> f32 {
        self.re
    }

    /// Angle in radians via deterministic `atan2`.
    #[must_use]
    pub fn angle(self) -> f32 {
        regia_core::math::det_atan2(self.im, self.re)
    }

    /// Rotates a 2D vector by this rotation.
    #[must_use]
    pub fn rotate(self, v: Vec2) -> Vec2 {
        Vec2::new(self.re * v.x - self.im * v.y, self.im * v.x + self.re * v.y)
    }
}

/// 2D axis-aligned bounding box exposed by [`Collider2dView::compute_aabb`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aabb2dView {
    /// Minimum XY corner.
    pub mins: Vec2,
    /// Maximum XY corner.
    pub maxs: Vec2,
}

/// Integration parameters exposed on [`World2dView`] for API compatibility.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IntegrationParameters2d {
    /// Fixed step duration (s) of the most recent step.
    pub dt: f32,
    /// Typical object size in world units (clamped positive by [`PhysicsWorld2d::set_length_unit`]).
    pub length_unit: f32,
}

impl Default for IntegrationParameters2d {
    fn default() -> Self {
        Self {
            dt: 1.0 / 60.0,
            length_unit: 1.0,
        }
    }
}

/// Lightweight read-only snapshot of one 2D rigid body on [`World2dView::bodies`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Body2dView {
    pub(crate) kind: BodyKind,
    pub(crate) translation: Vec2,
    pub(crate) rotation: Rotation2dView,
    pub(crate) linvel: Vec2,
    pub(crate) angvel: f32,
    pub(crate) sleeping: bool,
}

impl Body2dView {
    /// Body world position in XY.
    #[must_use]
    pub const fn translation(&self) -> Vec2 {
        self.translation
    }

    /// Body world rotation about Z.
    #[must_use]
    pub const fn rotation(&self) -> &Rotation2dView {
        &self.rotation
    }

    /// Linear velocity in XY.
    #[must_use]
    pub const fn linvel(&self) -> Vec2 {
        self.linvel
    }

    /// Angular velocity about Z (rad/s).
    #[must_use]
    pub const fn angvel(&self) -> f32 {
        self.angvel
    }

    /// True for dynamic bodies.
    #[must_use]
    pub const fn is_dynamic(&self) -> bool {
        matches!(self.kind, BodyKind::Dynamic)
    }

    /// True for kinematic bodies.
    #[must_use]
    pub const fn is_kinematic(&self) -> bool {
        matches!(self.kind, BodyKind::Kinematic)
    }

    /// True when the dynamic body is asleep.
    #[must_use]
    pub const fn is_sleeping(&self) -> bool {
        self.sleeping
    }
}

/// Lightweight read-only snapshot of one 2D collider on [`World2dView::colliders`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Collider2dView {
    pub(crate) translation: Vec2,
    pub(crate) rotation: Rotation2dView,
    pub(crate) friction: f32,
    pub(crate) restitution: f32,
    pub(crate) density: f32,
    pub(crate) sensor: bool,
    pub(crate) aabb: Aabb2dView,
}

impl Collider2dView {
    /// Collider world position in XY (including rotated local offset).
    #[must_use]
    pub const fn translation(&self) -> Vec2 {
        self.translation
    }

    /// Collider world rotation about Z.
    #[must_use]
    pub const fn rotation(&self) -> &Rotation2dView {
        &self.rotation
    }

    /// Friction coefficient.
    #[must_use]
    pub const fn friction(&self) -> f32 {
        self.friction
    }

    /// Restitution coefficient.
    #[must_use]
    pub const fn restitution(&self) -> f32 {
        self.restitution
    }

    /// Density (mass per unit area).
    #[must_use]
    pub const fn density(&self) -> f32 {
        self.density
    }

    /// True when this collider is a sensor.
    #[must_use]
    pub const fn is_sensor(&self) -> bool {
        self.sensor
    }

    /// World-space 2D AABB of this collider.
    #[must_use]
    pub const fn compute_aabb(&self) -> Aabb2dView {
        self.aabb
    }
}

/// Deterministic store of live 2D body views indexed by [`RawBody2dHandle`].
#[derive(Default, Debug)]
pub struct Body2dStore {
    entries: BTreeMap<RawBody2dHandle, Body2dView>,
}

impl Body2dStore {
    /// Number of live 2D rigid bodies.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no 2D rigid bodies exist.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Look up a body view by handle.
    #[must_use]
    pub fn get(&self, handle: RawBody2dHandle) -> Option<&Body2dView> {
        self.entries.get(&handle)
    }

    /// Iterate over all live `(handle, view)` pairs in handle order.
    pub fn iter(&self) -> impl Iterator<Item = (RawBody2dHandle, &Body2dView)> {
        self.entries.iter().map(|(&h, v)| (h, v))
    }
}

/// Deterministic store of live 2D collider views indexed by [`RawCollider2dHandle`].
#[derive(Default, Debug)]
pub struct Collider2dStore {
    entries: BTreeMap<RawCollider2dHandle, Collider2dView>,
}

impl Collider2dStore {
    /// Number of live 2D colliders (excluding internal tilemap chunk bodies).
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no 2D colliders exist.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Look up a collider view by handle.
    #[must_use]
    pub fn get(&self, handle: RawCollider2dHandle) -> Option<&Collider2dView> {
        self.entries.get(&handle)
    }

    /// Iterate over all live `(handle, view)` pairs in handle order.
    pub fn iter(&self) -> impl Iterator<Item = (RawCollider2dHandle, &Collider2dView)> {
        self.entries.iter().map(|(&h, v)| (h, v))
    }
}

impl Index<RawCollider2dHandle> for Collider2dStore {
    type Output = Collider2dView;

    fn index(&self, handle: RawCollider2dHandle) -> &Self::Output {
        self.entries
            .get(&handle)
            .unwrap_or_else(|| panic!("invalid Collider2dHandle {handle:?}"))
    }
}

/// Thin API-compatibility view exposed as [`PhysicsWorld2d::world`].
///
/// Authoritative simulation state lives inside [`PhysicsWorld2d::core_world`] (`regia_phys_core`);
/// this struct keeps `world.bodies`, `world.colliders`, `world.gravity`, and
/// `world.integration_parameters` working with zero `rapier2d` usage.
#[derive(Debug)]
pub struct World2dView {
    /// Live 2D rigid-body views.
    pub bodies: Body2dStore,
    /// Live 2D collider views.
    pub colliders: Collider2dStore,
    /// Step timing and length-unit settings.
    pub integration_parameters: IntegrationParameters2d,
    /// World gravity (units/s²). Synced to `regia_phys_core` before every step.
    pub gravity: Vec2,
}

impl Default for World2dView {
    fn default() -> Self {
        Self {
            bodies: Body2dStore::default(),
            colliders: Collider2dStore::default(),
            integration_parameters: IntegrationParameters2d::default(),
            gravity: Vec2::new(0.0, -9.81),
        }
    }
}

/// Two colliders in contact (or sensor overlap), keyed and ordered by collider handle parts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Touching2d {
    pub(crate) collider_a: (u32, u32),
    pub(crate) collider_b: (u32, u32),
    pub(crate) entity_a: Entity,
    pub(crate) entity_b: Entity,
}

#[derive(Clone, Copy, Debug)]
struct BodySpec {
    kind: BodyKind,
    linear_damping: f32,
    angular_damping: f32,
    gravity_scale: f32,
    ccd: bool,
    lock_rotation: bool,
    enable_sleep: bool,
}

#[derive(Clone, Debug)]
struct BodyRecord {
    core_id: BodyId,
    kind: BodyKind,
    linear_damping: f32,
    angular_damping: f32,
    gravity_scale: f32,
    ccd: bool,
    lock_rotation: bool,
    enable_sleep: bool,
    attached_collider: Option<RawCollider2dHandle>,
}

#[derive(Clone, Debug)]
struct ColliderRecord {
    core_id: BodyId,
    parent_body: Option<RawBody2dHandle>,
    offset: Vec2,
    friction: f32,
    restitution: f32,
    density: f32,
    sensor: bool,
    core_shape: Shape,
}

#[derive(Clone, Debug)]
struct JointRecord {
    handle: RawJoint2dHandle,
    owner_entity: Entity,
    core_joint: JointId,
    body_a: BodyId,
    body_b: BodyId,
    mouse_anchor: Option<BodyId>,
    def: Joint2d,
}

#[derive(Clone, Debug)]
struct TilemapChunkRecord {
    core_id: BodyId,
    collider_handle: RawCollider2dHandle,
}

#[derive(Clone, Debug, Default)]
struct TilemapRecord {
    world_offset: Vec2,
    friction: f32,
    restitution: f32,
    chunks: BTreeMap<(usize, usize), TilemapChunkRecord>,
}

/// Deterministic Z rotation angle of a `regia_core::math::Quat`.
pub(crate) fn angle_of(q: Quat) -> f32 {
    regia_core::math::det_atan2(2.0 * (q.x * q.y + q.w * q.z), 1.0 - 2.0 * (q.y * q.y + q.z * q.z))
}

/// Deterministic Z rotation quaternion (`glam::Quat`) from `angle` radians.
pub(crate) fn quat_from_z(angle: f32) -> Quat {
    let (sin, cos) = regia_core::math::det_sin_cos(angle * 0.5);
    Quat::from_xyzw(0.0, 0.0, sin, cos)
}

/// Deterministic `regia_phys_core::Quaternion` from `angle` radians about Z.
#[inline]
pub(crate) fn core_quat_from_z(angle: f32) -> CoreQuat {
    let (sin, cos) = regia_core::math::det_sin_cos(angle * 0.5);
    CoreQuat::new(CoreVec3::new(0.0, 0.0, sin), cos)
}

/// Deterministic Z angle extracted from a `regia_phys_core::Quaternion`.
#[inline]
pub(crate) fn angle_of_core_quat(q: CoreQuat) -> f32 {
    let (re, im) = (
        1.0 - 2.0 * (q.v.y * q.v.y + q.v.z * q.v.z),
        2.0 * (q.v.x * q.v.y + q.s * q.v.z),
    );
    regia_core::math::det_atan2(im, re)
}

/// Deterministic 2D complex rotation from a `regia_phys_core::Quaternion`.
#[inline]
fn rot_view_of_core_quat(q: CoreQuat) -> Rotation2dView {
    let re = 1.0 - 2.0 * (q.v.y * q.v.y + q.v.z * q.v.z);
    let im = 2.0 * (q.v.x * q.v.y + q.s * q.v.z);
    let n = core_sqrt(re * re + im * im);
    if n > 0.0 {
        Rotation2dView {
            re: re / n,
            im: im / n,
        }
    } else {
        Rotation2dView::default()
    }
}

fn core_aabb_to_2d(aabb: regia_phys_core::linalg::Aabb) -> Aabb2dView {
    Aabb2dView {
        mins: Vec2::new(aabb.lower.x, aabb.lower.y),
        maxs: Vec2::new(aabb.upper.x, aabb.upper.y),
    }
}

/// Ordered pair of raw `(index, generation)` collider handles used for refcounted contact tracking.
type ColliderPairKey = ((u32, u32), (u32, u32));

/// The 2D physics world backed by `regia_phys_core` in planar mode plus entity ↔ handle maps.
#[derive(Resource)]
pub struct PhysicsWorld2d {
    /// Compatibility view exposing `.bodies`, `.colliders`, `.gravity`, and
    /// `.integration_parameters`. Authoritative simulation lives in [`Self::core_world`].
    pub world: World2dView,
    core: CoreWorld,
    slab: f32,
    body_pool: HandlePool,
    collider_pool: HandlePool,
    joint_pool: HandlePool,
    body_records: BTreeMap<RawBody2dHandle, BodyRecord>,
    collider_records: BTreeMap<RawCollider2dHandle, ColliderRecord>,
    body_entities: BTreeMap<RawBody2dHandle, Entity>,
    collider_entities: BTreeMap<RawCollider2dHandle, Entity>,
    pub(crate) bodies_of: BTreeMap<Entity, RawBody2dHandle>,
    pub(crate) colliders_of: BTreeMap<Entity, RawCollider2dHandle>,
    core_body_owners: BTreeMap<BodyId, (RawCollider2dHandle, Entity)>,
    query_layer_masks: Vec<u32>,
    joints_by_entity: BTreeMap<Entity, JointRecord>,
    joints_by_handle: BTreeMap<RawJoint2dHandle, Entity>,
    tilemaps: BTreeMap<Entity, TilemapRecord>,
    pub(crate) touching: BTreeSet<Touching2d>,
    touching_counts: BTreeMap<ColliderPairKey, u32>,
    pub(crate) touching_inserts: u64,
    pub(crate) pending_events: Vec<(RawCollider2dHandle, RawCollider2dHandle, bool)>,
    pending_triggers: Vec<Trigger2d>,
    steps: u64,
    pub(crate) non_finite_inputs: u64,
    /// Pending exact kinematic targets applied after `core.step(dt)` so kinematic bodies never
    /// accumulate `v * dt` rounding drift while keeping their step velocity intact.
    pending_kinematic_targets: Vec<(BodyId, CoreTransform)>,
    pub(crate) removed_bodies: Vec<Entity>,
    pub(crate) removed_colliders: Vec<Entity>,
    pub(crate) removed_joints: Vec<Entity>,
    pub(crate) removed_tilemaps: Vec<Entity>,
}

impl Default for PhysicsWorld2d {
    fn default() -> Self {
        Self::new_with_mode(Mode::Strict, DEFAULT_PLANAR_SLAB)
    }
}

impl PhysicsWorld2d {
    /// Creates a new planar 2D world in `mode` (`Mode::Strict` by default) with `slab` thickness.
    #[must_use]
    pub fn new_with_mode(mode: Mode, slab: f32) -> Self {
        let slab = if PlanarDef::new(slab).is_valid() {
            slab
        } else {
            DEFAULT_PLANAR_SLAB
        };
        let core = CoreWorld::new(WorldDef {
            gravity: CoreVec3::new(0.0, -9.81, 0.0),
            mode,
            enable_sleep: true,
            substeps: 8,
            contact_hertz: 60.0,
            planar: Some(PlanarDef::new(slab)),
            ..WorldDef::default()
        });
        Self {
            world: World2dView::default(),
            core,
            slab,
            body_pool: HandlePool::default(),
            collider_pool: HandlePool::default(),
            joint_pool: HandlePool::default(),
            body_records: BTreeMap::new(),
            collider_records: BTreeMap::new(),
            body_entities: BTreeMap::new(),
            collider_entities: BTreeMap::new(),
            bodies_of: BTreeMap::new(),
            colliders_of: BTreeMap::new(),
            core_body_owners: BTreeMap::new(),
            query_layer_masks: Vec::new(),
            joints_by_entity: BTreeMap::new(),
            joints_by_handle: BTreeMap::new(),
            tilemaps: BTreeMap::new(),
            touching: BTreeSet::new(),
            touching_counts: BTreeMap::new(),
            touching_inserts: 0,
            pending_events: Vec::new(),
            pending_triggers: Vec::new(),
            steps: 0,
            non_finite_inputs: 0,
            pending_kinematic_targets: Vec::new(),
            removed_bodies: Vec::new(),
            removed_colliders: Vec::new(),
            removed_joints: Vec::new(),
            removed_tilemaps: Vec::new(),
        }
    }

    /// Borrow the underlying planar `regia_phys_core::World`.
    #[must_use]
    pub fn core_world(&self) -> &CoreWorld {
        &self.core
    }

    /// Mutably borrow the underlying planar `regia_phys_core::World`.
    pub fn core_world_mut(&mut self) -> &mut CoreWorld {
        &mut self.core
    }

    /// Determinism mode of the underlying planar core (`Mode::Strict` or `Mode::Fast`).
    #[must_use]
    pub fn mode(&self) -> Mode {
        self.core.def().mode
    }

    /// Planar slab thickness (metres) used for query/broadphase Z bounds.
    #[must_use]
    pub fn slab(&self) -> f32 {
        self.slab
    }

    /// Canonical 64-bit state hash of the underlying `regia_phys_core` planar world.
    #[must_use]
    pub fn state_hash(&self) -> u64 {
        self.core.state_hash()
    }

    /// Serializes the underlying `regia_phys_core` planar world state for lockstep rollback/replay.
    ///
    /// # Errors
    ///
    /// Propagates any [`DetStateError`] from `regia_phys_core::World::save_snapshot`.
    pub fn save_snapshot(&self) -> Result<Vec<u8>, DetStateError> {
        self.core.save_snapshot()
    }

    /// Restores the underlying `regia_phys_core` planar world from a snapshot created by
    /// [`Self::save_snapshot`], refreshes the compatibility views and rebuilds the tracked contacts:
    /// a pair touching in the restored world is already begun, so only later changes raise messages.
    ///
    /// # Errors
    ///
    /// Propagates any [`DetStateError`] from `regia_phys_core::World::restore_snapshot`.
    pub fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), DetStateError> {
        let _ = self.core.restore_snapshot(bytes)?;
        let g = self.core.def().gravity;
        self.world.gravity = Vec2::new(g.x, g.y);
        // Queued for the world this one replaces.
        self.pending_kinematic_targets.clear();
        self.pending_events.clear();
        self.pending_triggers.clear();
        self.rebuild_touching();
        self.refresh_all_views();
        Ok(())
    }

    /// Reads the tracked contact set back from the core: the end and begin events of the next step
    /// are relative to the core's own contacts, one per touching child pair or sensor overlap.
    fn rebuild_touching(&mut self) {
        self.touching.clear();
        self.touching_counts.clear();
        let mut pairs: Vec<(RawCollider2dHandle, RawCollider2dHandle)> = Vec::new();
        for pair in self.core.touching_pairs() {
            if let (Some((a, _)), Some((b, _))) = (
                self.core_body_owners.get(&pair.body_a),
                self.core_body_owners.get(&pair.body_b),
            ) {
                pairs.push((*a, *b));
            }
        }
        for (core_id, (sensor, _)) in &self.core_body_owners {
            for visitor in self.core.sensor_overlaps(*core_id) {
                pairs.push((*sensor, unpack_collider_handle(visitor.user_data)));
            }
        }
        for (h1, h2) in pairs {
            let ((collider_a, ha), (collider_b, hb)) = {
                let (p1, p2) = (h1.into_raw_parts(), h2.into_raw_parts());
                if p1 <= p2 {
                    ((p1, h1), (p2, h2))
                } else {
                    ((p2, h2), (p1, h1))
                }
            };
            *self.touching_counts.entry((collider_a, collider_b)).or_insert(0) += 1;
            if let (Some(entity_a), Some(entity_b)) =
                (self.entity_of_collider(ha), self.entity_of_collider(hb))
            {
                self.touching.insert(Touching2d {
                    collider_a,
                    collider_b,
                    entity_a,
                    entity_b,
                });
            }
        }
    }

    /// Gravity (units/s²).
    #[must_use]
    pub fn gravity(&self) -> Vec2 {
        self.world.gravity
    }

    /// Sets gravity (units/s²).
    pub fn set_gravity(&mut self, gravity: Vec2) {
        if gravity.is_finite() {
            self.world.gravity = gravity;
            self.core.set_gravity(CoreVec3::new(gravity.x, gravity.y, 0.0));
        } else {
            self.non_finite_inputs += 1;
        }
    }

    /// Sets the size of a typical object in world units (clamped strictly positive).
    pub fn set_length_unit(&mut self, unit: f32) {
        self.world.integration_parameters.length_unit = clamp_length_unit(unit);
    }

    /// The configured length unit.
    #[must_use]
    pub fn length_unit(&self) -> f32 {
        self.world.integration_parameters.length_unit
    }

    /// Number of live 2D rigid bodies.
    #[must_use]
    pub fn body_count(&self) -> usize {
        self.body_records.len()
    }

    /// Number of live 2D colliders (excluding internal tilemap chunks).
    #[must_use]
    pub fn collider_count(&self) -> usize {
        self.collider_records.len()
    }

    /// Number of live 2D joints.
    #[must_use]
    pub fn joint_count(&self) -> usize {
        self.joints_by_entity.len()
    }

    /// Number of fixed steps taken.
    #[must_use]
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Non-finite poses, body fields, collider materials, and velocities dropped or substituted at
    /// the 2D seam since the world was created (ADR-1507). Zero in a healthy app.
    #[must_use]
    pub fn non_finite_inputs(&self) -> u64 {
        self.non_finite_inputs
    }

    /// The entity owning a collider handle.
    #[must_use]
    pub fn entity_of_collider(&self, handle: RawCollider2dHandle) -> Option<Entity> {
        self.collider_entities.get(&handle).copied()
    }

    /// The entity owning a rigid-body handle.
    #[must_use]
    pub fn entity_of_body(&self, handle: RawBody2dHandle) -> Option<Entity> {
        self.body_entities.get(&handle).copied()
    }

    /// The rigid-body handle for `entity`, if live.
    #[must_use]
    pub fn body_handle_of(&self, entity: Entity) -> Option<RawBody2dHandle> {
        self.bodies_of.get(&entity).copied()
    }

    /// The collider handle for `entity`, if live.
    #[must_use]
    pub fn collider_handle_of(&self, entity: Entity) -> Option<RawCollider2dHandle> {
        self.colliders_of.get(&entity).copied()
    }

    /// Enables or disables sleeping on a specific 2D body.
    pub fn set_body_sleep_enabled(&mut self, handle: RawBody2dHandle, enabled: bool) -> bool {
        let Some(rec) = self.body_records.get_mut(&handle) else {
            return false;
        };
        rec.enable_sleep = enabled;
        let ok = self.core.set_body_enable_sleep(rec.core_id, enabled);
        if ok
            && !enabled
            && let Some(view) = self.world.bodies.entries.get_mut(&handle)
        {
            view.sleeping = false;
        }
        ok
    }

    /// True when every dynamic 2D body is asleep.
    #[must_use]
    pub fn all_asleep(&self) -> bool {
        self.body_records
            .values()
            .all(|rec| rec.kind != BodyKind::Dynamic || !self.core.is_awake(rec.core_id))
    }

    /// Entities currently overlapping `sensor_entity`, in deterministic collider-handle order.
    #[must_use]
    pub fn sensor_overlaps(&self, sensor_entity: Entity) -> Vec<Entity> {
        let Some(&ch) = self.colliders_of.get(&sensor_entity) else {
            return Vec::new();
        };
        let Some(rec) = self.collider_records.get(&ch) else {
            return Vec::new();
        };
        if !rec.sensor {
            return Vec::new();
        }
        let mut out: Vec<((u32, u32), Entity)> = Vec::new();
        for visitor in self.core.sensor_overlaps(rec.core_id) {
            let vh = unpack_collider_handle(visitor.user_data);
            if let Some(ent) = self.entity_of_collider(vh) {
                out.push((vh.into_raw_parts(), ent));
            }
        }
        out.sort_by_key(|(parts, _)| *parts);
        out.into_iter().map(|(_, e)| e).collect()
    }

    /// The closest hit along a ray (`direction` is normalised; a ray starting inside a shape hits
    /// it at distance 0).
    #[must_use]
    pub fn raycast(&self, origin: Vec2, direction: Vec2, max_distance: f32) -> Option<RaycastHit2d> {
        raycast_in(self, origin, direction, max_distance, QueryFilter2d::default())
    }

    /// Closest hit along a ray subject to `filter`.
    #[must_use]
    pub fn raycast_filtered(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: QueryFilter2d,
    ) -> Option<RaycastHit2d> {
        raycast_in(self, origin, direction, max_distance, filter)
    }

    /// All raycast hits in ascending distance order subject to `filter`.
    #[must_use]
    pub fn raycast_all(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: QueryFilter2d,
    ) -> Vec<RaycastHit2d> {
        raycast_all_in(self, origin, direction, max_distance, filter)
    }

    /// Closest swept shape-cast hit subject to `filter`.
    #[must_use]
    pub fn shape_cast(
        &self,
        shape: &ColliderShape2d,
        origin: Vec2,
        angle: f32,
        velocity: Vec2,
        max_toi: f32,
        filter: QueryFilter2d,
    ) -> Option<ShapeCastHit2d> {
        shape_cast_in(self, shape, (origin, angle), velocity, max_toi, filter)
    }

    /// All swept shape-cast hits in ascending time-of-impact order subject to `filter`.
    #[must_use]
    pub fn shape_cast_all(
        &self,
        shape: &ColliderShape2d,
        origin: Vec2,
        angle: f32,
        velocity: Vec2,
        max_toi: f32,
        filter: QueryFilter2d,
    ) -> Vec<ShapeCastHit2d> {
        shape_cast_all_in(self, shape, origin, angle, velocity, max_toi, filter)
    }

    /// Entities whose colliders contain `point`, in deterministic collider-handle order.
    #[must_use]
    pub fn entities_at(&self, point: Vec2) -> Vec<Entity> {
        point_overlaps_in(self, point, QueryFilter2d::default())
    }

    /// Entities whose colliders contain `point` subject to `filter`, in collider-handle order.
    #[must_use]
    pub fn point_overlaps(&self, point: Vec2, filter: QueryFilter2d) -> Vec<Entity> {
        point_overlaps_in(self, point, filter)
    }

    /// Entities whose colliders overlap the 2D AABB `[min, max]`, in collider-handle order.
    #[must_use]
    pub fn aabb_overlaps(&self, min: Vec2, max: Vec2, filter: QueryFilter2d) -> Vec<Entity> {
        aabb_overlaps_in(self, min, max, filter)
    }

    /// Entities whose colliders overlap `shape` placed at `(position, angle)`, in collider-handle
    /// order.
    #[must_use]
    pub fn shape_overlaps(
        &self,
        shape: &ColliderShape2d,
        position: Vec2,
        angle: f32,
        filter: QueryFilter2d,
    ) -> Vec<Entity> {
        shape_overlaps_in(self, shape, position, angle, filter)
    }

    /// Closest point on any matching collider to `point`.
    #[must_use]
    pub fn closest_point(&self, point: Vec2, filter: QueryFilter2d) -> Option<ClosestPoint2d> {
        closest_point_in(self, point, filter)
    }

    // -------------------------------------------------------------------------
    // Tilemap collider management
    // -------------------------------------------------------------------------

    /// Whether `entity`'s tilemap chunks are in the world.
    pub(crate) fn has_tilemap(&self, entity: Entity) -> bool {
        self.tilemaps.contains_key(&entity)
    }

    /// Builds (or replaces) static chunk colliders for `entity`'s [`TilemapCollider2d`] at
    /// `world_offset` in canonical `(chunk_y, chunk_x)` order. Returns the number of non-empty
    /// chunks built.
    pub fn set_tilemap(&mut self, entity: Entity, grid: &TilemapCollider2d, world_offset: Vec2) -> usize {
        self.remove_tilemap(entity);
        let offset = if world_offset.is_finite() {
            world_offset
        } else {
            self.non_finite_inputs += 1;
            Vec2::ZERO
        };
        let defaults = Collider2d::default();
        let friction = if grid.friction.is_finite() && grid.friction >= 0.0 {
            grid.friction
        } else {
            self.non_finite_inputs += 1;
            defaults.friction
        };
        let restitution = if grid.restitution.is_finite() && grid.restitution >= 0.0 {
            grid.restitution
        } else {
            self.non_finite_inputs += 1;
            defaults.restitution
        };
        let (nx, ny) = grid.chunk_dims();
        let mut rec = TilemapRecord {
            world_offset: offset,
            friction,
            restitution,
            chunks: BTreeMap::new(),
        };
        for cy in 0..ny {
            for cx in 0..nx {
                if let Some(chunk) =
                    self.spawn_tilemap_chunk(entity, grid, offset, (cx, cy), (friction, restitution))
                {
                    rec.chunks.insert((cx, cy), chunk);
                }
            }
        }
        let count = rec.chunks.len();
        self.tilemaps.insert(entity, rec);
        count
    }

    /// Updates a single cell `(tx, ty)` of `grid` and rebuilds ONLY the affected chunk(s) in place.
    /// Returns `false` if `(tx, ty)` is out of bounds or `entity` has no registered tilemap.
    pub fn update_tilemap_cell(
        &mut self,
        entity: Entity,
        grid: &mut TilemapCollider2d,
        tx: usize,
        ty: usize,
        cell: TileCell2d,
    ) -> bool {
        if tx >= grid.width || ty >= grid.height {
            return false;
        }
        let idx = ty * grid.width + tx;
        let Some(slot) = grid.cells.get_mut(idx) else {
            return false;
        };
        *slot = cell;
        let Some((world_offset, friction, restitution)) = self
            .tilemaps
            .get(&entity)
            .map(|tm| (tm.world_offset, tm.friction, tm.restitution))
        else {
            return false;
        };
        let affected = grid.affected_chunks(tx, ty);
        for (cx, cy) in affected {
            let old = self
                .tilemaps
                .get_mut(&entity)
                .and_then(|tm| tm.chunks.remove(&(cx, cy)));
            if let Some(old_chunk) = old {
                self.destroy_tilemap_chunk(old_chunk);
            }
            if let Some(new_chunk) =
                self.spawn_tilemap_chunk(entity, grid, world_offset, (cx, cy), (friction, restitution))
                && let Some(tm) = self.tilemaps.get_mut(&entity)
            {
                tm.chunks.insert((cx, cy), new_chunk);
            }
        }
        true
    }

    /// Removes all static chunk colliders associated with `entity`'s tilemap.
    pub fn remove_tilemap(&mut self, entity: Entity) {
        let Some(rec) = self.tilemaps.remove(&entity) else {
            return;
        };
        for (_, chunk) in rec.chunks {
            self.destroy_tilemap_chunk(chunk);
        }
    }

    fn spawn_tilemap_chunk(
        &mut self,
        entity: Entity,
        grid: &TilemapCollider2d,
        world_offset: Vec2,
        chunk_xy: (usize, usize),
        material: (f32, f32),
    ) -> Option<TilemapChunkRecord> {
        let (cx, cy) = chunk_xy;
        let (friction, restitution) = material;
        let shape = build_tilemap_chunk_shape(grid, world_offset, cx, cy, self.slab)?;
        let (idx, generation) = self.collider_pool.alloc();
        let collider_handle = RawCollider2dHandle::from_raw_parts(idx, generation);
        let mut sdef = ShapeDef::new(shape);
        sdef.material = Material {
            friction,
            restitution,
            ..Material::default()
        };
        sdef.filter = Filter::DEFAULT;
        sdef.enable_contact_events = true;
        sdef.enable_sensor_events = true;
        sdef.user_data = Some(pack_collider_handle(collider_handle));
        let bdef = BodyDef::new(BodyType::Static, CoreVec3::ZERO, sdef);
        let core_id = self.core.create_body(&bdef).ok()?;
        self.set_query_mask(core_id, LAYER_SOLID);
        self.collider_entities.insert(collider_handle, entity);
        self.core_body_owners.insert(core_id, (collider_handle, entity));
        Some(TilemapChunkRecord {
            core_id,
            collider_handle,
        })
    }

    fn destroy_tilemap_chunk(&mut self, chunk: TilemapChunkRecord) {
        self.set_query_mask(chunk.core_id, 0);
        self.core_body_owners.remove(&chunk.core_id);
        self.collider_entities.remove(&chunk.collider_handle);
        self.core.destroy_body(chunk.core_id);
        self.collider_pool.free(chunk.collider_handle.index);
    }

    // -------------------------------------------------------------------------
    // Internal query-backend & ECS-sync helpers
    // -------------------------------------------------------------------------

    #[inline]
    pub(crate) fn query_layer_masks(&self) -> &[u32] {
        &self.query_layer_masks
    }

    #[inline]
    fn set_query_mask(&mut self, id: BodyId, mask: u32) {
        let idx = id.index();
        if idx >= self.query_layer_masks.len() {
            self.query_layer_masks.resize(idx + 1, 0);
        }
        self.query_layer_masks[idx] = mask;
    }

    #[inline]
    pub(crate) fn owner_of_core_body(&self, id: BodyId) -> Option<((u32, u32), Entity)> {
        self.core_body_owners
            .get(&id)
            .map(|&(h, e)| (h.into_raw_parts(), e))
    }

    #[inline]
    pub(crate) fn core_body_of_handle(&self, handle: RawBody2dHandle) -> Option<BodyId> {
        self.body_records.get(&handle).map(|r| r.core_id)
    }

    fn make_body_def(
        spec: &BodySpec,
        pos: Vec2,
        angle: f32,
        linvel: Vec2,
        angvel: f32,
        shape_def: ShapeDef,
    ) -> BodyDef {
        let body_type = match spec.kind {
            BodyKind::Dynamic => BodyType::Dynamic,
            BodyKind::Kinematic => BodyType::Kinematic,
            BodyKind::Static => BodyType::Static,
        };
        let mut def = BodyDef::new(body_type, CoreVec3::new(pos.x, pos.y, 0.0), shape_def);
        def.rotation = core_quat_from_z(angle);
        def.linear_velocity = CoreVec3::new(linvel.x, linvel.y, 0.0);
        def.angular_velocity = CoreVec3::new(0.0, 0.0, angvel);
        def.linear_damping = det_max(spec.linear_damping, 0.0);
        def.angular_damping = det_max(spec.angular_damping, 0.0);
        def.gravity_scale = spec.gravity_scale;
        def.is_bullet = spec.ccd;
        def.continuous = true;
        def.enable_sleep = spec.enable_sleep;
        def
    }

    fn placeholder_shape_def() -> ShapeDef {
        let mut sdef = ShapeDef::new(Shape::planar_circle([0.0, 0.0], 0.01));
        sdef.filter = Filter {
            category_bits: 0,
            mask_bits: 0,
            group_index: 0,
        };
        sdef.density = 1.0;
        sdef.enable_contact_events = false;
        sdef.enable_sensor_events = false;
        sdef
    }

    pub(crate) fn add_body(
        &mut self,
        entity: Entity,
        body: &RigidBody2d,
        transform: &Transform,
        velocity: Velocity2d,
    ) {
        let pose_finite = transform.translation.is_finite() && transform.rotation.is_finite();
        if !pose_finite {
            self.non_finite_inputs += 1;
        }
        let translation = if pose_finite {
            transform.translation.truncate()
        } else {
            Vec2::ZERO
        };
        let rotation = if pose_finite {
            angle_of(transform.rotation)
        } else {
            0.0
        };
        let linear_damping = if body.linear_damping.is_finite() {
            body.linear_damping
        } else {
            self.non_finite_inputs += 1;
            0.0
        };
        let angular_damping = if body.angular_damping.is_finite() {
            body.angular_damping
        } else {
            self.non_finite_inputs += 1;
            0.0
        };
        let gravity_scale = if body.gravity_scale.is_finite() {
            body.gravity_scale
        } else {
            self.non_finite_inputs += 1;
            1.0
        };
        let velocity_finite = velocity.linear.is_finite() && velocity.angular.is_finite();
        if !velocity_finite {
            self.non_finite_inputs += 1;
        }
        let (linvel, angvel) = if velocity_finite {
            (velocity.linear, velocity.angular)
        } else {
            (Vec2::ZERO, 0.0)
        };

        let spec = BodySpec {
            kind: body.kind,
            linear_damping,
            angular_damping,
            gravity_scale,
            ccd: body.ccd,
            lock_rotation: body.lock_rotation,
            enable_sleep: true,
        };
        let def = Self::make_body_def(
            &spec,
            translation,
            rotation,
            linvel,
            angvel,
            Self::placeholder_shape_def(),
        );
        let Ok(core_id) = self.core.create_body(&def) else {
            tracing::warn!(?entity, "failed to create 2D core body");
            return;
        };
        if spec.lock_rotation {
            self.core.set_motion_locks(
                core_id,
                MotionLocks {
                    angular_z: true,
                    ..MotionLocks::NONE
                },
            );
        }
        let (idx, generation) = self.body_pool.alloc();
        let handle = RawBody2dHandle::from_raw_parts(idx, generation);
        self.set_query_mask(core_id, 0);
        self.body_records.insert(
            handle,
            BodyRecord {
                core_id,
                kind: body.kind,
                linear_damping,
                angular_damping,
                gravity_scale,
                ccd: body.ccd,
                lock_rotation: body.lock_rotation,
                enable_sleep: true,
                attached_collider: None,
            },
        );
        self.body_entities.insert(handle, entity);
        self.bodies_of.insert(entity, handle);
        self.refresh_body_view(handle);
    }

    /// Rebuilds a body's core slot in place while preserving its exact `BodyId`, pose, velocity,
    /// and any live joints attached to it.
    fn rebuild_core_body_in_place(&mut self, handle: RawBody2dHandle, shape_def: ShapeDef) -> bool {
        let Some(rec) = self.body_records.get(&handle).cloned() else {
            return false;
        };
        let core_id = rec.core_id;
        let pos_v = self.core.position(core_id);
        let pos = Vec2::new(pos_v.x, pos_v.y);
        let angle = angle_of_core_quat(self.core.rotation(core_id));
        let lv = self.core.linear_velocity(core_id);
        let linvel = Vec2::new(lv.x, lv.y);
        let angvel = self.core.angular_velocity(core_id).z;

        // Collect joints referencing `core_id` so they can be cleanly reattached.
        let affected_joint_entities: Vec<Entity> = self
            .joints_by_entity
            .iter()
            .filter(|(_, jr)| jr.body_a == core_id || jr.body_b == core_id)
            .map(|(&e, _)| e)
            .collect();
        let mut saved_joints = Vec::with_capacity(affected_joint_entities.len());
        for je in affected_joint_entities {
            if let Some(jr) = self.joints_by_entity.remove(&je) {
                let _ = self.core.destroy_joint(jr.core_joint);
                saved_joints.push(jr);
            }
        }

        self.core.destroy_body(core_id);
        let spec = BodySpec {
            kind: rec.kind,
            linear_damping: rec.linear_damping,
            angular_damping: rec.angular_damping,
            gravity_scale: rec.gravity_scale,
            ccd: rec.ccd,
            lock_rotation: rec.lock_rotation,
            enable_sleep: rec.enable_sleep,
        };
        let def = Self::make_body_def(&spec, pos, angle, linvel, angvel, shape_def);
        if self.core.create_body_with_id(core_id, &def).is_err() {
            for jr in saved_joints {
                self.joints_by_handle.remove(&jr.handle);
                self.joint_pool.free(jr.handle.into_raw_parts().0);
                if let Some(anchor) = jr.mouse_anchor {
                    self.core.destroy_body(anchor);
                }
            }
            return false;
        }
        if spec.lock_rotation {
            self.core.set_motion_locks(
                core_id,
                MotionLocks {
                    angular_z: true,
                    ..MotionLocks::NONE
                },
            );
        }
        for mut jr in saved_joints {
            if let Some(new_jid) = create_core_joint(&mut self.core, jr.body_a, jr.body_b, &jr.def) {
                jr.core_joint = new_jid;
                self.joints_by_entity.insert(jr.owner_entity, jr);
            } else {
                self.joints_by_handle.remove(&jr.handle);
                self.joint_pool.free(jr.handle.into_raw_parts().0);
                if let Some(anchor) = jr.mouse_anchor {
                    self.core.destroy_body(anchor);
                }
            }
        }
        true
    }

    pub(crate) fn add_collider(
        &mut self,
        entity: Entity,
        collider: &Collider2d,
        transform: &Transform,
    ) -> Option<RawCollider2dHandle> {
        let parent = self.bodies_of.get(&entity).copied();
        let parent_body_type = parent
            .and_then(|h| self.body_records.get(&h))
            .map_or(BodyType::Static, |r| match r.kind {
                BodyKind::Dynamic => BodyType::Dynamic,
                BodyKind::Kinematic => BodyType::Kinematic,
                BodyKind::Static => BodyType::Static,
            });

        let defaults = Collider2d::default();
        let mut material = |value: f32, default: f32| {
            if value.is_finite() && value >= 0.0 {
                value
            } else {
                self.non_finite_inputs += 1;
                default
            }
        };
        let friction = material(collider.friction, defaults.friction);
        let restitution = material(collider.restitution, defaults.restitution);
        let density = material(collider.density, defaults.density);
        let offset = if collider.offset.is_finite() {
            collider.offset
        } else {
            self.non_finite_inputs += 1;
            Vec2::ZERO
        };

        // For a body-attached collider, `offset` is baked into body-local coordinates; for a free
        // collider, `offset` is rotated by the entity's deterministic Z rotation and placed at the
        // static body's world position.
        let local_shape_offset = if parent.is_some() { offset } else { Vec2::ZERO };
        let Some(core_shape) =
            build_planar_shape(&collider.shape, local_shape_offset, self.slab, parent_body_type)
        else {
            tracing::warn!(?entity, "degenerate or invalid 2D collider shape; skipped");
            return None;
        };

        let (idx, generation) = self.collider_pool.alloc();
        let handle = RawCollider2dHandle::from_raw_parts(idx, generation);
        let packed = pack_collider_handle(handle);

        let mut sdef = ShapeDef::new(core_shape.clone());
        sdef.material = Material {
            friction,
            restitution,
            ..Material::default()
        };
        sdef.density = if parent_body_type == BodyType::Dynamic {
            det_max(density, 1.0e-4)
        } else {
            density
        };
        sdef.is_sensor = collider.sensor;
        sdef.filter = Filter::DEFAULT;
        sdef.enable_contact_events = !collider.sensor;
        sdef.enable_sensor_events = true;
        sdef.user_data = Some(packed);

        let core_id = if let Some(parent_handle) = parent {
            if !self.rebuild_core_body_in_place(parent_handle, sdef) {
                self.collider_pool.free(idx);
                return None;
            }
            let Some(rec) = self.body_records.get_mut(&parent_handle) else {
                self.collider_pool.free(idx);
                return None;
            };
            rec.attached_collider = Some(handle);
            rec.core_id
        } else {
            let pose_finite = transform.translation.is_finite() && transform.rotation.is_finite();
            let (origin, angle) = if pose_finite {
                (transform.translation.truncate(), angle_of(transform.rotation))
            } else {
                self.non_finite_inputs += 1;
                (Vec2::ZERO, 0.0)
            };
            let rot = Rotation2dView::from_angle(angle);
            let world_pos = origin + rot.rotate(offset);
            let mut bdef = BodyDef::new(
                BodyType::Static,
                CoreVec3::new(world_pos.x, world_pos.y, 0.0),
                sdef,
            );
            bdef.rotation = core_quat_from_z(angle);
            match self.core.create_body(&bdef) {
                Ok(id) => id,
                Err(_) => {
                    self.collider_pool.free(idx);
                    return None;
                }
            }
        };

        let layer_mask = if collider.sensor {
            LAYER_SENSOR
        } else {
            LAYER_SOLID
        };
        self.set_query_mask(core_id, layer_mask);
        self.core_body_owners.insert(core_id, (handle, entity));
        self.collider_entities.insert(handle, entity);
        self.colliders_of.insert(entity, handle);
        self.collider_records.insert(
            handle,
            ColliderRecord {
                core_id,
                parent_body: parent,
                offset,
                friction,
                restitution,
                density,
                sensor: collider.sensor,
                core_shape,
            },
        );
        if let Some(parent_handle) = parent {
            self.refresh_body_view(parent_handle);
        }
        self.refresh_collider_view(handle);
        Some(handle)
    }

    pub(crate) fn remove_collider_of(&mut self, entity: Entity) -> bool {
        let Some(handle) = self.colliders_of.remove(&entity) else {
            return false;
        };
        self.collider_entities.remove(&handle);
        self.world.colliders.entries.remove(&handle);
        let Some(rec) = self.collider_records.remove(&handle) else {
            self.collider_pool.free(handle.index);
            return true;
        };
        self.set_query_mask(rec.core_id, 0);
        self.core_body_owners.remove(&rec.core_id);
        if let Some(parent_handle) = rec.parent_body {
            if let Some(body_rec) = self.body_records.get_mut(&parent_handle) {
                body_rec.attached_collider = None;
            }
            let _ = self.rebuild_core_body_in_place(parent_handle, Self::placeholder_shape_def());
            self.refresh_body_view(parent_handle);
        } else {
            self.core.destroy_body(rec.core_id);
        }
        self.collider_pool.free(handle.index);
        true
    }

    pub(crate) fn remove_entity(&mut self, entity: Entity) -> Vec<Entity> {
        let mut orphaned = Vec::new();
        // Destroy any joints owned by or connected to this entity first.
        self.remove_joints_touching_entity(entity);
        if self.remove_collider_of(entity) {
            orphaned.push(entity);
        }
        if let Some(handle) = self.bodies_of.remove(&entity) {
            self.body_entities.remove(&handle);
            self.world.bodies.entries.remove(&handle);
            if let Some(rec) = self.body_records.remove(&handle) {
                self.set_query_mask(rec.core_id, 0);
                self.core_body_owners.remove(&rec.core_id);
                self.core.destroy_body(rec.core_id);
            }
            self.body_pool.free(handle.index);
        }
        orphaned
    }

    /// Creates or replaces the 2D joint owned by `owner_entity`. Returns its handle if both
    /// required bodies exist and the core joint succeeded.
    pub(crate) fn create_joint_for_entity(
        &mut self,
        owner_entity: Entity,
        joint: &Joint2d,
    ) -> Option<RawJoint2dHandle> {
        self.remove_joint_of(owner_entity);
        let owner_body_handle = self.bodies_of.get(&owner_entity).copied()?;
        let body_b = self.body_records.get(&owner_body_handle)?.core_id;

        let (body_a, mouse_anchor) = match joint.kind {
            Joint2dKind::Mouse { target, .. } => {
                let target = if target.is_finite() {
                    target
                } else {
                    self.non_finite_inputs += 1;
                    Vec2::ZERO
                };
                let bdef = BodyDef::new(
                    BodyType::Static,
                    CoreVec3::new(target.x, target.y, 0.0),
                    Self::placeholder_shape_def(),
                );
                let anchor_id = self.core.create_body(&bdef).ok()?;
                self.set_query_mask(anchor_id, 0);
                (anchor_id, Some(anchor_id))
            }
            _ => {
                if joint.connected == owner_entity {
                    return None;
                }
                let conn_handle = self.bodies_of.get(&joint.connected).copied()?;
                let body_a = self.body_records.get(&conn_handle)?.core_id;
                (body_a, None)
            }
        };

        let Some(core_joint) = create_core_joint(&mut self.core, body_a, body_b, joint) else {
            if let Some(anchor) = mouse_anchor {
                self.core.destroy_body(anchor);
            }
            return None;
        };
        let (idx, generation) = self.joint_pool.alloc();
        let handle = RawJoint2dHandle::from_raw_parts(idx, generation);
        self.core.wake_body(body_b);
        self.joints_by_handle.insert(handle, owner_entity);
        self.joints_by_entity.insert(
            owner_entity,
            JointRecord {
                handle,
                owner_entity,
                core_joint,
                body_a,
                body_b,
                mouse_anchor,
                def: *joint,
            },
        );
        Some(handle)
    }

    /// Moves a live mouse joint's world target in place and wakes the dragged body, when `joint`
    /// differs from the live one in nothing but the target. `false` leaves the joint alone: the
    /// solver joint holds the other numbers, so changing them takes a rebuild.
    pub(crate) fn retarget_mouse_joint(&mut self, owner_entity: Entity, joint: &Joint2d) -> bool {
        let Joint2dKind::Mouse { target, .. } = joint.kind else {
            return false;
        };
        let Some(jr) = self.joints_by_entity.get_mut(&owner_entity) else {
            return false;
        };
        let mut same_target = *joint;
        if let (
            Joint2dKind::Mouse { target: new, .. },
            Joint2dKind::Mouse {
                target: live_target, ..
            },
        ) = (&mut same_target.kind, jr.def.kind)
        {
            *new = live_target;
        }
        if same_target != jr.def {
            return false;
        }
        let Some(anchor_id) = jr.mouse_anchor else {
            return false;
        };
        if !target.is_finite() {
            self.non_finite_inputs += 1;
            return true;
        }
        let body_b = jr.body_b;
        if let Joint2dKind::Mouse {
            target: ref mut t, ..
        } = jr.def.kind
        {
            *t = target;
        }
        self.core.set_body_transform(
            anchor_id,
            CoreTransform::new(CoreVec3::new(target.x, target.y, 0.0), CoreQuat::IDENTITY),
            false,
        );
        self.core.wake_body(body_b);
        true
    }

    pub(crate) fn joint_is_live(&self, owner_entity: Entity) -> bool {
        self.joints_by_entity.contains_key(&owner_entity)
    }

    pub(crate) fn remove_joint_of(&mut self, owner_entity: Entity) -> bool {
        let Some(jr) = self.joints_by_entity.remove(&owner_entity) else {
            return false;
        };
        self.joints_by_handle.remove(&jr.handle);
        let _ = self.core.destroy_joint(jr.core_joint);
        if let Some(anchor) = jr.mouse_anchor {
            self.set_query_mask(anchor, 0);
            self.core.destroy_body(anchor);
        }
        self.joint_pool.free(jr.handle.into_raw_parts().0);
        true
    }

    fn remove_joints_touching_entity(&mut self, entity: Entity) {
        let target_core = self
            .bodies_of
            .get(&entity)
            .and_then(|h| self.body_records.get(h))
            .map(|r| r.core_id);
        let to_drop: Vec<Entity> = self
            .joints_by_entity
            .iter()
            .filter(|(owner, jr)| {
                **owner == entity
                    || jr.def.connected == entity
                    || target_core.is_some_and(|cid| jr.body_a == cid || jr.body_b == cid)
            })
            .map(|(&owner, _)| owner)
            .collect();
        for owner in to_drop {
            self.remove_joint_of(owner);
        }
    }

    pub(crate) fn set_kinematic_target(&mut self, handle: RawBody2dHandle, pos: Vec2, angle: f32, dt: f32) {
        let Some(rec) = self.body_records.get(&handle) else {
            return;
        };
        if rec.kind != BodyKind::Kinematic {
            return;
        }
        let target = CoreTransform::new(CoreVec3::new(pos.x, pos.y, 0.0), core_quat_from_z(angle));
        if dt.is_finite() && dt > 0.0 {
            self.core.set_target_transform(rec.core_id, target, dt, true);
            self.pending_kinematic_targets.push((rec.core_id, target));
        } else {
            self.core.set_body_transform(rec.core_id, target, true);
        }
    }

    pub(crate) fn set_dynamic_velocity(&mut self, handle: RawBody2dHandle, velocity: Velocity2d) {
        let Some(rec) = self.body_records.get(&handle) else {
            return;
        };
        if rec.kind != BodyKind::Dynamic {
            return;
        }
        let cur_lv = self.core.linear_velocity(rec.core_id);
        let cur_av = self.core.angular_velocity(rec.core_id).z;
        let cur_lin = Vec2::new(cur_lv.x, cur_lv.y);
        if cur_lin != velocity.linear || cur_av != velocity.angular {
            self.core.wake_body(rec.core_id);
            self.core.set_linear_velocity(
                rec.core_id,
                CoreVec3::new(velocity.linear.x, velocity.linear.y, 0.0),
            );
            self.core
                .set_angular_velocity(rec.core_id, CoreVec3::new(0.0, 0.0, velocity.angular));
        }
    }

    pub(crate) fn step_core_and_collect_events(
        &mut self,
        dt: f32,
        out_collisions: &mut Vec<Collision2d>,
        out_triggers: &mut Vec<Trigger2d>,
    ) {
        let g = self.world.gravity;
        if g.is_finite() {
            let cur = self.core.def().gravity;
            if cur.x != g.x || cur.y != g.y || cur.z != 0.0 {
                self.core.set_gravity(CoreVec3::new(g.x, g.y, 0.0));
            }
        }
        self.world.integration_parameters.dt = dt;
        self.core.step(dt);
        self.steps += 1;

        for (core_id, target) in self.pending_kinematic_targets.drain(..) {
            if self.core.is_alive(core_id) {
                self.core.set_body_transform_preserved(core_id, target, false);
            }
        }

        self.pending_events.clear();
        self.pending_triggers.clear();

        // Collect solid contact end/begin events.
        let ce = self.core.contact_events();
        for ev in ce.end {
            let h1 = unpack_collider_handle(ev.user_data_a);
            let h2 = unpack_collider_handle(ev.user_data_b);
            self.pending_events.push((h1, h2, false));
        }
        for ev in ce.begin {
            let h1 = unpack_collider_handle(ev.user_data_a);
            let h2 = unpack_collider_handle(ev.user_data_b);
            self.pending_events.push((h1, h2, true));
        }

        // Collect sensor overlap end/begin events.
        let se = self.core.sensor_events();
        for ev in se.end {
            let hs = unpack_collider_handle(ev.sensor_user_data);
            let hv = unpack_collider_handle(ev.visitor_user_data);
            self.pending_events.push((hs, hv, false));
            if let Some(sensor_ent) = self.lookup_entity_including_touching(hs)
                && let Some(visitor_ent) = self.lookup_entity_including_touching(hv)
            {
                self.pending_triggers.push(Trigger2d {
                    sensor: sensor_ent,
                    other: visitor_ent,
                    entered: false,
                });
            }
        }
        for ev in se.begin {
            let hs = unpack_collider_handle(ev.sensor_user_data);
            let hv = unpack_collider_handle(ev.visitor_user_data);
            self.pending_events.push((hs, hv, true));
            if let Some(sensor_ent) = self.entity_of_collider(hs)
                && let Some(visitor_ent) = self.entity_of_collider(hv)
            {
                self.pending_triggers.push(Trigger2d {
                    sensor: sensor_ent,
                    other: visitor_ent,
                    entered: true,
                });
            }
        }

        if !self.pending_events.is_empty() {
            // Apply contact/sensor ends and begins using reference counts so multi-feature
            // compounds only report one begin on 0->1 and one end on 1->0, while preserving
            // ends-before-begins and collider-handle order.
            type HandleParts = (u32, u32);
            let mut deltas: BTreeMap<(HandleParts, HandleParts), i32> = BTreeMap::new();
            for &(h1, h2, started) in &self.pending_events {
                let (ha, hb) = (h1.into_raw_parts(), h2.into_raw_parts());
                let key = if ha <= hb { (ha, hb) } else { (hb, ha) };
                let entry = deltas.entry(key).or_insert(0);
                if started {
                    *entry += 1;
                } else {
                    *entry -= 1;
                }
            }

            // Ends first.
            for (&(collider_a, collider_b), &delta) in &deltas {
                if delta >= 0 {
                    continue;
                }
                let prev = self
                    .touching_counts
                    .get(&(collider_a, collider_b))
                    .copied()
                    .unwrap_or(0);
                let next = prev.saturating_sub((-delta) as u32);
                if next == 0 {
                    self.touching_counts.remove(&(collider_a, collider_b));
                    if let Some(t) = self
                        .touching
                        .iter()
                        .find(|p| p.collider_a == collider_a && p.collider_b == collider_b)
                        .copied()
                    {
                        self.touching.remove(&t);
                        out_collisions.push(Collision2d {
                            a: t.entity_a,
                            b: t.entity_b,
                            started: false,
                        });
                    }
                } else {
                    self.touching_counts.insert((collider_a, collider_b), next);
                }
            }

            // Begins second.
            for (&(collider_a, collider_b), &delta) in &deltas {
                if delta <= 0 {
                    continue;
                }
                let prev = self
                    .touching_counts
                    .get(&(collider_a, collider_b))
                    .copied()
                    .unwrap_or(0);
                let next = prev.saturating_add(delta as u32);
                self.touching_counts.insert((collider_a, collider_b), next);
                if prev == 0 {
                    let h1 = RawCollider2dHandle::from_raw_parts(collider_a.0, collider_a.1);
                    let h2 = RawCollider2dHandle::from_raw_parts(collider_b.0, collider_b.1);
                    if let (Some(entity_a), Some(entity_b)) =
                        (self.entity_of_collider(h1), self.entity_of_collider(h2))
                    {
                        let t = Touching2d {
                            collider_a,
                            collider_b,
                            entity_a,
                            entity_b,
                        };
                        if self.touching.insert(t) {
                            self.touching_inserts += 1;
                            out_collisions.push(Collision2d {
                                a: t.entity_a,
                                b: t.entity_b,
                                started: true,
                            });
                        }
                    }
                }
            }
            self.pending_events.clear();
        }

        out_triggers.append(&mut self.pending_triggers);
        self.refresh_all_views();
    }

    fn lookup_entity_including_touching(&self, handle: RawCollider2dHandle) -> Option<Entity> {
        if let Some(e) = self.entity_of_collider(handle) {
            return Some(e);
        }
        let parts = handle.into_raw_parts();
        self.touching.iter().find_map(|t| {
            if t.collider_a == parts {
                Some(t.entity_a)
            } else if t.collider_b == parts {
                Some(t.entity_b)
            } else {
                None
            }
        })
    }

    pub(crate) fn shift_origin_2d(&mut self, shift: Vec2) {
        if !shift.is_finite() {
            return;
        }
        let shift_3 = CoreVec3::new(shift.x, shift.y, 0.0);
        // Shift all rigid bodies (including attached colliders).
        let body_ids: Vec<BodyId> = self.body_records.values().map(|r| r.core_id).collect();
        for core_id in body_ids {
            if !self.core.is_alive(core_id) {
                continue;
            }
            let xf = self.core.transform(core_id);
            let moved = CoreTransform::new(xf.p - shift_3, xf.q);
            self.core.set_body_transform_preserved(core_id, moved, false);
        }
        // Shift all free (body-less) static colliders.
        let free_ids: Vec<BodyId> = self
            .collider_records
            .values()
            .filter(|r| r.parent_body.is_none())
            .map(|r| r.core_id)
            .collect();
        for core_id in free_ids {
            if !self.core.is_alive(core_id) {
                continue;
            }
            let xf = self.core.transform(core_id);
            let moved = CoreTransform::new(xf.p - shift_3, xf.q);
            self.core.set_body_transform_preserved(core_id, moved, false);
        }
        // Shift mouse joint anchors.
        let anchors: Vec<BodyId> = self
            .joints_by_entity
            .values()
            .filter_map(|jr| jr.mouse_anchor)
            .collect();
        for anchor_id in anchors {
            if !self.core.is_alive(anchor_id) {
                continue;
            }
            let xf = self.core.transform(anchor_id);
            let moved = CoreTransform::new(xf.p - shift_3, xf.q);
            self.core.set_body_transform_preserved(anchor_id, moved, false);
        }
        // Shift tilemap chunk bodies and record new world offset.
        let mut chunk_ids = Vec::new();
        for tm in self.tilemaps.values_mut() {
            tm.world_offset -= shift;
            for ch in tm.chunks.values() {
                chunk_ids.push(ch.core_id);
            }
        }
        for core_id in chunk_ids {
            if !self.core.is_alive(core_id) {
                continue;
            }
            let xf = self.core.transform(core_id);
            let moved = CoreTransform::new(xf.p - shift_3, xf.q);
            self.core.set_body_transform_preserved(core_id, moved, false);
        }
        self.refresh_all_views();
    }

    pub(crate) fn dynamic_body_pose_vel(&self, handle: RawBody2dHandle) -> Option<(Vec2, f32, Vec2, f32)> {
        let rec = self.body_records.get(&handle)?;
        if rec.kind != BodyKind::Dynamic || !self.core.is_alive(rec.core_id) {
            return None;
        }
        let p = self.core.position(rec.core_id);
        let q = self.core.rotation(rec.core_id);
        let rot = rot_view_of_core_quat(q);
        let angle = regia_core::math::det_atan2(rot.im, rot.re);
        let lv = self.core.linear_velocity(rec.core_id);
        let av = self.core.angular_velocity(rec.core_id).z;
        Some((Vec2::new(p.x, p.y), angle, Vec2::new(lv.x, lv.y), av))
    }

    fn refresh_body_view(&mut self, handle: RawBody2dHandle) {
        let Some(rec) = self.body_records.get(&handle) else {
            return;
        };
        if !self.core.is_alive(rec.core_id) {
            return;
        }
        let p = self.core.position(rec.core_id);
        let q = self.core.rotation(rec.core_id);
        let lv = self.core.linear_velocity(rec.core_id);
        let av = self.core.angular_velocity(rec.core_id).z;
        let sleeping = rec.kind == BodyKind::Dynamic && !self.core.is_awake(rec.core_id);
        self.world.bodies.entries.insert(
            handle,
            Body2dView {
                kind: rec.kind,
                translation: Vec2::new(p.x, p.y),
                rotation: rot_view_of_core_quat(q),
                linvel: Vec2::new(lv.x, lv.y),
                angvel: av,
                sleeping,
            },
        );
    }

    fn refresh_collider_view(&mut self, handle: RawCollider2dHandle) {
        let Some(rec) = self.collider_records.get(&handle) else {
            return;
        };
        if !self.core.is_alive(rec.core_id) {
            return;
        }
        let xf = self.core.transform(rec.core_id);
        let rot = rot_view_of_core_quat(xf.q);
        let world_pos = if rec.parent_body.is_some() {
            Vec2::new(xf.p.x, xf.p.y) + rot.rotate(rec.offset)
        } else {
            Vec2::new(xf.p.x, xf.p.y)
        };
        let aabb = core_aabb_to_2d(rec.core_shape.compute_aabb(xf));
        self.world.colliders.entries.insert(
            handle,
            Collider2dView {
                translation: world_pos,
                rotation: rot,
                friction: rec.friction,
                restitution: rec.restitution,
                density: rec.density,
                sensor: rec.sensor,
                aabb,
            },
        );
    }

    fn refresh_all_views(&mut self) {
        for (&handle, rec) in &self.body_records {
            if !self.core.is_alive(rec.core_id) {
                continue;
            }
            let p = self.core.position(rec.core_id);
            let q = self.core.rotation(rec.core_id);
            let lv = self.core.linear_velocity(rec.core_id);
            let av = self.core.angular_velocity(rec.core_id).z;
            let sleeping = rec.kind == BodyKind::Dynamic && !self.core.is_awake(rec.core_id);
            self.world.bodies.entries.insert(
                handle,
                Body2dView {
                    kind: rec.kind,
                    translation: Vec2::new(p.x, p.y),
                    rotation: rot_view_of_core_quat(q),
                    linvel: Vec2::new(lv.x, lv.y),
                    angvel: av,
                    sleeping,
                },
            );
        }
        for (&handle, rec) in &self.collider_records {
            if !self.core.is_alive(rec.core_id) {
                continue;
            }
            let xf = self.core.transform(rec.core_id);
            let rot = rot_view_of_core_quat(xf.q);
            let world_pos = if rec.parent_body.is_some() {
                Vec2::new(xf.p.x, xf.p.y) + rot.rotate(rec.offset)
            } else {
                Vec2::new(xf.p.x, xf.p.y)
            };
            let aabb = core_aabb_to_2d(rec.core_shape.compute_aabb(xf));
            self.world.colliders.entries.insert(
                handle,
                Collider2dView {
                    translation: world_pos,
                    rotation: rot,
                    friction: rec.friction,
                    restitution: rec.restitution,
                    density: rec.density,
                    sensor: rec.sensor,
                    aabb,
                },
            );
        }
    }
}
