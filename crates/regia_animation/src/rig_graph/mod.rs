// SPDX-License-Identifier: MPL-2.0
//! Rig Graph: a document of posing controls over a skeleton, compiled once and solved by a pure,
//! deterministic pass (seed, FK, IK, constraints, mirror).
//!
//! Specification: `docs/specs/104-rig-graph.md` (ADR-10312, ADR-10651, ADR-10752). The module
//! adds no solver: chains solve with [`crate::ik::solve_two_bone_into`] and
//! [`crate::chain_ik::solve_chain`], unchanged.
//!
//! - [`RigGraphDocument`] is the in-memory document (controls, chains, constraints, mirror
//!   setup, pose presets), addressed by joint *names*. [`RigGraphDocument::validate`] runs the
//!   skeleton-free checks of spec 104 § 4.
//! - [`RigGraphDocument::compile`] resolves names against a [`Skeleton`](crate::skeleton::Skeleton) once and runs the
//!   skeleton checks, giving a [`CompiledRigGraph`].
//! - [`solve`] / [`solve_into`] run one solve pass over a working [`Pose`](crate::pose::Pose) (spec 104 § 5).
//! - [`JointMirror`] mirrors a whole local pose by sign flips only, so mirroring twice gives the
//!   input back bit for bit (spec 104 § 5.5).
//!
//! The module is runtime-safe and has no editor dependency (spec 104 § 8); the editor panel,
//! the `.riggraph.ron` file format and the `riggraph.*` agent methods build on it.
//!
//! Provenance: original code. FABRIK (Aristidou & Lasenby 2011) and CCD (Wang & Chen 1991) are
//! the engine's existing solvers; the mirror is a reflection conjugation (`R · L · R`) computed by
//! sign flips; constraint behavior follows public DCC rigging user documentation (behavior only).
//! See `docs/provenance.md`.

use regia_core::math::{Quat, Vec3};
use serde::{Deserialize, Serialize};

use crate::chain_ik::JointLimit;
pub use crate::graph::{ChainLimits, NamedJointLimit};
use crate::skeleton::LocalBind;

mod compile;
mod mirror;
mod solve;
mod validate;

pub use compile::{
    CompiledBinding, CompiledChain, CompiledConstraint, CompiledControl, CompiledPreset, CompiledRigGraph,
    CompiledSpace, ModeSwitch,
};
pub use mirror::{JointMirror, mirror_name};
pub use solve::{
    ChainResidual, ControlInput, RigInputs, RigSolveReport, RigSolveScratch, pose_hash, solve, solve_into,
};

/// The document version [`RigGraphDocument::default`] writes (spec 104 § 4: v1). The format
/// constant and its migrators belong to the `.riggraph.ron` loader.
const DOCUMENT_VERSION: u32 = 1;

/// Largest `iterations` a chain may ask for (spec 104 § 4 rule 5).
pub const MAX_CHAIN_ITERATIONS: u32 = 256;

/// Rig Graph default iteration count of a `Fabrik` or `Ccd` chain (spec 104 § 5 step 3).
pub const DEFAULT_CHAIN_ITERATIONS: u32 = 16;

/// Rig Graph default tolerance of a chain, meters (spec 104 § 5 step 3).
pub const DEFAULT_CHAIN_TOLERANCE: f32 = 1e-4;

/// A Rig Graph document: controls bound to the joints and chains of one skeleton, a constraint
/// stack, an optional mirror setup and named pose presets (spec 104 § 4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigGraphDocument {
    /// Document format version (1).
    pub format_version: u32,
    /// Mirror setup; `None` offers no mirroring.
    #[serde(default)]
    pub mirror: Option<MirrorSetup>,
    /// Named root→tip joint chains.
    #[serde(default)]
    pub chains: Vec<RigChain>,
    /// Controls, the only posing interface.
    #[serde(default)]
    pub controls: Vec<RigControl>,
    /// Constraints, evaluated after FK and IK in listed order.
    #[serde(default)]
    pub constraints: Vec<RigConstraint>,
    /// Named pose presets.
    #[serde(default)]
    pub poses: Vec<PosePreset>,
}

impl Default for RigGraphDocument {
    fn default() -> Self {
        RigGraphDocument {
            format_version: DOCUMENT_VERSION,
            mirror: None,
            chains: Vec::new(),
            controls: Vec::new(),
            constraints: Vec::new(),
            poses: Vec::new(),
        }
    }
}

/// The mirror plane and the name tokens that pair left and right joints (spec 104 § 5.5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MirrorSetup {
    /// Normal of the reflection plane through the skeleton origin.
    pub axis: MirrorAxis,
    /// Token pairs swapped all at once, each token matched only as a delimited segment
    /// (see [`mirror_name`]).
    pub pairs: Vec<(String, String)>,
}

/// A skeleton-root frame axis: the normal of the mirror plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirrorAxis {
    /// The YZ plane (normal +X): left and right of a character facing −Z.
    X,
    /// The XZ plane (normal +Y).
    Y,
    /// The XY plane (normal +Z).
    Z,
}

/// Which existing solver a chain runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RigSolverKind {
    /// Analytic two-bone IK ([`crate::ik::solve_two_bone_into`]); the chain has exactly three joints.
    TwoBone,
    /// FABRIK over any chain length ([`crate::chain_ik::solve_chain`]).
    Fabrik,
    /// Cyclic coordinate descent over any chain length ([`crate::chain_ik::solve_chain`]).
    Ccd,
}

/// A named root→tip parent chain of joints.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigChain {
    /// Chain name, unique in the document.
    pub name: String,
    /// First joint (it turns; its parent does not).
    pub root: String,
    /// Last joint, a descendant of `root`.
    pub tip: String,
    /// The solver.
    pub solver: RigSolverKind,
    /// Iteration cap in `1..=256`; `None` = [`DEFAULT_CHAIN_ITERATIONS`] (`TwoBone` runs one pass).
    #[serde(default)]
    pub iterations: Option<u32>,
    /// Tolerance in meters, finite and positive; `None` = [`DEFAULT_CHAIN_TOLERANCE`].
    #[serde(default)]
    pub tolerance: Option<f32>,
    /// Joint limits, the graph `ChainIK` node's shape. `TwoBone` ignores them.
    #[serde(default)]
    pub limits: Option<ChainLimits>,
}

impl RigChain {
    /// The iteration cap this chain solves with.
    #[must_use]
    pub fn effective_iterations(&self) -> u32 {
        match self.solver {
            RigSolverKind::TwoBone => 1,
            _ => self.iterations.unwrap_or(DEFAULT_CHAIN_ITERATIONS),
        }
    }

    /// The tolerance this chain solves with, meters.
    #[must_use]
    pub fn effective_tolerance(&self) -> f32 {
        self.tolerance.unwrap_or(DEFAULT_CHAIN_TOLERANCE)
    }
}

/// How a control draws (draw-only; the solve ignores it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlShape {
    /// No shape (an invisible pivot).
    Null,
    /// A wire box.
    Box,
    /// A wire sphere.
    Sphere,
    /// A circle.
    Circle,
    /// An arrow.
    Arrow,
}

/// The frame a control's rest transform is expressed in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ControlSpace {
    /// Relative to a joint's current world transform: control = joint · offset.
    Joint {
        /// The joint name.
        joint: String,
        /// Offset from the joint, in the joint's frame.
        offset: LocalBind,
    },
    /// Relative to the rig root (skeleton-root frame): control = offset.
    World(LocalBind),
}

/// What a control drives.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ControlBinding {
    /// Forward kinematics on one joint.
    Fk {
        /// The driven joint.
        joint: String,
        /// An FK drag may also move the joint (the skeleton's root always may).
        #[serde(default)]
        translate: bool,
    },
    /// The IK target of a chain.
    IkEffector {
        /// The chain name.
        chain: String,
    },
    /// The pole of a chain (always IK-side; its `mode` is ignored).
    IkPole {
        /// The chain name.
        chain: String,
    },
}

/// FK or IK posing of a control.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlMode {
    /// Forward kinematics.
    #[default]
    Fk,
    /// Inverse kinematics.
    Ik,
}

/// A named transform manipulator (spec 104 § 3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigControl {
    /// Control name, unique in the document.
    pub name: String,
    /// Draw shape.
    pub shape: ControlShape,
    /// Draw size at rest, meters.
    pub size: f32,
    /// Draw color hint, 0..1 rgb; `None` = theme default.
    #[serde(default)]
    pub color: Option<[f32; 3]>,
    /// The frame of the control's rest transform.
    pub space: ControlSpace,
    /// What the control drives.
    pub binding: ControlBinding,
    /// FK or IK (meaningful for `Fk` and `IkEffector` bindings).
    pub mode: ControlMode,
    /// The derived mirror partner (never authored; `None` or equal to the derived partner).
    #[serde(default)]
    pub mirror_of: Option<String>,
}

/// A constraint between two controls, applied after FK and IK in listed order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigConstraint {
    /// Constraint name, unique in the document.
    pub name: String,
    /// The constrained control.
    pub on: String,
    /// The relation and its target control.
    pub kind: ConstraintKind,
    /// Blend weight in `[0, 1]`.
    pub weight: f32,
    /// Disabled constraints are skipped.
    pub enabled: bool,
    /// Keep the rest offset between the two controls (captured at compile time).
    pub maintain_offset: bool,
}

/// The four constraint relations of spec 104 § 5 step 4.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ConstraintKind {
    /// Move the control's position to the target's.
    Point {
        /// Target control.
        target: String,
    },
    /// Rotate the control to the target's rotation.
    Orient {
        /// Target control.
        target: String,
    },
    /// Compose the target's transform before the control's own offset.
    Parent {
        /// Target control.
        target: String,
    },
    /// Rotate the control so its `axis` points at the target's position.
    Aim {
        /// Target control.
        target: String,
        /// The aiming axis in the control's frame (the engine convention is −Z).
        axis: Vec3,
        /// A control-frame axis kept as close as possible to rig-space +Y; `None` = the
        /// shortest-arc aim with no up rule.
        #[serde(default)]
        up: Option<Vec3>,
    },
}

impl ConstraintKind {
    /// The target control's name.
    #[must_use]
    pub fn target(&self) -> &str {
        match self {
            ConstraintKind::Point { target }
            | ConstraintKind::Orient { target }
            | ConstraintKind::Parent { target }
            | ConstraintKind::Aim { target, .. } => target,
        }
    }
}

/// A named pose preset: full local TRS per listed joint over a source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PosePreset {
    /// Preset name, unique in the document.
    pub name: String,
    /// What the preset was posed over.
    pub source: PresetSource,
    /// Local TRS per joint.
    pub joints: Vec<PresetJoint>,
}

/// The source a preset was posed over (presets store `Bind` or `Clip` only, spec 104 § 3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PresetSource {
    /// The skeleton's bind pose.
    Bind,
    /// A clip sampled at a time.
    Clip {
        /// Clip name.
        clip: String,
        /// Sample time, seconds.
        time: f32,
    },
}

/// One joint's local TRS in a preset.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetJoint {
    /// Joint name.
    pub joint: String,
    /// Local rotation.
    pub rotation: Quat,
    /// Local translation, meters.
    pub translation: Vec3,
    /// Local scale.
    pub scale: Vec3,
}

/// Why a Rig Graph document or a Rig Graph call was refused. [`RigGraphError::code`] gives the
/// lowercase agent error code of spec 104 § 9.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum RigGraphError {
    /// Two controls share a name.
    #[error("duplicate control {0:?}")]
    DuplicateControl(String),
    /// Two chains share a name.
    #[error("duplicate chain {0:?}")]
    DuplicateChain(String),
    /// Two chains share the same root and tip.
    #[error("chains {first:?} and {second:?} share root and tip")]
    DuplicateChainSpan {
        /// The earlier chain.
        first: String,
        /// The later chain.
        second: String,
    },
    /// A chain has a second `IkEffector` or a second `IkPole` control.
    #[error("chain {chain:?} has more than one {binding} control ({control:?})")]
    DuplicateBinding {
        /// The chain.
        chain: String,
        /// `IkEffector` or `IkPole`.
        binding: &'static str,
        /// The second control.
        control: String,
    },
    /// Two constraints share a name.
    #[error("duplicate constraint {0:?}")]
    DuplicateConstraint(String),
    /// Two pose presets share a name.
    #[error("duplicate pose preset {0:?}")]
    DuplicatePose(String),
    /// A name does not resolve to a control.
    #[error("unknown control {0:?}")]
    UnknownControl(String),
    /// A name does not resolve to a chain.
    #[error("unknown chain {0:?}")]
    UnknownChain(String),
    /// A name does not resolve to a constraint.
    #[error("unknown constraint {0:?}")]
    UnknownConstraint(String),
    /// A joint name is not in the skeleton.
    #[error("unknown joint {0:?}")]
    UnknownJoint(String),
    /// A name does not resolve to a pose preset.
    #[error("unknown pose preset {0:?}")]
    UnknownPreset(String),
    /// A chain's tip is not a descendant of its root.
    #[error("chain {chain:?}: {tip:?} is not a descendant of {root:?}")]
    ChainNotAChain {
        /// The chain.
        chain: String,
        /// Its root.
        root: String,
        /// Its tip.
        tip: String,
    },
    /// A `TwoBone` chain does not cover exactly three joints.
    #[error("chain {chain:?} is TwoBone but covers {joints} joints (needs 3)")]
    ChainNotTwoBone {
        /// The chain.
        chain: String,
        /// Its joint count.
        joints: usize,
    },
    /// The constraint graph has a cycle through this control.
    #[error("constraints form a cycle through control {0:?}")]
    CyclicConstraint(String),
    /// A setting is out of range.
    #[error("bad setting: {0}")]
    BadSetting(String),
    /// The mirror setup or a mirror partner is inconsistent.
    #[error("bad mirror: {0}")]
    BadMirror(String),
}

impl RigGraphError {
    /// The lowercase agent error code (spec 104 § 9).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            RigGraphError::DuplicateControl(_) => "duplicate_control",
            RigGraphError::DuplicateChain(_) => "duplicate_chain",
            RigGraphError::DuplicateChainSpan { .. } => "duplicate_chain_span",
            RigGraphError::DuplicateBinding { .. } => "duplicate_binding",
            RigGraphError::DuplicateConstraint(_) => "duplicate_constraint",
            RigGraphError::DuplicatePose(_) => "duplicate_pose",
            RigGraphError::UnknownControl(_) => "unknown_control",
            RigGraphError::UnknownChain(_) => "unknown_chain",
            RigGraphError::UnknownConstraint(_) => "unknown_constraint",
            RigGraphError::UnknownJoint(_) => "unknown_joint",
            RigGraphError::UnknownPreset(_) => "unknown_preset",
            RigGraphError::ChainNotAChain { .. } => "chain_not_a_chain",
            RigGraphError::ChainNotTwoBone { .. } => "chain_not_two_bone",
            RigGraphError::CyclicConstraint(_) => "cyclic_constraint",
            RigGraphError::BadSetting(_) => "bad_setting",
            RigGraphError::BadMirror(_) => "bad_mirror",
        }
    }
}

/// Every error code [`RigGraphError::code`] returns, in declaration order.
pub const RIG_GRAPH_ERROR_CODES: [&str; 16] = [
    "duplicate_control",
    "duplicate_chain",
    "duplicate_chain_span",
    "duplicate_binding",
    "duplicate_constraint",
    "duplicate_pose",
    "unknown_control",
    "unknown_chain",
    "unknown_constraint",
    "unknown_joint",
    "unknown_preset",
    "chain_not_a_chain",
    "chain_not_two_bone",
    "cyclic_constraint",
    "bad_setting",
    "bad_mirror",
];

/// The joint limit a chain gives `joint` (by name), `Free` without limits.
pub(crate) fn chain_limit(limits: Option<&ChainLimits>, joint: &str) -> JointLimit {
    limits.map_or(JointLimit::Free, |l| l.limit_of(joint))
}

// The `.riggraph.ron` v1 file format (spec 104 § 4).
mod format;
pub use format::*;
