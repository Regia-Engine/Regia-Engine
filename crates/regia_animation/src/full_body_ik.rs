// SPDX-License-Identifier: MPL-2.0
//! The graph's format-v5 IK nodes (`.animgraph.ron` v5, format batch 3, KI-AN-001, ADR-10433 and
//! ADR-10498): multi-effector [`FullBodyIkNode`] and [`HandGripNode`].
//!
//! Specification: `docs/specs/17-animation.md` § 3. Like the v4 IK nodes (`ik_nodes`), each node
//! resolves its joint names once per rig. The cache lives in the rig's
//! [`crate::eval::EvalReuse`], keyed by node and skeleton address and checked against the node's
//! names and the skeleton's parent links, so an edited node or a reloaded skeleton resolves
//! again. The solves then run on kept buffers: a warm rig allocates nothing per frame.
//!
//! `FullBodyIk` solves several chains together. It snapshots the input rotations, then each pass
//! solves all live effectors at full weight and stops early once every tip is within `tolerance`
//! of its goal. Effectors are ordered canonically by their chain joints and goal bits, so the
//! result does not depend on list order. When no rotating joint is shared, each live chain solves
//! with [`crate::chain_ik::solve_chain`] in topological root order. When two or more live
//! effectors share a rotating joint, `ChainSolver::Fabrik` runs multi-end-effector tree FABRIK
//! with weighted sub-base centroids on the backward pass and weighted tangent-space `so(3)`
//! rotation averaging on the forward pass (plus a multi-effector compromise CCD sweep when limits
//! are present); `ChainSolver::Ccd` runs bottom-up compromise CCD sweeps combining sharing
//! effectors in `so(3)`. An effector's weight moves its goal that fraction of the way from where
//! the inner graph left the tip to the target and weights its share of any shared-joint
//! compromise. The node weight then blends the solved rotations back toward the snapshot. Only
//! the rotations of non-tip chain joints are written.
//!
//! `HandGrip` builds the grip frame as `attach`'s object-space matrix times the node's (`offset`,
//! `rotation`) and calls [`crate::aim_ik::place_hand_into`]: the analytic two-bone reach, then
//! the hand takes the grip's rotation.
//!
//! `anim.ik_report` `clamped` follows that solve. A hand grip is clamped outside the two-bone
//! annulus, the hole inside the folded arm as well as past the straight arm. A full-body goal
//! is clamped when it lies past its chain's length from the root the pass solved, after earlier
//! effectors in that pass have moved the root. The bit is the last pass's unblended pose.
//!
//! Provenance (`docs/provenance.md`): single-chain solves are those of `chain_ik` (FABRIK, CCD)
//! and `aim_ik` (two-bone hand placement). Multi-end-effector sub-base centroid relaxation
//! follows Aristidou and Lasenby, "FABRIK: A fast, iterative solver for the Inverse Kinematics
//! problem", Graphical Models 73(5) (2011), § 5 (multiple end effectors). Weighted tangent-space
//! `so(3)` rotation averaging on shared joints follows Buss and Fillmore (2001) and Alexa (2002).

use regia_core::math::{Mat4, Quat, Vec3, det};

use crate::chain_ik::{
    ChainError, ChainIkScratch, ChainIkSettings, ChainSolver, JointChain, JointLimit, solve_chain,
};
use crate::debug::{IkNodeKind, IkRecord};
use crate::eval::{EvalError, first_warning};
use crate::graph::{
    ChainLimits, FullBodyIkNode, HandGripNode, MAX_CHAIN_IK_ITERATIONS, MAX_FULL_BODY_PASSES,
};
use crate::ik::IkChain;
use crate::ik_nodes::{Stamped, prune, store};
use crate::pose::Pose;
use crate::skeleton::Skeleton;

/// One effector's inputs for this evaluation, resolved by the evaluator from the parameters.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct EffectorGoal {
    /// The resolved target (object space), `None` when it did not resolve this frame.
    pub target: Option<Vec3>,
    /// The resolved pole, when the effector has one and it is finite.
    pub pole: Option<Vec3>,
    /// The effector's weight, `0..=1`.
    pub weight: f32,
}

#[derive(Clone, Copy, Debug)]
struct LiveEffector {
    goal: Vec3,
    pole: Option<Vec3>,
    weight: f32,
}

#[derive(Clone, Debug)]
struct BodySlot {
    node: usize,
    skeleton: usize,
    used: u64,
    /// The `(root, tip)` names each chain was resolved from.
    names: Vec<(String, String)>,
    limits: Option<ChainLimits>,
    /// The joint ids each effector's names resolved to (kept for a failed chain too).
    ends: Vec<(u32, u32)>,
    /// One chain per effector; empty when the names do not form a chain (warned once; that
    /// effector is skipped).
    chains: Vec<JointChain>,
    /// Every non-tip joint of every chain, ascending and without repeats: the joints the node
    /// may rotate.
    touched: Vec<u32>,
    /// Per-skeleton-joint limit resolved from `def.limits`.
    joint_limits: Vec<JointLimit>,
    /// True when at least one touched joint has a non-free limit.
    has_limits: bool,
    /// Per-skeleton-joint CSR slice `(start, end)` into `child_joints` (ascending unique chain
    /// children of each joint across all chains in this node).
    child_ranges: Vec<(usize, usize)>,
    child_joints: Vec<u32>,
}

impl Stamped for BodySlot {
    fn key(&self) -> (usize, usize) {
        (self.node, self.skeleton)
    }
    fn used(&self) -> u64 {
        self.used
    }
}

#[derive(Clone, Debug)]
struct GripSlot {
    node: usize,
    skeleton: usize,
    used: u64,
    hand: [String; 3],
    attach: String,
    chain: IkChain,
    attach_id: u32,
    /// False when `attach` sits on the arm itself (warned once; the node passes the pose).
    valid: bool,
}

impl Stamped for GripSlot {
    fn key(&self) -> (usize, usize) {
        (self.node, self.skeleton)
    }
    fn used(&self) -> u64 {
        self.used
    }
}

/// Reusable per-joint scratch buffers for multi-effector shared-joint compromise solves.
#[derive(Clone, Debug, Default)]
struct SharedScratch {
    active_order: Vec<usize>,
    rot_count: Vec<u16>,
    pull_weight: Vec<f32>,
    fwd_weight: Vec<f32>,
    pos: Vec<Vec3>,
    bone_len: Vec<f32>,
    bwd_pos: Vec<Vec3>,
    bwd_sum: Vec<Vec3>,
    bwd_weight: Vec<f32>,
    has_bwd: Vec<bool>,
    omega_sum: Vec<Vec3>,
    omega_weight: Vec<f32>,
}

impl SharedScratch {
    fn prepare(&mut self, n: usize) {
        self.rot_count.clear();
        self.rot_count.resize(n, 0);
        self.pull_weight.clear();
        self.pull_weight.resize(n, 0.0);
        self.fwd_weight.clear();
        self.fwd_weight.resize(n, 0.0);
        self.pos.resize(n, Vec3::ZERO);
        self.bone_len.resize(n, 0.0);
        self.bwd_pos.resize(n, Vec3::ZERO);
        self.bwd_sum.resize(n, Vec3::ZERO);
        self.bwd_weight.resize(n, 0.0);
        self.has_bwd.resize(n, false);
        self.omega_sum.resize(n, Vec3::ZERO);
        self.omega_weight.resize(n, 0.0);
    }
}

/// Resolved chains of one rig's `FullBodyIk` and `HandGrip` nodes, plus the buffers their solves
/// share (one node solves at a time).
#[derive(Clone, Debug, Default)]
pub(crate) struct FullBodyCache {
    bodies: Vec<BodySlot>,
    grips: Vec<GripSlot>,
    /// The evaluator fills this with one goal per effector before [`FullBodyCache::solve_body`].
    pub goals: Vec<EffectorGoal>,
    /// Effective goal, pole and weight per effector (`None`: the effector sits out this frame).
    live: Vec<Option<LiveEffector>>,
    original: Vec<Quat>,
    chain_scratch: ChainIkScratch,
    shared: SharedScratch,
    fk: Vec<Mat4>,
    /// Chains resolved by name (cache misses), for the slot tests.
    #[cfg(test)]
    resolves: u64,
}

fn joint_named(skeleton: &Skeleton, joint: u32, name: &str) -> bool {
    skeleton
        .joint_names
        .get(joint as usize)
        .is_some_and(|n| n == name)
}

/// True when the parent walk up from `tip` reaches `root` in at least one step (what
/// `JointChain::between` needs). Allocates nothing.
fn forms_chain(skeleton: &Skeleton, root: u32, tip: u32) -> bool {
    let mut len = 1usize;
    let mut current = tip;
    while current != root {
        if len > skeleton.parents.len() {
            return false;
        }
        match skeleton.parents.get(current as usize).copied().flatten() {
            Some(parent) => {
                len += 1;
                current = parent;
            }
            None => return false,
        }
    }
    len >= 2
}

/// True when `joint` is `ancestor` or below it.
fn under(skeleton: &Skeleton, joint: u32, ancestor: u32) -> bool {
    let mut current = joint;
    for _ in 0..=skeleton.parents.len() {
        if current == ancestor {
            return true;
        }
        match skeleton.parents.get(current as usize).copied().flatten() {
            Some(parent) => current = parent,
            None => return false,
        }
    }
    false
}

/// True when `chain` (resolved from `ends`) is still what `JointChain::between` would give: the
/// end ids still carry their names and every parent link is unchanged (a failed chain stays
/// failed only while the names still do not form one).
fn chain_current(skeleton: &Skeleton, chain: &JointChain, ends: (u32, u32), names: (&str, &str)) -> bool {
    if !joint_named(skeleton, ends.0, names.0) || !joint_named(skeleton, ends.1, names.1) {
        return false;
    }
    let joints = &chain.joints;
    if joints.is_empty() {
        return !forms_chain(skeleton, ends.0, ends.1);
    }
    joints.first() == Some(&ends.0)
        && joints.last() == Some(&ends.1)
        && joints
            .windows(2)
            .all(|w| skeleton.parents.get(w[1] as usize).copied().flatten() == Some(w[0]))
}

fn limits_of(skeleton: &Skeleton, joints: &[u32], limits: Option<&ChainLimits>) -> Vec<JointLimit> {
    let Some(limits) = limits else {
        return Vec::new();
    };
    joints
        .iter()
        .map(|&j| {
            skeleton
                .joint_names
                .get(j as usize)
                .map_or(JointLimit::Free, |name| limits.limit_of(name))
        })
        .collect()
}

fn object_point(fk: &[Mat4], joint: u32) -> Vec3 {
    fk.get(joint as usize).map_or(Vec3::ZERO, |m| m.w_axis.truncate())
}

/// Overflow-safe unit direction and Euclidean length of `delta`, handling coordinates up to
/// `f32::MAX` without squaring to infinity.
fn safe_dir_and_dist(delta: Vec3) -> (Vec3, f32) {
    let max_abs = delta.x.abs().max(delta.y.abs()).max(delta.z.abs());
    if !max_abs.is_finite() || max_abs == 0.0 {
        return (Vec3::ZERO, 0.0);
    }
    let scaled = delta / max_abs;
    let scaled_len = scaled.length();
    if scaled_len == 0.0 || !scaled_len.is_finite() {
        return (Vec3::ZERO, 0.0);
    }
    (scaled / scaled_len, scaled_len * max_abs)
}

fn norm_f32_bits(v: f32) -> u32 {
    if v == 0.0 { 0 } else { v.to_bits() }
}

fn norm_vec3_bits(v: Vec3) -> [u32; 3] {
    [norm_f32_bits(v.x), norm_f32_bits(v.y), norm_f32_bits(v.z)]
}

fn rotation_of_mat(m: Mat4) -> Quat {
    det::quat_normalize(m.to_scale_rotation_translation().1)
}

fn quat_from_scaled_axis(omega: Vec3) -> Quat {
    let angle = omega.length();
    if !angle.is_finite() || angle < 1e-8 {
        return Quat::IDENTITY;
    }
    det::quat_from_axis_angle(omega / angle, angle)
}

/// Canonical twist/bone axis for a joint's `JointLimit::Cone` from its active chain children
/// (in ascending child-id order). A single active child matches `chain_ik`'s bone axis;
/// symmetric branches cancel cleanly and fall back to `+Y`.
fn active_bone_axis(skeleton: &Skeleton, children: &[u32], fwd_weight: &[f32]) -> Vec3 {
    let mut sum = Vec3::ZERO;
    let mut count = 0u32;
    for &c in children {
        let ci = c as usize;
        if fwd_weight[ci] > 0.0 {
            let dir = skeleton.bind_pose[ci].translation.normalize_or_zero();
            if dir.length_squared() > 0.5 {
                sum += dir;
                count += 1;
            }
        }
    }
    if count == 0 {
        Vec3::Y
    } else {
        sum.normalize_or(Vec3::Y)
    }
}

/// True when `goal` lies past `chain`'s length from its root on `fk`.
fn goal_past_chain(chain: &JointChain, fk: &[Mat4], goal: Vec3) -> bool {
    let Some(&root) = chain.joints.first() else {
        return false;
    };
    let mut reach = 0.0f32;
    for pair in chain.joints.windows(2) {
        reach += (object_point(fk, pair[1]) - object_point(fk, pair[0])).length();
    }
    safe_dir_and_dist(goal - object_point(fk, root)).1 > reach + 1e-6
}

/// True when any live goal is past its chain on the pose `fk` describes.
fn goals_past_reach(chains: &[JointChain], live: &[Option<LiveEffector>], fk: &[Mat4]) -> bool {
    chains
        .iter()
        .zip(live)
        .any(|(chain, goal)| goal.is_some_and(|eff| goal_past_chain(chain, fk, eff.goal)))
}

/// Worst tip-to-goal distance across all live effectors on `fk` (overflow-safe).
fn worst_residual(chains: &[JointChain], live: &[Option<LiveEffector>], fk: &[Mat4]) -> f32 {
    chains
        .iter()
        .zip(live)
        .filter_map(|(chain, goal)| {
            let eff = (*goal)?;
            let tip = *chain.joints.last()?;
            Some(safe_dir_and_dist(object_point(fk, tip) - eff.goal).1)
        })
        .fold(0.0f32, f32::max)
}

/// One multi-end-effector tree FABRIK iteration with sub-base centroids on the backward pass
/// and weighted `so(3)` branching rotation compromise on the forward pass.
fn fabrik_shared_iteration(
    slot: &BodySlot,
    skeleton: &Skeleton,
    pose: &mut Pose,
    live: &[Option<LiveEffector>],
    fk: &mut [Mat4],
    shared: &mut SharedScratch,
    n: usize,
) {
    for (pos, mat) in shared.pos[..n].iter_mut().zip(&fk[..n]) {
        *pos = mat.w_axis.truncate();
    }
    shared.bwd_sum[..n].fill(Vec3::ZERO);
    shared.bwd_weight[..n].fill(0.0);
    shared.has_bwd[..n].fill(false);
    for c in 0..n {
        if shared.fwd_weight[c] > 0.0 {
            shared.bone_len[c] = match skeleton.parent_of(c) {
                Some(p) => (shared.pos[c] - shared.pos[p]).length(),
                None => 0.0,
            };
        } else {
            shared.bone_len[c] = 0.0;
        }
    }

    // Seed each live effector's tip with its goal clamped to the chain's current reach from
    // its root so distant unreachable targets stay bounded and cannot hijack centroids.
    for &e in &shared.active_order {
        let Some(eff) = live[e] else {
            continue;
        };
        let chain = &slot.chains[e];
        let (Some(&root), Some(&tip)) = (chain.joints.first(), chain.joints.last()) else {
            continue;
        };
        let reach: f32 = chain.joints[1..]
            .iter()
            .map(|&c| shared.bone_len[c as usize])
            .sum();
        if reach < 1e-6 {
            continue;
        }
        let root_pos = shared.pos[root as usize];
        let (dir, dist) = safe_dir_and_dist(eff.goal - root_pos);
        let clamped_goal = if dist > reach {
            root_pos + dir * reach
        } else {
            eff.goal
        };
        let tip_idx = tip as usize;
        shared.bwd_sum[tip_idx] += clamped_goal * eff.weight;
        shared.bwd_weight[tip_idx] += eff.weight;
        shared.has_bwd[tip_idx] = true;
    }

    // Backward reaching (bottom-up topological post-order): form the weighted sub-base
    // centroid at each joint, then pull its parent along edges strictly below an effector root.
    for c in (0..n).rev() {
        if !shared.has_bwd[c] || shared.bwd_weight[c] <= 0.0 {
            continue;
        }
        let centroid = shared.bwd_sum[c] / shared.bwd_weight[c];
        shared.bwd_pos[c] = centroid;
        let pw = shared.pull_weight[c];
        if pw > 0.0
            && let Some(p) = skeleton.parent_of(c)
        {
            let len = shared.bone_len[c];
            let proposed = if len > 1e-6 {
                centroid + (shared.pos[p] - centroid).normalize_or(Vec3::Y) * len
            } else {
                centroid
            };
            shared.bwd_sum[p] += proposed * pw;
            shared.bwd_weight[p] += pw;
            shared.has_bwd[p] = true;
        }
    }

    // Forward reaching (top-down topological pre-order): refresh FK and rotate each active
    // joint toward its children's backward positions, averaging multiple branches in `so(3)`.
    for j in 0..n {
        let parent_mat = match skeleton.parent_of(j) {
            Some(p) => fk[p],
            None => Mat4::IDENTITY,
        };
        fk[j] = parent_mat
            * Mat4::from_scale_rotation_translation(pose.scales[j], pose.rotations[j], pose.translations[j]);
        if shared.rot_count[j] == 0 {
            continue;
        }
        let (c_start, c_end) = slot.child_ranges[j];
        let children = &slot.child_joints[c_start..c_end];
        let pos_j = fk[j].w_axis.truncate();
        let rot_j = rotation_of_mat(fk[j]);
        let mut omega = Vec3::ZERO;
        let mut w_sum = 0.0f32;
        let mut single_arc = Quat::IDENTITY;
        let mut count = 0u32;
        for &c in children {
            let ci = c as usize;
            let wc = shared.fwd_weight[ci];
            if wc <= 0.0 || !shared.has_bwd[ci] {
                continue;
            }
            let cur_child = fk[j].transform_point3(pose.translations[ci]);
            let from = (cur_child - pos_j).normalize_or_zero();
            let to = (shared.bwd_pos[ci] - pos_j).normalize_or_zero();
            if from.length_squared() > 0.5 && to.length_squared() > 0.5 {
                let arc = det::quat_from_rotation_arc(from, to);
                let arc = if arc.w < 0.0 { -arc } else { arc };
                single_arc = arc;
                omega += det::quat_to_scaled_axis(arc) * wc;
                w_sum += wc;
                count += 1;
            }
        }
        if count > 0 && w_sum > 0.0 {
            let delta = if count == 1 {
                single_arc
            } else {
                quat_from_scaled_axis(omega / w_sum)
            };
            let new_global = det::quat_normalize(delta * rot_j);
            let parent_rot = rotation_of_mat(parent_mat);
            let local = det::quat_normalize(parent_rot.inverse() * new_global);
            let limit = slot.joint_limits[j];
            pose.rotations[j] = if limit == JointLimit::Free {
                local
            } else {
                limit.constrain(
                    local,
                    skeleton.bind_pose[j].rotation,
                    active_bone_axis(skeleton, children, &shared.fwd_weight),
                )
            };
            fk[j] = parent_mat
                * Mat4::from_scale_rotation_translation(
                    pose.scales[j],
                    pose.rotations[j],
                    pose.translations[j],
                );
        }
    }
}

/// One bottom-up multi-effector CCD sweep combining every live effector that rotates a joint
/// by weighted `so(3)` delta averaging. Refreshes `fk` on return.
fn ccd_shared_sweep(
    slot: &BodySlot,
    skeleton: &Skeleton,
    pose: &mut Pose,
    live: &[Option<LiveEffector>],
    fk: &mut Vec<Mat4>,
    shared: &SharedScratch,
) {
    for &j_u32 in slot.touched.iter().rev() {
        let j = j_u32 as usize;
        if shared.rot_count[j] == 0 {
            continue;
        }
        let pos_j = fk[j].w_axis.truncate();
        let rot_j = rotation_of_mat(fk[j]);
        let parent_rot = match skeleton.parent_of(j) {
            Some(p) => rotation_of_mat(fk[p]),
            None => Quat::IDENTITY,
        };
        let mut omega = Vec3::ZERO;
        let mut w_sum = 0.0f32;
        let mut single_arc = Quat::IDENTITY;
        let mut count = 0u32;
        for &e in &shared.active_order {
            let Some(eff) = live[e] else {
                continue;
            };
            let joints = &slot.chains[e].joints;
            if joints.len() < 2 {
                continue;
            }
            let Ok(idx) = joints[..joints.len() - 1].binary_search(&j_u32) else {
                continue;
            };
            let mut cur = fk[j];
            for &desc in &joints[idx + 1..] {
                let d = desc as usize;
                cur *= Mat4::from_scale_rotation_translation(
                    pose.scales[d],
                    pose.rotations[d],
                    pose.translations[d],
                );
            }
            let tip_pos = cur.w_axis.truncate();
            let to_tip = (tip_pos - pos_j).normalize_or_zero();
            let (to_target, _) = safe_dir_and_dist(eff.goal - pos_j);
            if to_tip.length_squared() > 0.5 && to_target.length_squared() > 0.5 {
                let arc = det::quat_from_rotation_arc(to_tip, to_target);
                let arc = if arc.w < 0.0 { -arc } else { arc };
                single_arc = arc;
                omega += det::quat_to_scaled_axis(arc) * eff.weight;
                w_sum += eff.weight;
                count += 1;
            }
        }
        if count > 0 && w_sum > 0.0 {
            let delta = if count == 1 {
                single_arc
            } else {
                quat_from_scaled_axis(omega / w_sum)
            };
            let new_global = det::quat_normalize(delta * rot_j);
            let local = det::quat_normalize(parent_rot.inverse() * new_global);
            let limit = slot.joint_limits[j];
            pose.rotations[j] = if limit == JointLimit::Free {
                local
            } else {
                let (c_start, c_end) = slot.child_ranges[j];
                limit.constrain(
                    local,
                    skeleton.bind_pose[j].rotation,
                    active_bone_axis(skeleton, &slot.child_joints[c_start..c_end], &shared.fwd_weight),
                )
            };
        }
    }
    skeleton.globals_into(pose, None, fk);
}

/// Compute the signed turn angle about `root -> tip` that rotates the mean of inner joints
/// `subchain[1..m-1]` into the half-plane of `pole`.
fn pole_turn_axis_angle(subchain: &[u32], fk: &[Mat4], pole: Vec3) -> Option<(Vec3, f32)> {
    let m = subchain.len();
    if m < 3 {
        return None;
    }
    let root = fk[subchain[0] as usize].w_axis.truncate();
    let tip = fk[subchain[m - 1] as usize].w_axis.truncate();
    let axis = (tip - root).normalize_or_zero();
    if axis.length_squared() < 0.5 {
        return None;
    }
    let mut bend = Vec3::ZERO;
    for &j in &subchain[1..m - 1] {
        bend += fk[j as usize].w_axis.truncate();
    }
    bend = bend / (m - 2) as f32 - root;
    let toward = pole - root;
    let from = (bend - axis * bend.dot(axis)).normalize_or_zero();
    let to = (toward - axis * toward.dot(axis)).normalize_or_zero();
    if from.length_squared() < 0.5 || to.length_squared() < 0.5 {
        return None;
    }
    let angle = det::atan2(from.cross(to).dot(axis), from.dot(to));
    Some((axis, angle))
}

/// Apply finite pole vectors at the end of a shared-joint pass. Each effector turns its first
/// unshared sub-chain of length `>= 3` without disturbing shared joints; if none exists, the
/// pole turn is averaged in `so(3)` at the shared root.
fn apply_shared_poles(
    slot: &BodySlot,
    skeleton: &Skeleton,
    pose: &mut Pose,
    live: &[Option<LiveEffector>],
    fk: &mut Vec<Mat4>,
    shared: &mut SharedScratch,
    n: usize,
) {
    let mut any_pole = false;
    for &e in &shared.active_order {
        if live[e].is_some_and(|eff| eff.pole.is_some()) {
            any_pole = true;
            break;
        }
    }
    if !any_pole {
        return;
    }
    shared.omega_sum[..n].fill(Vec3::ZERO);
    shared.omega_weight[..n].fill(0.0);
    let mut dirty = false;
    for &e in &shared.active_order {
        let Some(eff) = live[e] else {
            continue;
        };
        let Some(pole) = eff.pole else {
            continue;
        };
        let joints = &slot.chains[e].joints;
        let m = joints.len();
        if m < 3 {
            continue;
        }
        let private_start = joints.iter().position(|&j| shared.rot_count[j as usize] == 1);
        if let Some(start) = private_start
            && m - start >= 3
        {
            if let Some((axis, angle)) = pole_turn_axis_angle(&joints[start..], fk, pole) {
                let j = joints[start] as usize;
                let rot_j = rotation_of_mat(fk[j]);
                let parent_rot = match skeleton.parent_of(j) {
                    Some(p) => rotation_of_mat(fk[p]),
                    None => Quat::IDENTITY,
                };
                let turn = det::quat_from_axis_angle(axis, angle);
                let new_global = det::quat_normalize(turn * rot_j);
                let local = det::quat_normalize(parent_rot.inverse() * new_global);
                let limit = slot.joint_limits[j];
                pose.rotations[j] = if limit == JointLimit::Free {
                    local
                } else {
                    let (c_start, c_end) = slot.child_ranges[j];
                    limit.constrain(
                        local,
                        skeleton.bind_pose[j].rotation,
                        active_bone_axis(skeleton, &slot.child_joints[c_start..c_end], &shared.fwd_weight),
                    )
                };
                dirty = true;
            }
        } else if let Some((axis, angle)) = pole_turn_axis_angle(joints, fk, pole) {
            let root = joints[0] as usize;
            shared.omega_sum[root] += axis * (angle * eff.weight);
            shared.omega_weight[root] += eff.weight;
        }
    }
    for &j_u32 in &slot.touched {
        let j = j_u32 as usize;
        if shared.omega_weight[j] <= 0.0 {
            continue;
        }
        let rot_j = rotation_of_mat(fk[j]);
        let parent_rot = match skeleton.parent_of(j) {
            Some(p) => rotation_of_mat(fk[p]),
            None => Quat::IDENTITY,
        };
        let turn = quat_from_scaled_axis(shared.omega_sum[j] / shared.omega_weight[j]);
        let new_global = det::quat_normalize(turn * rot_j);
        let local = det::quat_normalize(parent_rot.inverse() * new_global);
        let limit = slot.joint_limits[j];
        pose.rotations[j] = if limit == JointLimit::Free {
            local
        } else {
            let (c_start, c_end) = slot.child_ranges[j];
            limit.constrain(
                local,
                skeleton.bind_pose[j].rotation,
                active_bone_axis(skeleton, &slot.child_joints[c_start..c_end], &shared.fwd_weight),
            )
        };
        dirty = true;
    }
    if dirty {
        skeleton.globals_into(pose, None, fk);
    }
}

impl FullBodyCache {
    /// Drop stale slots past the cache size (called once per evaluation).
    pub(crate) fn begin_evaluation(&mut self, now: u64) {
        prune(&mut self.bodies, now);
        prune(&mut self.grips, now);
    }

    /// Cached body and grip slots (tests: the cache stays bounded).
    #[cfg(test)]
    pub(crate) fn slot_counts(&self) -> (usize, usize) {
        (self.bodies.len(), self.grips.len())
    }

    fn body_slot(&mut self, def: &FullBodyIkNode, skeleton: &Skeleton, now: u64) -> Result<usize, EvalError> {
        let node = std::ptr::from_ref(def) as usize;
        let key = std::ptr::from_ref(skeleton) as usize;
        let found =
            self.bodies.iter().position(|slot| {
                slot.node == node
                    && slot.skeleton == key
                    && slot.joint_limits.len() == skeleton.len()
                    && slot.limits == def.limits
                    && slot.names.len() == def.effectors.len()
                    && slot
                        .names
                        .iter()
                        .zip(&def.effectors)
                        .all(|((root, tip), e)| *root == e.root && *tip == e.tip)
                    && slot.chains.iter().zip(&slot.ends).zip(&slot.names).all(
                        |((chain, ends), (root, tip))| chain_current(skeleton, chain, *ends, (root, tip)),
                    )
            });
        if let Some(index) = found {
            self.bodies[index].used = now;
            return Ok(index);
        }
        #[cfg(test)]
        {
            self.resolves += 1;
        }
        let mut names = Vec::with_capacity(def.effectors.len());
        let mut ends = Vec::with_capacity(def.effectors.len());
        let mut chains = Vec::with_capacity(def.effectors.len());
        let mut touched = Vec::new();
        let mut edges: Vec<(u32, u32)> = Vec::new();
        for effector in &def.effectors {
            let chain = match JointChain::between(skeleton, &effector.root, &effector.tip) {
                Ok(mut chain) => {
                    chain.limits = limits_of(skeleton, &chain.joints, def.limits.as_ref());
                    if let Some((_, rotating)) = chain.joints.split_last() {
                        touched.extend_from_slice(rotating);
                    }
                    for pair in chain.joints.windows(2) {
                        if pair[0] < pair[1] {
                            edges.push((pair[0], pair[1]));
                        }
                    }
                    chain
                }
                Err(ChainError::MissingJoint(name)) => return Err(EvalError::MissingJoint(name)),
                Err(error) => {
                    if first_warning(format!("full body ik {} {}", effector.root, effector.tip)) {
                        tracing::warn!(
                            target: "regia_animation",
                            "animgraph_chain_invalid: full-body IK effector {:?} to {:?}: {error}; the effector is skipped",
                            effector.root,
                            effector.tip
                        );
                    }
                    JointChain::default()
                }
            };
            ends.push((
                skeleton.joint_index(&effector.root).unwrap_or(u32::MAX),
                skeleton.joint_index(&effector.tip).unwrap_or(u32::MAX),
            ));
            names.push((effector.root.clone(), effector.tip.clone()));
            chains.push(chain);
        }
        touched.sort_unstable();
        touched.dedup();
        edges.sort_unstable();
        edges.dedup();
        let sk_len = skeleton.len();
        let mut child_ranges = vec![(0usize, 0usize); sk_len];
        let mut child_joints = Vec::with_capacity(edges.len());
        let mut cursor = 0usize;
        while cursor < edges.len() {
            let parent = edges[cursor].0 as usize;
            let start = child_joints.len();
            while cursor < edges.len() && edges[cursor].0 as usize == parent {
                if (edges[cursor].1 as usize) < sk_len {
                    child_joints.push(edges[cursor].1);
                }
                cursor += 1;
            }
            if parent < sk_len {
                child_ranges[parent] = (start, child_joints.len());
            }
        }
        let joint_limits: Vec<JointLimit> = (0..sk_len)
            .map(|j| match (&def.limits, skeleton.joint_names.get(j)) {
                (Some(limits), Some(name)) => limits.limit_of(name),
                _ => JointLimit::Free,
            })
            .collect();
        let has_limits = touched
            .iter()
            .any(|&j| joint_limits.get(j as usize).copied().unwrap_or_default() != JointLimit::Free);
        Ok(store(
            &mut self.bodies,
            BodySlot {
                node,
                skeleton: key,
                used: now,
                names,
                limits: def.limits.clone(),
                ends,
                chains,
                touched,
                joint_limits,
                has_limits,
                child_ranges,
                child_joints,
            },
            now,
        ))
    }

    /// Solve a `FullBodyIk` node on `pose` with the goals in [`FullBodyCache::goals`] (one per
    /// effector) at node weight `weight` (`0..=1`). Returns the `anim.ik_report` capture, or
    /// `None` when no effector was live (the pose is untouched then).
    pub(crate) fn solve_body(
        &mut self,
        def: &FullBodyIkNode,
        skeleton: &Skeleton,
        pose: &mut Pose,
        weight: f32,
        now: u64,
    ) -> Result<Option<IkRecord>, EvalError> {
        let index = self.body_slot(def, skeleton, now)?;
        let FullBodyCache {
            bodies,
            goals,
            live,
            original,
            chain_scratch,
            shared,
            fk,
            ..
        } = self;
        let slot = &bodies[index];
        let n = skeleton.len().min(pose.len());
        if n == 0 || slot.touched.iter().any(|&j| j as usize >= n) {
            return Ok(None);
        }
        let _span = tracing::trace_span!("anim_full_body_ik", effectors = slot.chains.len()).entered();
        skeleton.globals_into(pose, None, fk);
        live.clear();
        for (chain, goal) in slot.chains.iter().zip(goals.iter()) {
            let (Some(&_root), Some(&tip)) = (chain.joints.first(), chain.joints.last()) else {
                live.push(None);
                continue;
            };
            let valid_topo = chain.joints.len() >= 2
                && chain.joints.iter().all(|&j| (j as usize) < n)
                && chain
                    .joints
                    .windows(2)
                    .all(|w| skeleton.parent_of(w[1] as usize) == Some(w[0] as usize));
            if !valid_topo {
                live.push(None);
                continue;
            }
            let w = crate::num::unit_weight(goal.weight);
            let Some(target) = goal.target.filter(|t| t.is_finite() && w > 0.0) else {
                live.push(None);
                continue;
            };
            let start = object_point(fk, tip);
            let effective = if w >= 1.0 {
                target
            } else {
                start + (target - start) * w
            };
            if !effective.is_finite() {
                live.push(None);
                continue;
            }
            live.push(Some(LiveEffector {
                goal: effective,
                pole: goal.pole.filter(|p| p.is_finite()),
                weight: w,
            }));
        }
        // Effectors past the goal list (a list shorter than the node's) sit out.
        live.resize(slot.chains.len(), None);
        if live.iter().all(Option::is_none) {
            return Ok(None);
        }
        original.clear();
        original.extend_from_slice(&pose.rotations[..n]);

        // Canonicalize active effector order so every solve is invariant under effector
        // permutation, and classify whether any rotating joint is shared by >= 2 live effectors.
        shared.active_order.clear();
        for (i, entry) in live.iter().enumerate() {
            if entry.is_some() {
                shared.active_order.push(i);
            }
        }
        shared.active_order.sort_unstable_by(|&a, &b| {
            let ca = &slot.chains[a].joints;
            let cb = &slot.chains[b].joints;
            ca.cmp(cb).then_with(|| match (live[a], live[b]) {
                (Some(la), Some(lb)) => norm_vec3_bits(la.goal)
                    .cmp(&norm_vec3_bits(lb.goal))
                    .then_with(|| norm_f32_bits(la.weight).cmp(&norm_f32_bits(lb.weight)))
                    .then_with(|| la.pole.map(norm_vec3_bits).cmp(&lb.pole.map(norm_vec3_bits))),
                _ => std::cmp::Ordering::Equal,
            })
        });
        shared.prepare(n);
        let mut has_shared_joint = false;
        for &e in &shared.active_order {
            let Some(eff) = live[e] else {
                continue;
            };
            let joints = &slot.chains[e].joints;
            for &j in &joints[..joints.len() - 1] {
                let ji = j as usize;
                shared.rot_count[ji] = shared.rot_count[ji].saturating_add(1);
                if shared.rot_count[ji] >= 2 {
                    has_shared_joint = true;
                }
            }
            for (k, &c) in joints.iter().enumerate().skip(1) {
                let ci = c as usize;
                shared.fwd_weight[ci] += eff.weight;
                if k >= 2 {
                    shared.pull_weight[ci] += eff.weight;
                }
            }
        }

        let max_iters = def.iterations.min(MAX_CHAIN_IK_ITERATIONS);
        let settings = ChainIkSettings {
            iterations: max_iters,
            tolerance: def.tolerance,
            weight: 1.0,
        };
        // A zero-scaled rotating joint (or ancestor) cannot decompose to a finite rotation:
        // leave the pose untouched and report infinite residual.
        let singular_joint = slot.touched.iter().any(|&j| {
            let ji = j as usize;
            if shared.rot_count[ji] == 0 {
                return false;
            }
            let self_bad = !fk[ji].to_scale_rotation_translation().1.is_finite();
            let parent_bad = skeleton
                .parent_of(ji)
                .is_some_and(|p| !fk[p].to_scale_rotation_translation().1.is_finite());
            self_bad || parent_bad
        });
        if singular_joint {
            return Ok(Some(IkRecord {
                node: std::ptr::from_ref(def) as usize,
                kind: IkNodeKind::FullBodyIk,
                residual: f32::INFINITY,
                iterations: 0,
                clamped: goals_past_reach(&slot.chains, live, fk),
                weight,
            }));
        }
        let mut passes = 0u32;
        let mut worst = f32::INFINITY;
        // Measured after each pass, from the pose the pass wrote. An earlier effector can
        // translate a later chain's root (`base_of` rebuilds it), so the input pose's reach
        // is not the reach the solver used (ADR-10498 (4)).
        let mut clamped = false;
        for _ in 0..def.passes.clamp(1, MAX_FULL_BODY_PASSES) {
            if !has_shared_joint {
                for &e in &shared.active_order {
                    if let Some(eff) = live[e] {
                        solve_chain(
                            skeleton,
                            pose,
                            &slot.chains[e],
                            eff.goal,
                            eff.pole,
                            def.solver,
                            settings,
                            chain_scratch,
                        );
                    }
                }
                skeleton.globals_into(pose, None, fk);
            } else {
                match def.solver {
                    ChainSolver::Fabrik => {
                        for _ in 0..max_iters {
                            if worst_residual(&slot.chains, live, fk) <= def.tolerance {
                                break;
                            }
                            fabrik_shared_iteration(slot, skeleton, pose, live, fk, shared, n);
                            if slot.has_limits {
                                ccd_shared_sweep(slot, skeleton, pose, live, fk, shared);
                            }
                        }
                    }
                    ChainSolver::Ccd => {
                        for _ in 0..max_iters {
                            if worst_residual(&slot.chains, live, fk) <= def.tolerance {
                                break;
                            }
                            ccd_shared_sweep(slot, skeleton, pose, live, fk, shared);
                        }
                    }
                }
                apply_shared_poles(slot, skeleton, pose, live, fk, shared, n);
            }
            passes += 1;
            worst = worst_residual(&slot.chains, live, fk);
            clamped = goals_past_reach(&slot.chains, live, fk);
            if worst <= def.tolerance {
                break;
            }
        }
        // A zero-scaled joint decomposes to a NaN rotation: undo it all.
        if slot
            .touched
            .iter()
            .any(|&j| !pose.rotations[j as usize].is_finite())
        {
            for &j in &slot.touched {
                pose.rotations[j as usize] = original[j as usize];
            }
            worst = f32::INFINITY;
            skeleton.globals_into(pose, None, fk);
            clamped = goals_past_reach(&slot.chains, live, fk);
        } else if weight < 1.0 {
            for &j in &slot.touched {
                let j = j as usize;
                // The deterministic kernel: the blended bits match on every platform.
                pose.rotations[j] = det::quat_slerp(original[j], pose.rotations[j], weight).normalize();
            }
        }
        Ok(Some(IkRecord {
            node: std::ptr::from_ref(def) as usize,
            kind: IkNodeKind::FullBodyIk,
            residual: worst,
            iterations: passes,
            clamped,
            weight,
        }))
    }

    fn grip_slot(&mut self, def: &HandGripNode, skeleton: &Skeleton, now: u64) -> Result<usize, EvalError> {
        let node = std::ptr::from_ref(def) as usize;
        let key = std::ptr::from_ref(skeleton) as usize;
        let found = self.grips.iter().position(|slot| {
            slot.node == node
                && slot.skeleton == key
                && slot.hand == def.hand
                && slot.attach == def.attach
                && joint_named(skeleton, slot.chain.root, &def.hand[0])
                && joint_named(skeleton, slot.chain.mid, &def.hand[1])
                && joint_named(skeleton, slot.chain.tip, &def.hand[2])
                && joint_named(skeleton, slot.attach_id, &def.attach)
                && slot.valid != under(skeleton, slot.attach_id, slot.chain.root)
        });
        if let Some(index) = found {
            self.grips[index].used = now;
            return Ok(index);
        }
        #[cfg(test)]
        {
            self.resolves += 1;
        }
        let id = |name: &String| {
            skeleton
                .joint_index(name)
                .ok_or_else(|| EvalError::MissingJoint(name.clone()))
        };
        let chain = IkChain {
            root: id(&def.hand[0])?,
            mid: id(&def.hand[1])?,
            tip: id(&def.hand[2])?,
        };
        let attach_id = id(&def.attach)?;
        let valid = !under(skeleton, attach_id, chain.root);
        if !valid && first_warning(format!("hand grip {} {}", def.hand[0], def.attach)) {
            tracing::warn!(
                target: "regia_animation",
                "animgraph_grip_on_own_arm: hand grip attach {:?} hangs from {:?}, the arm that reaches for it; the node leaves the pose unchanged",
                def.attach,
                def.hand[0]
            );
        }
        Ok(store(
            &mut self.grips,
            GripSlot {
                node,
                skeleton: key,
                used: now,
                hand: def.hand.clone(),
                attach: def.attach.clone(),
                chain,
                attach_id,
                valid,
            },
            now,
        ))
    }

    /// Solve a `HandGrip` node on `pose` (`pole` already resolved, `weight` in `0..=1`).
    /// Returns the `anim.ik_report` capture, or `None` when the node passed the pose (an attach
    /// joint on the arm itself, a non-finite grip frame).
    pub(crate) fn solve_grip(
        &mut self,
        def: &HandGripNode,
        skeleton: &Skeleton,
        pose: &mut Pose,
        pole: Option<Vec3>,
        weight: f32,
        now: u64,
    ) -> Result<Option<IkRecord>, EvalError> {
        let index = self.grip_slot(def, skeleton, now)?;
        let slot = &self.grips[index];
        let n = skeleton.len().min(pose.len());
        let chain = slot.chain;
        if !slot.valid
            || [chain.root, chain.mid, chain.tip, slot.attach_id]
                .iter()
                .any(|&j| j as usize >= n)
        {
            return Ok(None);
        }
        let _span = tracing::trace_span!("anim_hand_grip").entered();
        let fk = &mut self.fk;
        skeleton.globals_into(pose, None, fk);
        let grip = fk[slot.attach_id as usize]
            * Mat4::from_rotation_translation(def.rotation.normalize(), def.offset);
        if !grip.is_finite() {
            return Ok(None);
        }
        let root = object_point(fk, chain.root);
        let upper = (object_point(fk, chain.mid) - root).length();
        let lower = (object_point(fk, chain.tip) - object_point(fk, chain.mid)).length();
        let dist = (grip.w_axis.truncate() - root).length();
        // `place_hand_into` only reaches the annulus between the folded and straight arm.
        // The outer sum alone leaves a grip inside the fold unclamped (ADR-10498 (4)).
        let clamped = crate::ik::two_bone_out_of_reach(upper, lower, dist);
        let residual = crate::aim_ik::place_hand_into(skeleton, pose, &chain, grip, pole, weight, fk);
        Ok(Some(IkRecord {
            node: std::ptr::from_ref(def) as usize,
            kind: IkNodeKind::HandGrip,
            residual,
            iterations: 1,
            clamped,
            weight,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{AnimNode, ClipNode, FullBodyEffector, IkTarget};
    use crate::pose::translated;

    fn arm_rig() -> Skeleton {
        let names = ["pelvis", "spine", "shoulder", "elbow", "hand", "prop"];
        let parents = vec![None, Some(0), Some(1), Some(2), Some(3), Some(1)];
        let binds = vec![
            translated(Vec3::new(0.0, 1.0, 0.0)),
            translated(Vec3::new(0.0, 0.3, 0.0)),
            translated(Vec3::new(-0.2, 0.0, 0.0)),
            translated(Vec3::new(-0.3, 0.0, 0.0)),
            translated(Vec3::new(-0.3, 0.0, 0.0)),
            translated(Vec3::new(0.0, 0.0, -0.4)),
        ];
        Skeleton::from_local_bind(names.iter().map(|s| s.to_string()).collect(), parents, binds).expect("rig")
    }

    fn body(root: &str, tip: &str) -> FullBodyIkNode {
        FullBodyIkNode {
            inner: Box::new(AnimNode::Clip(ClipNode {
                clip: "idle".into(),
                looping: true,
                speed: 1.0,
                sync_group: None,
            })),
            effectors: vec![FullBodyEffector {
                root: root.into(),
                tip: tip.into(),
                target: IkTarget::Param("T".into()),
                pole: None,
                weight_param: None,
            }],
            solver: crate::chain_ik::ChainSolver::Fabrik,
            passes: 4,
            iterations: 64,
            tolerance: 1e-4,
            limits: None,
            weight_param: None,
        }
    }

    fn bind_pose(skeleton: &Skeleton) -> Pose {
        let mut pose = Pose::from_identity(skeleton.len());
        for (j, bind) in skeleton.bind_pose.iter().enumerate() {
            pose.translations[j] = bind.translation;
            pose.rotations[j] = bind.rotation;
            pose.scales[j] = bind.scale;
        }
        pose
    }

    #[test]
    fn a_warm_node_resolves_once_and_an_invalid_chain_is_skipped() {
        let skeleton = arm_rig();
        let def = body("shoulder", "hand");
        let mut cache = FullBodyCache::default();
        let goal = EffectorGoal {
            target: Some(Vec3::new(-0.3, 1.1, -0.3)),
            pole: None,
            weight: 1.0,
        };
        for now in 1..=5 {
            cache.begin_evaluation(now);
            cache.goals.clear();
            cache.goals.push(goal);
            let mut pose = bind_pose(&skeleton);
            let record = cache
                .solve_body(&def, &skeleton, &mut pose, 1.0, now)
                .expect("solves")
                .expect("live effector");
            assert!(record.residual < 1e-3, "{record:?}");
        }
        assert_eq!(cache.resolves, 1);
        assert_eq!(cache.slot_counts(), (1, 0));

        // `prop` does not hang below `hand`: the effector sits out and the pose is untouched.
        let bad = body("hand", "prop");
        cache.goals.clear();
        cache.goals.push(goal);
        let mut pose = bind_pose(&skeleton);
        let before = pose.clone();
        assert!(
            cache
                .solve_body(&bad, &skeleton, &mut pose, 1.0, 6)
                .expect("ok")
                .is_none()
        );
        assert_eq!(pose.rotations, before.rotations);
        // A missing joint is an evaluation error, like the other IK nodes.
        let missing = body("shoulder", "nope");
        assert!(matches!(
            cache.solve_body(&missing, &skeleton, &mut pose, 1.0, 7),
            Err(EvalError::MissingJoint(name)) if name == "nope"
        ));
    }

    #[test]
    fn a_grip_on_its_own_arm_passes_the_pose() {
        let skeleton = arm_rig();
        let def = HandGripNode {
            inner: Box::new(AnimNode::Clip(ClipNode {
                clip: "idle".into(),
                looping: true,
                speed: 1.0,
                sync_group: None,
            })),
            hand: ["spine".into(), "shoulder".into(), "elbow".into()],
            attach: "hand".into(),
            offset: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            pole: None,
            weight_param: None,
        };
        let mut cache = FullBodyCache::default();
        let mut pose = bind_pose(&skeleton);
        let before = pose.clone();
        assert!(
            cache
                .solve_grip(&def, &skeleton, &mut pose, None, 1.0, 1)
                .expect("ok")
                .is_none()
        );
        assert_eq!(pose.rotations, before.rotations);
        // The prop hangs from the spine, not from the arm: that grip solves.
        let ok = HandGripNode {
            hand: ["shoulder".into(), "elbow".into(), "hand".into()],
            attach: "prop".into(),
            offset: Vec3::new(-0.2, 0.0, 0.0),
            ..def
        };
        let record = cache
            .solve_grip(&ok, &skeleton, &mut pose, None, 1.0, 2)
            .expect("ok")
            .expect("solved");
        assert!(record.residual < 1e-4, "{record:?}");
        assert!(!record.clamped);
        let hand = skeleton.globals(&pose, None)[4].w_axis.truncate();
        assert!((hand - Vec3::new(-0.2, 1.3, -0.4)).length() < 1e-4, "{hand}");
    }

    /// A 0.40 m / 0.10 m arm cannot put the hand 5 cm from the shoulder. The solve parks the
    /// hand on the inner edge of the annulus and the row is clamped (ADR-10498 (4)).
    #[test]
    fn grip_inside_the_folded_reach_is_clamped() {
        let names = ["pelvis", "shoulder", "elbow", "hand", "prop"];
        let parents = vec![None, Some(0), Some(1), Some(2), Some(0)];
        let binds = vec![
            translated(Vec3::ZERO),
            translated(Vec3::new(0.0, 1.0, 0.0)),
            translated(Vec3::new(0.40, 0.0, 0.0)),
            translated(Vec3::new(0.10, 0.0, 0.0)),
            translated(Vec3::new(0.0, 0.0, 1.0)),
        ];
        let skeleton =
            Skeleton::from_local_bind(names.iter().map(|s| (*s).to_string()).collect(), parents, binds)
                .expect("rig");
        let def = HandGripNode {
            inner: Box::new(AnimNode::Clip(ClipNode {
                clip: "idle".into(),
                looping: true,
                speed: 1.0,
                sync_group: None,
            })),
            hand: ["shoulder".into(), "elbow".into(), "hand".into()],
            attach: "prop".into(),
            offset: Vec3::new(0.0, 1.0, -0.95),
            rotation: Quat::IDENTITY,
            pole: None,
            weight_param: None,
        };
        let mut cache = FullBodyCache::default();
        let mut pose = bind_pose(&skeleton);
        let record = cache
            .solve_grip(&def, &skeleton, &mut pose, None, 1.0, 1)
            .expect("ok")
            .expect("solved");
        assert!(record.residual > 0.1, "{record:?}");
        assert!(record.clamped, "{record:?}");
    }

    /// The spine effector plants the shoulder one bone-length away, which swings the arm's
    /// root. The hand goal was inside the arm on the input pose and is past it afterwards.
    #[test]
    fn body_clamped_when_an_earlier_effector_moves_the_root() {
        let names = ["spine", "shoulder", "elbow", "hand"];
        let parents = vec![None, Some(0), Some(1), Some(2)];
        let binds = vec![
            translated(Vec3::ZERO),
            translated(Vec3::new(0.0, 1.0, 0.0)),
            translated(Vec3::new(0.0, 0.0, -0.25)),
            translated(Vec3::new(0.0, 0.0, -0.25)),
        ];
        let skeleton =
            Skeleton::from_local_bind(names.iter().map(|s| (*s).to_string()).collect(), parents, binds)
                .expect("rig");
        let mut def = body("spine", "shoulder");
        def.effectors.push(FullBodyEffector {
            root: "shoulder".into(),
            tip: "hand".into(),
            target: IkTarget::Param("Hand".into()),
            pole: None,
            weight_param: None,
        });
        let shoulder_target = Vec3::new(0.0, 0.0, 1.0);
        let hand_target = Vec3::new(0.0, 1.2, 0.0);
        let mut cache = FullBodyCache::default();
        cache.goals.push(EffectorGoal {
            target: Some(shoulder_target),
            pole: None,
            weight: 1.0,
        });
        cache.goals.push(EffectorGoal {
            target: Some(hand_target),
            pole: None,
            weight: 1.0,
        });
        let mut pose = bind_pose(&skeleton);
        let record = cache
            .solve_body(&def, &skeleton, &mut pose, 1.0, 1)
            .expect("ok")
            .expect("live");
        let shoulder = skeleton.globals(&pose, None)[1].w_axis.truncate();
        assert!((shoulder - shoulder_target).length() < 1e-3, "{shoulder:?}");
        assert!(record.residual > 0.5, "{record:?}");
        assert!(record.clamped, "{record:?}");
    }

    fn upper_body_rig() -> Skeleton {
        let names = [
            "pelvis",
            "spine",
            "r_shoulder",
            "r_elbow",
            "r_hand",
            "l_shoulder",
            "l_elbow",
            "l_hand",
            "head",
        ];
        let parents = vec![
            None,
            Some(0),
            Some(1),
            Some(2),
            Some(3),
            Some(1),
            Some(5),
            Some(6),
            Some(1),
        ];
        let binds = vec![
            translated(Vec3::new(0.0, 1.0, 0.0)),
            translated(Vec3::new(0.0, 0.3, 0.0)),
            translated(Vec3::new(-0.2, 0.0, 0.0)),
            translated(Vec3::new(-0.3, 0.0, 0.0)),
            translated(Vec3::new(-0.3, 0.0, 0.0)),
            translated(Vec3::new(0.2, 0.0, 0.0)),
            translated(Vec3::new(0.3, 0.0, 0.0)),
            translated(Vec3::new(0.3, 0.0, 0.0)),
            translated(Vec3::new(0.0, 0.25, 0.0)),
        ];
        Skeleton::from_local_bind(names.iter().map(|s| s.to_string()).collect(), parents, binds).expect("rig")
    }

    fn multi_body(
        pairs: &[(&str, &str)],
        solver: crate::chain_ik::ChainSolver,
        passes: u32,
        limits: Option<ChainLimits>,
    ) -> FullBodyIkNode {
        FullBodyIkNode {
            inner: Box::new(AnimNode::Clip(ClipNode {
                clip: "idle".into(),
                looping: true,
                speed: 1.0,
                sync_group: None,
            })),
            effectors: pairs
                .iter()
                .enumerate()
                .map(|(i, &(root, tip))| FullBodyEffector {
                    root: root.into(),
                    tip: tip.into(),
                    target: IkTarget::Param(format!("T{i}")),
                    pole: None,
                    weight_param: None,
                })
                .collect(),
            solver,
            passes,
            iterations: 32,
            tolerance: 1e-4,
            limits,
            weight_param: None,
        }
    }

    fn solve_goals(skeleton: &Skeleton, def: &FullBodyIkNode, goals: &[EffectorGoal]) -> (Pose, IkRecord) {
        let mut cache = FullBodyCache::default();
        cache.goals.extend_from_slice(goals);
        let mut pose = bind_pose(skeleton);
        let record = cache
            .solve_body(def, skeleton, &mut pose, 1.0, 1)
            .expect("solve")
            .expect("live");
        (pose, record)
    }

    /// Two arms sharing the spine reach for the same point straight in front of the chest:
    /// each arm can reach it alone by turning the spine, so the goals conflict on `spine`.
    /// Both FABRIK and CCD must settle on a symmetric compromise rather than letting the
    /// last-listed effector win, and swapping effector order must produce the same pose.
    #[test]
    fn kib_fullbody_ik_compromise_shared_root_symmetry_and_swapped_order() {
        let skeleton = upper_body_rig();
        let target = Vec3::new(0.0, 1.3, -0.75);
        for solver in [
            crate::chain_ik::ChainSolver::Fabrik,
            crate::chain_ik::ChainSolver::Ccd,
        ] {
            let ab = multi_body(&[("spine", "r_hand"), ("spine", "l_hand")], solver, 6, None);
            let ba = multi_body(&[("spine", "l_hand"), ("spine", "r_hand")], solver, 6, None);
            let goals = [
                EffectorGoal {
                    target: Some(target),
                    pole: None,
                    weight: 1.0,
                },
                EffectorGoal {
                    target: Some(target),
                    pole: None,
                    weight: 1.0,
                },
            ];
            let (pose_ab, rec_ab) = solve_goals(&skeleton, &ab, &goals);
            let (pose_ba, rec_ba) = solve_goals(&skeleton, &ba, &goals);

            assert!(rec_ab.residual.is_finite());
            assert!(pose_ab.rotations.iter().all(|q| q.is_finite()));

            // Swapped order produces the exact same pose and residual.
            assert_eq!(
                pose_ab.rotations, pose_ba.rotations,
                "{solver:?}: swapped effector order changed the solved pose"
            );
            assert!(
                (rec_ab.residual - rec_ba.residual).abs() < 1e-6,
                "{solver:?}: swapped residual {} vs {}",
                rec_ab.residual,
                rec_ba.residual
            );

            // Both hands share the miss symmetrically; spine stays centered (no yaw bias).
            let g = skeleton.globals(&pose_ab, None);
            let r_err = (object_point(&g, 4) - target).length();
            let l_err = (object_point(&g, 7) - target).length();
            assert!(
                (r_err - l_err).abs() < 1e-3,
                "{solver:?}: asymmetric errors r={r_err}, l={l_err}"
            );
            let r_shoulder = object_point(&g, 2);
            let l_shoulder = object_point(&g, 5);
            assert!(
                (r_shoulder.z - l_shoulder.z).abs() < 1e-3,
                "{solver:?}: spine biased toward one effector: r_sh={r_shoulder:?}, l_sh={l_shoulder:?}"
            );
        }
    }

    /// Two arms sharing the trunk (`pelvis -> spine`) pull symmetrically forward and outward:
    /// the sub-base centroid at `spine` must lean forward (`-Z`) to assist both effectors while
    /// staying centered in `X`, and swapping effector order must produce the same pose.
    #[test]
    fn kib_fullbody_ik_compromise_shared_trunk_centroid_and_swapped_order() {
        let skeleton = upper_body_rig();
        let target_r = Vec3::new(-1.0, 1.15, -0.6);
        let target_l = Vec3::new(1.0, 1.15, -0.6);
        for solver in [
            crate::chain_ik::ChainSolver::Fabrik,
            crate::chain_ik::ChainSolver::Ccd,
        ] {
            let ab = multi_body(&[("pelvis", "r_hand"), ("pelvis", "l_hand")], solver, 8, None);
            let ba = multi_body(&[("pelvis", "l_hand"), ("pelvis", "r_hand")], solver, 8, None);
            let goals_ab = [
                EffectorGoal {
                    target: Some(target_r),
                    pole: None,
                    weight: 1.0,
                },
                EffectorGoal {
                    target: Some(target_l),
                    pole: None,
                    weight: 1.0,
                },
            ];
            let goals_ba = [goals_ab[1], goals_ab[0]];

            let (pose_ab, rec_ab) = solve_goals(&skeleton, &ab, &goals_ab);
            let (pose_ba, rec_ba) = solve_goals(&skeleton, &ba, &goals_ba);

            assert_eq!(
                pose_ab.rotations, pose_ba.rotations,
                "{solver:?}: swapped trunk-sharing effectors changed the pose"
            );
            assert!((rec_ab.residual - rec_ba.residual).abs() < 1e-6);

            let g = skeleton.globals(&pose_ab, None);
            let spine = object_point(&g, 1);
            // Sub-base centroid leans forward (-Z) to help both arms, centered in X.
            assert!(
                spine.x.abs() < 1e-3,
                "{solver:?}: spine should stay centered in X, got {spine:?}"
            );
            assert!(
                spine.z < -0.05,
                "{solver:?}: spine centroid should pitch forward (-Z) to help both arms, got {spine:?}"
            );
            let r_err = (object_point(&g, 4) - target_r).length();
            let l_err = (object_point(&g, 7) - target_l).length();
            assert!(
                (r_err - l_err).abs() < 1e-3,
                "{solver:?}: symmetric trunk goals gave unequal errors r={r_err}, l={l_err}"
            );
        }
    }

    /// Three effectors sharing `pelvis -> spine` (both arms + head) must be invariant under
    /// permutation and stay finite and deterministic.
    #[test]
    fn kib_fullbody_ik_compromise_three_effectors_permutation_invariant() {
        let skeleton = upper_body_rig();
        let gr = EffectorGoal {
            target: Some(Vec3::new(-0.95, 1.2, -0.5)),
            pole: Some(Vec3::new(-0.5, 1.0, 0.5)),
            weight: 1.0,
        };
        let gl = EffectorGoal {
            target: Some(Vec3::new(0.85, 1.4, -0.4)),
            pole: Some(Vec3::new(0.5, 1.0, 0.5)),
            weight: 0.75,
        };
        let gh = EffectorGoal {
            target: Some(Vec3::new(0.1, 1.65, -0.3)),
            pole: None,
            weight: 0.5,
        };
        for solver in [
            crate::chain_ik::ChainSolver::Fabrik,
            crate::chain_ik::ChainSolver::Ccd,
        ] {
            let def_abc = multi_body(
                &[("pelvis", "r_hand"), ("pelvis", "l_hand"), ("pelvis", "head")],
                solver,
                8,
                None,
            );
            let def_cba = multi_body(
                &[("pelvis", "head"), ("pelvis", "l_hand"), ("pelvis", "r_hand")],
                solver,
                8,
                None,
            );
            let (pose_abc, rec_abc) = solve_goals(&skeleton, &def_abc, &[gr, gl, gh]);
            let (pose_cba, rec_cba) = solve_goals(&skeleton, &def_cba, &[gh, gl, gr]);
            assert_eq!(
                pose_abc.rotations, pose_cba.rotations,
                "{solver:?}: 3-effector permutation drifted"
            );
            assert_eq!(rec_abc.residual.to_bits(), rec_cba.residual.to_bits());
            assert_eq!(rec_abc.clamped, rec_cba.clamped);
            assert!(pose_abc.rotations.iter().all(|q| q.is_finite()));
        }
    }

    /// Unequal effector weights bias the shared-joint compromise toward the heavier effector
    /// while remaining invariant when the list order is swapped.
    #[test]
    fn kib_fullbody_ik_compromise_weighted_conflict_and_swapped_order() {
        let skeleton = upper_body_rig();
        let target_r = Vec3::new(-1.1, 1.0, 0.0);
        let target_l = Vec3::new(1.1, 1.0, 0.0);
        let ab = multi_body(
            &[("pelvis", "r_hand"), ("pelvis", "l_hand")],
            crate::chain_ik::ChainSolver::Fabrik,
            8,
            None,
        );
        let ba = multi_body(
            &[("pelvis", "l_hand"), ("pelvis", "r_hand")],
            crate::chain_ik::ChainSolver::Fabrik,
            8,
            None,
        );
        let gr = EffectorGoal {
            target: Some(target_r),
            pole: None,
            weight: 1.0,
        };
        let gl = EffectorGoal {
            target: Some(target_l),
            pole: None,
            weight: 0.25,
        };
        let (pose_ab, _) = solve_goals(&skeleton, &ab, &[gr, gl]);
        let (pose_ba, _) = solve_goals(&skeleton, &ba, &[gl, gr]);
        assert_eq!(pose_ab.rotations, pose_ba.rotations);
        let spine = object_point(&skeleton.globals(&pose_ab, None), 1);
        // Heavier right effector pulls spine toward -X.
        assert!(
            spine.x < -0.02,
            "heavier right effector should pull spine toward -X, got {spine:?}"
        );
    }

    /// Unreachable and extreme finite targets (100 m / 1e20 m) on one effector must not
    /// overflow, produce NaN, or let raw distance overwhelm an equal-weight conflicting target.
    #[test]
    fn kib_fullbody_ik_compromise_unreachable_extreme_targets_stay_bounded_and_finite() {
        let skeleton = upper_body_rig();
        for far in [100.0f32, 1.0e20f32] {
            let def = multi_body(
                &[("pelvis", "r_hand"), ("pelvis", "l_hand")],
                crate::chain_ik::ChainSolver::Fabrik,
                8,
                None,
            );
            let def_rev = multi_body(
                &[("pelvis", "l_hand"), ("pelvis", "r_hand")],
                crate::chain_ik::ChainSolver::Fabrik,
                8,
                None,
            );
            // Both targets are unreachable along opposite directions (-X and +X); one is far
            // more distant in meters, yet both demand full extension along opposite axes.
            let gr = EffectorGoal {
                target: Some(Vec3::new(-far, 1.0, 0.0)),
                pole: None,
                weight: 1.0,
            };
            let gl = EffectorGoal {
                target: Some(Vec3::new(2.0, 1.0, 0.0)),
                pole: None,
                weight: 1.0,
            };
            let (pose_ab, rec_ab) = solve_goals(&skeleton, &def, &[gr, gl]);
            let (pose_ba, rec_ba) = solve_goals(&skeleton, &def_rev, &[gl, gr]);

            assert!(pose_ab.rotations.iter().all(|q| q.is_finite()));
            assert!(rec_ab.residual.is_finite());
            assert!(rec_ab.clamped, "unreachable targets must report clamped");
            assert_eq!(pose_ab.rotations, pose_ba.rotations);
            assert_eq!(rec_ab.clamped, rec_ba.clamped);

            let spine = object_point(&skeleton.globals(&pose_ab, None), 1);
            // Clamped backward targets prevent the 100 m / 1e20 m target from pulling pelvis
            // 90 degrees sideways into -X.
            assert!(
                spine.x.abs() < 0.08,
                "far={far}: distant unreachable target hijacked spine to {spine:?}"
            );
        }
    }

    /// Constrained (cone-limited) multi-effector solve and rollback on a zero-scaled joint
    /// stay finite, obey limits, and preserve order-independence.
    #[test]
    fn kib_fullbody_ik_compromise_limits_and_zero_scale_rollback() {
        let skeleton = upper_body_rig();
        let limit = JointLimit::Cone {
            max_swing: 0.2,
            min_twist: -0.1,
            max_twist: 0.1,
        };
        let limits = Some(ChainLimits::Uniform(limit));
        let ab = multi_body(
            &[("pelvis", "r_hand"), ("pelvis", "l_hand")],
            crate::chain_ik::ChainSolver::Fabrik,
            6,
            limits.clone(),
        );
        let ba = multi_body(
            &[("pelvis", "l_hand"), ("pelvis", "r_hand")],
            crate::chain_ik::ChainSolver::Fabrik,
            6,
            limits,
        );
        let target = Vec3::new(0.0, 1.3, -1.2);
        let goals = [
            EffectorGoal {
                target: Some(target),
                pole: None,
                weight: 1.0,
            },
            EffectorGoal {
                target: Some(target),
                pole: None,
                weight: 1.0,
            },
        ];
        let (pose_ab, rec_ab) = solve_goals(&skeleton, &ab, &goals);
        let (pose_ba, _) = solve_goals(&skeleton, &ba, &goals);
        assert!(pose_ab.rotations.iter().all(|q| q.is_finite()));
        assert!(rec_ab.residual.is_finite());
        assert_eq!(pose_ab.rotations, pose_ba.rotations);

        // Zero-scaled joint on shared trunk rolls back all touched rotations to the snapshot.
        let mut cache = FullBodyCache::default();
        cache.goals.extend_from_slice(&goals);
        let mut pose = bind_pose(&skeleton);
        pose.scales[1] = Vec3::ZERO;
        let before = pose.rotations.clone();
        let rec = cache
            .solve_body(&ab, &skeleton, &mut pose, 1.0, 1)
            .expect("ok")
            .expect("live");
        assert_eq!(pose.rotations, before, "zero-scale must roll back rotations");
        assert!(rec.residual.is_infinite());
    }

    /// Single-effector regression stays exact and deterministic for both FABRIK and CCD.
    #[test]
    fn kib_fullbody_ik_compromise_single_effector_regression() {
        let skeleton = upper_body_rig();
        let target = Vec3::new(-0.35, 1.15, -0.35);
        for solver in [
            crate::chain_ik::ChainSolver::Fabrik,
            crate::chain_ik::ChainSolver::Ccd,
        ] {
            let def = multi_body(&[("r_shoulder", "r_hand")], solver, 4, None);
            let goal = [EffectorGoal {
                target: Some(target),
                pole: Some(Vec3::new(-0.4, 1.0, 0.5)),
                weight: 1.0,
            }];
            let (pose1, rec1) = solve_goals(&skeleton, &def, &goal);
            let (pose2, rec2) = solve_goals(&skeleton, &def, &goal);
            assert_eq!(pose1.rotations, pose2.rotations);
            assert_eq!(rec1.residual.to_bits(), rec2.residual.to_bits());
            assert!(rec1.residual < 1e-3, "{solver:?}: residual {}", rec1.residual);
            assert!(!rec1.clamped);
            let hand = object_point(&skeleton.globals(&pose1, None), 4);
            assert!((hand - target).length() < 1e-3, "{solver:?}: hand {hand:?}");
        }
    }

    /// Two effectors sharing the exact same chain with conflicting goals converge to the
    /// weighted midpoint and produce bit-identical poses under swapped order.
    #[test]
    fn kib_fullbody_ik_compromise_same_chain_conflict_and_swapped_order() {
        let skeleton = upper_body_rig();
        let target_a = Vec3::new(-0.4, 1.45, -0.35);
        let target_b = Vec3::new(-0.4, 1.15, -0.35);
        let midpoint = (target_a + target_b) * 0.5;
        let def = multi_body(
            &[("r_shoulder", "r_hand"), ("r_shoulder", "r_hand")],
            crate::chain_ik::ChainSolver::Fabrik,
            4,
            None,
        );
        let ga = EffectorGoal {
            target: Some(target_a),
            pole: None,
            weight: 1.0,
        };
        let gb = EffectorGoal {
            target: Some(target_b),
            pole: None,
            weight: 1.0,
        };
        let (pose_ab, _) = solve_goals(&skeleton, &def, &[ga, gb]);
        let (pose_ba, _) = solve_goals(&skeleton, &def, &[gb, ga]);
        assert_eq!(pose_ab.rotations, pose_ba.rotations);
        let hand = object_point(&skeleton.globals(&pose_ab, None), 4);
        assert!(
            (hand - midpoint).length() < 2e-3,
            "same-chain conflicting goals should converge to midpoint {midpoint:?}, got {hand:?}"
        );
    }

    /// Asymmetric roots sharing a sub-base (`pelvis -> head` and `spine -> r_hand`) compromise on
    /// `spine` and stay invariant under swapped effector order.
    #[test]
    fn kib_fullbody_ik_compromise_asymmetric_roots_swapped_order() {
        let skeleton = upper_body_rig();
        let ab = multi_body(
            &[("pelvis", "head"), ("spine", "r_hand")],
            crate::chain_ik::ChainSolver::Fabrik,
            6,
            None,
        );
        let ba = multi_body(
            &[("spine", "r_hand"), ("pelvis", "head")],
            crate::chain_ik::ChainSolver::Fabrik,
            6,
            None,
        );
        let gh = EffectorGoal {
            target: Some(Vec3::new(0.25, 1.5, -0.2)),
            pole: None,
            weight: 1.0,
        };
        let gr = EffectorGoal {
            target: Some(Vec3::new(-0.6, 1.1, -0.65)),
            pole: None,
            weight: 1.0,
        };
        let (pose_ab, rec_ab) = solve_goals(&skeleton, &ab, &[gh, gr]);
        let (pose_ba, rec_ba) = solve_goals(&skeleton, &ba, &[gr, gh]);
        assert_eq!(pose_ab.rotations, pose_ba.rotations);
        assert_eq!(rec_ab.residual.to_bits(), rec_ba.residual.to_bits());
        assert!(pose_ab.rotations.iter().all(|q| q.is_finite()));
    }

    /// Root-on-tip serial chains (`spine -> shoulder` and `shoulder -> hand`, no shared rotating
    /// joints) solve parent chain before child chain in canonical topological order regardless of
    /// effector list order, even in a single pass.
    #[test]
    fn kib_fullbody_ik_compromise_serial_root_on_tip_order_independent() {
        let names = ["spine", "shoulder", "elbow", "hand"];
        let parents = vec![None, Some(0), Some(1), Some(2)];
        let binds = vec![
            translated(Vec3::ZERO),
            translated(Vec3::new(0.0, 1.0, 0.0)),
            translated(Vec3::new(0.0, 0.0, -0.25)),
            translated(Vec3::new(0.0, 0.0, -0.25)),
        ];
        let skeleton =
            Skeleton::from_local_bind(names.iter().map(|s| (*s).to_string()).collect(), parents, binds)
                .expect("rig");
        let ab = multi_body(
            &[("spine", "shoulder"), ("shoulder", "hand")],
            crate::chain_ik::ChainSolver::Fabrik,
            1,
            None,
        );
        let ba = multi_body(
            &[("shoulder", "hand"), ("spine", "shoulder")],
            crate::chain_ik::ChainSolver::Fabrik,
            1,
            None,
        );
        let gs = EffectorGoal {
            target: Some(Vec3::new(0.0, 0.0, 1.0)),
            pole: None,
            weight: 1.0,
        };
        let gh = EffectorGoal {
            target: Some(Vec3::new(0.0, 1.2, 0.0)),
            pole: None,
            weight: 1.0,
        };
        let (pose_ab, rec_ab) = solve_goals(&skeleton, &ab, &[gs, gh]);
        let (pose_ba, rec_ba) = solve_goals(&skeleton, &ba, &[gh, gs]);
        assert_eq!(pose_ab.rotations, pose_ba.rotations);
        assert_eq!(rec_ab.clamped, rec_ba.clamped);
        assert!(rec_ab.clamped);
        let shoulder = object_point(&skeleton.globals(&pose_ab, None), 1);
        assert!((shoulder - Vec3::new(0.0, 0.0, 1.0)).length() < 1e-3);
    }
}
