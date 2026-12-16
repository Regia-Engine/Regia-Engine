// SPDX-License-Identifier: MPL-2.0
//! One Rig Graph solve pass (spec 104 § 5): seed, FK, IK, constraints, mirror.

use regia_core::math::{Quat, Vec3, det};

use super::compile::{CompiledBinding, CompiledRigGraph, Frames, aim_rotation};
use super::{ConstraintKind, ControlMode, RigSolverKind};
use crate::chain_ik::{ChainIkScratch, ChainSolver, solve_chain};
use crate::ik::solve_two_bone_rounded;
use crate::pose::Pose;

/// One control moved this pass: its target transform in rig space (the skeleton-root frame).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControlInput {
    /// Control index ([`CompiledRigGraph::control_index`]).
    pub control: usize,
    /// Target position; an `Fk` control moves its joint only where the binding allows it, an
    /// `IkEffector` moves its chain's target, an `IkPole` its chain's pole.
    pub translation: Option<Vec3>,
    /// Target rotation (`Fk` and `IkEffector` controls; a pole ignores it).
    pub rotation: Option<Quat>,
}

/// The inputs of one solve pass.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigInputs {
    /// Moved controls, applied in this order (FK) or chain order (IK).
    pub controls: Vec<ControlInput>,
    /// Mirror-follow (the panel's mirror toggle): a moved control's partner chain or joint
    /// follows to the mirrored goal.
    pub mirror_follow: bool,
}

/// A chain's final tip distance after a pass solved it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChainResidual {
    /// Chain index.
    pub chain: usize,
    /// Distance from the tip to its target, meters.
    pub residual: f32,
}

/// What a solve pass did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RigSolveReport {
    /// Joints whose local TRS bits changed, ascending.
    pub moved: Vec<u32>,
    /// One entry per chain solve, in solve order.
    pub residuals: Vec<ChainResidual>,
    /// Chains solved to a mirrored goal, in solve order.
    pub mirrored_chains: Vec<usize>,
    /// Inputs that did nothing (an `Fk` control in IK mode, an effector in FK mode, an index
    /// out of range).
    pub ignored: u32,
}

/// Buffers a solve reuses; keep one per editing session and a warm pass allocates nothing.
#[derive(Clone, Debug, Default)]
pub struct RigSolveScratch {
    frames: Frames,
    start: Pose,
    chain: ChainIkScratch,
    two_bone: Vec<regia_core::math::Mat4>,
    targets: Vec<Option<(Vec3, Option<Quat>)>>,
    poles: Vec<Option<Vec3>>,
    constrained: Vec<bool>,
    applied: Vec<bool>,
    mirrored_targets: Vec<Option<Vec3>>,
}

impl RigSolveScratch {
    /// The mirrored goal used for an effector or pole control in the last solve pass.
    ///
    /// Returns `None` for controls that were not mirror-followed, including indices outside
    /// that pass's graph. Goals retain unreachable targets rather than the solved joint's
    /// best-effort position, so an editor can place its widgets on the requested goals.
    #[must_use]
    pub fn mirrored_target(&self, control: usize) -> Option<Vec3> {
        self.mirrored_targets.get(control).copied().flatten()
    }
}

/// One solve pass over a copy of `pose` (spec 104 § 5). Pure: the same compiled graph, pose
/// and inputs give the same bits.
#[must_use]
pub fn solve(compiled: &CompiledRigGraph, pose: &Pose, inputs: &RigInputs) -> Pose {
    let mut out = pose.clone();
    let mut scratch = RigSolveScratch::default();
    let mut report = RigSolveReport::default();
    solve_into(compiled, &mut out, inputs, &mut scratch, &mut report);
    out
}

/// One solve pass in place, reusing `scratch` and `report`.
///
/// Order: FK inputs (in input order), then IK chains with a target or a moved pole (document
/// order), then enabled constraints (listed order; a constraint on an effector or pole re-solves
/// its chain at most once per pass), then mirror-follow. A chain whose tip is already within
/// tolerance of its target, with no moved pole and no rotation change, is left as it is, so a
/// chain solved to where it already is keeps its bits (spec 104 § 6).
pub fn solve_into(
    compiled: &CompiledRigGraph,
    pose: &mut Pose,
    inputs: &RigInputs,
    scratch: &mut RigSolveScratch,
    report: &mut RigSolveReport,
) {
    let _span = tracing::trace_span!("rig_graph::solve").entered();
    report.moved.clear();
    report.residuals.clear();
    report.mirrored_chains.clear();
    report.ignored = 0;
    reset(&mut scratch.mirrored_targets, compiled.controls.len(), None);
    if pose.len() < compiled.skeleton.len() {
        report.ignored = inputs.controls.len() as u32;
        return;
    }
    scratch.start.clone_from(pose);
    let n_chains = compiled.chains.len();
    reset(&mut scratch.targets, n_chains, None);
    reset(&mut scratch.poles, n_chains, None);
    reset(&mut scratch.constrained, n_chains, false);
    reset(&mut scratch.applied, compiled.controls.len(), false);

    // FK, and collect IK targets and poles.
    for input in &inputs.controls {
        let Some(control) = compiled.controls.get(input.control) else {
            report.ignored += 1;
            continue;
        };
        match (control.binding, control.mode) {
            (CompiledBinding::Fk { .. }, ControlMode::Fk) => {
                apply_fk(
                    compiled,
                    scratch,
                    pose,
                    input.control,
                    input.translation,
                    input.rotation,
                );
            }
            (CompiledBinding::IkEffector { chain }, ControlMode::Ik)
                if input.translation.is_some() || input.rotation.is_some() =>
            {
                scratch.targets[chain] = Some((
                    input.translation.unwrap_or_else(|| {
                        scratch.frames.refresh(&compiled.skeleton, pose);
                        scratch.frames.control_world(control).0
                    }),
                    input.rotation,
                ));
            }
            (CompiledBinding::IkPole { chain }, _) if input.translation.is_some() => {
                scratch.poles[chain] = input.translation;
            }
            _ => {
                report.ignored += 1;
                continue;
            }
        }
        scratch.applied[input.control] = true;
    }

    // IK, chains in document order.
    for chain in 0..n_chains {
        let effector_ik = compiled.chains[chain]
            .effector
            .is_some_and(|e| compiled.controls[e].mode == ControlMode::Ik);
        if !effector_ik {
            continue;
        }
        match (scratch.targets[chain], scratch.poles[chain]) {
            (Some((target, rotation)), pole) => {
                solve_chain_to(
                    compiled,
                    scratch,
                    pose,
                    report,
                    chain,
                    Goal {
                        target,
                        rotation,
                        pole,
                    },
                );
            }
            (None, Some(pole)) => {
                let target = effector_position(compiled, scratch, pose, chain);
                solve_chain_to(
                    compiled,
                    scratch,
                    pose,
                    report,
                    chain,
                    Goal {
                        target,
                        rotation: None,
                        pole: Some(pole),
                    },
                );
            }
            (None, None) => {}
        }
    }

    // Constraints, listed order.
    for constraint in &compiled.constraints {
        if !constraint.enabled || constraint.weight <= 0.0 {
            continue;
        }
        scratch.frames.refresh(&compiled.skeleton, pose);
        let on = &compiled.controls[constraint.on];
        let (po, qo) = scratch.frames.control_world(on);
        let (pt, qt) = scratch
            .frames
            .control_world(&compiled.controls[constraint.target]);
        let keep = constraint.maintain_offset;
        let (position, rotation) = match &constraint.kind {
            ConstraintKind::Point { .. } => (
                Some(if keep {
                    pt + constraint.rest_translation
                } else {
                    pt
                }),
                None,
            ),
            ConstraintKind::Orient { .. } => (
                None,
                Some(if keep {
                    det::quat_normalize(qt * constraint.rest_rotation)
                } else {
                    qt
                }),
            ),
            ConstraintKind::Parent { .. } => {
                if keep {
                    (
                        Some(pt + qt * constraint.rest_translation),
                        Some(det::quat_normalize(qt * constraint.rest_rotation)),
                    )
                } else {
                    (Some(pt), Some(qt))
                }
            }
            ConstraintKind::Aim { axis, up, .. } => {
                // With an offset, aim the control's frame without it, then put it back.
                let base = if keep {
                    det::quat_normalize(qo * constraint.rest_rotation.inverse())
                } else {
                    qo
                };
                let aimed = aim_rotation(base, po, pt, *axis, *up);
                (
                    None,
                    Some(if keep {
                        det::quat_normalize(aimed * constraint.rest_rotation)
                    } else {
                        aimed
                    }),
                )
            }
        };
        let w = constraint.weight;
        let position = position.map(|p| if w >= 1.0 { p } else { po.lerp(p, w) });
        let rotation = rotation.map(|q| if w >= 1.0 { q } else { det::quat_slerp(qo, q, w) });
        match (on.binding, on.mode) {
            (CompiledBinding::Fk { .. }, _) => {
                apply_fk(compiled, scratch, pose, constraint.on, position, rotation);
            }
            (CompiledBinding::IkEffector { chain }, ControlMode::Ik) if !scratch.constrained[chain] => {
                scratch.constrained[chain] = true;
                let target = position.unwrap_or(po);
                let pole = scratch.poles[chain];
                solve_chain_to(
                    compiled,
                    scratch,
                    pose,
                    report,
                    chain,
                    Goal {
                        target,
                        rotation,
                        pole,
                    },
                );
            }
            (CompiledBinding::IkPole { chain }, _) if !scratch.constrained[chain] => {
                let effector_ik = compiled.chains[chain]
                    .effector
                    .is_some_and(|e| compiled.controls[e].mode == ControlMode::Ik);
                if let (true, Some(pole)) = (effector_ik, position) {
                    scratch.constrained[chain] = true;
                    scratch.poles[chain] = Some(pole);
                    let target = effector_position(compiled, scratch, pose, chain);
                    solve_chain_to(
                        compiled,
                        scratch,
                        pose,
                        report,
                        chain,
                        Goal {
                            target,
                            rotation: None,
                            pole: Some(pole),
                        },
                    );
                }
            }
            _ => {}
        }
    }

    // Mirror-follow.
    if inputs.mirror_follow
        && let Some(mirror) = &compiled.mirror
    {
        let axis = mirror.axis();
        for input in &inputs.controls {
            if !scratch.applied.get(input.control).copied().unwrap_or(false) {
                continue;
            }
            let control = &compiled.controls[input.control];
            let Some(partner) = control.partner else { continue };
            if partner == input.control || inputs.controls.iter().any(|i| i.control == partner) {
                continue;
            }
            match control.binding {
                CompiledBinding::Fk { joint, .. } => {
                    let j = joint as usize;
                    let m = mirror.partners()[j] as usize;
                    pose.translations[m] = axis.reflect_translation(pose.translations[j]);
                    pose.rotations[m] = axis.reflect_rotation(pose.rotations[j]);
                    pose.scales[m] = pose.scales[j];
                }
                CompiledBinding::IkEffector { chain } | CompiledBinding::IkPole { chain } => {
                    let Some(partner_chain) = compiled.chains[chain].partner else {
                        continue;
                    };
                    if partner_chain == chain || report.mirrored_chains.contains(&partner_chain) {
                        continue;
                    }
                    let pole = scratch.poles[chain].map(|p| axis.reflect_translation(p));
                    let (target, rotation) = match scratch.targets[chain] {
                        Some((t, r)) => (axis.reflect_translation(t), r.map(|q| axis.reflect_rotation(q))),
                        None => (effector_position(compiled, scratch, pose, partner_chain), None),
                    };
                    report.mirrored_chains.push(partner_chain);
                    if let Some(effector) = compiled.chains[partner_chain].effector {
                        scratch.mirrored_targets[effector] = Some(target);
                    }
                    if let Some(pole_control) = compiled.chains[partner_chain].pole {
                        scratch.mirrored_targets[pole_control] = pole;
                    }
                    solve_chain_to(
                        compiled,
                        scratch,
                        pose,
                        report,
                        partner_chain,
                        Goal {
                            target,
                            rotation,
                            pole,
                        },
                    );
                }
            }
        }
    }

    for j in 0..compiled.skeleton.len() {
        let a = &scratch.start;
        let changed = !bits_eq3(a.translations[j], pose.translations[j])
            || !bits_eq4(a.rotations[j], pose.rotations[j])
            || !bits_eq3(a.scales[j], pose.scales[j]);
        if changed {
            report.moved.push(j as u32);
        }
    }
}

fn reset<T: Clone>(v: &mut Vec<T>, n: usize, value: T) {
    v.clear();
    v.resize(n, value);
}

fn bits_eq3(a: Vec3, b: Vec3) -> bool {
    a.to_array().map(f32::to_bits) == b.to_array().map(f32::to_bits)
}

fn bits_eq4(a: Quat, b: Quat) -> bool {
    a.to_array().map(f32::to_bits) == b.to_array().map(f32::to_bits)
}

/// The chain's effector control position (its tip when it has no effector).
fn effector_position(
    compiled: &CompiledRigGraph,
    scratch: &mut RigSolveScratch,
    pose: &Pose,
    chain: usize,
) -> Vec3 {
    scratch.frames.refresh(&compiled.skeleton, pose);
    let c = &compiled.chains[chain];
    match c.effector {
        Some(e) => scratch.frames.control_world(&compiled.controls[e]).0,
        None => scratch.frames.position(c.tip()),
    }
}

/// Move an `Fk` control's joint so the control reaches `translation`/`rotation` (rig space).
/// Rotation always; translation only where the binding allows it. A value equal to the
/// control's current one (bit for bit) writes nothing.
fn apply_fk(
    compiled: &CompiledRigGraph,
    scratch: &mut RigSolveScratch,
    pose: &mut Pose,
    control: usize,
    translation: Option<Vec3>,
    rotation: Option<Quat>,
) {
    let c = &compiled.controls[control];
    let CompiledBinding::Fk { joint, translate } = c.binding else {
        return;
    };
    let j = joint as usize;
    let parent = compiled.skeleton.parent_of(j);
    if let Some(target) = rotation {
        scratch.frames.refresh(&compiled.skeleton, pose);
        let (_, current) = scratch.frames.control_world(c);
        if !bits_eq4(current, target) {
            let delta = det::quat_normalize(target * current.inverse());
            let world = det::quat_normalize(delta * scratch.frames.rotation(joint));
            let parent_rotation = parent.map_or(Quat::IDENTITY, |p| scratch.frames.rotation(p as u32));
            pose.rotations[j] = det::quat_normalize(parent_rotation.inverse() * world);
        }
    }
    if let (Some(target), true) = (translation, translate) {
        scratch.frames.refresh(&compiled.skeleton, pose);
        let (current, _) = scratch.frames.control_world(c);
        if !bits_eq3(current, target) {
            let world = scratch.frames.position(joint) + (target - current);
            pose.translations[j] = match parent {
                Some(p) => scratch.frames.globals[p].inverse().transform_point3(world),
                None => world,
            };
        }
    }
}

/// A chain's goal for one solve: the effector target (rig space), an optional tip rotation and
/// an optional pole.
#[derive(Clone, Copy)]
struct Goal {
    target: Vec3,
    rotation: Option<Quat>,
    pole: Option<Vec3>,
}

/// Solve one chain so its effector control reaches the goal; records the residual.
fn solve_chain_to(
    compiled: &CompiledRigGraph,
    scratch: &mut RigSolveScratch,
    pose: &mut Pose,
    report: &mut RigSolveReport,
    chain: usize,
    goal: Goal,
) {
    let Goal {
        target,
        rotation,
        pole,
    } = goal;
    let c = &compiled.chains[chain];
    let tip = c.tip();
    scratch.frames.refresh(&compiled.skeleton, pose);
    // The effector control may sit off the tip: keep that offset (rig space).
    let (effector_now, effector_rotation_now) = match c.effector {
        Some(e) => scratch.frames.control_world(&compiled.controls[e]),
        None => (scratch.frames.position(tip), scratch.frames.rotation(tip)),
    };
    let tip_now = scratch.frames.position(tip);
    let offset = effector_now - tip_now;
    let tip_target = target - offset;
    let error_now = tip_now.distance(tip_target);
    let rotation_change = rotation.is_some_and(|r| !bits_eq4(r, effector_rotation_now));
    if error_now <= c.settings.tolerance && pole.is_none() && !rotation_change {
        report.residuals.push(ChainResidual {
            chain,
            residual: error_now,
        });
        return;
    }
    match c.solver {
        RigSolverKind::TwoBone => {
            if let Some(ik) = c.two_bone() {
                compiled.skeleton.globals_into(pose, None, &mut scratch.two_bone);
                solve_two_bone_rounded::<true>(
                    &compiled.skeleton,
                    pose,
                    &ik,
                    tip_target,
                    pole,
                    1.0,
                    &mut scratch.two_bone,
                );
            }
        }
        RigSolverKind::Fabrik | RigSolverKind::Ccd => {
            let solver = if c.solver == RigSolverKind::Fabrik {
                ChainSolver::Fabrik
            } else {
                ChainSolver::Ccd
            };
            solve_chain(
                &compiled.skeleton,
                pose,
                &c.joints,
                tip_target,
                pole,
                solver,
                c.settings,
                &mut scratch.chain,
            );
        }
    }
    if let (Some(target_rotation), true) = (rotation, rotation_change) {
        scratch.frames.refresh(&compiled.skeleton, pose);
        let current = match c.effector {
            Some(e) => scratch.frames.control_world(&compiled.controls[e]).1,
            None => scratch.frames.rotation(tip),
        };
        let delta = det::quat_normalize(target_rotation * current.inverse());
        let world = det::quat_normalize(delta * scratch.frames.rotation(tip));
        let parent_rotation = compiled
            .skeleton
            .parent_of(tip as usize)
            .map_or(Quat::IDENTITY, |p| scratch.frames.rotation(p as u32));
        pose.rotations[tip as usize] = det::quat_normalize(parent_rotation.inverse() * world);
    }
    scratch.frames.refresh(&compiled.skeleton, pose);
    report.residuals.push(ChainResidual {
        chain,
        residual: scratch.frames.position(tip).distance(tip_target),
    });
}

/// A 64-bit FNV-1a hash of a pose's bits (translations, rotations, scales in joint order), the
/// same function as the editor recorder's pose hash: equal poses hash equal on every platform.
#[must_use]
pub fn pose_hash(pose: &Pose) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    let mut eat = |value: f32| {
        for byte in value.to_bits().to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(PRIME);
        }
    };
    for t in &pose.translations {
        t.to_array().into_iter().for_each(&mut eat);
    }
    for r in &pose.rotations {
        r.to_array().into_iter().for_each(&mut eat);
    }
    for s in &pose.scales {
        s.to_array().into_iter().for_each(&mut eat);
    }
    hash
}
