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
//! `FullBodyIk` relaxes several chains against each other. It snapshots the input rotations,
//! then each pass runs [`crate::chain_ik::solve_chain`] on every live effector in list order, at
//! full weight. After each pass it measures every tip against its goal and stops once all are
//! within the tolerance. Chains that share joints (two arms rooted at the spine) settle over the
//! passes. Where their goals conflict, the effector listed last holds the shared joints. An
//! effector's weight moves its goal: the goal sits that fraction of the way from where the inner
//! graph left the tip to the target. The node weight then blends the solved rotations back
//! toward the snapshot. Only the rotations of non-tip chain joints are written.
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
//! Provenance (`docs/provenance.md`): the chain solves are those of `chain_ik` (FABRIK, CCD) and
//! `aim_ik` (two-bone hand placement). Solving several end effectors by repeated per-chain
//! passes is the sequential approach in Aristidou and Lasenby, "FABRIK: A fast, iterative solver
//! for the Inverse Kinematics problem", Graphical Models 73 (2011), § 5 (multiple end
//! effectors). The pass loop, the weighted goal and the last-listed-wins order are our own
//! formulation.

use regia_core::math::{Mat4, Quat, Vec3, det};

use crate::chain_ik::{ChainError, ChainIkScratch, ChainIkSettings, JointChain, JointLimit, solve_chain};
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

/// Resolved chains of one rig's `FullBodyIk` and `HandGrip` nodes, plus the buffers their solves
/// share (one node solves at a time).
#[derive(Clone, Debug, Default)]
pub(crate) struct FullBodyCache {
    bodies: Vec<BodySlot>,
    grips: Vec<GripSlot>,
    /// The evaluator fills this with one goal per effector before [`FullBodyCache::solve_body`].
    pub goals: Vec<EffectorGoal>,
    /// Effective goal and pole per effector (`None`: the effector sits out this frame).
    live: Vec<Option<(Vec3, Option<Vec3>)>>,
    original: Vec<Quat>,
    chain_scratch: ChainIkScratch,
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

/// True when `goal` lies past `chain`'s length from its root on `fk`.
fn goal_past_chain(chain: &JointChain, fk: &[Mat4], goal: Vec3) -> bool {
    let Some(&root) = chain.joints.first() else {
        return false;
    };
    let mut reach = 0.0f32;
    for pair in chain.joints.windows(2) {
        reach += (object_point(fk, pair[1]) - object_point(fk, pair[0])).length();
    }
    (goal - object_point(fk, root)).length() > reach + 1e-6
}

/// True when any live goal is past its chain on the pose `fk` describes.
fn goals_past_reach(chains: &[JointChain], live: &[Option<(Vec3, Option<Vec3>)>], fk: &[Mat4]) -> bool {
    chains
        .iter()
        .zip(live)
        .any(|(chain, goal)| goal.is_some_and(|(target, _)| goal_past_chain(chain, fk, target)))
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
        for effector in &def.effectors {
            let chain = match JointChain::between(skeleton, &effector.root, &effector.tip) {
                Ok(mut chain) => {
                    chain.limits = limits_of(skeleton, &chain.joints, def.limits.as_ref());
                    if let Some((_, rotating)) = chain.joints.split_last() {
                        touched.extend_from_slice(rotating);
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
            let w = crate::num::unit_weight(goal.weight);
            let Some(target) = goal.target.filter(|t| t.is_finite() && w > 0.0) else {
                live.push(None);
                continue;
            };
            let start = object_point(fk, tip);
            let effective = start + (target - start) * w;
            live.push(Some((effective, goal.pole)));
        }
        // Effectors past the goal list (a list shorter than the node's) sit out.
        live.resize(slot.chains.len(), None);
        if live.iter().all(Option::is_none) {
            return Ok(None);
        }
        original.clear();
        original.extend_from_slice(&pose.rotations[..n]);
        let settings = ChainIkSettings {
            iterations: def.iterations.min(MAX_CHAIN_IK_ITERATIONS),
            tolerance: def.tolerance,
            weight: 1.0,
        };
        let mut passes = 0u32;
        let mut worst = f32::INFINITY;
        // Measured after each pass, from the pose the pass wrote. An earlier effector can
        // translate a later chain's root (`base_of` rebuilds it), so the input pose's reach
        // is not the reach the solver used (ADR-10498 (4)).
        let mut clamped = false;
        for _ in 0..def.passes.clamp(1, MAX_FULL_BODY_PASSES) {
            for (chain, goal) in slot.chains.iter().zip(live.iter()) {
                if let Some((target, pole)) = *goal {
                    solve_chain(
                        skeleton,
                        pose,
                        chain,
                        target,
                        pole,
                        def.solver,
                        settings,
                        chain_scratch,
                    );
                }
            }
            passes += 1;
            skeleton.globals_into(pose, None, fk);
            worst = slot
                .chains
                .iter()
                .zip(live.iter())
                .filter_map(|(chain, goal)| {
                    let (target, _) = (*goal)?;
                    Some((object_point(fk, *chain.joints.last()?) - target).length())
                })
                .fold(0.0f32, f32::max);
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
}
