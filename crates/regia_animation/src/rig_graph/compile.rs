// SPDX-License-Identifier: MPL-2.0
//! `RigGraphDocument::compile`: names resolved once against a skeleton, the skeleton checks of
//! spec 104 § 4 (rules 2, 3 and 8), mirror partners and the constraints' rest offsets.

use std::collections::HashMap;

use regia_core::math::{Mat4, Quat, Vec3, det};

use super::mirror::{JointMirror, mirror_name};
use super::{
    ConstraintKind, ControlBinding, ControlMode, ControlSpace, PosePreset, PresetJoint, PresetSource,
    RigGraphDocument, RigGraphError, RigSolverKind, chain_limit,
};
use crate::chain_ik::{ChainError, ChainIkSettings, JointChain};
use crate::ik::IkChain;
use crate::pose::Pose;
use crate::skeleton::{LocalBind, Skeleton};

/// A control's frame, resolved to joint indices.
#[derive(Clone, Debug, PartialEq)]
pub enum CompiledSpace {
    /// control = joint world · offset.
    Joint {
        /// Joint index.
        joint: u32,
        /// Offset in the joint's frame.
        offset: LocalBind,
    },
    /// control = offset, in the skeleton-root frame.
    World(LocalBind),
}

/// A control's binding, resolved to indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompiledBinding {
    /// FK on a joint.
    Fk {
        /// Joint index.
        joint: u32,
        /// The binding lets an FK drag move the joint (always true for a skeleton root).
        translate: bool,
    },
    /// The IK target of a chain (index into [`CompiledRigGraph::chains`]).
    IkEffector {
        /// Chain index.
        chain: usize,
    },
    /// The pole of a chain.
    IkPole {
        /// Chain index.
        chain: usize,
    },
}

/// A compiled control.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledControl {
    /// Control name.
    pub name: String,
    /// Its frame.
    pub space: CompiledSpace,
    /// What it drives.
    pub binding: CompiledBinding,
    /// FK or IK.
    pub mode: ControlMode,
    /// The mirror partner control (itself for a centerline control), if any.
    pub partner: Option<usize>,
}

/// A compiled chain.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledChain {
    /// Chain name.
    pub name: String,
    /// Joints root to tip, with per-joint limits.
    pub joints: JointChain,
    /// The solver.
    pub solver: RigSolverKind,
    /// Iterations and tolerance (weight 1).
    pub settings: ChainIkSettings,
    /// The chain's `IkEffector` control, if any.
    pub effector: Option<usize>,
    /// The chain's `IkPole` control, if any.
    pub pole: Option<usize>,
    /// The mirror partner chain (itself for a centerline chain), if any.
    pub partner: Option<usize>,
}

impl CompiledChain {
    /// The tip joint.
    #[must_use]
    pub fn tip(&self) -> u32 {
        self.joints.joints.last().copied().unwrap_or(0)
    }

    /// The root joint.
    #[must_use]
    pub fn root(&self) -> u32 {
        self.joints.joints.first().copied().unwrap_or(0)
    }

    /// The three joints of a `TwoBone` chain.
    pub(super) fn two_bone(&self) -> Option<IkChain> {
        match self.joints.joints.as_slice() {
            &[root, mid, tip] => Some(IkChain { root, mid, tip }),
            _ => None,
        }
    }
}

/// A compiled constraint with its rest offsets (captured on the bind pose at compile time).
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledConstraint {
    /// Constraint name.
    pub name: String,
    /// The constrained control.
    pub on: usize,
    /// The target control.
    pub target: usize,
    /// The relation (names as authored; `target` above is the resolved index).
    pub kind: ConstraintKind,
    /// Blend weight in `[0, 1]`.
    pub weight: f32,
    /// Skipped when false.
    pub enabled: bool,
    /// Keep the rest offsets below.
    pub maintain_offset: bool,
    /// Rest offset of the constrained control's position: rig space for `Point`, the target's
    /// frame for `Parent`.
    pub rest_translation: Vec3,
    /// Rest offset of the constrained control's rotation: after the target's rotation for
    /// `Orient` and `Parent`, after the aimed rotation for `Aim`.
    pub rest_rotation: Quat,
}

/// A compiled pose preset.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledPreset {
    /// Preset name.
    pub name: String,
    /// What it was posed over.
    pub source: PresetSource,
    /// (joint index, translation, rotation, scale) per listed joint.
    pub joints: Vec<(u32, Vec3, Quat, Vec3)>,
}

/// What a mode switch did ([`CompiledRigGraph::set_mode`]); the pose is never touched.
#[derive(Clone, Debug, PartialEq)]
pub enum ModeSwitch {
    /// The mode was already the requested one.
    Unchanged,
    /// FK → IK: the control's current world transform. For an effector this seeds its
    /// target; an `Fk` binding is disabled in IK mode and has no chain to solve.
    ToIk {
        /// Seeded target position, rig space.
        translation: Vec3,
        /// Seeded target rotation, rig space.
        rotation: Quat,
    },
    /// IK → FK: the effector's target is discarded and these joints keep their solved local
    /// rotations as FK values.
    ToFk {
        /// The chain's joints, root to tip.
        joints: Vec<u32>,
    },
}

/// A Rig Graph resolved against one skeleton (spec 104 § 4): evaluates without name lookups.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledRigGraph {
    pub(super) skeleton: Skeleton,
    pub(super) controls: Vec<CompiledControl>,
    pub(super) chains: Vec<CompiledChain>,
    pub(super) constraints: Vec<CompiledConstraint>,
    pub(super) presets: Vec<CompiledPreset>,
    pub(super) mirror: Option<JointMirror>,
}

impl RigGraphDocument {
    /// Validate the document ([`RigGraphDocument::validate`]), then resolve every name against
    /// `skeleton` and run the skeleton checks of spec 104 § 4.
    ///
    /// # Errors
    ///
    /// Every [`RigGraphDocument::validate`] error, then `unknown_joint` (a space, `Fk`, chain or
    /// preset joint not in the skeleton), `chain_not_a_chain` (tip not a descendant of root),
    /// `chain_not_two_bone` (a `TwoBone` chain not of three joints) and `bad_mirror` (rule 8).
    pub fn compile(&self, skeleton: &Skeleton) -> Result<CompiledRigGraph, RigGraphError> {
        self.validate()?;
        let joint = |name: &str| {
            skeleton
                .joint_index(name)
                .ok_or_else(|| RigGraphError::UnknownJoint(name.to_string()))
        };
        let chain_index: HashMap<&str, usize> = self
            .chains
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name.as_str(), i))
            .collect();
        let control_index: HashMap<&str, usize> = self
            .controls
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name.as_str(), i))
            .collect();

        let mut chains = Vec::with_capacity(self.chains.len());
        for chain in &self.chains {
            let mut joints = JointChain::between(skeleton, &chain.root, &chain.tip).map_err(|e| match e {
                ChainError::MissingJoint(name) => RigGraphError::UnknownJoint(name),
                ChainError::NotDescendant { .. } | ChainError::TooShort => RigGraphError::ChainNotAChain {
                    chain: chain.name.clone(),
                    root: chain.root.clone(),
                    tip: chain.tip.clone(),
                },
            })?;
            if chain.solver == RigSolverKind::TwoBone && joints.joints.len() != 3 {
                return Err(RigGraphError::ChainNotTwoBone {
                    chain: chain.name.clone(),
                    joints: joints.joints.len(),
                });
            }
            if chain.limits.is_some() {
                joints.limits = joints
                    .joints
                    .iter()
                    .map(|&j| chain_limit(chain.limits.as_ref(), &skeleton.joint_names[j as usize]))
                    .collect();
            }
            chains.push(CompiledChain {
                name: chain.name.clone(),
                joints,
                solver: chain.solver,
                settings: ChainIkSettings {
                    iterations: chain.effective_iterations(),
                    tolerance: chain.effective_tolerance(),
                    weight: 1.0,
                },
                effector: None,
                pole: None,
                partner: None,
            });
        }

        let mut controls = Vec::with_capacity(self.controls.len());
        for (i, control) in self.controls.iter().enumerate() {
            let space = match &control.space {
                ControlSpace::Joint { joint: name, offset } => CompiledSpace::Joint {
                    joint: joint(name)?,
                    offset: *offset,
                },
                ControlSpace::World(offset) => CompiledSpace::World(*offset),
            };
            // `validate` checked every chain name, so the lookups below cannot miss.
            let chain_of = |name: &String| {
                chain_index
                    .get(name.as_str())
                    .copied()
                    .ok_or_else(|| RigGraphError::UnknownChain(name.clone()))
            };
            let binding = match &control.binding {
                ControlBinding::Fk {
                    joint: name,
                    translate,
                } => {
                    let j = joint(name)?;
                    CompiledBinding::Fk {
                        joint: j,
                        translate: *translate || skeleton.parent_of(j as usize).is_none(),
                    }
                }
                ControlBinding::IkEffector { chain } => {
                    let c = chain_of(chain)?;
                    chains[c].effector = Some(i);
                    CompiledBinding::IkEffector { chain: c }
                }
                ControlBinding::IkPole { chain } => {
                    let c = chain_of(chain)?;
                    chains[c].pole = Some(i);
                    CompiledBinding::IkPole { chain: c }
                }
            };
            controls.push(CompiledControl {
                name: control.name.clone(),
                space,
                binding,
                mode: control.mode,
                partner: None,
            });
        }

        let mut presets = Vec::with_capacity(self.poses.len());
        for preset in &self.poses {
            let mut joints = Vec::with_capacity(preset.joints.len());
            for j in &preset.joints {
                joints.push((joint(&j.joint)?, j.translation, j.rotation, j.scale));
            }
            presets.push(CompiledPreset {
                name: preset.name.clone(),
                source: preset.source.clone(),
                joints,
            });
        }

        let mirror = match &self.mirror {
            Some(setup) => Some(JointMirror::new(skeleton, setup)?),
            None => None,
        };
        if let (Some(setup), Some(mirror)) = (&self.mirror, &mirror) {
            // Rule 7 makes (root, tip) unique, so a chain has at most one partner.
            let spans: HashMap<(u32, u32), usize> = chains
                .iter()
                .enumerate()
                .map(|(i, c)| ((c.root(), c.tip()), i))
                .collect();
            let mut partners = Vec::with_capacity(chains.len());
            for chain in &chains {
                let root = mirror.partners()[chain.root() as usize];
                let tip = mirror.partners()[chain.tip() as usize];
                partners.push(spans.get(&(root, tip)).copied());
            }
            for (chain, partner) in chains.iter_mut().zip(partners) {
                chain.partner = partner;
            }
            for control in &mut controls {
                let partner_name = mirror_name(&control.name, &setup.pairs);
                control.partner = control_index.get(partner_name.as_str()).copied();
            }
            for control in &controls {
                let Some(p) = control.partner else { continue };
                let other = &controls[p];
                let binding_ok = match (control.binding, other.binding) {
                    (CompiledBinding::Fk { joint: a, .. }, CompiledBinding::Fk { joint: b, .. }) => {
                        mirror.partners()[a as usize] == b
                    }
                    (CompiledBinding::IkEffector { chain: a }, CompiledBinding::IkEffector { chain: b })
                    | (CompiledBinding::IkPole { chain: a }, CompiledBinding::IkPole { chain: b }) => {
                        chains[a].partner == Some(b)
                    }
                    _ => false,
                };
                let space_ok = matches!(
                    (&control.space, &other.space),
                    (CompiledSpace::Joint { .. }, CompiledSpace::Joint { .. })
                        | (CompiledSpace::World(_), CompiledSpace::World(_))
                );
                if !(binding_ok && space_ok) {
                    return Err(RigGraphError::BadMirror(format!(
                        "control {:?} and its partner {:?} do not bind mirrored joints or chains with the same binding and space kind",
                        control.name, other.name
                    )));
                }
            }
        }
        for (control, authored) in controls.iter().zip(&self.controls) {
            if let Some(mirror_of) = &authored.mirror_of {
                let derived = control.partner.map(|p| controls[p].name.as_str());
                if derived != Some(mirror_of.as_str()) {
                    return Err(RigGraphError::BadMirror(format!(
                        "control {:?}: mirror_of {mirror_of:?} is not its derived partner {derived:?}",
                        control.name
                    )));
                }
            }
        }

        let mut compiled = CompiledRigGraph {
            skeleton: skeleton.clone(),
            controls,
            chains,
            constraints: Vec::with_capacity(self.constraints.len()),
            presets,
            mirror,
        };
        let rest = skeleton.bind_pose_pose();
        let mut frames = Frames::default();
        frames.refresh(&compiled.skeleton, &rest);
        for constraint in &self.constraints {
            let on = control_index
                .get(constraint.on.as_str())
                .copied()
                .ok_or_else(|| RigGraphError::UnknownControl(constraint.on.clone()))?;
            let target_name = constraint.kind.target();
            let target = control_index
                .get(target_name)
                .copied()
                .ok_or_else(|| RigGraphError::UnknownControl(target_name.to_string()))?;
            let (po, qo) = frames.control_world(&compiled.controls[on]);
            let (pt, qt) = frames.control_world(&compiled.controls[target]);
            let (rest_translation, rest_rotation) = match &constraint.kind {
                ConstraintKind::Point { .. } => (po - pt, Quat::IDENTITY),
                ConstraintKind::Orient { .. } => (Vec3::ZERO, det::quat_normalize(qt.inverse() * qo)),
                ConstraintKind::Parent { .. } => {
                    (qt.inverse() * (po - pt), det::quat_normalize(qt.inverse() * qo))
                }
                ConstraintKind::Aim { axis, up, .. } => {
                    let aimed = aim_rotation(qo, po, pt, *axis, *up);
                    (Vec3::ZERO, det::quat_normalize(aimed.inverse() * qo))
                }
            };
            compiled.constraints.push(CompiledConstraint {
                name: constraint.name.clone(),
                on,
                target,
                kind: constraint.kind.clone(),
                weight: constraint.weight,
                enabled: constraint.enabled,
                maintain_offset: constraint.maintain_offset,
                rest_translation,
                rest_rotation,
            });
        }
        Ok(compiled)
    }
}

impl CompiledRigGraph {
    /// The skeleton the graph was compiled against.
    #[must_use]
    pub fn skeleton(&self) -> &Skeleton {
        &self.skeleton
    }

    /// Compiled controls, document order.
    #[must_use]
    pub fn controls(&self) -> &[CompiledControl] {
        &self.controls
    }

    /// Compiled chains, document order.
    #[must_use]
    pub fn chains(&self) -> &[CompiledChain] {
        &self.chains
    }

    /// Compiled constraints, document order.
    #[must_use]
    pub fn constraints(&self) -> &[CompiledConstraint] {
        &self.constraints
    }

    /// Compiled pose presets, document order.
    #[must_use]
    pub fn presets(&self) -> &[CompiledPreset] {
        &self.presets
    }

    /// The joint mirror, when the document sets one.
    #[must_use]
    pub fn mirror(&self) -> Option<&JointMirror> {
        self.mirror.as_ref()
    }

    /// The index of a control.
    ///
    /// # Errors
    ///
    /// `unknown_control`.
    pub fn control_index(&self, name: &str) -> Result<usize, RigGraphError> {
        self.controls
            .iter()
            .position(|c| c.name == name)
            .ok_or_else(|| RigGraphError::UnknownControl(name.to_string()))
    }

    /// The index of a chain.
    ///
    /// # Errors
    ///
    /// `unknown_chain`.
    pub fn chain_index(&self, name: &str) -> Result<usize, RigGraphError> {
        self.chains
            .iter()
            .position(|c| c.name == name)
            .ok_or_else(|| RigGraphError::UnknownChain(name.to_string()))
    }

    /// The index of a constraint.
    ///
    /// # Errors
    ///
    /// `unknown_constraint`.
    pub fn constraint_index(&self, name: &str) -> Result<usize, RigGraphError> {
        self.constraints
            .iter()
            .position(|c| c.name == name)
            .ok_or_else(|| RigGraphError::UnknownConstraint(name.to_string()))
    }

    /// The index of a pose preset.
    ///
    /// # Errors
    ///
    /// `unknown_preset`.
    pub fn preset_index(&self, name: &str) -> Result<usize, RigGraphError> {
        self.presets
            .iter()
            .position(|p| p.name == name)
            .ok_or_else(|| RigGraphError::UnknownPreset(name.to_string()))
    }

    /// A control's world transform (rig space: position, rotation) on `pose`.
    ///
    /// # Errors
    ///
    /// `unknown_control` for an index out of range.
    pub fn control_world(&self, control: usize, pose: &Pose) -> Result<(Vec3, Quat), RigGraphError> {
        let c = self
            .controls
            .get(control)
            .ok_or_else(|| RigGraphError::UnknownControl(format!("#{control}")))?;
        let mut frames = Frames::default();
        frames.refresh(&self.skeleton, pose);
        Ok(frames.control_world(c))
    }

    /// Every control's world transform on `pose` (rig space), in document order, written into
    /// `out`: one forward-kinematics pass for all of them, where [`Self::control_world`] runs one
    /// per control.
    pub fn controls_world(&self, pose: &Pose, out: &mut Vec<(Vec3, Quat)>) {
        let mut frames = Frames::default();
        frames.refresh(&self.skeleton, pose);
        out.clear();
        out.extend(self.controls.iter().map(|c| frames.control_world(c)));
    }

    /// Switch a control between FK and IK without moving the pose (spec 104 § 6). The pose is
    /// read, never written: FK → IK returns the current control transform (an effector's
    /// target seed); IK → FK keeps the bound joint or chain's solved rotations as FK values.
    ///
    /// # Errors
    ///
    /// `unknown_control` for an index out of range.
    pub fn set_mode(
        &mut self,
        control: usize,
        mode: ControlMode,
        pose: &Pose,
    ) -> Result<ModeSwitch, RigGraphError> {
        let current = self
            .controls
            .get(control)
            .ok_or_else(|| RigGraphError::UnknownControl(format!("#{control}")))?;
        if current.mode == mode {
            return Ok(ModeSwitch::Unchanged);
        }
        let switch = match (current.binding, mode) {
            (CompiledBinding::IkEffector { .. } | CompiledBinding::Fk { .. }, ControlMode::Ik) => {
                let (translation, rotation) = self.control_world(control, pose)?;
                ModeSwitch::ToIk {
                    translation,
                    rotation,
                }
            }
            (CompiledBinding::IkEffector { chain }, ControlMode::Fk) => ModeSwitch::ToFk {
                joints: self.chains[chain].joints.joints.clone(),
            },
            (CompiledBinding::Fk { joint, .. }, ControlMode::Fk) => ModeSwitch::ToFk { joints: vec![joint] },
            _ => ModeSwitch::Unchanged,
        };
        self.controls[control].mode = mode;
        Ok(switch)
    }

    /// Write a preset's joints into `pose` (joints the preset does not list keep their values).
    ///
    /// # Errors
    ///
    /// `unknown_preset` for an index out of range.
    pub fn apply_preset(&self, preset: usize, pose: &mut Pose) -> Result<(), RigGraphError> {
        let p = self
            .presets
            .get(preset)
            .ok_or_else(|| RigGraphError::UnknownPreset(format!("#{preset}")))?;
        for &(joint, translation, rotation, scale) in &p.joints {
            let j = joint as usize;
            if j < pose.len() {
                pose.translations[j] = translation;
                pose.rotations[j] = rotation;
                pose.scales[j] = scale;
            }
        }
        Ok(())
    }
}

impl PosePreset {
    /// Capture every joint of `pose` (full local TRS) as a preset named `name`.
    #[must_use]
    pub fn capture(name: &str, source: PresetSource, skeleton: &Skeleton, pose: &Pose) -> PosePreset {
        let n = skeleton.len().min(pose.len());
        PosePreset {
            name: name.to_string(),
            source,
            joints: (0..n)
                .map(|j| PresetJoint {
                    joint: skeleton.joint_names[j].clone(),
                    rotation: pose.rotations[j],
                    translation: pose.translations[j],
                    scale: pose.scales[j],
                })
                .collect(),
        }
    }
}

/// World frames of a pose: object-space matrices (positions) and accumulated rotations.
#[derive(Clone, Debug, Default)]
pub(super) struct Frames {
    pub(super) globals: Vec<Mat4>,
    pub(super) rotations: Vec<Quat>,
}

impl Frames {
    /// Recompute both arrays from `pose` (no allocation once the buffers fit the skeleton).
    pub(super) fn refresh(&mut self, skeleton: &Skeleton, pose: &Pose) {
        skeleton.globals_into(pose, None, &mut self.globals);
        let n = skeleton.len();
        self.rotations.clear();
        self.rotations.resize(n, Quat::IDENTITY);
        for j in 0..n.min(pose.len()) {
            let local = pose.rotations[j];
            self.rotations[j] = match skeleton.parent_of(j) {
                Some(p) => det::quat_normalize(self.rotations[p] * local),
                None => local,
            };
        }
    }

    /// A joint's world position.
    pub(super) fn position(&self, joint: u32) -> Vec3 {
        self.globals
            .get(joint as usize)
            .map_or(Vec3::ZERO, |m| m.w_axis.truncate())
    }

    /// A joint's world rotation.
    pub(super) fn rotation(&self, joint: u32) -> Quat {
        self.rotations
            .get(joint as usize)
            .copied()
            .unwrap_or(Quat::IDENTITY)
    }

    /// A control's world transform.
    pub(super) fn control_world(&self, control: &CompiledControl) -> (Vec3, Quat) {
        match &control.space {
            CompiledSpace::Joint { joint, offset } => {
                let global = self
                    .globals
                    .get(*joint as usize)
                    .copied()
                    .unwrap_or(Mat4::IDENTITY);
                (
                    global.transform_point3(offset.translation),
                    det::quat_normalize(self.rotation(*joint) * offset.rotation),
                )
            }
            CompiledSpace::World(offset) => (offset.translation, offset.rotation),
        }
    }
}

/// `rotation` turned so its `axis` points from `from` at `to`, then (with `up`) twisted about
/// that direction so its `up` axis is as close as possible to rig-space +Y. A zero-length aim
/// or a degenerate axis leaves `rotation` unchanged.
pub(super) fn aim_rotation(rotation: Quat, from: Vec3, to: Vec3, axis: Vec3, up: Option<Vec3>) -> Quat {
    let dir = (to - from).normalize_or_zero();
    let axis_world = (rotation * axis).normalize_or_zero();
    if dir == Vec3::ZERO || axis_world == Vec3::ZERO {
        return rotation;
    }
    let mut aimed = det::quat_normalize(det::quat_from_rotation_arc(axis_world, dir) * rotation);
    if let Some(up) = up {
        let up_world = aimed * up;
        let a = (up_world - dir * up_world.dot(dir)).normalize_or_zero();
        let b = (Vec3::Y - dir * Vec3::Y.dot(dir)).normalize_or_zero();
        if a != Vec3::ZERO && b != Vec3::ZERO {
            aimed = det::quat_normalize(det::quat_from_rotation_arc(a, b) * aimed);
        }
    }
    aimed
}
