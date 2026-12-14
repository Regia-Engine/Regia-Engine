// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021-2022 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Skeleton/Skeleton.{h,cpp}, SkeletonPose.{h,cpp}, SkeletonMapper.{h,cpp}, MIT license.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
//! Plain-array skeleton hierarchy, rigid pose, and low-detail to high-detail skeleton mapper.
//!
//! This module knows no engine animation type: the bridge from `regia_animation::Skeleton` lives on
//! the facade side (`regia_physics`). All math uses the Strict `linalg` types without fused
//! multiply-add or platform transcendentals.

use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, TINY_SQ, Transform, Vec3, sqrt};
use crate::narrow::vec_math::{invert_transform, mul_transforms};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// One joint entry in a [`CoreSkeleton`] (Jolt's `Skeleton::Joint`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreSkeletonJoint {
    /// Joint name (empty allowed when built from plain parent arrays).
    pub name: String,
    /// Parent joint name (optional when `parent_index` is supplied directly).
    pub parent_name: String,
    /// Index of the parent joint in [`CoreSkeleton::joints`], or `-1` for a root joint.
    pub parent_index: i32,
}

impl CoreSkeletonJoint {
    fn save(&self, w: &mut DetWriter) {
        w.bytes(self.name.as_bytes());
        w.bytes(self.parent_name.as_bytes());
        w.i32(self.parent_index);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let name_bytes = r.bytes()?;
        let name = std::str::from_utf8(name_bytes)
            .map(str::to_owned)
            .map_err(|_| DetStateError::bad_value("invalid utf8 joint name"))?;
        let parent_bytes = r.bytes()?;
        let parent_name = std::str::from_utf8(parent_bytes)
            .map(str::to_owned)
            .map_err(|_| DetStateError::bad_value("invalid utf8 parent joint name"))?;
        let parent_index = r.i32()?;
        Ok(Self {
            name,
            parent_name,
            parent_index,
        })
    }
}

impl StateHash for CoreSkeletonJoint {
    fn hash_into(&self, mix: &mut Mix) {
        mix.bytes(self.name.as_bytes());
        mix.bytes(self.parent_name.as_bytes());
        mix.u64(i64::from(self.parent_index) as u64);
    }
}

/// Plain-array skeleton hierarchy (Jolt's `Skeleton`).
///
/// Algorithms expect parents to precede their children (`parent_index < joint_index`, verified by
/// [`CoreSkeleton::are_joints_correctly_ordered`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoreSkeleton {
    /// Joints in topological (parent-first) order.
    pub joints: Vec<CoreSkeletonJoint>,
}

impl CoreSkeleton {
    /// Create a skeleton directly from a parent-index array (`-1` for roots).
    #[must_use]
    pub fn from_parents(parents: &[i32]) -> Self {
        let joints = parents
            .iter()
            .enumerate()
            .map(|(i, &p)| CoreSkeletonJoint {
                name: format!("part_{i}"),
                parent_name: if p >= 0 {
                    format!("part_{p}")
                } else {
                    String::new()
                },
                parent_index: p,
            })
            .collect();
        Self { joints }
    }

    /// Append a joint by parent index (`-1` for a root) and return its index.
    pub fn add_joint(&mut self, name: impl Into<String>, parent_index: i32) -> usize {
        let parent_name = if parent_index >= 0 {
            self.joints
                .get(parent_index as usize)
                .map(|j| j.name.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let idx = self.joints.len();
        self.joints.push(CoreSkeletonJoint {
            name: name.into(),
            parent_name,
            parent_index,
        });
        idx
    }

    /// Append a joint by parent name (call [`Self::calculate_parent_joint_indices`] afterward).
    pub fn add_joint_by_name(&mut self, name: impl Into<String>, parent_name: impl Into<String>) -> usize {
        let idx = self.joints.len();
        self.joints.push(CoreSkeletonJoint {
            name: name.into(),
            parent_name: parent_name.into(),
            parent_index: -1,
        });
        idx
    }

    /// Number of joints in the skeleton.
    #[must_use]
    pub fn joint_count(&self) -> usize {
        self.joints.len()
    }

    /// Find the first joint matching `name`.
    #[must_use]
    pub fn joint_index(&self, name: &str) -> Option<usize> {
        self.joints.iter().position(|j| j.name == name)
    }

    /// Resolve every `parent_index` from `parent_name` (Jolt's `CalculateParentJointIndices`).
    pub fn calculate_parent_joint_indices(&mut self) {
        let names: Vec<String> = self.joints.iter().map(|j| j.name.clone()).collect();
        for j in &mut self.joints {
            if j.parent_name.is_empty() {
                j.parent_index = -1;
            } else {
                j.parent_index = names
                    .iter()
                    .position(|n| n == &j.parent_name)
                    .map_or(-1, |idx| idx as i32);
            }
        }
    }

    /// Return `true` when every parent precedes its children (`parent_index < index`) and every
    /// parent index is either `-1` or in bounds.
    #[must_use]
    pub fn are_joints_correctly_ordered(&self) -> bool {
        for (i, j) in self.joints.iter().enumerate() {
            if j.parent_index < -1 || j.parent_index >= i as i32 {
                return false;
            }
        }
        true
    }

    /// Depth of each joint from its root (`0` for a root, `parent_depth + 1` for children).
    ///
    /// Stored on ragdoll data so the solver priority scheduler can map root-to-leaf depth into solver
    /// priority without altering solver order here.
    #[must_use]
    pub fn joint_depths(&self) -> Vec<u32> {
        let mut depths = vec![0u32; self.joints.len()];
        for (i, j) in self.joints.iter().enumerate() {
            if j.parent_index >= 0 && (j.parent_index as usize) < i {
                depths[i] = depths[j.parent_index as usize].saturating_add(1);
            }
        }
        depths
    }
}

impl StateHash for CoreSkeleton {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.joints.len() as u64);
        for j in &self.joints {
            j.hash_into(mix);
        }
    }
}

impl DetState for CoreSkeleton {
    const STATE_TAG: [u8; 8] = *b"physkel0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.seq(&self.joints, |w, j| j.save(w));
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            joints: r.seq(CoreSkeletonJoint::load)?,
        })
    }
}

/// Local translation and rotation of one joint relative to its parent (Jolt's `JointState`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CoreJointPose {
    /// Translation relative to the parent joint.
    pub translation: Vec3,
    /// Rotation relative to the parent joint.
    pub rotation: Quaternion,
}

impl Default for CoreJointPose {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl CoreJointPose {
    /// Identity local joint pose.
    pub const IDENTITY: Self = Self {
        translation: Vec3::ZERO,
        rotation: Quaternion::IDENTITY,
    };

    /// Convert to a rigid [`Transform`].
    #[must_use]
    pub const fn to_transform(self) -> Transform {
        Transform::new(self.translation, self.rotation)
    }

    /// Build from a rigid [`Transform`].
    #[must_use]
    pub const fn from_transform(xf: Transform) -> Self {
        Self {
            translation: xf.p,
            rotation: xf.q,
        }
    }

    pub(crate) fn save(self, w: &mut DetWriter) {
        self.translation.save(w);
        self.rotation.save(w);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            translation: Vec3::load(r)?,
            rotation: Quaternion::load(r)?,
        })
    }
}

impl StateHash for CoreJointPose {
    fn hash_into(&self, mix: &mut Mix) {
        self.translation.hash_into(mix);
        self.rotation.hash_into(mix);
    }
}

/// Rigid pose of a [`CoreSkeleton`] in both local-space and model-space forms (Jolt's `SkeletonPose`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CoreSkeletonPose {
    /// World-space offset applied to the root (and therefore to all model-space transforms).
    pub root_offset: Vec3,
    /// Joint transforms relative to each joint's parent.
    pub joints: Vec<CoreJointPose>,
    /// Joint transforms in model space (relative to `root_offset`).
    pub model_poses: Vec<Transform>,
}

impl CoreSkeletonPose {
    /// Allocate an identity pose for `joint_count` joints.
    #[must_use]
    pub fn identity(joint_count: usize) -> Self {
        Self {
            root_offset: Vec3::ZERO,
            joints: vec![CoreJointPose::IDENTITY; joint_count],
            model_poses: vec![Transform::IDENTITY; joint_count],
        }
    }

    /// Build a pose from world-space transforms, storing `world_poses[0].p` as `root_offset`,
    /// subtracting it from every model-space pose, and computing local joint poses.
    #[must_use]
    pub fn from_world_poses(skeleton: &CoreSkeleton, world_poses: &[Transform]) -> Self {
        let n = world_poses.len();
        if n == 0 {
            return Self::default();
        }
        let root_offset = world_poses[0].p;
        let model_poses: Vec<Transform> = world_poses
            .iter()
            .map(|xf| Transform::new(xf.p - root_offset, xf.q.normalize()))
            .collect();
        let mut pose = Self {
            root_offset,
            joints: vec![CoreJointPose::IDENTITY; n],
            model_poses,
        };
        pose.calculate_local_poses(skeleton);
        pose
    }

    /// Forward kinematics: compute `model_poses` from `joints` (Jolt's `CalculateJointMatrices`).
    pub fn calculate_model_poses(&mut self, skeleton: &CoreSkeleton) {
        let _span = tracing::trace_span!("phys_core.skeleton_model_poses").entered();
        let n = self.joints.len().min(skeleton.joints.len());
        self.model_poses.resize(n, Transform::IDENTITY);
        for i in 0..n {
            let local = self.joints[i].to_transform();
            let parent = skeleton.joints[i].parent_index;
            if parent >= 0 && (parent as usize) < i {
                self.model_poses[i] = mul_transforms(self.model_poses[parent as usize], local);
            } else {
                self.model_poses[i] = local;
            }
        }
    }

    /// Inverse kinematics: compute parent-relative `joints` from `model_poses`
    /// (Jolt's `CalculateJointStates`).
    pub fn calculate_local_poses(&mut self, skeleton: &CoreSkeleton) {
        let _span = tracing::trace_span!("phys_core.skeleton_local_poses").entered();
        let n = self.model_poses.len().min(skeleton.joints.len());
        self.joints.resize(n, CoreJointPose::IDENTITY);
        for i in 0..n {
            let parent = skeleton.joints[i].parent_index;
            let local = if parent >= 0 && (parent as usize) < n {
                self.model_poses[parent as usize].inv_mul(self.model_poses[i])
            } else {
                self.model_poses[i]
            };
            self.joints[i] = CoreJointPose {
                translation: local.p,
                rotation: local.q.normalize(),
            };
        }
    }

    /// World-space transform of joint `index` (`root_offset + model_poses[index]`).
    #[must_use]
    pub fn world_pose(&self, index: usize) -> Transform {
        let m = self.model_poses[index];
        Transform::new(self.root_offset + m.p, m.q)
    }
}

impl StateHash for CoreSkeletonPose {
    fn hash_into(&self, mix: &mut Mix) {
        self.root_offset.hash_into(mix);
        mix.u64(self.joints.len() as u64);
        for j in &self.joints {
            j.hash_into(mix);
        }
        mix.u64(self.model_poses.len() as u64);
        for xf in &self.model_poses {
            xf.hash_into(mix);
        }
    }
}

/// Shortest-arc unit quaternion rotating direction `from` onto `to` (Jolt's `Quat::sFromTo`).
fn quat_from_to(from: Vec3, to: Vec3) -> Quaternion {
    let len_v1_v2 = sqrt(from.length_squared() * to.length_squared());
    if len_v1_v2 <= TINY_SQ {
        return Quaternion::IDENTITY;
    }
    let w = len_v1_v2 + from.dot(to);
    if w <= 1.0e-6 * len_v1_v2 {
        // Nearly opposite vectors: rotate 180 degrees about any perpendicular axis.
        let axis = from.normalize().perp();
        Quaternion::new(axis, 0.0)
    } else {
        Quaternion::new(from.cross(to), w).normalize()
    }
}

/// Direct 1-to-1 joint mapping between low-detail skeleton 1 and high-detail skeleton 2.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JointMapping {
    /// Index in skeleton 1 (ragdoll).
    pub joint_idx1: usize,
    /// Index in skeleton 2 (animation).
    pub joint_idx2: usize,
    /// Rigid offset taking joint 1's frame to joint 2's frame.
    pub joint1_to_2: Transform,
    /// Inverse of `joint1_to_2`.
    pub joint2_to_1: Transform,
}

/// Chain of intermediate unmapped joints in skeleton 2 between two mapped endpoints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JointChain {
    /// Joint indices along the chain in skeleton 1 (start to end).
    pub joint_indices1: Vec<usize>,
    /// Joint indices along the chain in skeleton 2 (start to end).
    pub joint_indices2: Vec<usize>,
}

/// An unmapped joint in skeleton 2 driven from its local animation transform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnmappedJoint {
    /// Index in skeleton 2.
    pub joint_idx: usize,
    /// Parent index in skeleton 2 (`-1` if root).
    pub parent_joint_idx: i32,
}

/// A joint in skeleton 2 whose translation relative to its parent is locked to the neutral pose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LockedTranslation {
    /// Index in skeleton 2.
    pub joint_idx: usize,
    /// Parent index in skeleton 2 (`-1` if root).
    pub parent_joint_idx: i32,
    /// Reference parent-local translation from the neutral pose.
    pub translation: Vec3,
}

/// Maps poses between a low-detail ragdoll skeleton (skeleton 1) and a high-detail animation
/// skeleton (skeleton 2) (Jolt's `SkeletonMapper`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CoreSkeletonMapper {
    /// Directly mapped 1-on-1 joints.
    pub mappings: Vec<JointMapping>,
    /// Chains of intermediate joints reoriented between mapped endpoints.
    pub chains: Vec<JointChain>,
    /// Unmapped joints propagated from local animation poses.
    pub unmapped: Vec<UnmappedJoint>,
    /// Joints with translations locked to remove visual constraint stretch.
    pub locked_translations: Vec<LockedTranslation>,
}

impl CoreSkeletonMapper {
    /// Initialize by matching joint names (`skel1.joints[i].name == skel2.joints[j].name`).
    pub fn initialize_by_name(
        &mut self,
        skel1: &CoreSkeleton,
        neutral_model1: &[Transform],
        skel2: &CoreSkeleton,
        neutral_model2: &[Transform],
    ) {
        self.initialize(skel1, neutral_model1, skel2, neutral_model2, |s1, i1, s2, i2| {
            s1.joints[i1].name == s2.joints[i2].name
        });
    }

    /// Initialize the mapper between low-detail `skel1` and high-detail `skel2`
    /// (Jolt's `SkeletonMapper::Initialize`).
    pub fn initialize<F>(
        &mut self,
        skel1: &CoreSkeleton,
        neutral_model1: &[Transform],
        skel2: &CoreSkeleton,
        neutral_model2: &[Transform],
        mut can_map: F,
    ) where
        F: FnMut(&CoreSkeleton, usize, &CoreSkeleton, usize) -> bool,
    {
        self.mappings.clear();
        self.chains.clear();
        self.unmapped.clear();
        self.locked_translations.clear();

        let n1 = skel1.joint_count();
        let n2 = skel2.joint_count();
        let mut mapped1 = vec![false; n1];
        let mut mapped2 = vec![false; n2];

        for j1 in 0..n1 {
            for j2 in 0..n2 {
                if can_map(skel1, j1, skel2, j2) {
                    let joint1_to_2 = neutral_model1[j1].inv_mul(neutral_model2[j2]);
                    let joint2_to_1 = invert_transform(joint1_to_2);
                    self.mappings.push(JointMapping {
                        joint_idx1: j1,
                        joint_idx2: j2,
                        joint1_to_2,
                        joint2_to_1,
                    });
                    mapped1[j1] = true;
                    mapped2[j2] = true;
                    break;
                }
            }
        }

        let mut cur_chain = Vec::new();
        for m1 in 0..self.mappings.len() {
            let mut chain2: Vec<usize> = Vec::new();
            let mut chain2_m: Option<usize> = None;

            for m2 in (m1 + 1)..self.mappings.len() {
                let start = self.mappings[m1].joint_idx2;
                let end = self.mappings[m2].joint_idx2;
                let mut cur = end as i32;
                cur_chain.clear();
                while cur >= 0 && cur as usize != start && !mapped2[cur as usize] || cur == end as i32 {
                    cur_chain.push(cur as usize);
                    cur = skel2.joints[cur as usize].parent_index;
                    if cur < 0 || cur as usize == start || mapped2[cur as usize] {
                        break;
                    }
                }
                cur_chain.push(start);

                if cur == start as i32 && cur_chain.len() > 2 && cur_chain.len() > chain2.len() {
                    std::mem::swap(&mut chain2, &mut cur_chain);
                    chain2_m = Some(m2);
                }
            }

            if let Some(m2) = chain2_m {
                let mut chain1 = Vec::new();
                let start = self.mappings[m1].joint_idx1;
                let mut cur = self.mappings[m2].joint_idx1 as i32;
                loop {
                    chain1.push(cur as usize);
                    cur = skel1.joints[cur as usize].parent_index;
                    if cur < 0 || cur as usize == start || mapped1[cur as usize] {
                        break;
                    }
                }
                chain1.push(start);

                if cur == start as i32 {
                    chain1.reverse();
                    chain2.reverse();
                    for &j1 in &chain1 {
                        mapped1[j1] = true;
                    }
                    for &j2 in &chain2 {
                        mapped2[j2] = true;
                    }
                    self.chains.push(JointChain {
                        joint_indices1: chain1,
                        joint_indices2: chain2,
                    });
                }
            }
        }

        for (j2, &is_mapped) in mapped2.iter().enumerate() {
            if !is_mapped {
                self.unmapped.push(UnmappedJoint {
                    joint_idx: j2,
                    parent_joint_idx: skel2.joints[j2].parent_index,
                });
            }
        }
    }

    /// Lock translations of selected joints in `skel2` to their neutral parent-local offsets.
    pub fn lock_translations(
        &mut self,
        skel2: &CoreSkeleton,
        locked_flags: &[bool],
        neutral_model2: &[Transform],
    ) {
        self.locked_translations.clear();
        let n = skel2.joint_count().min(locked_flags.len());
        for i in 0..n {
            if locked_flags[i] {
                let parent = skel2.joints[i].parent_index;
                let translation = if parent >= 0 {
                    neutral_model2[parent as usize].inv_apply(neutral_model2[i].p)
                } else {
                    neutral_model2[i].p
                };
                self.locked_translations.push(LockedTranslation {
                    joint_idx: i,
                    parent_joint_idx: parent,
                    translation,
                });
            }
        }
    }

    /// Lock translations of all joints in `skel2` below the first mapped joint
    /// (Jolt's `SkeletonMapper::LockAllTranslations`).
    pub fn lock_all_translations(&mut self, skel2: &CoreSkeleton, neutral_model2: &[Transform]) {
        let Some(first) = self.mappings.first() else {
            return;
        };
        let root_idx = first.joint_idx2;
        let n = skel2.joint_count();
        let mut flags = vec![false; n];
        if root_idx < n {
            flags[root_idx] = true;
            for i in (root_idx + 1)..n {
                let p = skel2.joints[i].parent_index;
                if p >= 0 && (p as usize) < n {
                    flags[i] = flags[p as usize];
                }
            }
            flags[root_idx] = false;
        }
        self.lock_translations(skel2, &flags, neutral_model2);
    }

    /// Map a low-detail ragdoll model-space pose onto the high-detail animation skeleton
    /// (Jolt's `SkeletonMapper::Map`).
    pub fn map(
        &self,
        pose1_model: &[Transform],
        pose2_local: &[Transform],
        out_pose2_model: &mut [Transform],
    ) {
        let _span = tracing::trace_span!("phys_core.skeleton_map").entered();
        for m in &self.mappings {
            out_pose2_model[m.joint_idx2] = mul_transforms(pose1_model[m.joint_idx1], m.joint1_to_2);
        }

        for c in &self.chains {
            let start_idx2 = c.joint_indices2[0];
            let mut chain_end = out_pose2_model[start_idx2];
            for &idx2 in &c.joint_indices2[1..] {
                chain_end = mul_transforms(chain_end, pose2_local[idx2]);
            }
            let actual = chain_end.p - out_pose2_model[start_idx2].p;
            let desired =
                pose1_model[*c.joint_indices1.last().unwrap_or(&0)].p - pose1_model[c.joint_indices1[0]].p;
            let rot = quat_from_to(actual, desired);
            out_pose2_model[start_idx2].q = rot.mul_quat(out_pose2_model[start_idx2].q).normalize();

            for j in 1..(c.joint_indices2.len() - 1) {
                let parent = c.joint_indices2[j - 1];
                let child = c.joint_indices2[j];
                out_pose2_model[child] = mul_transforms(out_pose2_model[parent], pose2_local[child]);
            }
        }

        for u in &self.unmapped {
            if u.parent_joint_idx >= 0 {
                out_pose2_model[u.joint_idx] = mul_transforms(
                    out_pose2_model[u.parent_joint_idx as usize],
                    pose2_local[u.joint_idx],
                );
            } else {
                out_pose2_model[u.joint_idx] = pose2_local[u.joint_idx];
            }
        }

        for l in &self.locked_translations {
            if l.parent_joint_idx >= 0 {
                out_pose2_model[l.joint_idx].p =
                    out_pose2_model[l.parent_joint_idx as usize].apply(l.translation);
            } else {
                out_pose2_model[l.joint_idx].p = l.translation;
            }
        }
    }

    /// Reverse-map a high-detail animation model-space pose onto the low-detail ragdoll skeleton
    /// (Jolt's `SkeletonMapper::MapReverse`).
    pub fn map_reverse(&self, pose2_model: &[Transform], out_pose1_model: &mut [Transform]) {
        let _span = tracing::trace_span!("phys_core.skeleton_map_reverse").entered();
        for m in &self.mappings {
            out_pose1_model[m.joint_idx1] = mul_transforms(pose2_model[m.joint_idx2], m.joint2_to_1);
        }
    }

    /// Find the skeleton-2 joint mapped to `joint1_idx`, if any.
    #[must_use]
    pub fn mapped_joint_idx(&self, joint1_idx: usize) -> Option<usize> {
        self.mappings
            .iter()
            .find(|m| m.joint_idx1 == joint1_idx)
            .map(|m| m.joint_idx2)
    }

    /// Whether `joint2_idx` has its translation locked.
    #[must_use]
    pub fn is_joint_translation_locked(&self, joint2_idx: usize) -> bool {
        self.locked_translations.iter().any(|l| l.joint_idx == joint2_idx)
    }
}
