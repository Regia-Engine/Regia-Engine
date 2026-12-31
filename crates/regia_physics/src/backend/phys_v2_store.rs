// SPDX-License-Identifier: MPL-2.0
//! Authoritative Regia-owned handle, body, and collider store for `phys_v2` (ADR-15736).
//!
//! Under `phys_v2`, [`OwnStore`] owns all body and collider handles, descriptors, shapes, mass
//! properties, and parent-child links without allocating rapier's `RigidBodySet`, `ColliderSet`,
//! or parry `SharedShape`s during normal gameplay, stepping, or spatial queries.
//!
//! Rapier handle types (`RigidBodyHandle`, `ColliderHandle`) stay at the public API edge as thin
//! `(index, generation)` keys whose allocation order matches `rapier3d::data::Arena` exactly
//! (LIFO free list, ascending index growth, global monotonic generation counter). When a legacy
//! caller accesses raw rapier sets (`Deref`, `DerefMut`, `get`, `get_mut`, `query_pipeline`), the
//! compact [`TopoOp`] journal replays into lazily created compatibility sets with identical
//! `(index, generation)` handles, `RigidBody::colliders()`, and `Collider::parent()`.
//!
//! Provenance:
//! - Generational arena layout (LIFO free list + global generation counter): standard generational
//!   index arena matching `rapier3d::data::Arena` (Apache-2.0).
//! - Analytical rigid-body mass properties (box, sphere, capsule, cylinder, cone) and parallel-axis
//!   combination: textbook solid-body mechanics (Eberly / Goldstein) and symmetric 3x3 Jacobi
//!   eigendecomposition (Golub & Van Loan, *Matrix Computations*). Principal frames are Shepperd
//!   quaternions from `regia_phys_core::hover::basis_to_quaternion` (`linalg::sqrt`, `w >= 0`).

use std::sync::{Arc, OnceLock};

use rapier3d::dynamics::{
    CoefficientCombineRule, LockedAxes, MassProperties, RigidBody, RigidBodyActivation,
    RigidBodyAdditionalMassProps, RigidBodyBuilder, RigidBodyHandle, RigidBodyType,
};
use rapier3d::geometry::{
    ActiveCollisionTypes, Collider, ColliderBuilder, ColliderHandle, InteractionGroups, SharedShape,
    TypedShape,
};
use rapier3d::math::Pose;
use rapier3d::pipeline::{ActiveEvents, ActiveHooks};
use regia_core::math::det::{quat_mul, quat_rotate};
use regia_core::math::{Mat3 as GlamMat3, Quat, Vec3};
use regia_phys_core::det_math::{DetMath, PinnedLibm};
use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::linalg::{
    Aabb as CoreAabb, Mat3 as CoreMat3, Transform as CoreTransform, Vec3 as CoreVec3,
};
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::{MassData, Shape};

use super::phys_v2::{pose_compose, pose_point};
use crate::components::{
    BodyKind, Collider as ColliderComp, ColliderRole, ColliderShape, Mass, RigidBody as BodyComp,
};
use crate::convert::{
    from_rapier_pose, from_rapier_rotation, from_rapier_vec3, to_rapier_pose, to_rapier_vec3,
};
use crate::layers::PhysicsLayers;
use crate::step::{shape_axis_rotation, shape_to_shared_shape};

/// Segments around a cylinder or cone when converted to a core convex hull.
pub(super) const ROUND_SUBDIVISIONS: u32 = 16;

/// Unit cuboid vertex order matching `parry3d::shape::Cuboid::to_trimesh` for bit-exact hull faces.
const CUBOID_UNIT_VERTS: [[f32; 3]; 8] = [
    [-0.5, -0.5, 0.5],
    [-0.5, -0.5, -0.5],
    [0.5, -0.5, -0.5],
    [0.5, -0.5, 0.5],
    [-0.5, 0.5, 0.5],
    [-0.5, 0.5, -0.5],
    [0.5, 0.5, -0.5],
    [0.5, 0.5, 0.5],
];

/// Unit cuboid triangle indices matching `parry3d::shape::Cuboid::to_trimesh`.
const CUBOID_TRIS: [[u32; 3]; 12] = [
    [4, 5, 0],
    [5, 1, 0],
    [5, 6, 1],
    [6, 2, 1],
    [6, 7, 3],
    [2, 6, 3],
    [7, 4, 0],
    [3, 7, 0],
    [0, 1, 2],
    [3, 0, 2],
    [7, 6, 5],
    [4, 7, 5],
];

/// FNV-1a 64-bit mixer. Shape fingerprints mix geometry bits only, so two processes that build
/// the same shapes produce the same rebuild signature.
struct Fnv64(u64);

impl Fnv64 {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn mix_u64(&mut self, value: u64) {
        self.0 ^= value;
        self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
    }

    fn mix_u32(&mut self, value: u32) {
        self.mix_u64(u64::from(value));
    }

    fn mix_usize(&mut self, value: usize) {
        self.mix_u64(value as u64);
    }

    fn mix_f32(&mut self, value: f32) {
        self.mix_u64(u64::from(value.to_bits()));
    }

    fn mix_vec3(&mut self, value: Vec3) {
        self.mix_f32(value.x);
        self.mix_f32(value.y);
        self.mix_f32(value.z);
    }

    fn mix_quat(&mut self, value: Quat) {
        self.mix_f32(value.x);
        self.mix_f32(value.y);
        self.mix_f32(value.z);
        self.mix_f32(value.w);
    }

    fn finish(self) -> u64 {
        self.0
    }
}

#[inline]
fn cv_glam(v: Vec3) -> CoreVec3 {
    CoreVec3::new(v.x, v.y, v.z)
}

#[inline]
fn from_core_vec3(v: CoreVec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

#[inline]
fn inv_f32(x: f32) -> f32 {
    if x == 0.0 { 0.0 } else { 1.0 / x }
}

/// Composes two `(translation, rotation)` rigid transforms: `a * b`.
#[inline]
pub(crate) fn compose_pose(a: (Vec3, Quat), b: (Vec3, Quat)) -> (Vec3, Quat) {
    (a.0 + quat_rotate(a.1, b.0), quat_mul(a.1, b.1))
}

/// Transforms a local `CoreAabb` by rigid transform `(translation, rotation)`.
#[inline]
pub(crate) fn transform_core_aabb(pose: (Vec3, Quat), aabb: CoreAabb) -> CoreAabb {
    let center = Vec3::new(
        0.5 * (aabb.lower.x + aabb.upper.x),
        0.5 * (aabb.lower.y + aabb.upper.y),
        0.5 * (aabb.lower.z + aabb.upper.z),
    );
    let half = Vec3::new(
        0.5 * (aabb.upper.x - aabb.lower.x),
        0.5 * (aabb.upper.y - aabb.lower.y),
        0.5 * (aabb.upper.z - aabb.lower.z),
    );
    let world_center = pose.0 + quat_rotate(pose.1, center);
    let rot = GlamMat3::from_quat(pose.1);
    let abs_rot = GlamMat3::from_cols(rot.x_axis.abs(), rot.y_axis.abs(), rot.z_axis.abs());
    let world_half = abs_rot * half;
    CoreAabb {
        lower: cv_glam(world_center - world_half),
        upper: cv_glam(world_center + world_half),
    }
}

#[inline]
fn rapier_aabb_to_core(aabb: rapier3d::parry::bounding_volume::Aabb) -> CoreAabb {
    CoreAabb {
        lower: CoreVec3::new(aabb.mins.x, aabb.mins.y, aabb.mins.z),
        upper: CoreVec3::new(aabb.maxs.x, aabb.maxs.y, aabb.maxs.z),
    }
}

// ---------------------------------------------------------------------------
// Generational slot arena
// ---------------------------------------------------------------------------

enum SlotEntry<T> {
    Free { next_free: Option<u32> },
    Occupied { generation: u32, value: T },
}

/// Generational slot arena matching `rapier3d::data::Arena` handle assignment and iteration order.
pub(crate) struct SlotArena<T> {
    items: Vec<SlotEntry<T>>,
    generation: u32,
    free_list_head: Option<u32>,
    len: usize,
}

impl<T> Default for SlotArena<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> SlotArena<T> {
    /// Creates an empty arena.
    pub(crate) fn new() -> Self {
        Self {
            items: Vec::new(),
            generation: 0,
            free_list_head: None,
            len: 0,
        }
    }

    /// Number of live entries.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Inserts `value`, returning its `(index, generation)` handle key.
    pub(crate) fn insert(&mut self, value: T) -> (u32, u32) {
        let generation = self.generation;
        self.len += 1;
        if let Some(index) = self.free_list_head {
            let slot = &mut self.items[index as usize];
            let next_free = match *slot {
                SlotEntry::Free { next_free } => next_free,
                SlotEntry::Occupied { .. } => unreachable!("corrupt arena free list"),
            };
            self.free_list_head = next_free;
            *slot = SlotEntry::Occupied { generation, value };
            (index, generation)
        } else {
            let index = self.items.len() as u32;
            self.items.push(SlotEntry::Occupied { generation, value });
            (index, generation)
        }
    }

    /// Removes and returns the entry at `key` when its generation matches.
    pub(crate) fn remove(&mut self, key: (u32, u32)) -> Option<T> {
        let slot = self.items.get_mut(key.0 as usize)?;
        match *slot {
            SlotEntry::Occupied { generation, .. } if generation == key.1 => {
                let prev = std::mem::replace(
                    slot,
                    SlotEntry::Free {
                        next_free: self.free_list_head,
                    },
                );
                self.free_list_head = Some(key.0);
                self.generation = self.generation.wrapping_add(1);
                self.len -= 1;
                match prev {
                    SlotEntry::Occupied { value, .. } => Some(value),
                    SlotEntry::Free { .. } => unreachable!(),
                }
            }
            _ => None,
        }
    }

    /// Whether `key` refers to a live entry.
    #[inline]
    pub(crate) fn contains(&self, key: (u32, u32)) -> bool {
        matches!(
            self.items.get(key.0 as usize),
            Some(SlotEntry::Occupied { generation, .. }) if *generation == key.1
        )
    }

    /// Shared reference to the live entry at `key`.
    #[inline]
    pub(crate) fn get(&self, key: (u32, u32)) -> Option<&T> {
        match self.items.get(key.0 as usize)? {
            SlotEntry::Occupied { generation, value } if *generation == key.1 => Some(value),
            _ => None,
        }
    }

    /// Mutable reference to the live entry at `key`.
    #[inline]
    pub(crate) fn get_mut(&mut self, key: (u32, u32)) -> Option<&mut T> {
        match self.items.get_mut(key.0 as usize)? {
            SlotEntry::Occupied { generation, value } if *generation == key.1 => Some(value),
            _ => None,
        }
    }

    /// Shared reference to the live entry at `index` regardless of generation.
    #[inline]
    pub(crate) fn get_unknown_gen(&self, index: u32) -> Option<(&T, (u32, u32))> {
        match self.items.get(index as usize)? {
            SlotEntry::Occupied { generation, value } => Some((value, (index, *generation))),
            SlotEntry::Free { .. } => None,
        }
    }

    /// Iterates live entries in ascending slot index order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = ((u32, u32), &T)> {
        self.items
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| match entry {
                SlotEntry::Occupied { generation, value } => Some(((idx as u32, *generation), value)),
                SlotEntry::Free { .. } => None,
            })
    }

    /// Mutably iterates live entries in ascending slot index order.
    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = ((u32, u32), &mut T)> {
        self.items
            .iter_mut()
            .enumerate()
            .filter_map(|(idx, entry)| match entry {
                SlotEntry::Occupied { generation, value } => Some(((idx as u32, *generation), value)),
                SlotEntry::Free { .. } => None,
            })
    }

    /// Number of vacant slots below the high-water mark.
    pub(crate) fn free_len(&self) -> usize {
        self.items.len() - self.len
    }

    /// The generation the next insertion gets.
    pub(crate) fn next_generation(&self) -> u32 {
        self.generation
    }

    /// Replaces the entire arena contents with an exact `(index, generation) -> value` snapshot
    /// (used only when raw `DerefMut` mutated the compatibility set's topology directly).
    ///
    /// `next_keys` holds the keys the raw set hands out next, in order ([`probe_next_keys`]), so
    /// both sides keep assigning the same handle to the same insertion.
    pub(crate) fn sync_from_raw_entries(&mut self, entries: Vec<((u32, u32), T)>, next_keys: &[(u32, u32)]) {
        let slots = entries
            .iter()
            .map(|((idx, _), _)| *idx)
            .chain(next_keys.iter().map(|(idx, _)| *idx))
            .max()
            .map_or(0, |idx| idx as usize + 1);
        self.items.clear();
        self.items
            .resize_with(slots, || SlotEntry::Free { next_free: None });
        self.len = entries.len();
        for ((idx, generation), value) in entries {
            self.items[idx as usize] = SlotEntry::Occupied { generation, value };
        }
        // Slots handed out in ascending order past the last live one need no free-list entry: an
        // insertion into a full arena takes them in the same order.
        let mut free = next_keys;
        while let Some(((idx, _), rest)) = free.split_last()
            && *idx as usize + 1 == self.items.len()
        {
            self.items.pop();
            free = rest;
        }
        let mut head = None;
        for (idx, _) in free.iter().rev() {
            self.items[*idx as usize] = SlotEntry::Free { next_free: head };
            head = Some(*idx);
        }
        self.free_list_head = head;
        if let Some((_, generation)) = next_keys.first() {
            self.generation = *generation;
        }
    }
}

/// The keys a raw rapier set hands out for its next insertions, in order, read by inserting into a
/// scratch copy (`insert`): its free list and generation are private.
///
/// `live` is the number of live entries of the raw set; `prior_free` and `prior_generation`
/// describe the own arena before the raw edits. Each raw removal frees one slot and raises the
/// generation by one, so at most `prior_free` plus the generation difference slots are vacant out
/// of order; every later key takes the next higher index.
pub(crate) fn probe_next_keys(
    live: usize,
    prior_free: usize,
    prior_generation: u32,
    mut insert: impl FnMut() -> (u32, u32),
    highest_live: Option<u32>,
) -> Vec<(u32, u32)> {
    let first = insert();
    let bound = match first.1.checked_sub(prior_generation) {
        Some(removed) => prior_free + removed as usize,
        // Another set was assigned over the old one: it freed at most one slot per generation.
        None => first.1 as usize,
    };
    let mut highest = highest_live.map_or(first.0, |live| live.max(first.0));
    let mut keys = vec![first];
    // The vacant slots are all known once live and probed ones fill every index up to the highest.
    while keys.len() <= bound || highest as usize + 1 != live + keys.len() {
        let key = insert();
        highest = highest.max(key.0);
        keys.push(key);
    }
    keys
}

// ---------------------------------------------------------------------------
// Body types and mass properties
// ---------------------------------------------------------------------------

/// Authored rigid body kind inside [`OwnStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnBodyType {
    Dynamic,
    Fixed,
    KinematicPositionBased,
    KinematicVelocityBased,
    SoftFrame,
}

impl OwnBodyType {
    #[inline]
    pub(crate) fn from_kind(kind: BodyKind) -> Self {
        match kind {
            BodyKind::Dynamic => Self::Dynamic,
            BodyKind::Kinematic => Self::KinematicPositionBased,
            BodyKind::Static => Self::Fixed,
        }
    }

    #[inline]
    pub(crate) fn from_rapier(ty: RigidBodyType) -> Self {
        match ty {
            RigidBodyType::Dynamic => Self::Dynamic,
            RigidBodyType::Fixed => Self::Fixed,
            RigidBodyType::KinematicPositionBased => Self::KinematicPositionBased,
            RigidBodyType::KinematicVelocityBased => Self::KinematicVelocityBased,
            RigidBodyType::SoftFrame => Self::SoftFrame,
        }
    }

    #[inline]
    pub(crate) fn to_rapier(self) -> RigidBodyType {
        match self {
            Self::Dynamic => RigidBodyType::Dynamic,
            Self::Fixed => RigidBodyType::Fixed,
            Self::KinematicPositionBased => RigidBodyType::KinematicPositionBased,
            Self::KinematicVelocityBased => RigidBodyType::KinematicVelocityBased,
            Self::SoftFrame => RigidBodyType::SoftFrame,
        }
    }

    #[inline]
    pub(crate) fn is_dynamic(self) -> bool {
        self == Self::Dynamic
    }

    #[inline]
    pub(crate) fn is_fixed(self) -> bool {
        self == Self::Fixed
    }

    #[inline]
    pub(crate) fn is_kinematic(self) -> bool {
        matches!(self, Self::KinematicPositionBased | Self::KinematicVelocityBased)
    }
}

/// Pure-Regia local rigid-body mass properties.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct OwnMassProps {
    pub(crate) local_com: Vec3,
    pub(crate) inv_mass: f32,
    pub(crate) inv_principal_inertia: Vec3,
    pub(crate) principal_frame: Quat,
}

impl Default for OwnMassProps {
    fn default() -> Self {
        Self::zero()
    }
}

impl OwnMassProps {
    /// Massless default properties.
    #[inline]
    pub(crate) const fn zero() -> Self {
        Self {
            local_com: Vec3::ZERO,
            inv_mass: 0.0,
            inv_principal_inertia: Vec3::ZERO,
            principal_frame: Quat::IDENTITY,
        }
    }

    /// Constructs mass properties from center of mass, mass, and diagonal principal inertia.
    #[inline]
    pub(crate) fn new(local_com: Vec3, mass: f32, principal_inertia: Vec3) -> Self {
        Self::with_frame(local_com, mass, principal_inertia, Quat::IDENTITY)
    }

    /// Constructs mass properties with an explicit principal inertia frame.
    #[inline]
    pub(crate) fn with_frame(
        local_com: Vec3,
        mass: f32,
        principal_inertia: Vec3,
        principal_frame: Quat,
    ) -> Self {
        Self {
            local_com,
            inv_mass: inv_f32(mass),
            inv_principal_inertia: Vec3::new(
                inv_f32(principal_inertia.x),
                inv_f32(principal_inertia.y),
                inv_f32(principal_inertia.z),
            ),
            principal_frame,
        }
    }

    /// Whether mass, inertia, and center of mass are all zero.
    #[inline]
    pub(crate) fn is_zero(&self) -> bool {
        self.inv_mass == 0.0
            && self.inv_principal_inertia == Vec3::ZERO
            && self.local_com == Vec3::ZERO
            && self.principal_frame == Quat::IDENTITY
    }

    /// Total mass (kg), or `0.0` for infinite/zero mass.
    #[inline]
    pub(crate) fn mass(&self) -> f32 {
        inv_f32(self.inv_mass)
    }

    /// Diagonal principal moments of inertia in the principal frame.
    #[inline]
    pub(crate) fn principal_inertia(&self) -> Vec3 {
        Vec3::new(
            inv_f32(self.inv_principal_inertia.x),
            inv_f32(self.inv_principal_inertia.y),
            inv_f32(self.inv_principal_inertia.z),
        )
    }

    /// Reconstructs the 3x3 symmetric inertia tensor in the body's local frame (`R * diag(I) * R^T`).
    pub(crate) fn reconstruct_inertia_matrix(&self) -> GlamMat3 {
        let diag = self.principal_inertia();
        let rot = GlamMat3::from_quat(self.principal_frame);
        let inv_rot = GlamMat3::from_quat(self.principal_frame.inverse());
        rot * GlamMat3::from_diagonal(diag) * inv_rot
    }

    /// Converts to [`regia_phys_core::MassData`] when mass is finite and positive.
    pub(crate) fn to_core_mass_data(self) -> Option<MassData> {
        let mass = self.mass();
        if !(mass.is_finite() && mass > 0.0) {
            return None;
        }
        let m = self.reconstruct_inertia_matrix();
        Some(MassData {
            mass,
            center: cv_glam(self.local_com),
            inertia: CoreMat3 {
                cx: cv_glam(m.x_axis),
                cy: cv_glam(m.y_axis),
                cz: cv_glam(m.z_axis),
            },
        })
    }

    /// Converts from rapier's `MassProperties` at the API edge.
    #[inline]
    pub(crate) fn from_rapier(mp: MassProperties) -> Self {
        Self {
            local_com: from_rapier_vec3(mp.local_com),
            inv_mass: mp.inv_mass,
            inv_principal_inertia: from_rapier_vec3(mp.inv_principal_inertia),
            principal_frame: from_rapier_rotation(mp.principal_inertia_local_frame),
        }
    }

    /// Converts to rapier's `MassProperties` at the API edge.
    #[inline]
    pub(crate) fn to_rapier(self) -> MassProperties {
        MassProperties {
            local_com: to_rapier_vec3(self.local_com),
            inv_mass: self.inv_mass,
            inv_principal_inertia: to_rapier_vec3(self.inv_principal_inertia),
            principal_inertia_local_frame: crate::convert::to_rapier_rotation(self.principal_frame),
        }
    }

    /// Transforms mass properties by a local rigid transform `(translation, rotation)`.
    #[inline]
    pub(crate) fn transform_by(&self, translation: Vec3, rotation: Quat) -> Self {
        Self {
            local_com: translation + quat_rotate(rotation, self.local_com),
            inv_mass: self.inv_mass,
            inv_principal_inertia: self.inv_principal_inertia,
            principal_frame: quat_mul(rotation, self.principal_frame),
        }
    }

    /// Rescales mass (and optionally angular inertia proportionally to `new_mass / prev_mass`).
    #[inline]
    pub(crate) fn set_mass(&mut self, new_mass: f32, adjust_angular_inertia: bool) {
        let new_inv_mass = inv_f32(new_mass);
        if adjust_angular_inertia {
            let curr_mass = inv_f32(self.inv_mass);
            self.inv_principal_inertia *= new_inv_mass * curr_mass;
        }
        self.inv_mass = new_inv_mass;
    }

    /// Parallel-axis shifted inertia matrix about `self.local_com + shift`.
    fn shifted_inertia_matrix(&self, shift: Vec3) -> GlamMat3 {
        let matrix = self.reconstruct_inertia_matrix();
        if self.inv_mass != 0.0 {
            let mass = 1.0 / self.inv_mass;
            let diag = shift.length_squared();
            let outer = GlamMat3::from_cols(
                Vec3::new(diag - shift.x * shift.x, -shift.x * shift.y, -shift.x * shift.z),
                Vec3::new(-shift.y * shift.x, diag - shift.y * shift.y, -shift.y * shift.z),
                Vec3::new(-shift.z * shift.x, -shift.z * shift.y, diag - shift.z * shift.z),
            );
            matrix + outer * mass
        } else {
            matrix
        }
    }

    /// Unit quaternion of a right-handed orthonormal principal basis.
    ///
    /// Uses Shepperd's extraction (`basis_to_quaternion`) so the bits come from `linalg::sqrt`
    /// and the scalar part is non-negative.
    fn quat_from_principal_basis(basis: GlamMat3) -> Quat {
        let to_core = |v: Vec3| regia_phys_core::Vec3::new(v.x, v.y, v.z);
        let axes = regia_phys_core::types::Basis3 {
            right: to_core(basis.x_axis),
            up: to_core(basis.y_axis),
            front: to_core(basis.z_axis),
        };
        let q = regia_phys_core::hover::basis_to_quaternion(&axes);
        let frame = Quat::from_xyzw(q.v.x, q.v.y, q.v.z, q.s);
        if frame.is_finite() { frame } else { Quat::IDENTITY }
    }

    /// Builds principal mass properties from a 3x3 symmetric inertia tensor via Jacobi
    /// eigendecomposition (Golub & Van Loan).
    pub(crate) fn from_inertia_matrix(local_com: Vec3, mass: f32, inertia: GlamMat3) -> Self {
        let mut a = [
            [
                inertia.x_axis.x,
                0.5 * (inertia.x_axis.y + inertia.y_axis.x),
                0.5 * (inertia.x_axis.z + inertia.z_axis.x),
            ],
            [
                0.5 * (inertia.x_axis.y + inertia.y_axis.x),
                inertia.y_axis.y,
                0.5 * (inertia.y_axis.z + inertia.z_axis.y),
            ],
            [
                0.5 * (inertia.x_axis.z + inertia.z_axis.x),
                0.5 * (inertia.y_axis.z + inertia.z_axis.y),
                inertia.z_axis.z,
            ],
        ];
        let max_diag = a[0][0].abs().max(a[1][1].abs()).max(a[2][2].abs());
        let max_off = a[0][1].abs().max(a[0][2].abs()).max(a[1][2].abs());
        if max_off <= 1.0e-7 * max_diag.max(1.0) {
            let principal = Vec3::new(a[0][0].max(0.0), a[1][1].max(0.0), a[2][2].max(0.0));
            return Self::with_frame(local_com, mass, principal, Quat::IDENTITY);
        }

        // Eigenvector columns stored in `v` (starts as identity).
        let mut v = [[1.0f32, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        for _ in 0..24 {
            // Find largest off-diagonal element (p < q).
            let (p, q) = {
                let a01 = a[0][1].abs();
                let a02 = a[0][2].abs();
                let a12 = a[1][2].abs();
                if a01 >= a02 && a01 >= a12 {
                    (0, 1)
                } else if a02 >= a12 {
                    (0, 2)
                } else {
                    (1, 2)
                }
            };
            let apq = a[p][q];
            if apq.abs() <= 1.0e-7 * max_diag.max(1.0) {
                break;
            }
            let diff = a[q][q] - a[p][p];
            let t = if apq.abs() < 1.0e-20 * diff.abs() {
                apq / diff
            } else {
                let phi = 0.5 * diff / apq;
                let root = regia_phys_core::linalg::sqrt(phi * phi + 1.0);
                let denom = if phi >= 0.0 { phi + root } else { phi - root };
                1.0 / denom
            };
            let c = 1.0 / regia_phys_core::linalg::sqrt(1.0 + t * t);
            let s = t * c;
            let tau = s / (1.0 + c);

            a[p][p] -= t * apq;
            a[q][q] += t * apq;
            a[p][q] = 0.0;
            a[q][p] = 0.0;
            let r = 3 - p - q;
            let arp = a[r][p];
            let arq = a[r][q];
            a[r][p] = arp - s * (arq + tau * arp);
            a[p][r] = a[r][p];
            a[r][q] = arq + s * (arp - tau * arq);
            a[q][r] = a[r][q];

            for row in &mut v {
                let vrp = row[p];
                let vrq = row[q];
                row[p] = vrp - s * (vrq + tau * vrp);
                row[q] = vrq + s * (vrp - tau * vrq);
            }
        }

        let mut cx = Vec3::new(v[0][0], v[1][0], v[2][0]);
        let cy = Vec3::new(v[0][1], v[1][1], v[2][1]);
        let cz = Vec3::new(v[0][2], v[1][2], v[2][2]);
        let mut basis = GlamMat3::from_cols(cx, cy, cz);
        if basis.determinant() < 0.0 {
            cx = -cx;
            basis = GlamMat3::from_cols(cx, cy, cz);
        }
        let frame = Self::quat_from_principal_basis(basis);
        let principal = Vec3::new(a[0][0].max(0.0), a[1][1].max(0.0), a[2][2].max(0.0));
        Self::with_frame(local_com, mass, principal, frame)
    }

    /// Combines two local mass properties using the parallel-axis theorem.
    pub(crate) fn combine(self, other: Self) -> Self {
        if self.is_zero() {
            return other;
        }
        if other.is_zero() {
            return self;
        }
        let m1 = inv_f32(self.inv_mass);
        let m2 = inv_f32(other.inv_mass);
        let new_mass = m1 + m2;
        let inv_mass = inv_f32(new_mass);
        let local_com = (self.local_com * m1 + other.local_com * m2) * inv_mass;
        let i1 = self.shifted_inertia_matrix(local_com - self.local_com);
        let i2 = other.shifted_inertia_matrix(local_com - other.local_com);
        Self::from_inertia_matrix(local_com, new_mass, i1 + i2)
    }

    /// Analytical cuboid mass properties matching parry's formula.
    pub(crate) fn from_box(density: f32, half_extents: Vec3) -> Self {
        let volume = half_extents.x * half_extents.y * half_extents.z * 8.0;
        let ix = (half_extents.x * half_extents.x) / 3.0;
        let iy = (half_extents.y * half_extents.y) / 3.0;
        let iz = (half_extents.z * half_extents.z) / 3.0;
        let mass = volume * density;
        let inertia = Vec3::new(iy + iz, ix + iz, ix + iy) * mass;
        Self::new(Vec3::ZERO, mass, inertia)
    }

    /// Analytical sphere mass properties matching parry's formula.
    pub(crate) fn from_sphere(density: f32, radius: f32) -> Self {
        let volume = std::f32::consts::PI * radius * radius * radius * 4.0 / 3.0;
        let unit_i = radius * radius * 2.0 / 5.0;
        let mass = volume * density;
        Self::new(Vec3::ZERO, mass, Vec3::splat(unit_i * mass))
    }

    /// Analytical +Y cylinder mass properties matching parry's formula.
    pub(crate) fn from_cylinder_y(density: f32, half_height: f32, radius: f32) -> Self {
        let volume = half_height * radius * radius * std::f32::consts::PI * 2.0;
        let sq_r = radius * radius;
        let sq_h = half_height * half_height * 4.0;
        let off = (sq_r * 3.0 + sq_h) / 12.0;
        let mass = volume * density;
        Self::new(Vec3::ZERO, mass, Vec3::new(off, sq_r / 2.0, off) * mass)
    }

    /// Analytical +Y capsule mass properties matching parry's formula.
    pub(crate) fn from_capsule_y(density: f32, half_height: f32, radius: f32) -> Self {
        let cyl_vol = half_height * radius * radius * std::f32::consts::PI * 2.0;
        let sq_r = radius * radius;
        let sq_h = half_height * half_height * 4.0;
        let cyl_off = (sq_r * 3.0 + sq_h) / 12.0;
        let cyl_unit_i = Vec3::new(cyl_off, sq_r / 2.0, cyl_off);

        let ball_vol = std::f32::consts::PI * radius * radius * radius * 4.0 / 3.0;
        let ball_unit_i = Vec3::splat(sq_r * 2.0 / 5.0);

        let cap_mass = (cyl_vol + ball_vol) * density;
        let mut cap_i = (cyl_unit_i * cyl_vol + ball_unit_i * ball_vol) * density;
        let h = half_height * 2.0;
        let extra = (h * h * 0.25 + h * radius * 3.0 / 8.0) * ball_vol * density;
        cap_i.x += extra;
        cap_i.z += extra;
        Self::new(Vec3::ZERO, cap_mass, cap_i)
    }

    /// Analytical +Y cone mass properties matching parry's formula.
    pub(crate) fn from_cone_y(density: f32, half_height: f32, radius: f32) -> Self {
        let volume = radius * radius * std::f32::consts::PI * half_height * 2.0 / 3.0;
        let sq_r = radius * radius;
        let sq_h = half_height * half_height * 4.0;
        let off = sq_r * 3.0 / 20.0 + sq_h * 3.0 / 80.0;
        let principal = sq_r * 3.0 / 10.0;
        let mass = volume * density;
        Self::new(
            Vec3::new(0.0, -half_height * 0.5, 0.0),
            mass,
            Vec3::new(off, principal, off) * mass,
        )
    }

    /// Polyhedral mass properties derived from a core [`Hull`].
    pub(crate) fn from_hull(density: f32, hull: &Hull) -> Self {
        let mass = density * hull.volume;
        if !(mass.is_finite() && mass > 0.0) {
            return Self::zero();
        }
        let ci = hull.central_inertia.scale(density);
        let inertia = GlamMat3::from_cols(
            from_core_vec3(ci.cx),
            from_core_vec3(ci.cy),
            from_core_vec3(ci.cz),
        );
        Self::from_inertia_matrix(from_core_vec3(hull.center), mass, inertia)
    }
}

/// Additional body-level mass properties (mirrors `RigidBodyAdditionalMassProps`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum OwnAdditionalMass {
    None,
    Mass(f32),
    MassProps(OwnMassProps),
}

impl OwnAdditionalMass {
    pub(crate) fn from_rapier(extra: Option<&RigidBodyAdditionalMassProps>) -> Self {
        match extra {
            None => Self::None,
            Some(RigidBodyAdditionalMassProps::Mass(m)) => Self::Mass(*m),
            Some(RigidBodyAdditionalMassProps::MassProps(mp)) => {
                Self::MassProps(OwnMassProps::from_rapier(*mp))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Collider shapes and mass inputs
// ---------------------------------------------------------------------------

/// Native geometry stored inside [`OwnColliderRecord`].
#[derive(Clone)]
pub(crate) enum OwnShapeKind {
    Box {
        half_extents: Vec3,
    },
    Sphere {
        radius: f32,
    },
    /// +Y-aligned capsule (axis rotation already baked into collider local rotation).
    CapsuleY {
        half_height: f32,
        radius: f32,
    },
    /// +Y-aligned cylinder (axis rotation already baked into collider local rotation).
    CylinderY {
        half_height: f32,
        radius: f32,
    },
    /// +Y-aligned cone (axis rotation already baked into collider local rotation).
    ConeY {
        half_height: f32,
        radius: f32,
    },
    /// 3D convex hull stored as its quickhull triangle mesh.
    ConvexHull {
        points: Vec<Vec3>,
        indices: Vec<[u32; 3]>,
    },
    /// Static/kinematic triangle mesh.
    TriMesh {
        vertices: Vec<Vec3>,
        indices: Vec<[u32; 3]>,
    },
    /// Static terrain heightfield (NaN entries represent removed hole cells).
    HeightField {
        nx: usize,
        nz: usize,
        heights: Vec<f32>,
        scale: Vec3,
    },
    /// Infinite half-space with outward unit normal.
    HalfSpace {
        normal: Vec3,
    },
    /// Compound of child shapes at local poses.
    Compound {
        children: Vec<((Vec3, Quat), OwnShape)>,
    },
    /// Fallback parry shape entered via raw compatibility API (e.g. `RoundCuboid`, coplanar quad).
    Compat(SharedShape),
}

/// Regia-owned collider shape with cached local AABB and lazy parry compatibility view.
pub(crate) struct OwnShape {
    kind: OwnShapeKind,
    local_aabb: CoreAabb,
    compat_shape: OnceLock<SharedShape>,
    identity: u64,
}

impl Clone for OwnShape {
    fn clone(&self) -> Self {
        let compat_shape = OnceLock::new();
        if let Some(shared) = self.compat_shape.get() {
            let _ = compat_shape.set(shared.clone());
        }
        Self {
            kind: self.kind.clone(),
            local_aabb: self.local_aabb,
            compat_shape,
            identity: self.identity,
        }
    }
}

/// Geometry the local AABB does not fix.
///
/// A heightfield's interior samples and removed cells, a compound's child order and poses,
/// a capsule's endpoints, a triangle or segment's vertices, a round shape's border radius
/// (the outer AABB is the inner extents plus that radius), a polyline's interior vertices,
/// a voxel grid's filled cells, and a half-space's outward normal (its local AABB is a
/// constant box) can all change while the shape's local AABB stays the same. Those bits
/// go into the rebuild signature so a later edit is not skipped.
fn mix_compat_geometry(hash: &mut Fnv64, shared: &SharedShape) {
    match shared.as_typed_shape() {
        TypedShape::Capsule(cap) => {
            hash.mix_u32(3);
            hash.mix_f32(cap.radius);
            hash.mix_vec3(from_rapier_vec3(cap.segment.a));
            hash.mix_vec3(from_rapier_vec3(cap.segment.b));
        }
        TypedShape::Segment(segment) => {
            hash.mix_u32(11);
            hash.mix_vec3(from_rapier_vec3(segment.a));
            hash.mix_vec3(from_rapier_vec3(segment.b));
        }
        TypedShape::Triangle(tri) => {
            hash.mix_u32(12);
            hash.mix_vec3(from_rapier_vec3(tri.a));
            hash.mix_vec3(from_rapier_vec3(tri.b));
            hash.mix_vec3(from_rapier_vec3(tri.c));
        }
        TypedShape::TriMesh(mesh) => {
            hash.mix_u32(7);
            hash.mix_usize(mesh.vertices().len());
            for vertex in mesh.vertices() {
                hash.mix_f32(vertex.x);
                hash.mix_f32(vertex.y);
                hash.mix_f32(vertex.z);
            }
            hash.mix_usize(mesh.indices().len());
            for tri in mesh.indices() {
                hash.mix_u32(tri[0]);
                hash.mix_u32(tri[1]);
                hash.mix_u32(tri[2]);
            }
        }
        TypedShape::ConvexPolyhedron(poly) => {
            hash.mix_u32(6);
            let (points, tris) = poly.to_trimesh();
            hash.mix_usize(points.len());
            for point in &points {
                hash.mix_f32(point.x);
                hash.mix_f32(point.y);
                hash.mix_f32(point.z);
            }
            hash.mix_usize(tris.len());
            for tri in &tris {
                hash.mix_u32(tri[0]);
                hash.mix_u32(tri[1]);
                hash.mix_u32(tri[2]);
            }
        }
        TypedShape::RoundCuboid(round) => {
            // Outer AABB is `half_extents + border_radius` on each axis, so the split is free.
            hash.mix_u32(20);
            hash.mix_f32(round.border_radius);
            hash.mix_vec3(from_rapier_vec3(round.inner_shape.half_extents));
        }
        TypedShape::RoundCylinder(round) => {
            hash.mix_u32(21);
            hash.mix_f32(round.border_radius);
            hash.mix_f32(round.inner_shape.half_height);
            hash.mix_f32(round.inner_shape.radius);
        }
        TypedShape::RoundCone(round) => {
            hash.mix_u32(22);
            hash.mix_f32(round.border_radius);
            hash.mix_f32(round.inner_shape.half_height);
            hash.mix_f32(round.inner_shape.radius);
        }
        TypedShape::RoundConvexPolyhedron(round) => {
            hash.mix_u32(23);
            hash.mix_f32(round.border_radius);
            let (points, tris) = round.inner_shape.to_trimesh();
            hash.mix_usize(points.len());
            for point in &points {
                hash.mix_f32(point.x);
                hash.mix_f32(point.y);
                hash.mix_f32(point.z);
            }
            hash.mix_usize(tris.len());
            for tri in &tris {
                hash.mix_u32(tri[0]);
                hash.mix_u32(tri[1]);
                hash.mix_u32(tri[2]);
            }
        }
        TypedShape::RoundTriangle(round) => {
            hash.mix_u32(25);
            hash.mix_f32(round.border_radius);
            let tri = &round.inner_shape;
            hash.mix_vec3(from_rapier_vec3(tri.a));
            hash.mix_vec3(from_rapier_vec3(tri.b));
            hash.mix_vec3(from_rapier_vec3(tri.c));
        }
        TypedShape::Polyline(line) => {
            hash.mix_u32(26);
            hash.mix_usize(line.vertices().len());
            for vertex in line.vertices() {
                hash.mix_vec3(from_rapier_vec3(*vertex));
            }
            hash.mix_usize(line.indices().len());
            for segment in line.indices() {
                hash.mix_u32(segment[0]);
                hash.mix_u32(segment[1]);
            }
        }
        TypedShape::Voxels(voxels) => {
            // BVH leaf order is not part of the shape. Sort the filled cells so two grids
            // with the same occupied coordinates hash the same.
            hash.mix_u32(24);
            hash.mix_vec3(from_rapier_vec3(voxels.voxel_size()));
            let mut cells: Vec<(i32, i32, i32, u8)> = voxels
                .voxels()
                .map(|voxel| {
                    let grid = voxel.grid_coords;
                    (grid.x, grid.y, grid.z, voxel.state.free_faces().bits())
                })
                .collect();
            cells.sort_unstable();
            hash.mix_usize(cells.len());
            for (x, y, z, faces) in cells {
                hash.mix_u32(x.cast_unsigned());
                hash.mix_u32(y.cast_unsigned());
                hash.mix_u32(z.cast_unsigned());
                hash.mix_u32(u32::from(faces));
            }
        }
        TypedShape::HeightField(field) => {
            // `to_trimesh` bakes scale into the vertices and drops removed cells, so a hole
            // or an interior sample changes the hash when min and max height do not.
            hash.mix_u32(8);
            hash.mix_vec3(from_rapier_vec3(field.scale()));
            let (points, tris) = field.to_trimesh();
            hash.mix_usize(points.len());
            for point in &points {
                hash.mix_f32(point.x);
                hash.mix_f32(point.y);
                hash.mix_f32(point.z);
            }
            hash.mix_usize(tris.len());
            for tri in &tris {
                hash.mix_u32(tri[0]);
                hash.mix_u32(tri[1]);
                hash.mix_u32(tri[2]);
            }
        }
        TypedShape::Compound(compound) => {
            hash.mix_u32(10);
            let children = compound.shapes();
            hash.mix_usize(children.len());
            for (pose, child) in children {
                let (translation, rotation) = from_rapier_pose(pose);
                hash.mix_vec3(translation);
                hash.mix_quat(rotation);
                hash.mix_u32(100 + child.shape_type() as u32);
                let aabb = child.compute_local_aabb();
                hash.mix_f32(aabb.mins.x);
                hash.mix_f32(aabb.mins.y);
                hash.mix_f32(aabb.mins.z);
                hash.mix_f32(aabb.maxs.x);
                hash.mix_f32(aabb.maxs.y);
                hash.mix_f32(aabb.maxs.z);
                mix_compat_geometry(hash, child);
            }
        }
        TypedShape::HalfSpace(half) => {
            // `local_aabb` is `±Vector::MAX / 2` for every normal, so the plane is free.
            hash.mix_u32(27);
            hash.mix_vec3(from_rapier_vec3(half.normal));
        }
        _ => {}
    }
}

/// Geometry fingerprint of `kind`. Equal geometry hashes equal in every process.
fn shape_fingerprint(kind: &OwnShapeKind) -> u64 {
    let mut hash = Fnv64::new();
    match kind {
        OwnShapeKind::Box { half_extents } => {
            hash.mix_u32(1);
            hash.mix_vec3(*half_extents);
        }
        OwnShapeKind::Sphere { radius } => {
            hash.mix_u32(2);
            hash.mix_f32(*radius);
        }
        OwnShapeKind::CapsuleY { half_height, radius } => {
            hash.mix_u32(3);
            hash.mix_f32(*half_height);
            hash.mix_f32(*radius);
        }
        OwnShapeKind::CylinderY { half_height, radius } => {
            hash.mix_u32(4);
            hash.mix_f32(*half_height);
            hash.mix_f32(*radius);
        }
        OwnShapeKind::ConeY { half_height, radius } => {
            hash.mix_u32(5);
            hash.mix_f32(*half_height);
            hash.mix_f32(*radius);
        }
        OwnShapeKind::ConvexHull { points, indices } => {
            hash.mix_u32(6);
            hash.mix_usize(points.len());
            for point in points {
                hash.mix_vec3(*point);
            }
            hash.mix_usize(indices.len());
            for tri in indices {
                hash.mix_u32(tri[0]);
                hash.mix_u32(tri[1]);
                hash.mix_u32(tri[2]);
            }
        }
        OwnShapeKind::TriMesh { vertices, indices } => {
            hash.mix_u32(7);
            hash.mix_usize(vertices.len());
            for vertex in vertices {
                hash.mix_vec3(*vertex);
            }
            hash.mix_usize(indices.len());
            for tri in indices {
                hash.mix_u32(tri[0]);
                hash.mix_u32(tri[1]);
                hash.mix_u32(tri[2]);
            }
        }
        OwnShapeKind::HeightField {
            nx,
            nz,
            heights,
            scale,
        } => {
            hash.mix_u32(8);
            hash.mix_usize(*nx);
            hash.mix_usize(*nz);
            hash.mix_usize(heights.len());
            for height in heights {
                hash.mix_f32(*height);
            }
            hash.mix_vec3(*scale);
        }
        OwnShapeKind::HalfSpace { normal } => {
            hash.mix_u32(9);
            hash.mix_vec3(*normal);
        }
        OwnShapeKind::Compound { children } => {
            hash.mix_u32(10);
            hash.mix_usize(children.len());
            for (pose, child) in children {
                hash.mix_vec3(pose.0);
                hash.mix_quat(pose.1);
                hash.mix_u64(child.identity);
            }
        }
        OwnShapeKind::Compat(shared) => {
            hash.mix_u32(100 + shared.shape_type() as u32);
            let aabb = shared.compute_local_aabb();
            hash.mix_f32(aabb.mins.x);
            hash.mix_f32(aabb.mins.y);
            hash.mix_f32(aabb.mins.z);
            hash.mix_f32(aabb.maxs.x);
            hash.mix_f32(aabb.maxs.y);
            hash.mix_f32(aabb.maxs.z);
            mix_compat_geometry(&mut hash, shared);
        }
    }
    hash.finish()
}

impl OwnShape {
    fn new(kind: OwnShapeKind, local_aabb: CoreAabb, compat: Option<SharedShape>) -> Self {
        let identity = shape_fingerprint(&kind);
        let compat_shape = OnceLock::new();
        if let Some(shared) = compat {
            let _ = compat_shape.set(shared);
        }
        Self {
            kind,
            local_aabb,
            compat_shape,
            identity,
        }
    }

    /// Validates and builds an [`OwnShape`] from a Regia [`ColliderShape`] without allocating a
    /// parry `SharedShape` for any standard shape.
    pub(crate) fn from_collider_shape(shape: &ColliderShape) -> Option<Self> {
        let size_ok = |values: &[f32]| values.iter().all(|v| v.is_finite() && *v >= 0.0);
        match shape {
            ColliderShape::Box { half_extents } => {
                if !size_ok(&half_extents.to_array()) {
                    return None;
                }
                let aabb = CoreAabb {
                    lower: cv_glam(-*half_extents),
                    upper: cv_glam(*half_extents),
                };
                Some(Self::new(
                    OwnShapeKind::Box {
                        half_extents: *half_extents,
                    },
                    aabb,
                    None,
                ))
            }
            ColliderShape::Sphere { radius } => {
                if !size_ok(&[*radius]) {
                    return None;
                }
                let ext = CoreVec3::new(*radius, *radius, *radius);
                Some(Self::new(
                    OwnShapeKind::Sphere { radius: *radius },
                    CoreAabb {
                        lower: -ext,
                        upper: ext,
                    },
                    None,
                ))
            }
            ColliderShape::Capsule {
                half_height, radius, ..
            } => {
                if !size_ok(&[*half_height, *radius]) {
                    return None;
                }
                let aabb = CoreAabb {
                    lower: CoreVec3::new(-*radius, -(*half_height + *radius), -*radius),
                    upper: CoreVec3::new(*radius, *half_height + *radius, *radius),
                };
                Some(Self::new(
                    OwnShapeKind::CapsuleY {
                        half_height: *half_height,
                        radius: *radius,
                    },
                    aabb,
                    None,
                ))
            }
            ColliderShape::Cylinder {
                half_height, radius, ..
            } => {
                if !size_ok(&[*half_height, *radius])
                    || !half_height.is_sign_positive()
                    || !radius.is_sign_positive()
                {
                    return None;
                }
                let aabb = CoreAabb {
                    lower: CoreVec3::new(-*radius, -*half_height, -*radius),
                    upper: CoreVec3::new(*radius, *half_height, *radius),
                };
                Some(Self::new(
                    OwnShapeKind::CylinderY {
                        half_height: *half_height,
                        radius: *radius,
                    },
                    aabb,
                    None,
                ))
            }
            ColliderShape::Cone {
                half_height, radius, ..
            } => {
                if !size_ok(&[*half_height, *radius]) {
                    return None;
                }
                let aabb = CoreAabb {
                    lower: CoreVec3::new(-*radius, -*half_height, -*radius),
                    upper: CoreVec3::new(*radius, *half_height, *radius),
                };
                Some(Self::new(
                    OwnShapeKind::ConeY {
                        half_height: *half_height,
                        radius: *radius,
                    },
                    aabb,
                    None,
                ))
            }
            ColliderShape::ConvexHull { points } => {
                if points.len() < 3 || !points.iter().all(|p| p.is_finite()) {
                    return None;
                }
                if let Some(hull) = crate::convex_decomposition::convex_hull_of_points(points, 0) {
                    let aabb = points_aabb(&hull.vertices);
                    return Some(Self::new(
                        OwnShapeKind::ConvexHull {
                            points: hull.vertices,
                            indices: hull.triangles,
                        },
                        aabb,
                        None,
                    ));
                }
                // Flat coplanar polygons (e.g. a 2D quad) are accepted as thin convex shapes while
                // collinear/degenerate sets are rejected.
                let shared = shape_to_shared_shape(shape)?;
                Some(Self::from_shared_shape(shared))
            }
            ColliderShape::TriMesh { vertices, indices } => {
                if vertices.len() < 3
                    || indices.is_empty()
                    || !vertices.iter().all(|p| p.is_finite())
                    || indices
                        .iter()
                        .any(|tri| tri.iter().any(|&i| i as usize >= vertices.len()))
                {
                    return None;
                }
                let aabb = points_aabb(vertices);
                Some(Self::new(
                    OwnShapeKind::TriMesh {
                        vertices: vertices.clone(),
                        indices: indices.clone(),
                    },
                    aabb,
                    None,
                ))
            }
            ColliderShape::HeightField {
                nx,
                nz,
                heights,
                scale,
            } => {
                if *nx < 2
                    || *nz < 2
                    || nx.checked_mul(*nz) != Some(heights.len())
                    || !scale.is_finite()
                    || !heights.iter().all(|h| !h.is_infinite())
                {
                    return None;
                }
                let (min_y, max_y) = heightfield_y_bounds(heights)?;
                let hx = 0.5 * scale.x.abs();
                let hz = 0.5 * scale.z.abs();
                let y0 = min_y * scale.y;
                let y1 = max_y * scale.y;
                let aabb = CoreAabb {
                    lower: CoreVec3::new(-hx, y0.min(y1), -hz),
                    upper: CoreVec3::new(hx, y0.max(y1), hz),
                };
                Some(Self::new(
                    OwnShapeKind::HeightField {
                        nx: *nx,
                        nz: *nz,
                        heights: heights.clone(),
                        scale: *scale,
                    },
                    aabb,
                    None,
                ))
            }
            ColliderShape::Compound { shapes } => {
                if shapes.is_empty() {
                    return None;
                }
                let mut children = Vec::with_capacity(shapes.len());
                let mut bounds: Option<CoreAabb> = None;
                for (offset, child) in shapes {
                    if !offset.translation.is_finite() || !offset.rotation.is_finite() {
                        return None;
                    }
                    if matches!(
                        child,
                        ColliderShape::Compound { .. } | ColliderShape::TriMesh { .. }
                    ) {
                        return None;
                    }
                    let own_child = Self::from_collider_shape(child)?;
                    let child_pose = (
                        offset.translation,
                        quat_mul(offset.rotation, shape_axis_rotation(child)),
                    );
                    let child_aabb = own_child.compute_aabb(child_pose);
                    bounds = Some(match bounds {
                        Some(acc) => union_aabb(acc, child_aabb),
                        None => child_aabb,
                    });
                    children.push((child_pose, own_child));
                }
                Some(Self::new(
                    OwnShapeKind::Compound { children },
                    bounds.unwrap_or_else(zero_aabb),
                    None,
                ))
            }
        }
    }

    /// Wraps a parry `SharedShape` entered through the raw compatibility API.
    pub(crate) fn from_shared_shape(shared: SharedShape) -> Self {
        let local_aabb = rapier_aabb_to_core(shared.compute_local_aabb());
        let kind = match shared.as_typed_shape() {
            TypedShape::Cuboid(c) => OwnShapeKind::Box {
                half_extents: from_rapier_vec3(c.half_extents),
            },
            TypedShape::Ball(b) => OwnShapeKind::Sphere { radius: b.radius },
            TypedShape::Cylinder(c) => OwnShapeKind::CylinderY {
                half_height: c.half_height,
                radius: c.radius,
            },
            TypedShape::Cone(c) => OwnShapeKind::ConeY {
                half_height: c.half_height,
                radius: c.radius,
            },
            TypedShape::HalfSpace(h) => OwnShapeKind::HalfSpace {
                normal: from_rapier_vec3(h.normal),
            },
            TypedShape::Capsule(cap)
                if cap.segment.a.x == 0.0
                    && cap.segment.a.z == 0.0
                    && cap.segment.b.x == 0.0
                    && cap.segment.b.z == 0.0
                    && (cap.segment.a.y + cap.segment.b.y) == 0.0 =>
            {
                OwnShapeKind::CapsuleY {
                    half_height: cap.half_height(),
                    radius: cap.radius,
                }
            }
            _ => OwnShapeKind::Compat(shared.clone()),
        };
        Self::new(kind, local_aabb, Some(shared))
    }

    /// Cached local-space AABB at identity pose.
    #[inline]
    pub(crate) fn local_aabb(&self) -> CoreAabb {
        self.local_aabb
    }

    /// Geometry fingerprint. Equal shapes built in any order return the same value.
    #[inline]
    pub(crate) fn identity(&self) -> u64 {
        self.identity
    }

    /// Shape kind discriminant for rebuild signatures.
    #[inline]
    pub(crate) fn shape_type_tag(&self) -> u32 {
        match &self.kind {
            OwnShapeKind::Box { .. } => 1,
            OwnShapeKind::Sphere { .. } => 2,
            OwnShapeKind::CapsuleY { .. } => 3,
            OwnShapeKind::CylinderY { .. } => 4,
            OwnShapeKind::ConeY { .. } => 5,
            OwnShapeKind::ConvexHull { .. } => 6,
            OwnShapeKind::TriMesh { .. } => 7,
            OwnShapeKind::HeightField { .. } => 8,
            OwnShapeKind::HalfSpace { .. } => 9,
            OwnShapeKind::Compound { .. } => 10,
            OwnShapeKind::Compat(shared) => 100 + shared.shape_type() as u32,
        }
    }

    /// Whether this shape is a heightfield (used by the vertical cell-line ray rescue).
    #[inline]
    pub(crate) fn is_heightfield(&self) -> bool {
        match &self.kind {
            OwnShapeKind::HeightField { .. } => true,
            OwnShapeKind::Compat(s) => s.as_heightfield().is_some(),
            _ => false,
        }
    }

    /// Computes the world/parent-space AABB at rigid transform `pose` without parry allocation.
    pub(crate) fn compute_aabb(&self, pose: (Vec3, Quat)) -> CoreAabb {
        match &self.kind {
            OwnShapeKind::Box { half_extents } => {
                let rot = GlamMat3::from_quat(pose.1);
                let abs_rot = GlamMat3::from_cols(rot.x_axis.abs(), rot.y_axis.abs(), rot.z_axis.abs());
                let ext = abs_rot * *half_extents;
                CoreAabb {
                    lower: cv_glam(pose.0 - ext),
                    upper: cv_glam(pose.0 + ext),
                }
            }
            OwnShapeKind::Sphere { radius } => {
                let ext = Vec3::splat(*radius);
                CoreAabb {
                    lower: cv_glam(pose.0 - ext),
                    upper: cv_glam(pose.0 + ext),
                }
            }
            OwnShapeKind::CapsuleY { half_height, radius } => {
                let axis = quat_rotate(pose.1, Vec3::new(0.0, *half_height, 0.0));
                let a = pose.0 - axis;
                let b = pose.0 + axis;
                let r = Vec3::splat(*radius);
                CoreAabb {
                    lower: cv_glam(a.min(b) - r),
                    upper: cv_glam(a.max(b) + r),
                }
            }
            OwnShapeKind::CylinderY { half_height, radius } => {
                let u = quat_rotate(pose.1, Vec3::Y);
                let ext = Vec3::new(
                    u.x.abs() * *half_height
                        + *radius * regia_phys_core::linalg::sqrt((1.0 - u.x * u.x).max(0.0)),
                    u.y.abs() * *half_height
                        + *radius * regia_phys_core::linalg::sqrt((1.0 - u.y * u.y).max(0.0)),
                    u.z.abs() * *half_height
                        + *radius * regia_phys_core::linalg::sqrt((1.0 - u.z * u.z).max(0.0)),
                );
                CoreAabb {
                    lower: cv_glam(pose.0 - ext),
                    upper: cv_glam(pose.0 + ext),
                }
            }
            OwnShapeKind::ConeY { half_height, radius } => {
                let u = quat_rotate(pose.1, Vec3::Y);
                let apex = pose.0 + u * *half_height;
                let base = pose.0 - u * *half_height;
                let base_ext = Vec3::new(
                    *radius * regia_phys_core::linalg::sqrt((1.0 - u.x * u.x).max(0.0)),
                    *radius * regia_phys_core::linalg::sqrt((1.0 - u.y * u.y).max(0.0)),
                    *radius * regia_phys_core::linalg::sqrt((1.0 - u.z * u.z).max(0.0)),
                );
                CoreAabb {
                    lower: cv_glam(apex.min(base - base_ext)),
                    upper: cv_glam(apex.max(base + base_ext)),
                }
            }
            OwnShapeKind::ConvexHull { points, .. } => {
                if points.is_empty() {
                    return transform_core_aabb(pose, self.local_aabb);
                }
                let mut min = Vec3::splat(f32::INFINITY);
                let mut max = Vec3::splat(f32::NEG_INFINITY);
                for &p in points {
                    let wp = pose.0 + quat_rotate(pose.1, p);
                    min = min.min(wp);
                    max = max.max(wp);
                }
                CoreAabb {
                    lower: cv_glam(min),
                    upper: cv_glam(max),
                }
            }
            OwnShapeKind::TriMesh { .. } | OwnShapeKind::HeightField { .. } => {
                transform_core_aabb(pose, self.local_aabb)
            }
            OwnShapeKind::HalfSpace { .. } => {
                let huge = CoreVec3::new(1.0e6, 1.0e6, 1.0e6);
                let c = cv_glam(pose.0);
                CoreAabb {
                    lower: c - huge,
                    upper: c + huge,
                }
            }
            OwnShapeKind::Compound { children } => {
                let mut acc: Option<CoreAabb> = None;
                for (child_pose, child) in children {
                    let aabb = child.compute_aabb(compose_pose(pose, *child_pose));
                    acc = Some(match acc {
                        Some(prev) => union_aabb(prev, aabb),
                        None => aabb,
                    });
                }
                acc.unwrap_or_else(zero_aabb)
            }
            OwnShapeKind::Compat(shared) => {
                rapier_aabb_to_core(shared.compute_aabb(&to_rapier_pose(pose.0, pose.1)))
            }
        }
    }

    /// Computes local mass properties at `density` without allocating parry shapes.
    pub(crate) fn mass_properties(&self, density: f32) -> OwnMassProps {
        if !(density.is_finite() && density > 0.0) {
            return OwnMassProps::zero();
        }
        match &self.kind {
            OwnShapeKind::Box { half_extents } => OwnMassProps::from_box(density, *half_extents),
            OwnShapeKind::Sphere { radius } => OwnMassProps::from_sphere(density, *radius),
            OwnShapeKind::CapsuleY { half_height, radius } => {
                OwnMassProps::from_capsule_y(density, *half_height, *radius)
            }
            OwnShapeKind::CylinderY { half_height, radius } => {
                OwnMassProps::from_cylinder_y(density, *half_height, *radius)
            }
            OwnShapeKind::ConeY { half_height, radius } => {
                OwnMassProps::from_cone_y(density, *half_height, *radius)
            }
            OwnShapeKind::ConvexHull { points, indices } => {
                let pts: Vec<CoreVec3> = points.iter().copied().map(cv_glam).collect();
                match Hull::from_triangles(&pts, indices) {
                    Ok(hull) => OwnMassProps::from_hull(density, &hull),
                    Err(_) => OwnMassProps::zero(),
                }
            }
            OwnShapeKind::TriMesh { .. }
            | OwnShapeKind::HeightField { .. }
            | OwnShapeKind::HalfSpace { .. } => OwnMassProps::zero(),
            OwnShapeKind::Compound { children } => {
                let mut total = OwnMassProps::zero();
                for (child_pose, child) in children {
                    let child_mp = child
                        .mass_properties(density)
                        .transform_by(child_pose.0, child_pose.1);
                    total = total.combine(child_mp);
                }
                total
            }
            OwnShapeKind::Compat(shared) => OwnMassProps::from_rapier(shared.mass_properties(density)),
        }
    }

    /// Converts this shape at `pose` directly into `regia_phys_core::Shape` values without parry.
    pub(crate) fn to_core_shapes(&self, pose: (Vec3, Quat), out: &mut Vec<Shape>) -> bool {
        match &self.kind {
            OwnShapeKind::Box { half_extents } => {
                let scale = *half_extents * 2.0;
                let mut pts = [CoreVec3::ZERO; 8];
                for (dst, u) in pts.iter_mut().zip(&CUBOID_UNIT_VERTS) {
                    let local = Vec3::new(u[0] * scale.x, u[1] * scale.y, u[2] * scale.z);
                    *dst = cv_glam(pose.0 + quat_rotate(pose.1, local));
                }
                match Hull::from_triangles(&pts, &CUBOID_TRIS) {
                    Ok(hull) => {
                        out.push(Shape::Hull(hull));
                        true
                    }
                    Err(_) => false,
                }
            }
            OwnShapeKind::Sphere { radius } => {
                out.push(Shape::sphere(cv_glam(pose.0), *radius));
                true
            }
            OwnShapeKind::CapsuleY { half_height, radius } => {
                let a = pose.0 + quat_rotate(pose.1, Vec3::new(0.0, -*half_height, 0.0));
                let b = pose.0 + quat_rotate(pose.1, Vec3::new(0.0, *half_height, 0.0));
                out.push(Shape::capsule(cv_glam(a), cv_glam(b), *radius));
                true
            }
            OwnShapeKind::CylinderY { half_height, radius } => {
                let (verts, tris) = cylinder_trimesh(*half_height, *radius, ROUND_SUBDIVISIONS);
                let pts: Vec<CoreVec3> = verts
                    .into_iter()
                    .map(|p| cv_glam(pose.0 + quat_rotate(pose.1, p)))
                    .collect();
                match Hull::from_triangles(&pts, &tris) {
                    Ok(hull) => {
                        out.push(Shape::Hull(hull));
                        true
                    }
                    Err(_) => false,
                }
            }
            OwnShapeKind::ConeY { half_height, radius } => {
                let (verts, tris) = cone_trimesh(*half_height, *radius, ROUND_SUBDIVISIONS);
                let pts: Vec<CoreVec3> = verts
                    .into_iter()
                    .map(|p| cv_glam(pose.0 + quat_rotate(pose.1, p)))
                    .collect();
                match Hull::from_triangles(&pts, &tris) {
                    Ok(hull) => {
                        out.push(Shape::Hull(hull));
                        true
                    }
                    Err(_) => false,
                }
            }
            OwnShapeKind::ConvexHull { points, indices } => {
                let pts: Vec<CoreVec3> = points
                    .iter()
                    .map(|&p| cv_glam(pose.0 + quat_rotate(pose.1, p)))
                    .collect();
                match Hull::from_triangles(&pts, indices) {
                    Ok(hull) => {
                        out.push(Shape::Hull(hull));
                        true
                    }
                    Err(_) => false,
                }
            }
            OwnShapeKind::TriMesh { vertices, indices } => {
                let verts: Vec<CoreVec3> = vertices
                    .iter()
                    .map(|&p| cv_glam(pose.0 + quat_rotate(pose.1, p)))
                    .collect();
                let flat: Vec<u32> = indices.iter().flatten().copied().collect();
                match Mesh::build(&MeshDef::new(&verts, &flat)) {
                    Some(mesh) => {
                        out.push(Shape::mesh(mesh));
                        true
                    }
                    None => false,
                }
            }
            OwnShapeKind::HeightField {
                nx,
                nz,
                heights,
                scale,
            } => {
                let (verts, flat) = heightfield_to_mesh(*nx, *nz, heights, *scale, pose);
                match Mesh::build(&MeshDef::new(&verts, &flat)) {
                    Some(mesh) => {
                        out.push(Shape::mesh(mesh));
                        true
                    }
                    None => false,
                }
            }
            OwnShapeKind::HalfSpace { normal } => {
                let n = quat_rotate(pose.1, *normal);
                out.push(Shape::half_space(cv_glam(n), n.dot(pose.0)));
                true
            }
            OwnShapeKind::Compound { children } => {
                let mut all = true;
                for (child_pose, child) in children {
                    all &= child.to_core_shapes(compose_pose(pose, *child_pose), out);
                }
                all
            }
            OwnShapeKind::Compat(shared) => {
                compat_shape_to_core(shared.as_ref(), &to_rapier_pose(pose.0, pose.1), out)
            }
        }
    }

    /// Lazily constructs and caches a parry `SharedShape` for compatibility exports or parry queries.
    pub(crate) fn shared_shape(&self) -> &SharedShape {
        self.compat_shape.get_or_init(|| self.build_shared_shape())
    }

    fn build_shared_shape(&self) -> SharedShape {
        match &self.kind {
            OwnShapeKind::Box { half_extents } => {
                SharedShape::cuboid(half_extents.x, half_extents.y, half_extents.z)
            }
            OwnShapeKind::Sphere { radius } => SharedShape::ball(*radius),
            OwnShapeKind::CapsuleY { half_height, radius } => SharedShape::capsule_y(*half_height, *radius),
            OwnShapeKind::CylinderY { half_height, radius } => SharedShape::cylinder(*half_height, *radius),
            OwnShapeKind::ConeY { half_height, radius } => SharedShape::cone(*half_height, *radius),
            OwnShapeKind::ConvexHull { points, .. } => {
                let pts: Vec<rapier3d::math::Vector> = points.iter().copied().map(to_rapier_vec3).collect();
                SharedShape::convex_hull(&pts).unwrap_or_else(|| SharedShape::ball(0.0))
            }
            OwnShapeKind::TriMesh { vertices, indices } => {
                let verts: Vec<rapier3d::math::Vector> =
                    vertices.iter().copied().map(to_rapier_vec3).collect();
                SharedShape::trimesh(verts, indices.clone()).unwrap_or_else(|_| SharedShape::ball(0.0))
            }
            OwnShapeKind::HeightField {
                nx,
                nz,
                heights,
                scale,
            } => shape_to_shared_shape(&ColliderShape::HeightField {
                nx: *nx,
                nz: *nz,
                heights: heights.clone(),
                scale: *scale,
            })
            .unwrap_or_else(|| SharedShape::ball(0.0)),
            OwnShapeKind::HalfSpace { normal } => {
                let n = normal.normalize_or(Vec3::Y);
                SharedShape::halfspace(to_rapier_vec3(n))
            }
            OwnShapeKind::Compound { children } => {
                let parts = children
                    .iter()
                    .map(|(pose, child)| (to_rapier_pose(pose.0, pose.1), child.shared_shape().clone()))
                    .collect();
                SharedShape::compound(parts)
            }
            OwnShapeKind::Compat(shared) => shared.clone(),
        }
    }
}

/// Converts a fallback parry shape into core shapes (used only for `OwnShapeKind::Compat`).
fn compat_shape_to_core(
    shape: &dyn rapier3d::parry::shape::Shape,
    pose: &Pose,
    out: &mut Vec<Shape>,
) -> bool {
    let cv = |v: rapier3d::math::Vector| CoreVec3::new(v.x, v.y, v.z);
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
        TypedShape::ConvexPolyhedron(poly) => hull(poly.to_trimesh()),
        TypedShape::RoundConvexPolyhedron(round) => hull(round.inner_shape.to_trimesh()),
        TypedShape::Cylinder(cylinder) => hull(cylinder.to_trimesh(ROUND_SUBDIVISIONS)),
        TypedShape::RoundCylinder(round) => hull(round.inner_shape.to_trimesh(ROUND_SUBDIVISIONS)),
        TypedShape::Cone(cone) => hull(cone.to_trimesh(ROUND_SUBDIVISIONS)),
        TypedShape::RoundCone(round) => hull(round.inner_shape.to_trimesh(ROUND_SUBDIVISIONS)),
        TypedShape::TriMesh(trimesh) => mesh((trimesh.vertices().to_vec(), trimesh.indices().to_vec())),
        TypedShape::Triangle(tri) => mesh((vec![tri.a, tri.b, tri.c], vec![[0, 1, 2]])),
        TypedShape::RoundTriangle(round) => {
            // Core shapes have no rounded margin. The inner face is the solid; the
            // border radius stays in the rebuild fingerprint and is not added to the mesh.
            let tri = &round.inner_shape;
            mesh((vec![tri.a, tri.b, tri.c], vec![[0, 1, 2]]))
        }
        TypedShape::HeightField(field) => mesh(field.to_trimesh()),
        TypedShape::HalfSpace(half) => {
            let normal = quat_rotate(pose.rotation, half.normal);
            Some(Shape::half_space(cv(normal), normal.dot(pose.translation)))
        }
        TypedShape::Compound(compound) => {
            let mut all = true;
            for (child_pose, child) in compound.shapes() {
                all &= compat_shape_to_core(child.as_ref(), &pose_compose(pose, child_pose), out);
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

fn zero_aabb() -> CoreAabb {
    CoreAabb {
        lower: CoreVec3::ZERO,
        upper: CoreVec3::ZERO,
    }
}

fn union_aabb(a: CoreAabb, b: CoreAabb) -> CoreAabb {
    CoreAabb {
        lower: a.lower.min(b.lower),
        upper: a.upper.max(b.upper),
    }
}

fn points_aabb(points: &[Vec3]) -> CoreAabb {
    if points.is_empty() {
        return zero_aabb();
    }
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    for &p in points {
        min = min.min(p);
        max = max.max(p);
    }
    CoreAabb {
        lower: cv_glam(min),
        upper: cv_glam(max),
    }
}

fn heightfield_y_bounds(heights: &[f32]) -> Option<(f32, f32)> {
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut any = false;
    for &h in heights {
        if h.is_finite() {
            min_y = min_y.min(h);
            max_y = max_y.max(h);
            any = true;
        }
    }
    any.then_some((min_y, max_y))
}

/// Deterministic cylinder discretization using `PinnedLibm::sin_cos` (outward CCW triangles).
fn cylinder_trimesh(half_height: f32, radius: f32, nsubdiv: u32) -> (Vec<Vec3>, Vec<[u32; 3]>) {
    let n = nsubdiv.max(3);
    let dtheta = std::f32::consts::TAU / n as f32;
    let math = PinnedLibm;
    let mut verts = Vec::with_capacity((2 * n) as usize);
    for y in [-half_height, half_height] {
        for i in 0..n {
            let (s, c) = math.sin_cos(i as f32 * dtheta);
            verts.push(Vec3::new(radius * c, y, radius * s));
        }
    }
    let mut tris = Vec::with_capacity((4 * n - 4) as usize);
    // Side quads (outward normal).
    for i in 0..n {
        let j = (i + 1) % n;
        let b0 = i;
        let b1 = j;
        let t0 = n + i;
        let t1 = n + j;
        tris.push([b0, t0, t1]);
        tris.push([b0, t1, b1]);
    }
    // Bottom cap (-Y normal) and top cap (+Y normal).
    for i in 1..(n - 1) {
        tris.push([0, i, i + 1]);
        tris.push([n, n + i + 1, n + i]);
    }
    (verts, tris)
}

/// Deterministic cone discretization using `PinnedLibm::sin_cos` (outward CCW triangles).
fn cone_trimesh(half_height: f32, radius: f32, nsubdiv: u32) -> (Vec<Vec3>, Vec<[u32; 3]>) {
    let n = nsubdiv.max(3);
    let dtheta = std::f32::consts::TAU / n as f32;
    let math = PinnedLibm;
    let mut verts = Vec::with_capacity((n + 1) as usize);
    for i in 0..n {
        let (s, c) = math.sin_cos(i as f32 * dtheta);
        verts.push(Vec3::new(radius * c, -half_height, radius * s));
    }
    let apex = n;
    verts.push(Vec3::new(0.0, half_height, 0.0));
    let mut tris = Vec::with_capacity((2 * n - 2) as usize);
    for i in 0..n {
        let j = (i + 1) % n;
        tris.push([i, apex, j]);
    }
    for i in 1..(n - 1) {
        tris.push([0, i, i + 1]);
    }
    (verts, tris)
}

/// Converts a column-major heightfield grid (with optional NaN hole cells) into transformed mesh
/// vertices and triangle indices matching parry's cell layout.
fn heightfield_to_mesh(
    nx: usize,
    nz: usize,
    heights: &[f32],
    scale: Vec3,
    pose: (Vec3, Quat),
) -> (Vec<CoreVec3>, Vec<u32>) {
    let cell_w = 1.0 / (nz - 1) as f32;
    let cell_h = 1.0 / (nx - 1) as f32;
    let cells = (nx - 1) * (nz - 1);
    let mut verts = Vec::with_capacity(cells * 6);
    let mut indices = Vec::with_capacity(cells * 6);
    let mut push_tri = |a: Vec3, b: Vec3, c: Vec3| {
        let base = verts.len() as u32;
        verts.push(cv_glam(pose.0 + quat_rotate(pose.1, a)));
        verts.push(cv_glam(pose.0 + quat_rotate(pose.1, b)));
        verts.push(cv_glam(pose.0 + quat_rotate(pose.1, c)));
        indices.extend_from_slice(&[base, base + 1, base + 2]);
    };
    for i in 0..(nx - 1) {
        let z0 = -0.5 + cell_h * i as f32;
        let z1 = -0.5 + cell_h * (i + 1) as f32;
        for j in 0..(nz - 1) {
            let y00 = heights[i + j * nx];
            let y10 = heights[(i + 1) + j * nx];
            let y01 = heights[i + (j + 1) * nx];
            let y11 = heights[(i + 1) + (j + 1) * nx];
            if !(y00.is_finite() && y10.is_finite() && y01.is_finite() && y11.is_finite()) {
                continue;
            }
            let x0 = -0.5 + cell_w * j as f32;
            let x1 = -0.5 + cell_w * (j + 1) as f32;
            let p00 = Vec3::new(x0, y00, z0) * scale;
            let p10 = Vec3::new(x0, y10, z1) * scale;
            let p01 = Vec3::new(x1, y01, z0) * scale;
            let p11 = Vec3::new(x1, y11, z1) * scale;
            push_tri(p00, p10, p01);
            push_tri(p10, p11, p01);
        }
    }
    (verts, indices)
}

/// How a collider's mass contribution is specified.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum OwnColliderMass {
    /// Mass derived from `shape.mass_properties(density)`.
    Density(f32),
    /// Explicit mass properties (used by vehicles and raw rapier `ColliderBuilder::mass_properties`).
    Explicit { density: f32, props: OwnMassProps },
}

// ---------------------------------------------------------------------------
// Body and collider records
// ---------------------------------------------------------------------------

/// Stores `value` in `slot` and raises `changed` when it differs from what was there.
fn replace_if_new<T: PartialEq>(slot: &mut T, value: T, changed: &mut bool) {
    *changed |= *slot != value;
    *slot = value;
}

/// Authoritative body description and staged/initial state in [`OwnStore`].
#[derive(Clone)]
pub(crate) struct OwnBodyRecord {
    pub(crate) body_type: OwnBodyType,
    pub(crate) enabled: bool,
    pub(crate) translation: Vec3,
    pub(crate) rotation: Quat,
    pub(crate) next_translation: Vec3,
    pub(crate) next_rotation: Quat,
    pub(crate) linear_velocity: Vec3,
    pub(crate) angular_velocity: Vec3,
    pub(crate) linear_damping: f32,
    pub(crate) angular_damping: f32,
    pub(crate) gravity_scale: f32,
    pub(crate) dominance_group: i8,
    pub(crate) locked_axes: LockedAxes,
    pub(crate) ccd_enabled: bool,
    pub(crate) can_sleep: bool,
    pub(crate) sleeping: bool,
    pub(crate) user_force: Vec3,
    pub(crate) user_torque: Vec3,
    pub(crate) additional_mass: OwnAdditionalMass,
    pub(crate) local_mprops: OwnMassProps,
    pub(crate) colliders: Vec<ColliderHandle>,
    pub(crate) user_data: u128,
    pub(crate) gyroscopic_forces_enabled: bool,
    pub(crate) soft_ccd_prediction: f32,
    pub(crate) additional_solver_iterations: usize,
    pub(crate) additional_pgs_iterations: usize,
    pub(crate) allow_fast_rotation: bool,
}

impl OwnBodyRecord {
    /// Builds a Regia-owned body record from ECS [`BodyComp`] and optional [`Mass`] without
    /// constructing a rapier `RigidBody`. Returns `(record, non_finite_substitutions)`.
    pub(crate) fn from_ecs(body: &BodyComp, mass: Option<&Mass>, pose: (Vec3, Quat)) -> (Self, u32) {
        let mut non_finite = 0u32;
        let linear_damping = if body.linear_damping.is_finite() {
            body.linear_damping
        } else {
            non_finite += 1;
            0.0
        };
        let angular_damping = if body.angular_damping.is_finite() {
            body.angular_damping
        } else {
            non_finite += 1;
            0.0
        };
        let gravity_scale = if body.gravity_scale.is_finite() {
            body.gravity_scale
        } else {
            non_finite += 1;
            1.0
        };
        let additional_mass = match mass {
            Some(Mass::Explicit {
                mass,
                center_of_mass,
                principal_inertia,
            }) => {
                if crate::step::explicit_mass_usable(*mass, *center_of_mass, *principal_inertia) {
                    OwnAdditionalMass::MassProps(OwnMassProps::new(
                        *center_of_mass,
                        *mass,
                        *principal_inertia,
                    ))
                } else {
                    non_finite += 1;
                    OwnAdditionalMass::None
                }
            }
            _ => OwnAdditionalMass::None,
        };
        let body_type = OwnBodyType::from_kind(body.kind);
        let sleeping = body.start_asleep && body.can_sleep && body.kind == BodyKind::Dynamic;
        let mut record = Self {
            body_type,
            enabled: true,
            translation: pose.0,
            rotation: pose.1,
            next_translation: pose.0,
            next_rotation: pose.1,
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            linear_damping,
            angular_damping,
            gravity_scale,
            dominance_group: body.dominance_group,
            locked_axes: body.locked_axes.to_rapier(),
            ccd_enabled: body.ccd,
            can_sleep: body.can_sleep,
            sleeping,
            user_force: Vec3::ZERO,
            user_torque: Vec3::ZERO,
            additional_mass,
            local_mprops: OwnMassProps::zero(),
            colliders: Vec::new(),
            user_data: 0,
            gyroscopic_forces_enabled: false,
            soft_ccd_prediction: 0.0,
            additional_solver_iterations: 0,
            additional_pgs_iterations: 0,
            allow_fast_rotation: false,
        };
        if let OwnAdditionalMass::MassProps(mp) = additional_mass {
            record.local_mprops = mp;
        }
        (record, non_finite)
    }

    /// Builds a Regia-owned body record for legacy [`BodyKind`] spawns.
    pub(crate) fn from_legacy_kind(kind: BodyKind, pose: (Vec3, Quat)) -> Self {
        Self {
            body_type: OwnBodyType::from_kind(kind),
            enabled: true,
            translation: pose.0,
            rotation: pose.1,
            next_translation: pose.0,
            next_rotation: pose.1,
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            linear_damping: 0.0,
            angular_damping: 0.0,
            gravity_scale: 1.0,
            dominance_group: 0,
            locked_axes: LockedAxes::empty(),
            ccd_enabled: false,
            can_sleep: true,
            sleeping: false,
            user_force: Vec3::ZERO,
            user_torque: Vec3::ZERO,
            additional_mass: OwnAdditionalMass::None,
            local_mprops: OwnMassProps::zero(),
            colliders: Vec::new(),
            user_data: 0,
            gyroscopic_forces_enabled: false,
            soft_ccd_prediction: 0.0,
            additional_solver_iterations: 0,
            additional_pgs_iterations: 0,
            allow_fast_rotation: false,
        }
    }

    /// Converts a rapier `RigidBody` into an [`OwnBodyRecord`] at the compatibility API edge.
    pub(crate) fn from_rapier(rb: &RigidBody) -> Self {
        let (translation, rotation) = from_rapier_pose(rb.position());
        let (next_translation, next_rotation) = from_rapier_pose(rb.next_position());
        Self {
            body_type: OwnBodyType::from_rapier(rb.body_type()),
            enabled: rb.is_enabled(),
            translation,
            rotation,
            next_translation,
            next_rotation,
            linear_velocity: from_rapier_vec3(rb.linvel()),
            angular_velocity: from_rapier_vec3(rb.angvel()),
            linear_damping: rb.linear_damping(),
            angular_damping: rb.angular_damping(),
            gravity_scale: rb.gravity_scale(),
            dominance_group: rb.dominance_group(),
            locked_axes: rb.locked_axes(),
            ccd_enabled: rb.is_ccd_enabled(),
            can_sleep: rb.activation().normalized_linear_threshold >= 0.0,
            sleeping: rb.is_sleeping(),
            user_force: from_rapier_vec3(rb.user_force()),
            user_torque: from_rapier_vec3(rb.user_torque()),
            additional_mass: OwnAdditionalMass::from_rapier(
                rb.mass_properties().additional_local_mprops.as_deref(),
            ),
            local_mprops: OwnMassProps::from_rapier(rb.mass_properties().local_mprops),
            colliders: rb.colliders().to_vec(),
            user_data: rb.user_data,
            gyroscopic_forces_enabled: rb.gyroscopic_forces_enabled(),
            soft_ccd_prediction: rb.soft_ccd_prediction(),
            additional_solver_iterations: rb.additional_solver_iterations(),
            additional_pgs_iterations: rb.additional_pgs_iterations(),
            allow_fast_rotation: rb.is_fast_rotation_allowed(),
        }
    }

    /// Absorbs mutated fields from a compatibility `RigidBody` while preserving attached collider list.
    /// Returns whether any field took a new value.
    pub(crate) fn absorb_from_rapier(&mut self, rb: &RigidBody) -> bool {
        let mut changed = false;
        let (translation, rotation) = from_rapier_pose(rb.position());
        let (next_translation, next_rotation) = from_rapier_pose(rb.next_position());
        replace_if_new(
            &mut self.body_type,
            OwnBodyType::from_rapier(rb.body_type()),
            &mut changed,
        );
        replace_if_new(&mut self.enabled, rb.is_enabled(), &mut changed);
        replace_if_new(&mut self.translation, translation, &mut changed);
        replace_if_new(&mut self.rotation, rotation, &mut changed);
        replace_if_new(&mut self.next_translation, next_translation, &mut changed);
        replace_if_new(&mut self.next_rotation, next_rotation, &mut changed);
        replace_if_new(
            &mut self.linear_velocity,
            from_rapier_vec3(rb.linvel()),
            &mut changed,
        );
        replace_if_new(
            &mut self.angular_velocity,
            from_rapier_vec3(rb.angvel()),
            &mut changed,
        );
        replace_if_new(&mut self.linear_damping, rb.linear_damping(), &mut changed);
        replace_if_new(&mut self.angular_damping, rb.angular_damping(), &mut changed);
        replace_if_new(&mut self.gravity_scale, rb.gravity_scale(), &mut changed);
        replace_if_new(&mut self.dominance_group, rb.dominance_group(), &mut changed);
        replace_if_new(&mut self.locked_axes, rb.locked_axes(), &mut changed);
        replace_if_new(&mut self.ccd_enabled, rb.is_ccd_enabled(), &mut changed);
        replace_if_new(
            &mut self.can_sleep,
            rb.activation().normalized_linear_threshold >= 0.0,
            &mut changed,
        );
        replace_if_new(&mut self.sleeping, rb.is_sleeping(), &mut changed);
        replace_if_new(
            &mut self.user_force,
            from_rapier_vec3(rb.user_force()),
            &mut changed,
        );
        replace_if_new(
            &mut self.user_torque,
            from_rapier_vec3(rb.user_torque()),
            &mut changed,
        );
        replace_if_new(
            &mut self.additional_mass,
            OwnAdditionalMass::from_rapier(rb.mass_properties().additional_local_mprops.as_deref()),
            &mut changed,
        );
        replace_if_new(
            &mut self.local_mprops,
            OwnMassProps::from_rapier(rb.mass_properties().local_mprops),
            &mut changed,
        );
        replace_if_new(&mut self.user_data, rb.user_data, &mut changed);
        replace_if_new(
            &mut self.gyroscopic_forces_enabled,
            rb.gyroscopic_forces_enabled(),
            &mut changed,
        );
        replace_if_new(
            &mut self.soft_ccd_prediction,
            rb.soft_ccd_prediction(),
            &mut changed,
        );
        replace_if_new(
            &mut self.additional_solver_iterations,
            rb.additional_solver_iterations(),
            &mut changed,
        );
        replace_if_new(
            &mut self.additional_pgs_iterations,
            rb.additional_pgs_iterations(),
            &mut changed,
        );
        replace_if_new(
            &mut self.allow_fast_rotation,
            rb.is_fast_rotation_allowed(),
            &mut changed,
        );
        changed
    }

    /// Exports this body description into a rapier `RigidBody` at the lazy compatibility edge.
    pub(crate) fn to_rapier(&self) -> RigidBody {
        let mut builder = RigidBodyBuilder::new(self.body_type.to_rapier())
            .pose(to_rapier_pose(self.translation, self.rotation))
            .linvel(to_rapier_vec3(self.linear_velocity))
            .angvel(to_rapier_vec3(self.angular_velocity))
            .linear_damping(self.linear_damping)
            .angular_damping(self.angular_damping)
            .gravity_scale(self.gravity_scale)
            .dominance_group(self.dominance_group)
            .locked_axes(self.locked_axes)
            .ccd_enabled(self.ccd_enabled)
            .can_sleep(self.can_sleep)
            .sleeping(self.sleeping)
            .enabled(self.enabled)
            .user_data(self.user_data)
            .gyroscopic_forces_enabled(self.gyroscopic_forces_enabled)
            .soft_ccd_prediction(self.soft_ccd_prediction)
            .additional_solver_iterations(self.additional_solver_iterations)
            .additional_pgs_iterations(self.additional_pgs_iterations)
            .allow_fast_rotation(self.allow_fast_rotation);
        match self.additional_mass {
            OwnAdditionalMass::None => {}
            OwnAdditionalMass::Mass(m) => {
                builder = builder.additional_mass(m);
            }
            OwnAdditionalMass::MassProps(mp) => {
                builder = builder.additional_mass_properties(mp.to_rapier());
            }
        }
        let mut rb = builder.build();
        if self.body_type == OwnBodyType::KinematicPositionBased
            && (self.next_translation != self.translation || self.next_rotation != self.rotation)
        {
            rb.set_next_kinematic_position(to_rapier_pose(self.next_translation, self.next_rotation));
        }
        if self.body_type.is_dynamic() {
            if self.user_force != Vec3::ZERO {
                rb.add_force(to_rapier_vec3(self.user_force), false);
            }
            if self.user_torque != Vec3::ZERO {
                rb.add_torque(to_rapier_vec3(self.user_torque), false);
            }
        }
        rb
    }

    /// Synchronizes descriptive (non-pose/velocity) fields onto an existing compatibility body.
    pub(crate) fn sync_meta_to_rapier(&self, rb: &mut RigidBody) {
        if rb.body_type() != self.body_type.to_rapier() {
            rb.set_body_type(self.body_type.to_rapier(), false);
        }
        if rb.is_enabled() != self.enabled {
            rb.set_enabled(self.enabled);
        }
        rb.set_linear_damping(self.linear_damping);
        rb.set_angular_damping(self.angular_damping);
        rb.set_gravity_scale(self.gravity_scale, false);
        rb.set_dominance_group(self.dominance_group);
        rb.set_locked_axes(self.locked_axes, false);
        rb.enable_ccd(self.ccd_enabled);
        rb.user_data = self.user_data;
        rb.enable_gyroscopic_forces(self.gyroscopic_forces_enabled);
        rb.set_soft_ccd_prediction(self.soft_ccd_prediction);
        rb.set_additional_solver_iterations(self.additional_solver_iterations);
        rb.set_additional_pgs_iterations(self.additional_pgs_iterations);
        rb.set_allow_fast_rotation(self.allow_fast_rotation);
        if !self.can_sleep && rb.activation().normalized_linear_threshold >= 0.0 {
            *rb.activation_mut() = RigidBodyActivation::cannot_sleep();
        } else if self.can_sleep && rb.activation().normalized_linear_threshold < 0.0 {
            *rb.activation_mut() = RigidBodyActivation::active();
        }
        // The setters box their argument even when nothing changes, so equal mass is left alone.
        let held = OwnAdditionalMass::from_rapier(rb.mass_properties().additional_local_mprops.as_deref());
        match self.additional_mass {
            wanted if wanted == held => {}
            OwnAdditionalMass::None => {
                if held != OwnAdditionalMass::MassProps(OwnMassProps::from_rapier(MassProperties::default()))
                {
                    rb.set_additional_mass_properties(MassProperties::default(), false);
                }
            }
            OwnAdditionalMass::Mass(m) => {
                rb.set_additional_mass(m, false);
            }
            OwnAdditionalMass::MassProps(mp) => {
                rb.set_additional_mass_properties(mp.to_rapier(), false);
            }
        }
    }

    /// Copies the pose, velocities, sleep flag and user forces onto an existing compatibility body.
    /// Returns whether any of them differed.
    pub(crate) fn sync_motion_to_rapier(&self, rb: &mut RigidBody) -> bool {
        let mut changed = false;
        let pose = to_rapier_pose(self.translation, self.rotation);
        if *rb.position() != pose {
            rb.set_position(pose, false);
            changed = true;
        }
        if self.body_type.is_kinematic() {
            let next = to_rapier_pose(self.next_translation, self.next_rotation);
            if *rb.next_position() != next {
                rb.set_next_kinematic_position(next);
                changed = true;
            }
        }
        if self.body_type.is_dynamic() || self.body_type == OwnBodyType::KinematicVelocityBased {
            if self.sleeping != rb.is_sleeping() {
                if self.sleeping {
                    rb.sleep();
                } else {
                    rb.wake_up(false);
                }
                changed = true;
            }
            let (linear, angular) = (
                to_rapier_vec3(self.linear_velocity),
                to_rapier_vec3(self.angular_velocity),
            );
            if rb.linvel() != linear || rb.angvel() != angular {
                rb.set_linvel(linear, false);
                rb.set_angvel(angular, false);
                changed = true;
            }
        }
        if self.body_type.is_dynamic() {
            let (force, torque) = (to_rapier_vec3(self.user_force), to_rapier_vec3(self.user_torque));
            if rb.user_force() != force || rb.user_torque() != torque {
                rb.reset_forces(false);
                rb.reset_torques(false);
                rb.add_force(force, false);
                rb.add_torque(torque, false);
                changed = true;
            }
        }
        changed
    }

    /// World center of mass at `(translation, rotation)`.
    #[inline]
    pub(crate) fn world_com(&self, translation: Vec3, rotation: Quat) -> Vec3 {
        translation + quat_rotate(rotation, self.local_mprops.local_com)
    }
}

/// Authoritative collider description in [`OwnStore`].
#[derive(Clone)]
pub(crate) struct OwnColliderRecord {
    pub(crate) parent: Option<RigidBodyHandle>,
    /// Pose relative to parent when attached, or world pose when parentless.
    pub(crate) local_translation: Vec3,
    pub(crate) local_rotation: Quat,
    pub(crate) shape: OwnShape,
    pub(crate) enabled: bool,
    pub(crate) sensor: bool,
    pub(crate) friction: f32,
    pub(crate) restitution: f32,
    pub(crate) friction_combine: CoefficientCombineRule,
    pub(crate) restitution_combine: CoefficientCombineRule,
    pub(crate) mass: OwnColliderMass,
    pub(crate) collision_groups: InteractionGroups,
    pub(crate) solver_groups: InteractionGroups,
    pub(crate) active_events: ActiveEvents,
    pub(crate) active_hooks: ActiveHooks,
    pub(crate) active_collision_types: ActiveCollisionTypes,
    pub(crate) contact_force_event_threshold: f32,
    pub(crate) contact_skin: f32,
    pub(crate) user_data: u128,
}

impl OwnColliderRecord {
    /// Builds a Regia-owned collider record from ECS [`ColliderComp`] without allocating a rapier
    /// `Collider` or parry `SharedShape`. Returns `(record, non_finite_substitutions)`.
    pub(crate) fn from_ecs(
        collider: &ColliderComp,
        layers: &PhysicsLayers,
        hooks: ActiveHooks,
    ) -> Option<(Self, u32)> {
        let role = collider.effective_role()?;
        let shape = OwnShape::from_collider_shape(&collider.shape)?;
        let defaults = ColliderComp::default();
        let mut substituted = 0u32;
        let mut pick = |value: f32, default: f32, ok: bool| {
            if ok {
                value
            } else {
                substituted += 1;
                default
            }
        };
        let in_domain = |v: f32| v.is_finite() && v >= 0.0;
        let friction = pick(collider.friction, defaults.friction, in_domain(collider.friction));
        let restitution = pick(
            collider.restitution,
            defaults.restitution,
            in_domain(collider.restitution),
        );
        let mut density = pick(collider.density, defaults.density, in_domain(collider.density));
        let contact_force_event_threshold = pick(
            collider.contact_force_threshold,
            defaults.contact_force_threshold,
            !collider.contact_force_threshold.is_nan(),
        );
        let mut events = ActiveEvents::empty();
        if collider.active_events.collision {
            events |= ActiveEvents::COLLISION_EVENTS;
        }
        if collider.active_events.contact_force {
            events |= ActiveEvents::CONTACT_FORCE_EVENTS;
        }
        let mut groups = layers.rapier_interaction_groups(&collider.layer);
        if role == ColliderRole::QueryOnly {
            groups = InteractionGroups::none();
            density = 0.0;
            events = ActiveEvents::empty();
        }
        Some((
            Self {
                parent: None,
                local_translation: collider.offset.translation,
                local_rotation: quat_mul(collider.offset.rotation, shape_axis_rotation(&collider.shape)),
                shape,
                enabled: true,
                sensor: role != ColliderRole::Solid,
                friction,
                restitution,
                friction_combine: collider.friction_combine.to_rapier(),
                restitution_combine: collider.restitution_combine.to_rapier(),
                mass: OwnColliderMass::Density(density),
                collision_groups: groups,
                solver_groups: groups,
                active_events: events,
                active_hooks: hooks,
                active_collision_types: ActiveCollisionTypes::default(),
                contact_force_event_threshold,
                contact_skin: 0.0,
                user_data: 0,
            },
            substituted,
        ))
    }

    /// Builds the complex query twin of `collider` when `query_shape` is valid and within
    /// `MAX_QUERY_GEOMETRY_OVERHANG` of `owner`'s local bounds.
    pub(crate) fn query_twin_from_ecs(collider: &ColliderComp, owner: &Self) -> Option<Self> {
        let query_shape = collider.query_shape.as_ref()?;
        let shape = OwnShape::from_collider_shape(query_shape)?;
        let local_translation = collider.offset.translation;
        let local_rotation = quat_mul(collider.offset.rotation, shape_axis_rotation(query_shape));
        let outer = owner.local_aabb_in_parent();
        let inner = shape.compute_aabb((local_translation, local_rotation));
        let reach = regia_phys_core::body::MAX_QUERY_GEOMETRY_OVERHANG;
        let within = inner.lower.x >= outer.lower.x - reach
            && inner.lower.y >= outer.lower.y - reach
            && inner.lower.z >= outer.lower.z - reach
            && inner.upper.x <= outer.upper.x + reach
            && inner.upper.y <= outer.upper.y + reach
            && inner.upper.z <= outer.upper.z + reach;
        within.then_some(Self {
            parent: None,
            local_translation,
            local_rotation,
            shape,
            enabled: true,
            sensor: true,
            friction: 0.5,
            restitution: 0.0,
            friction_combine: CoefficientCombineRule::Average,
            restitution_combine: CoefficientCombineRule::Average,
            mass: OwnColliderMass::Density(0.0),
            collision_groups: InteractionGroups::none(),
            solver_groups: InteractionGroups::none(),
            active_events: ActiveEvents::empty(),
            active_hooks: ActiveHooks::empty(),
            active_collision_types: ActiveCollisionTypes::default(),
            contact_force_event_threshold: f32::MAX,
            contact_skin: 0.0,
            user_data: 0,
        })
    }

    /// Builds a legacy bare-shape collider with default material.
    pub(crate) fn from_bare_shape(shape: &ColliderShape, hooks: ActiveHooks) -> Option<Self> {
        let own_shape = OwnShape::from_collider_shape(shape)?;
        Some(Self {
            parent: None,
            local_translation: Vec3::ZERO,
            local_rotation: Quat::IDENTITY,
            shape: own_shape,
            enabled: true,
            sensor: false,
            friction: 0.5,
            restitution: 0.0,
            friction_combine: CoefficientCombineRule::Average,
            restitution_combine: CoefficientCombineRule::Average,
            mass: OwnColliderMass::Density(1.0),
            collision_groups: InteractionGroups::all(),
            solver_groups: InteractionGroups::all(),
            active_events: ActiveEvents::empty(),
            active_hooks: hooks,
            active_collision_types: ActiveCollisionTypes::default(),
            contact_force_event_threshold: f32::MAX,
            contact_skin: 0.0,
            user_data: 0,
        })
    }

    /// Converts a rapier `Collider` into an [`OwnColliderRecord`] at the compatibility API edge
    /// (preserving any parent link and parent-relative pose).
    pub(crate) fn from_rapier(co: &Collider) -> Self {
        let parent = co.parent();
        let (local_translation, local_rotation) = match co.position_wrt_parent() {
            Some(local) => from_rapier_pose(local),
            None => from_rapier_pose(co.position()),
        };
        Self::from_rapier_with_pose(co, parent, local_translation, local_rotation)
    }

    /// Converts a rapier `Collider` inserted as a standalone/orphan collider (`ColliderSet::insert`),
    /// dropping any prior parent link while keeping the collider's world pose.
    pub(crate) fn from_rapier_orphan(co: &Collider) -> Self {
        let (world_translation, world_rotation) = from_rapier_pose(co.position());
        Self::from_rapier_with_pose(co, None, world_translation, world_rotation)
    }

    fn from_rapier_with_pose(
        co: &Collider,
        parent: Option<RigidBodyHandle>,
        local_translation: Vec3,
        local_rotation: Quat,
    ) -> Self {
        let shape = OwnShape::from_shared_shape(co.shared_shape().clone());
        let mp = OwnMassProps::from_rapier(co.mass_properties());
        Self {
            parent,
            local_translation,
            local_rotation,
            shape,
            enabled: co.is_enabled(),
            sensor: co.is_sensor(),
            friction: co.friction(),
            restitution: co.restitution(),
            friction_combine: co.friction_combine_rule(),
            restitution_combine: co.restitution_combine_rule(),
            mass: OwnColliderMass::Explicit {
                density: co.density(),
                props: mp,
            },
            collision_groups: co.collision_groups(),
            solver_groups: co.solver_groups(),
            active_events: co.active_events(),
            active_hooks: co.active_hooks(),
            active_collision_types: co.active_collision_types(),
            contact_force_event_threshold: co.contact_force_event_threshold(),
            contact_skin: co.contact_skin(),
            user_data: co.user_data,
        }
    }

    /// Absorbs mutated fields from a compatibility `Collider`. Returns whether any field took
    /// a new value.
    pub(crate) fn absorb_from_rapier(&mut self, co: &Collider) -> bool {
        let mut changed = false;
        replace_if_new(&mut self.parent, co.parent(), &mut changed);
        let (t, r) = match co.position_wrt_parent() {
            Some(local) => from_rapier_pose(local),
            None => from_rapier_pose(co.position()),
        };
        replace_if_new(&mut self.local_translation, t, &mut changed);
        replace_if_new(&mut self.local_rotation, r, &mut changed);
        let same_shape = self
            .shape
            .compat_shape
            .get()
            .is_some_and(|s| std::sync::Arc::ptr_eq(&s.0, &co.shared_shape().0));
        if !same_shape {
            self.shape = OwnShape::from_shared_shape(co.shared_shape().clone());
            changed = true;
        }
        replace_if_new(&mut self.enabled, co.is_enabled(), &mut changed);
        replace_if_new(&mut self.sensor, co.is_sensor(), &mut changed);
        replace_if_new(&mut self.friction, co.friction(), &mut changed);
        replace_if_new(&mut self.restitution, co.restitution(), &mut changed);
        replace_if_new(
            &mut self.friction_combine,
            co.friction_combine_rule(),
            &mut changed,
        );
        replace_if_new(
            &mut self.restitution_combine,
            co.restitution_combine_rule(),
            &mut changed,
        );
        replace_if_new(
            &mut self.mass,
            OwnColliderMass::Explicit {
                density: co.density(),
                props: OwnMassProps::from_rapier(co.mass_properties()),
            },
            &mut changed,
        );
        replace_if_new(&mut self.collision_groups, co.collision_groups(), &mut changed);
        replace_if_new(&mut self.solver_groups, co.solver_groups(), &mut changed);
        replace_if_new(&mut self.active_events, co.active_events(), &mut changed);
        replace_if_new(&mut self.active_hooks, co.active_hooks(), &mut changed);
        replace_if_new(
            &mut self.active_collision_types,
            co.active_collision_types(),
            &mut changed,
        );
        replace_if_new(
            &mut self.contact_force_event_threshold,
            co.contact_force_event_threshold(),
            &mut changed,
        );
        replace_if_new(&mut self.contact_skin, co.contact_skin(), &mut changed);
        replace_if_new(&mut self.user_data, co.user_data, &mut changed);
        changed
    }

    /// Exports this collider description into a rapier `Collider` at the lazy compatibility edge.
    pub(crate) fn to_rapier(&self) -> Collider {
        let mut builder = ColliderBuilder::new(self.shape.shared_shape().clone())
            .position(to_rapier_pose(self.local_translation, self.local_rotation))
            .enabled(self.enabled)
            .sensor(self.sensor)
            .friction(self.friction)
            .restitution(self.restitution)
            .friction_combine_rule(self.friction_combine)
            .restitution_combine_rule(self.restitution_combine)
            .collision_groups(self.collision_groups)
            .solver_groups(self.solver_groups)
            .active_events(self.active_events)
            .active_hooks(self.active_hooks)
            .active_collision_types(self.active_collision_types)
            .contact_force_event_threshold(self.contact_force_event_threshold)
            .contact_skin(self.contact_skin)
            .user_data(self.user_data);
        builder = match self.mass {
            OwnColliderMass::Density(d) => builder.density(d),
            OwnColliderMass::Explicit { props, .. } => builder.mass_properties(props.to_rapier()),
        };
        builder.build()
    }

    /// Synchronizes descriptive fields onto an existing compatibility collider (for edits made
    /// through the own store after compat was already materialized).
    pub(crate) fn sync_meta_to_rapier(&self, co: &mut Collider) {
        if co.is_enabled() != self.enabled {
            co.set_enabled(self.enabled);
        }
        if co.is_sensor() != self.sensor {
            co.set_sensor(self.sensor);
        }
        if co.friction().to_bits() != self.friction.to_bits() {
            co.set_friction(self.friction);
        }
        if co.restitution().to_bits() != self.restitution.to_bits() {
            co.set_restitution(self.restitution);
        }
        co.set_friction_combine_rule(self.friction_combine);
        co.set_restitution_combine_rule(self.restitution_combine);
        if co.collision_groups() != self.collision_groups {
            co.set_collision_groups(self.collision_groups);
        }
        if co.solver_groups() != self.solver_groups {
            co.set_solver_groups(self.solver_groups);
        }
        if co.active_events() != self.active_events {
            co.set_active_events(self.active_events);
        }
        if co.active_hooks() != self.active_hooks {
            co.set_active_hooks(self.active_hooks);
        }
        co.set_active_collision_types(self.active_collision_types);
        co.set_contact_force_event_threshold(self.contact_force_event_threshold);
        co.set_contact_skin(self.contact_skin);
        co.user_data = self.user_data;
        if self.parent.is_some() {
            let local = to_rapier_pose(self.local_translation, self.local_rotation);
            if co.position_wrt_parent() != Some(&local) {
                co.set_position_wrt_parent(local);
            }
        } else {
            let world = to_rapier_pose(self.local_translation, self.local_rotation);
            if *co.position() != world {
                co.set_position(world);
            }
        }
    }

    /// Collider's local pose (relative to parent when attached, world pose when parentless).
    #[inline]
    pub(crate) fn local_pose(&self) -> (Vec3, Quat) {
        (self.local_translation, self.local_rotation)
    }

    /// Collider's local AABB transformed by its parent-relative pose (or identity for orphans).
    #[inline]
    pub(crate) fn local_aabb_in_parent(&self) -> CoreAabb {
        self.shape.compute_aabb(self.local_pose())
    }

    /// Mass properties in the collider's own local frame.
    #[inline]
    pub(crate) fn mass_properties(&self) -> OwnMassProps {
        match self.mass {
            OwnColliderMass::Density(d) => self.shape.mass_properties(d),
            OwnColliderMass::Explicit { props, .. } => props,
        }
    }
}

// ---------------------------------------------------------------------------
// Topology journal and OwnStore
// ---------------------------------------------------------------------------

/// One topology operation recorded for lazy compatibility replay.
#[derive(Debug, Clone)]
pub(crate) enum TopoOp {
    InsertBody(RigidBodyHandle),
    RemoveBody {
        handle: RigidBodyHandle,
        remove_attached_colliders: bool,
    },
    InsertCollider {
        handle: ColliderHandle,
        parent: Option<RigidBodyHandle>,
    },
    RemoveCollider {
        handle: ColliderHandle,
    },
    /// A raw caller inserted into or removed from the compatibility body set itself; this is the
    /// set afterwards, free list included.
    AdoptBodies(Arc<rapier3d::dynamics::RigidBodySet>),
    /// The same for the compatibility collider set.
    AdoptColliders(Arc<rapier3d::geometry::ColliderSet>),
    #[cfg(test)]
    SetParent {
        handle: ColliderHandle,
        new_parent: Option<RigidBodyHandle>,
    },
}

/// Records `epoch` for slot `index`.
fn stamp(epochs: &mut Vec<u64>, index: u32, epoch: u64) {
    let index = index as usize;
    if index >= epochs.len() {
        epochs.resize(index + 1, 0);
    }
    epochs[index] = epoch;
}

/// The epoch recorded for slot `index`, 0 when it was never edited.
fn stamped(epochs: &[u64], index: u32) -> u64 {
    epochs.get(index as usize).copied().unwrap_or(0)
}

/// Authoritative body and collider handle/description store for `phys_v2` (ADR-15736).
#[derive(Default)]
pub(crate) struct OwnStore {
    pub(crate) bodies: SlotArena<OwnBodyRecord>,
    pub(crate) colliders: SlotArena<OwnColliderRecord>,
    /// Compact topology log replayed lazily into compatibility `RigidBodySet`/`ColliderSet`.
    pub(crate) topo_log: Vec<TopoOp>,
    /// Whether `topo_log` holds a whole adopted set, which the next compaction should free.
    pub(crate) topo_holds_set: bool,
    /// Monotonic counter incremented when any own-store metadata edit should propagate to an
    /// already-materialized compatibility store.
    pub(crate) meta_epoch: u64,
    /// Epoch of the last edit that touched every record at once.
    all_meta_epoch: u64,
    /// Epoch of the last metadata edit of the body in each slot (shorter than the arena until one
    /// of the later slots is edited). Slot reuse needs no reset: an insertion is replayed whole.
    body_meta_epochs: Vec<u64>,
    /// The same for each collider slot.
    collider_meta_epochs: Vec<u64>,
}

/// Topology log length from which a step replays it into both compatibility sets and empties it.
pub(crate) const TOPO_LOG_COMPACT_LEN: usize = 65_536;

impl OwnStore {
    /// Logs a compatibility set whose topology a raw caller changed.
    pub(crate) fn adopt_raw_set(&mut self, op: TopoOp) {
        self.topo_log.push(op);
        self.topo_holds_set = true;
    }

    /// Whether the topology log is worth emptying.
    pub(crate) fn topo_compaction_due(&self) -> bool {
        self.topo_holds_set || self.topo_log.len() >= TOPO_LOG_COMPACT_LEN
    }

    /// Creates an empty store.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Inserts a body record and records the topology op.
    pub(crate) fn insert_body(&mut self, record: OwnBodyRecord) -> RigidBodyHandle {
        let (index, generation) = self.bodies.insert(record);
        let handle = RigidBodyHandle::from_raw_parts(index, generation);
        self.topo_log.push(TopoOp::InsertBody(handle));
        handle
    }

    /// Inserts a parentless collider record and records the topology op.
    pub(crate) fn insert_collider(&mut self, mut record: OwnColliderRecord) -> ColliderHandle {
        record.parent = None;
        let (index, generation) = self.colliders.insert(record);
        let handle = ColliderHandle::from_raw_parts(index, generation);
        self.topo_log
            .push(TopoOp::InsertCollider { handle, parent: None });
        handle
    }

    /// Inserts a collider attached to `parent` and updates the parent's mass properties.
    pub(crate) fn insert_collider_with_parent(
        &mut self,
        mut record: OwnColliderRecord,
        parent: RigidBodyHandle,
    ) -> ColliderHandle {
        record.parent = Some(parent);
        let (index, generation) = self.colliders.insert(record);
        let handle = ColliderHandle::from_raw_parts(index, generation);
        if let Some(body) = self.bodies.get_mut(parent.into_raw_parts()) {
            body.colliders.push(handle);
        }
        self.recompute_body_mass(parent);
        self.topo_log.push(TopoOp::InsertCollider {
            handle,
            parent: Some(parent),
        });
        handle
    }

    /// Reparents `handle` to `new_parent`, returning the old parent (if any).
    #[cfg(test)]
    pub(crate) fn set_collider_parent(
        &mut self,
        handle: ColliderHandle,
        new_parent: Option<RigidBodyHandle>,
        old_parent_pose: Option<(Vec3, Quat)>,
    ) -> Option<RigidBodyHandle> {
        let co = self.colliders.get_mut(handle.into_raw_parts())?;
        let old_parent = co.parent;
        if old_parent == new_parent {
            return old_parent;
        }
        co.parent = new_parent;
        if new_parent.is_none()
            && let Some(parent_pose) = old_parent_pose
        {
            let world = compose_pose(parent_pose, (co.local_translation, co.local_rotation));
            co.local_translation = world.0;
            co.local_rotation = world.1;
        }
        if let Some(old) = old_parent {
            if let Some(body) = self.bodies.get_mut(old.into_raw_parts())
                && let Some(pos) = body.colliders.iter().position(|&c| c == handle)
            {
                body.colliders.swap_remove(pos);
            }
            self.recompute_body_mass(old);
        }
        if let Some(new_p) = new_parent {
            if let Some(body) = self.bodies.get_mut(new_p.into_raw_parts()) {
                body.colliders.push(handle);
            }
            self.recompute_body_mass(new_p);
        }
        self.topo_log.push(TopoOp::SetParent { handle, new_parent });
        old_parent
    }

    /// Removes a body (and either removes or detaches its colliders in attachment order).
    /// Returns `(removed_body, affected_colliders)`.
    pub(crate) fn remove_body(
        &mut self,
        handle: RigidBodyHandle,
        remove_attached_colliders: bool,
        body_world_pose: Option<(Vec3, Quat)>,
    ) -> Option<(OwnBodyRecord, Vec<ColliderHandle>)> {
        let body = self.bodies.remove(handle.into_raw_parts())?;
        let attached = body.colliders.clone();
        let fallback_pose = body_world_pose.unwrap_or((body.translation, body.rotation));
        if remove_attached_colliders {
            for &ch in &attached {
                let _ = self.colliders.remove(ch.into_raw_parts());
            }
        } else {
            for &ch in &attached {
                if let Some(co) = self.colliders.get_mut(ch.into_raw_parts()) {
                    let world = compose_pose(fallback_pose, (co.local_translation, co.local_rotation));
                    co.parent = None;
                    co.local_translation = world.0;
                    co.local_rotation = world.1;
                }
            }
        }
        self.topo_log.push(TopoOp::RemoveBody {
            handle,
            remove_attached_colliders,
        });
        Some((body, attached))
    }

    /// Removes a collider, detaching it from its parent body and recomputing parent mass.
    pub(crate) fn remove_collider(&mut self, handle: ColliderHandle) -> Option<OwnColliderRecord> {
        let co = self.colliders.remove(handle.into_raw_parts())?;
        if let Some(parent) = co.parent {
            if let Some(body) = self.bodies.get_mut(parent.into_raw_parts())
                && let Some(pos) = body.colliders.iter().position(|&c| c == handle)
            {
                body.colliders.swap_remove(pos);
            }
            self.recompute_body_mass(parent);
        }
        self.topo_log.push(TopoOp::RemoveCollider { handle });
        Some(co)
    }

    /// Recomputes `local_mprops` of `handle` from its enabled attached colliders and
    /// `additional_mass`, matching `rapier3d::dynamics::RigidBodyMassProps::recompute_mass_properties_from_colliders`.
    pub(crate) fn recompute_body_mass(&mut self, handle: RigidBodyHandle) {
        let Some(body) = self.bodies.get(handle.into_raw_parts()) else {
            return;
        };
        if body.body_type == OwnBodyType::SoftFrame {
            return;
        }
        let additional = body.additional_mass;
        let mut local_mprops = OwnMassProps::zero();
        for &ch in &body.colliders {
            let Some(co) = self.colliders.get(ch.into_raw_parts()) else {
                continue;
            };
            if !co.enabled {
                continue;
            }
            let contrib = co
                .mass_properties()
                .transform_by(co.local_translation, co.local_rotation);
            local_mprops = local_mprops.combine(contrib);
        }
        match additional {
            OwnAdditionalMass::None => {}
            OwnAdditionalMass::MassProps(mp) => {
                local_mprops = local_mprops.combine(mp);
            }
            OwnAdditionalMass::Mass(mass) => {
                let prev_mass = local_mprops.mass();
                if prev_mass > 0.0 {
                    local_mprops.set_mass(prev_mass + mass, true);
                } else {
                    let mut unit_mprops = OwnMassProps::zero();
                    for &ch in &body.colliders {
                        let Some(co) = self.colliders.get(ch.into_raw_parts()) else {
                            continue;
                        };
                        if !co.enabled {
                            continue;
                        }
                        let contrib = co
                            .shape
                            .mass_properties(1.0)
                            .transform_by(co.local_translation, co.local_rotation);
                        unit_mprops = unit_mprops.combine(contrib);
                    }
                    if unit_mprops.mass() > 0.0 {
                        unit_mprops.set_mass(mass, true);
                        local_mprops = local_mprops.combine(unit_mprops);
                    } else {
                        local_mprops.set_mass(mass, true);
                    }
                }
            }
        }
        if let Some(body_mut) = self.bodies.get_mut(handle.into_raw_parts()) {
            body_mut.local_mprops = local_mprops;
        }
    }

    /// Marks the metadata of every record changed, so an already-materialized compatibility store
    /// refreshes all of it.
    pub(crate) fn touch_all_meta(&mut self) {
        self.meta_epoch += 1;
        self.all_meta_epoch = self.meta_epoch;
    }

    /// Marks one body's metadata changed.
    pub(crate) fn touch_body_meta(&mut self, handle: RigidBodyHandle) {
        self.meta_epoch += 1;
        stamp(
            &mut self.body_meta_epochs,
            handle.into_raw_parts().0,
            self.meta_epoch,
        );
    }

    /// Marks one collider's metadata changed, and with it the mass of the body it hangs on.
    pub(crate) fn touch_collider_meta(&mut self, handle: ColliderHandle) {
        self.meta_epoch += 1;
        stamp(
            &mut self.collider_meta_epochs,
            handle.into_raw_parts().0,
            self.meta_epoch,
        );
        if let Some(parent) = self.collider(handle).and_then(|co| co.parent) {
            stamp(
                &mut self.body_meta_epochs,
                parent.into_raw_parts().0,
                self.meta_epoch,
            );
        }
    }

    /// Whether the body in slot `index` changed after a view was synchronized at `synced`.
    fn body_meta_changed_since(&self, index: u32, synced: u64) -> bool {
        self.all_meta_epoch.max(stamped(&self.body_meta_epochs, index)) > synced
    }

    /// Whether the collider in slot `index` changed after a view was synchronized at `synced`.
    fn collider_meta_changed_since(&self, index: u32, synced: u64) -> bool {
        self.all_meta_epoch
            .max(stamped(&self.collider_meta_epochs, index))
            > synced
    }

    /// Shared lookup of a live body record.
    #[inline]
    pub(crate) fn body(&self, handle: RigidBodyHandle) -> Option<&OwnBodyRecord> {
        self.bodies.get(handle.into_raw_parts())
    }

    /// Mutable lookup of a live body record.
    #[inline]
    pub(crate) fn body_mut(&mut self, handle: RigidBodyHandle) -> Option<&mut OwnBodyRecord> {
        self.bodies.get_mut(handle.into_raw_parts())
    }

    /// Shared lookup of a live collider record.
    #[inline]
    pub(crate) fn collider(&self, handle: ColliderHandle) -> Option<&OwnColliderRecord> {
        self.colliders.get(handle.into_raw_parts())
    }

    /// Mutable lookup of a live collider record.
    #[inline]
    pub(crate) fn collider_mut(&mut self, handle: ColliderHandle) -> Option<&mut OwnColliderRecord> {
        self.colliders.get_mut(handle.into_raw_parts())
    }

    /// Iterates live bodies as `(RigidBodyHandle, &OwnBodyRecord)` in deterministic handle order.
    pub(crate) fn bodies_iter(&self) -> impl Iterator<Item = (RigidBodyHandle, &OwnBodyRecord)> {
        self.bodies
            .iter()
            .map(|((i, g), b)| (RigidBodyHandle::from_raw_parts(i, g), b))
    }

    /// Iterates live colliders as `(ColliderHandle, &OwnColliderRecord)` in deterministic handle order.
    pub(crate) fn colliders_iter(&self) -> impl Iterator<Item = (ColliderHandle, &OwnColliderRecord)> {
        self.colliders
            .iter()
            .map(|((i, g), c)| (ColliderHandle::from_raw_parts(i, g), c))
    }
}

/// Replays unapplied [`OwnStore::topo_log`] ops into a compatibility `RigidBodySet` (using a
/// lightweight shadow `ColliderSet` solely so `RigidBody::colliders()` keeps exact handles).
pub(crate) fn replay_topo_into_bodies(
    store: &OwnStore,
    bodies: &mut rapier3d::dynamics::RigidBodySet,
    shadow_colliders: &mut rapier3d::geometry::ColliderSet,
    cursor: &mut usize,
) {
    if *cursor >= store.topo_log.len() {
        return;
    }
    let mut islands = rapier3d::dynamics::IslandManager::new();
    let mut ij = rapier3d::dynamics::ImpulseJointSet::new();
    let mut mj = rapier3d::dynamics::MultibodyJointSet::new();
    let mut sb = rapier3d::dynamics::SoftBodySet::new();
    let dummy_shape = SharedShape::ball(f32::MAX);

    for op in &store.topo_log[*cursor..] {
        match *op {
            TopoOp::InsertBody(expected) => {
                let rb = match store.body(expected) {
                    Some(rec) => rec.to_rapier(),
                    None => RigidBodyBuilder::fixed().build(),
                };
                let got = bodies.insert(rb);
                debug_assert_eq!(
                    got, expected,
                    "own-store body handle diverged during compat replay"
                );
            }
            TopoOp::RemoveBody {
                handle,
                remove_attached_colliders,
            } => {
                let _ = bodies.remove(
                    handle,
                    &mut islands,
                    shadow_colliders,
                    &mut ij,
                    &mut mj,
                    &mut sb,
                    remove_attached_colliders,
                );
            }
            TopoOp::InsertCollider {
                handle: expected,
                parent,
            } => {
                let co = match store.collider(expected) {
                    Some(rec) => {
                        let mut builder = ColliderBuilder::new(rec.shape.shared_shape().clone())
                            .position(to_rapier_pose(rec.local_translation, rec.local_rotation))
                            .enabled(rec.enabled);
                        builder = match rec.mass {
                            OwnColliderMass::Density(d) => builder.density(d),
                            OwnColliderMass::Explicit { props, .. } => {
                                builder.mass_properties(props.to_rapier())
                            }
                        };
                        builder.build()
                    }
                    None => ColliderBuilder::new(dummy_shape.clone())
                        .mass_properties(MassProperties::default())
                        .build(),
                };
                let got = match parent {
                    Some(p) if bodies.contains(p) => shadow_colliders.insert_with_parent(co, p, bodies),
                    _ => shadow_colliders.insert(co),
                };
                debug_assert_eq!(
                    got, expected,
                    "own-store shadow collider handle diverged during compat body replay"
                );
            }
            TopoOp::RemoveCollider { handle } => {
                let _ = shadow_colliders.remove(handle, &mut islands, bodies, &mut sb, false);
            }
            TopoOp::AdoptBodies(ref set) => *bodies = (**set).clone(),
            TopoOp::AdoptColliders(ref set) => *shadow_colliders = (**set).clone(),
            #[cfg(test)]
            TopoOp::SetParent { handle, new_parent } => {
                shadow_colliders.set_parent(handle, new_parent, bodies);
            }
        }
    }
    *cursor = store.topo_log.len();
}

/// Refreshes the body and shadow-collider metadata that changed since `synced_epoch` into an
/// already-materialized compatibility `RigidBodySet`, skipping any body with pending unabsorbed raw
/// edits.
pub(crate) fn sync_meta_into_compat_bodies(
    store: &OwnStore,
    bodies: &mut rapier3d::dynamics::RigidBodySet,
    shadow_colliders: &mut rapier3d::geometry::ColliderSet,
    synced_epoch: &mut u64,
    skip_body: impl Fn(u32) -> bool,
) {
    if *synced_epoch == store.meta_epoch {
        return;
    }
    let mut skipped = false;
    for (ch, rec) in store.colliders_iter() {
        if !store.collider_meta_changed_since(ch.into_raw_parts().0, *synced_epoch) {
            continue;
        }
        if let Some(p) = rec.parent
            && skip_body(p.into_raw_parts().0)
        {
            skipped = true;
            continue;
        }
        if let Some(co) = shadow_colliders.get_mut(ch) {
            if co.is_enabled() != rec.enabled {
                co.set_enabled(rec.enabled);
            }
            let target_shape = rec.shape.shared_shape();
            if !std::sync::Arc::ptr_eq(&co.shared_shape().0, &target_shape.0) {
                co.set_shape(target_shape.clone());
            }
            match rec.mass {
                OwnColliderMass::Density(d) => co.set_density(d),
                OwnColliderMass::Explicit { props, .. } => co.set_mass_properties(props.to_rapier()),
            }
            if rec.parent.is_some() {
                co.set_position_wrt_parent(to_rapier_pose(rec.local_translation, rec.local_rotation));
            }
        }
    }
    for (handle, rec) in store.bodies_iter() {
        let index = handle.into_raw_parts().0;
        if !store.body_meta_changed_since(index, *synced_epoch) {
            continue;
        }
        if skip_body(index) {
            skipped = true;
            continue;
        }
        if let Some(rb) = bodies.get_mut(handle) {
            rec.sync_meta_to_rapier(rb);
            rb.recompute_mass_properties_from_colliders(shadow_colliders);
        }
    }
    // A skipped record stays due: it is refreshed once its raw edits are absorbed.
    if !skipped {
        *synced_epoch = store.meta_epoch;
    }
}

/// Refreshes the collider metadata that changed since `synced_epoch` into an already-materialized
/// compatibility `ColliderSet`, skipping colliders with pending raw edits.
pub(crate) fn sync_meta_into_compat_colliders(
    store: &OwnStore,
    colliders: &mut rapier3d::geometry::ColliderSet,
    synced_epoch: &mut u64,
    skip_collider: impl Fn(ColliderHandle, Option<RigidBodyHandle>) -> bool,
) {
    if *synced_epoch == store.meta_epoch {
        return;
    }
    let mut skipped = false;
    for (ch, rec) in store.colliders_iter() {
        if !store.collider_meta_changed_since(ch.into_raw_parts().0, *synced_epoch) {
            continue;
        }
        if skip_collider(ch, rec.parent) {
            skipped = true;
            continue;
        }
        if let Some(co) = colliders.get_mut(ch) {
            rec.sync_meta_to_rapier(co);
        }
    }
    if !skipped {
        *synced_epoch = store.meta_epoch;
    }
}

/// Replays unapplied [`OwnStore::topo_log`] ops into a compatibility `ColliderSet` (using a
/// lightweight shadow `RigidBodySet` solely so `Collider::parent()` keeps exact handles).
pub(crate) fn replay_topo_into_colliders(
    store: &OwnStore,
    colliders: &mut rapier3d::geometry::ColliderSet,
    shadow_bodies: &mut rapier3d::dynamics::RigidBodySet,
    cursor: &mut usize,
) {
    if *cursor >= store.topo_log.len() {
        return;
    }
    let mut islands = rapier3d::dynamics::IslandManager::new();
    let mut ij = rapier3d::dynamics::ImpulseJointSet::new();
    let mut mj = rapier3d::dynamics::MultibodyJointSet::new();
    let mut sb = rapier3d::dynamics::SoftBodySet::new();
    let dummy_shape = SharedShape::ball(0.0);

    for op in &store.topo_log[*cursor..] {
        match *op {
            TopoOp::InsertBody(expected) => {
                let rb = match store.body(expected) {
                    Some(rec) => RigidBodyBuilder::fixed()
                        .pose(to_rapier_pose(rec.translation, rec.rotation))
                        .build(),
                    None => RigidBodyBuilder::fixed().build(),
                };
                let got = shadow_bodies.insert(rb);
                debug_assert_eq!(
                    got, expected,
                    "own-store shadow body handle diverged during compat collider replay"
                );
            }
            TopoOp::RemoveBody {
                handle,
                remove_attached_colliders,
            } => {
                let _ = shadow_bodies.remove(
                    handle,
                    &mut islands,
                    colliders,
                    &mut ij,
                    &mut mj,
                    &mut sb,
                    remove_attached_colliders,
                );
            }
            TopoOp::InsertCollider {
                handle: expected,
                parent,
            } => {
                let co = match store.collider(expected) {
                    Some(rec) => rec.to_rapier(),
                    None => ColliderBuilder::new(dummy_shape.clone()).build(),
                };
                let got = match parent {
                    Some(p) if shadow_bodies.contains(p) => {
                        colliders.insert_with_parent(co, p, shadow_bodies)
                    }
                    _ => colliders.insert(co),
                };
                debug_assert_eq!(
                    got, expected,
                    "own-store collider handle diverged during compat replay"
                );
            }
            TopoOp::RemoveCollider { handle } => {
                let _ = colliders.remove(handle, &mut islands, shadow_bodies, &mut sb, false);
            }
            TopoOp::AdoptBodies(ref set) => *shadow_bodies = (**set).clone(),
            TopoOp::AdoptColliders(ref set) => *colliders = (**set).clone(),
            #[cfg(test)]
            TopoOp::SetParent { handle, new_parent } => {
                colliders.set_parent(handle, new_parent, shadow_bodies);
            }
        }
    }
    *cursor = store.topo_log.len();
}

/// Builds a core [`Shape`] from a non-empty list of shapes (wrapping multiple shapes in a
/// [`Compound`], falling back to the first shape when a child is static-only).
pub(crate) fn combine_core_shapes(
    mut shapes: Vec<Shape>,
    children: &mut Vec<ColliderHandle>,
    gaps: &mut Vec<&'static str>,
) -> Option<Shape> {
    match shapes.len() {
        0 => None,
        1 => shapes.pop(),
        _ => {
            let parts: Vec<CompoundChild> = shapes
                .iter()
                .cloned()
                .map(|s| CompoundChild::new(s, CoreTransform::IDENTITY))
                .collect();
            match Compound::new(parts) {
                Ok(compound) => Some(Shape::compound(compound)),
                Err(_) => {
                    gaps.push("compound-children");
                    children.truncate(1);
                    shapes.into_iter().next()
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rapier3d::dynamics::{ImpulseJointSet, IslandManager, MultibodyJointSet, RigidBodySet, SoftBodySet};
    use rapier3d::geometry::ColliderSet;

    /// Deterministic PRNG for property tests (xorshift64).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn next_usize(&mut self, bound: usize) -> usize {
            (self.next() as usize) % bound
        }
    }

    #[test]
    fn slot_arena_matches_rapier_handle_sequence_and_iteration_order() {
        let mut arena: SlotArena<u32> = SlotArena::new();
        let mut rapier = RigidBodySet::new();
        let mut islands = IslandManager::new();
        let mut colliders = ColliderSet::new();
        let mut ij = ImpulseJointSet::new();
        let mut mj = MultibodyJointSet::new();
        let mut sb = SoftBodySet::new();
        let mut live: Vec<RigidBodyHandle> = Vec::new();
        let mut rng = Rng(0x5eed_cafe_1234_5678);

        for step in 0..500u32 {
            if live.is_empty() || rng.next_usize(10) < 6 {
                let k = arena.insert(step);
                let rh = rapier.insert(RigidBodyBuilder::dynamic());
                assert_eq!(k, rh.into_raw_parts(), "step {step} insert mismatch");
                live.push(rh);
            } else {
                let idx = rng.next_usize(live.len());
                let h = live.swap_remove(idx);
                let removed_a = arena.remove(h.into_raw_parts());
                let removed_r =
                    rapier.remove(h, &mut islands, &mut colliders, &mut ij, &mut mj, &mut sb, true);
                assert!(removed_a.is_some() && removed_r.is_some());
                // Double remove is a no-op and must not bump generation.
                assert!(arena.remove(h.into_raw_parts()).is_none());
                assert!(
                    rapier
                        .remove(h, &mut islands, &mut colliders, &mut ij, &mut mj, &mut sb, true)
                        .is_none()
                );
            }
            assert_eq!(arena.len(), rapier.len());
            let keys_a: Vec<(u32, u32)> = arena.iter().map(|(k, _)| k).collect();
            let keys_r: Vec<(u32, u32)> = rapier.iter().map(|(h, _)| h.into_raw_parts()).collect();
            assert_eq!(keys_a, keys_r, "step {step} iteration order mismatch");
        }
    }

    #[test]
    fn topo_replay_reproduces_exact_handles_parents_and_attached_colliders() {
        let mut store = OwnStore::new();
        let mut live_bodies: Vec<RigidBodyHandle> = Vec::new();
        let mut live_colliders: Vec<ColliderHandle> = Vec::new();
        let mut rng = Rng(0x1234_5678_9abc_def0);

        for _ in 0..250 {
            match rng.next_usize(6) {
                0 => {
                    let b = store.insert_body(OwnBodyRecord::from_legacy_kind(
                        BodyKind::Dynamic,
                        (Vec3::ZERO, Quat::IDENTITY),
                    ));
                    live_bodies.push(b);
                }
                1 if !live_bodies.is_empty() => {
                    let b = live_bodies[rng.next_usize(live_bodies.len())];
                    let co = OwnColliderRecord::from_bare_shape(
                        &ColliderShape::Sphere { radius: 0.5 },
                        ActiveHooks::empty(),
                    )
                    .expect("valid sphere");
                    let ch = store.insert_collider_with_parent(co, b);
                    live_colliders.push(ch);
                }
                2 => {
                    let co = OwnColliderRecord::from_bare_shape(
                        &ColliderShape::Box {
                            half_extents: Vec3::splat(0.5),
                        },
                        ActiveHooks::empty(),
                    )
                    .expect("valid box");
                    let ch = store.insert_collider(co);
                    live_colliders.push(ch);
                }
                3 if !live_colliders.is_empty() => {
                    let idx = rng.next_usize(live_colliders.len());
                    let ch = live_colliders.swap_remove(idx);
                    assert!(store.remove_collider(ch).is_some());
                }
                4 if !live_colliders.is_empty() => {
                    let ch = live_colliders[rng.next_usize(live_colliders.len())];
                    let new_parent = if live_bodies.is_empty() || rng.next_usize(3) == 0 {
                        None
                    } else {
                        Some(live_bodies[rng.next_usize(live_bodies.len())])
                    };
                    let _ = store.set_collider_parent(ch, new_parent, None);
                }
                5 if !live_bodies.is_empty() => {
                    let idx = rng.next_usize(live_bodies.len());
                    let b = live_bodies.swap_remove(idx);
                    let remove_colliders = rng.next_usize(2) == 0;
                    let (_, attached) = store.remove_body(b, remove_colliders, None).expect("live body");
                    if remove_colliders {
                        live_colliders.retain(|c| !attached.contains(c));
                    }
                }
                _ => {}
            }
        }

        // Replay independently into a fresh body set and a fresh collider set.
        let mut compat_bodies = RigidBodySet::new();
        let mut shadow_colliders = ColliderSet::new();
        let mut b_cursor = 0;
        replay_topo_into_bodies(&store, &mut compat_bodies, &mut shadow_colliders, &mut b_cursor);

        let mut compat_colliders = ColliderSet::new();
        let mut shadow_bodies = RigidBodySet::new();
        let mut c_cursor = 0;
        replay_topo_into_colliders(&store, &mut compat_colliders, &mut shadow_bodies, &mut c_cursor);

        assert_eq!(compat_bodies.len(), store.bodies.len());
        assert_eq!(compat_colliders.len(), store.colliders.len());
        for (h, rec) in store.bodies_iter() {
            let rb = compat_bodies.get(h).expect("replayed body present");
            assert_eq!(rb.colliders(), rec.colliders.as_slice());
        }
        for (h, rec) in store.colliders_iter() {
            let co = compat_colliders.get(h).expect("replayed collider present");
            assert_eq!(co.parent(), rec.parent);
        }
    }

    #[test]
    fn own_mass_props_match_rapier_for_primitives_and_compounds() {
        let assert_close = |name: &str, own: OwnMassProps, rap: MassProperties| {
            let rm = OwnMassProps::from_rapier(rap);
            assert!(
                (own.mass() - rm.mass()).abs() <= 1e-4 * rm.mass().max(1.0),
                "{name}: mass {} vs {}",
                own.mass(),
                rm.mass()
            );
            assert!(
                (own.local_com - rm.local_com).length() <= 1e-4,
                "{name}: com {:?} vs {:?}",
                own.local_com,
                rm.local_com
            );
            let oi = own.reconstruct_inertia_matrix();
            let ri = rm.reconstruct_inertia_matrix();
            let err = (oi.x_axis - ri.x_axis)
                .length()
                .max((oi.y_axis - ri.y_axis).length())
                .max((oi.z_axis - ri.z_axis).length());
            assert!(
                err <= 1e-3,
                "{name}: inertia tensor error {err} ({oi:?} vs {ri:?})"
            );
        };

        let shapes = [
            (
                "box",
                ColliderShape::Box {
                    half_extents: Vec3::new(0.4, 0.3, 0.7),
                },
            ),
            ("sphere", ColliderShape::Sphere { radius: 0.6 }),
            (
                "capsule",
                ColliderShape::Capsule {
                    half_height: 0.5,
                    radius: 0.25,
                    axis: crate::ShapeAxis::Y,
                },
            ),
            (
                "cylinder",
                ColliderShape::Cylinder {
                    half_height: 0.8,
                    radius: 0.35,
                    axis: crate::ShapeAxis::Y,
                },
            ),
            (
                "cone",
                ColliderShape::Cone {
                    half_height: 0.9,
                    radius: 0.4,
                    axis: crate::ShapeAxis::Y,
                },
            ),
        ];

        for (name, shape) in &shapes {
            let own = OwnShape::from_collider_shape(shape)
                .expect("own shape")
                .mass_properties(2.5);
            let rap = shape_to_shared_shape(shape)
                .expect("shared shape")
                .mass_properties(2.5);
            assert_close(name, own, rap);
        }

        // Combined off-center + rotated shapes (exercises parallel-axis + Jacobi eigendecomp).
        let a_own = OwnShape::from_collider_shape(&shapes[0].1)
            .expect("box shape")
            .mass_properties(3.0)
            .transform_by(
                Vec3::new(1.2, -0.4, 0.5),
                Quat::from_euler(regia_core::math::EulerRot::XYZ, 0.3, 0.5, 0.2),
            );
        let b_own = OwnShape::from_collider_shape(&shapes[2].1)
            .expect("capsule shape")
            .mass_properties(1.5)
            .transform_by(Vec3::new(-0.8, 0.9, -0.3), Quat::from_rotation_x(0.7));
        let a_rap = shape_to_shared_shape(&shapes[0].1)
            .expect("box shared shape")
            .mass_properties(3.0)
            .transform_by(&to_rapier_pose(
                Vec3::new(1.2, -0.4, 0.5),
                Quat::from_euler(regia_core::math::EulerRot::XYZ, 0.3, 0.5, 0.2),
            ));
        let b_rap = shape_to_shared_shape(&shapes[2].1)
            .expect("capsule shared shape")
            .mass_properties(1.5)
            .transform_by(&to_rapier_pose(
                Vec3::new(-0.8, 0.9, -0.3),
                Quat::from_rotation_x(0.7),
            ));
        assert_close("combined_rotated", a_own.combine(b_own), a_rap + b_rap);

        // Cylinder and cone convert cleanly to valid core Hulls.
        let mut core_shapes = Vec::new();
        for (_, shape) in &shapes {
            let own = OwnShape::from_collider_shape(shape).expect("own shape");
            assert!(own.to_core_shapes((Vec3::ZERO, Quat::IDENTITY), &mut core_shapes));
        }
        assert_eq!(core_shapes.len(), shapes.len());
    }

    #[test]
    fn own_shape_identity_depends_on_geometry_not_allocation_order() {
        let box_shape = ColliderShape::Box {
            half_extents: Vec3::splat(0.5),
        };
        let first = OwnShape::from_collider_shape(&box_shape).expect("box");
        let _noise = OwnShape::from_collider_shape(&ColliderShape::Sphere { radius: 1.25 }).expect("sphere");
        let second = OwnShape::from_collider_shape(&box_shape).expect("box again");
        let other = OwnShape::from_collider_shape(&ColliderShape::Box {
            half_extents: Vec3::new(0.5, 0.6, 0.5),
        })
        .expect("other box");
        assert_eq!(
            first.identity(),
            second.identity(),
            "identical boxes must share a fingerprint after another shape was allocated"
        );
        assert_eq!(first.identity(), first.clone().identity());
        assert_ne!(first.identity(), other.identity());
        assert_ne!(first.identity(), _noise.identity());
    }

    #[test]
    fn compat_fingerprint_sees_geometry_inside_one_aabb() {
        let heightfield = |mid: f32| {
            let shape = ColliderShape::HeightField {
                nx: 3,
                nz: 2,
                heights: vec![0.0, mid, 0.0, 1.0, 1.0, 1.0],
                scale: Vec3::new(4.0, 2.0, 6.0),
            };
            let shared = shape_to_shared_shape(&shape).expect("heightfield");
            OwnShape::from_shared_shape(shared)
        };
        let low = heightfield(0.2);
        let low_again = heightfield(0.2);
        let high = heightfield(0.8);
        assert_eq!(low.identity(), low_again.identity());
        assert_eq!(low.identity(), low.clone().identity());
        assert_ne!(
            low.identity(),
            high.identity(),
            "an interior sample must change the fingerprint when min, max, and scale do not"
        );

        let at = |x: f32| to_rapier_pose(Vec3::new(x, 0.0, 0.0), Quat::IDENTITY);
        let ordered = SharedShape::compound(vec![
            (at(0.0), SharedShape::ball(0.5)),
            (at(3.0), SharedShape::cuboid(0.5, 0.5, 0.5)),
        ]);
        let swapped = SharedShape::compound(vec![
            (at(3.0), SharedShape::cuboid(0.5, 0.5, 0.5)),
            (at(0.0), SharedShape::ball(0.5)),
        ]);
        let again = SharedShape::compound(vec![
            (at(0.0), SharedShape::ball(0.5)),
            (at(3.0), SharedShape::cuboid(0.5, 0.5, 0.5)),
        ]);
        let first = OwnShape::from_shared_shape(ordered);
        let second = OwnShape::from_shared_shape(swapped);
        let third = OwnShape::from_shared_shape(again);
        assert_eq!(first.identity(), third.identity());
        assert_ne!(
            first.identity(),
            second.identity(),
            "compound child order is part of the shape the step rebuilds"
        );
    }

    #[test]
    fn compat_fingerprint_sees_round_border_polyline_and_voxel_hole() {
        let blunt = SharedShape::round_cuboid(1.0, 1.0, 1.0, 0.5);
        let sharp = SharedShape::round_cuboid(1.25, 1.25, 1.25, 0.25);
        let blunt_aabb = blunt.compute_local_aabb();
        let sharp_aabb = sharp.compute_local_aabb();
        assert_eq!(blunt_aabb.mins, sharp_aabb.mins);
        assert_eq!(blunt_aabb.maxs, sharp_aabb.maxs);
        let blunt_own = OwnShape::from_shared_shape(blunt);
        let sharp_own = OwnShape::from_shared_shape(sharp);
        let blunt_again = OwnShape::from_shared_shape(SharedShape::round_cuboid(1.0, 1.0, 1.0, 0.5));
        assert_eq!(blunt_own.identity(), blunt_again.identity());
        assert_ne!(
            blunt_own.identity(),
            sharp_own.identity(),
            "a different border radius inside the same outer AABB must change the fingerprint"
        );

        let v = |x, y, z| to_rapier_vec3(Vec3::new(x, y, z));
        let crest = SharedShape::polyline(vec![v(0.0, 0.0, 0.0), v(1.0, 1.0, 0.0), v(2.0, 0.0, 0.0)], None);
        let other = SharedShape::polyline(vec![v(0.0, 0.0, 0.0), v(1.0, 0.0, 0.0), v(2.0, 1.0, 0.0)], None);
        let crest_again =
            SharedShape::polyline(vec![v(0.0, 0.0, 0.0), v(1.0, 1.0, 0.0), v(2.0, 0.0, 0.0)], None);
        assert_eq!(crest.compute_local_aabb(), other.compute_local_aabb());
        let crest_own = OwnShape::from_shared_shape(crest);
        assert_eq!(
            crest_own.identity(),
            OwnShape::from_shared_shape(crest_again).identity()
        );
        assert_ne!(
            crest_own.identity(),
            OwnShape::from_shared_shape(other).identity()
        );

        let cell = |x, y, z| rapier3d::math::IVector::new(x, y, z);
        let size = to_rapier_vec3(Vec3::splat(1.0));
        let solid = SharedShape::voxels(
            size,
            &[
                cell(0, 0, 0),
                cell(1, 0, 0),
                cell(2, 0, 0),
                cell(0, 1, 0),
                cell(1, 1, 0),
                cell(2, 1, 0),
                cell(0, 2, 0),
                cell(1, 2, 0),
                cell(2, 2, 0),
            ],
        );
        let hole = SharedShape::voxels(
            size,
            &[
                cell(0, 0, 0),
                cell(1, 0, 0),
                cell(2, 0, 0),
                cell(0, 1, 0),
                cell(2, 1, 0),
                cell(0, 2, 0),
                cell(1, 2, 0),
                cell(2, 2, 0),
            ],
        );
        assert_eq!(solid.compute_local_aabb(), hole.compute_local_aabb());
        assert_ne!(
            OwnShape::from_shared_shape(solid).identity(),
            OwnShape::from_shared_shape(hole).identity(),
            "a missing interior voxel must change the fingerprint when the outer cells do not"
        );
    }

    #[test]
    fn compat_fingerprint_sees_halfspace_normal_inside_one_aabb() {
        // A raw compound stays a compatibility shape. Its half-space child is not lifted
        // into `OwnShapeKind::HalfSpace`, and that child's local AABB ignores the normal.
        let plane = |normal: Vec3| {
            SharedShape::compound(vec![(
                to_rapier_pose(Vec3::ZERO, Quat::IDENTITY),
                SharedShape::halfspace(to_rapier_vec3(normal)),
            )])
        };
        let up = plane(Vec3::Y);
        let side = plane(Vec3::X);
        let up_child = up.as_compound().expect("compound").shapes()[0]
            .1
            .compute_local_aabb();
        let side_child = side.as_compound().expect("compound").shapes()[0]
            .1
            .compute_local_aabb();
        assert_eq!(up_child.mins, side_child.mins);
        assert_eq!(up_child.maxs, side_child.maxs);
        let up_own = OwnShape::from_shared_shape(up);
        assert_eq!(
            up_own.identity(),
            OwnShape::from_shared_shape(plane(Vec3::Y)).identity()
        );
        assert_ne!(
            up_own.identity(),
            OwnShape::from_shared_shape(side).identity(),
            "a different half-space normal inside the same AABB must change the fingerprint"
        );
    }

    #[test]
    fn compat_triangle_becomes_a_core_mesh() {
        let v = |x, y, z| to_rapier_vec3(Vec3::new(x, y, z));
        let tri = SharedShape::triangle(v(0.0, 0.0, 0.0), v(2.0, 0.0, 0.0), v(0.0, 2.0, 0.0));
        let mut shapes = Vec::new();
        assert!(
            OwnShape::from_shared_shape(tri).to_core_shapes((Vec3::ZERO, Quat::IDENTITY), &mut shapes),
            "a non-degenerate compatibility triangle must become a core shape"
        );
        assert!(matches!(shapes.as_slice(), [Shape::Mesh(_)]), "got {shapes:?}");

        let round = SharedShape::round_triangle(v(0.0, 0.0, 0.0), v(2.0, 0.0, 0.0), v(0.0, 2.0, 0.0), 0.25);
        let mut round_shapes = Vec::new();
        assert!(
            OwnShape::from_shared_shape(round)
                .to_core_shapes((Vec3::ZERO, Quat::IDENTITY), &mut round_shapes)
        );
        assert!(matches!(round_shapes.as_slice(), [Shape::Mesh(_)]));

        let flat = SharedShape::triangle(v(0.0, 0.0, 0.0), v(0.0, 0.0, 0.0), v(1.0, 0.0, 0.0));
        let mut none = Vec::new();
        assert!(
            !OwnShape::from_shared_shape(flat).to_core_shapes((Vec3::ZERO, Quat::IDENTITY), &mut none),
            "a degenerate triangle has no area and must not become a mesh"
        );
        assert!(none.is_empty());
    }

    #[test]
    fn principal_frame_matches_shepperd_extraction() {
        use regia_phys_core::{PinnedLibm, Quaternion, Vec3 as CoreVec3};

        let axis = CoreVec3::new(1.0, 2.0, -0.5).normalize();
        let mut q = Quaternion::from_axis_angle(axis, 1.2, &PinnedLibm).normalize();
        if q.s < 0.0 {
            q = Quaternion::new(CoreVec3::new(-q.v.x, -q.v.y, -q.v.z), -q.s);
        }
        let m = q.to_matrix();
        let rotation = GlamMat3::from_cols(
            Vec3::new(m.cx.x, m.cx.y, m.cx.z),
            Vec3::new(m.cy.x, m.cy.y, m.cy.z),
            Vec3::new(m.cz.x, m.cz.y, m.cz.z),
        );
        let diag = GlamMat3::from_diagonal(Vec3::new(2.0, 5.0, 11.0));
        let inertia = rotation * diag * rotation.transpose();
        let props = OwnMassProps::from_inertia_matrix(Vec3::ZERO, 3.0, inertia);
        assert!(
            props.principal_frame.w >= 0.0,
            "Shepperd canonicalizes the scalar part non-negative, got {}",
            props.principal_frame.w
        );
        let back = props.reconstruct_inertia_matrix();
        let err = (back.x_axis - inertia.x_axis)
            .length()
            .max((back.y_axis - inertia.y_axis).length())
            .max((back.z_axis - inertia.z_axis).length());
        assert!(err <= 1.0e-3, "reconstructed inertia error {err}");

        let frame = Quaternion::new(
            CoreVec3::new(
                props.principal_frame.x,
                props.principal_frame.y,
                props.principal_frame.z,
            ),
            props.principal_frame.w,
        )
        .normalize();
        let got = frame.to_matrix();
        let input_cols = [m.cx, m.cy, m.cz];
        let input_eigs = [2.0f32, 5.0, 11.0];
        let got_cols = [got.cx, got.cy, got.cz];
        let principal = props.principal_inertia();
        let got_eigs = [principal.x, principal.y, principal.z];
        for (column, eigenvalue) in got_cols.iter().zip(got_eigs) {
            let aligned = input_cols.iter().zip(input_eigs).any(|(input, expected)| {
                (eigenvalue - expected).abs() <= 1.0e-3 && column.dot(*input).abs() >= 1.0 - 1.0e-4
            });
            assert!(
                aligned,
                "principal axis {column:?} eigenvalue {eigenvalue} is not a Shepperd axis of the input basis"
            );
        }
    }
}
