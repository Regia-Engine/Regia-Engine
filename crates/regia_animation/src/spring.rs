// SPDX-License-Identifier: MPL-2.0
//! Spring bones: secondary motion for hair, cloth strips, tails and antennae (C3).
//!
//! A [`SpringBones`] component on a rig runs after the animation is evaluated (and after any
//! ragdoll blend) and before the pose reaches the joint entities and the skin palette: it
//! reads the animated pose, simulates the chain points and writes **joint rotations** back
//! into the pose. Joint translations change only for a chain that asks for it
//! ([`SpringChain::stretch`], [`SpringChain::root_travel`]); otherwise bone lengths stay the
//! animator's.
//!
//! The solver follows the behaviour of the VRM `springBone` extension (a chain hangs from an
//! animated parent; each joint is a point that is pulled back to its animated pose, damped,
//! pushed by gravity, kept at its bone length and pushed out of sphere and capsule colliders
//! on body bones), implemented as position-based Verlet integration:
//!
//! 1. free motion `next = cur + (cur - prev) * (1 - damping) + gravity * dt²`;
//! 2. shape matching: `next = lerp(next, target, stiffness)`, where `target` is the pose the
//!    animation (plus the already-moved parent joints) asks for, so `stiffness = 1` keeps the
//!    animated pose and `0` leaves the chain free;
//! 3. a bone-length constraint, collider push-out, and the length constraint again.
//!
//! Optional parts of a chain, all off by default:
//!
//! - **Tuning** ([`SpringTuning`]) replaces steps 1 and 2 by the exact solution of a damped
//!   oscillator over one step, given as a frequency and a damping ratio. The damping acts on world
//!   motion, like `damping` does, so a steadily moving rig keeps a lag of `2ζ/ω` times its speed.
//! - **Stretch** turns the length constraint into a band around the bone length.
//! - **Root travel** gives the first joint a spring of its own around its animated position. It is
//!   simulated relative to that position and driven by changes of its velocity, so it answers
//!   starts, stops and turns and does not lag in steady motion.
//! - **Impulses** ([`SpringBones::apply_impulse`]) change the velocity of the simulated joints.
//!
//! The simulation runs in **world space** (rig `Transform` times the pose), so moving the rig
//! drags the chain and a turn makes it swing, with a **fixed internal step**
//! ([`SpringBoneSetup::step_hz`], 60 Hz by default): a frame accumulates its delta and runs
//! `floor(accumulated / step)` substeps (at most [`MAX_SUBSTEPS`]; the rest of the backlog
//! stays in the accumulator and drains over later frames, clamped at one second or one step,
//! whichever is longer), all against that frame's animated pose. The result depends on the
//! number of steps, not on the frame rate. The step counts are exact, so two runs of one frame
//! sequence are bit-identical.
//!
//! Level of detail ([`SpringLod`], distance to [`crate::AnimLodCamera`]): beyond
//! `reduced_distance` the step drops to `reduced_step_hz`; beyond `freeze_distance` the rig
//! shows the plain animation and the chain re-seeds from the pose when it comes back.
//!
//! Authoring: a `.spring.ron` document ([`SpringBoneSetup`], `docs/formats/spring-ron.md`).
//! Joints are named, so one setup binds to any skeleton that has the joints.

use std::collections::BTreeMap;

use regia_core::math::{Mat3, Mat4, Quat, Vec3, det};
use regia_ecs::prelude::*;
use regia_scene::Transform;
use serde::{Deserialize, Serialize};

use crate::clip::AnimationClip;
use crate::pose::Pose;
use crate::skeleton::{LocalBind, Skeleton};
use crate::twist::swing_twist;

/// The `.spring.ron` format version. Version 1 is the first freeze. Version 2 adds optional
/// per-joint angle limits ([`SpringChain::joint_limits`], ADR-15797) and the optional
/// [`SpringChain::tuning`], [`SpringChain::stretch`] and [`SpringChain::root_travel`] (ADR-16722).
pub const SPRING_FORMAT_VERSION: u32 = 2;

/// The most substeps one frame runs; the rest of a longer hitch stays in the accumulator and
/// drains over later frames (clamped at one second or one step, whichever is longer).
pub const MAX_SUBSTEPS: u32 = 8;

/// Default checkpoint interval in fixed simulation steps (0.5 s at 60 Hz) for seek-deterministic
/// spring evaluation (ADR-15347).
pub const DEFAULT_CHECKPOINT_INTERVAL: u64 = 30;

/// Default maximum memory budget in bytes for cached seek checkpoints on one [`SpringBones`]
/// instance (4 MiB, ADR-15347).
pub const DEFAULT_MAX_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// Default maximum simulation step index simulated from `t = 0` during a seek (1 hour at 60 Hz,
/// ADR-15347).
pub const DEFAULT_MAX_SIM_STEPS: u64 = 3600 * 60;

/// Step-boundary snap tolerance in fixed-step units used by [`step_index_at`] so accumulated
/// frame deltas and nanosecond `Duration` rounding at 30, 60 and 144 fps land on the same step
/// at shared instants.
const STEP_SNAP_EPSILON: f64 = 1e-5;

/// The lowest [`SpringTuning::frequency_hz`] a chain runs; a smaller value runs as this one.
pub const MIN_SPRING_FREQUENCY_HZ: f32 = 0.01;

/// The highest [`SpringTuning::damping_ratio`].
pub const MAX_SPRING_DAMPING_RATIO: f32 = 100.0;

/// The highest [`SpringChain::stretch`]: a bone always keeps a tenth of its length, so its
/// direction stays defined.
pub const MAX_SPRING_STRETCH: f32 = 0.9;

/// The largest velocity change, in m/s, that impulses can add to one joint between two fixed
/// steps ([`SpringBones::apply_impulse`]).
pub const MAX_SPRING_IMPULSE: f32 = 1000.0;

fn default_stiffness() -> f32 {
    0.2
}
fn default_damping() -> f32 {
    0.1
}
fn default_gravity_dir() -> Vec3 {
    Vec3::NEG_Y
}
fn default_gravity_power() -> f32 {
    0.0
}
fn default_hit_radius() -> f32 {
    0.0
}
fn default_true() -> bool {
    true
}
fn default_step_hz() -> f32 {
    60.0
}
fn default_reduced_hz() -> f32 {
    30.0
}

/// The collision shape of a [`SpringCollider`], in the space of its joint.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub enum ColliderShape {
    /// A sphere at the collider's offset.
    Sphere {
        /// Radius in metres.
        radius: f32,
    },
    /// A capsule from the offset to `tail` (both in the joint's local frame).
    Capsule {
        /// Radius in metres.
        radius: f32,
        /// The other end of the capsule's axis, joint-local.
        tail: Vec3,
    },
}

/// A collider on a body bone that chain joints are pushed out of (VRM springBone collider).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SpringCollider {
    /// Name chains refer to.
    pub name: String,
    /// The joint the collider rides (animated; use a body bone, not a simulated one).
    pub joint: String,
    /// Offset of the shape's origin in the joint's local frame, metres.
    #[serde(default)]
    pub offset: Vec3,
    /// The shape.
    pub shape: ColliderShape,
}

/// A spring described by how it moves instead of by per-step fractions: how often it swings and
/// how fast the swing dies out.
///
/// The solver samples the exact motion of the damped oscillator `x'' + 2ζω x' + ω² x = 0`
/// (`ω = 2π · frequency_hz`, `ζ = damping_ratio`) at the fixed step, so the same numbers give the
/// same motion at every step rate and in the reduced distance tier. Under gravity `g` a joint
/// sags by `g / ω²`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct SpringTuning {
    /// Undamped swings per second. A quarter of the step rate in use is the upper limit (15 Hz at
    /// the default 60 Hz step), and [`MIN_SPRING_FREQUENCY_HZ`] the lower one.
    pub frequency_hz: f32,
    /// Damping ratio: `0` swings forever, below `1` overshoots and settles, `1` returns as fast
    /// as possible without overshoot, above `1` creeps back. At most [`MAX_SPRING_DAMPING_RATIO`].
    pub damping_ratio: f32,
}

/// Optional angle limits for one named joint of a [`SpringChain`] (format v2, ADR-15797).
///
/// All angles are in radians, measured relative to the joint's animated rest orientation. `None`
/// leaves the corresponding degree of freedom unconstrained.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SpringJointLimit {
    /// Name of the joint in the owning [`SpringChain::joints`].
    pub joint: String,
    /// Optional cone half-angle limit in radians (`0..=PI`). `None` leaves swing unconstrained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cone_half_angle: Option<f32>,
    /// Optional minimum twist angle about the bone axis in radians (`-PI..=PI`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub twist_min: Option<f32>,
    /// Optional maximum twist angle about the bone axis in radians (`-PI..=PI`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub twist_max: Option<f32>,
}

/// One spring chain: `joints` run root to tip, each the child of the one before. The root keeps
/// its animated position (it hangs from the animated parent) unless `root_travel` lets it move,
/// and is rotated to follow the next joint; every later joint is simulated.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SpringChain {
    /// Chain name (the agent addresses chains by it).
    pub name: String,
    /// Joint names, root first. At least two, each the child of the previous.
    pub joints: Vec<String>,
    /// Fraction `0..=1` of the distance to the animated pose recovered per fixed step. `1`
    /// keeps the pose exactly; `0` is a free rope.
    #[serde(default = "default_stiffness")]
    pub stiffness: f32,
    /// Fraction `0..=1` of the velocity lost per fixed step (VRM `dragForce`).
    #[serde(default = "default_damping")]
    pub damping: f32,
    /// World direction gravity pulls in (normalized on use).
    #[serde(default = "default_gravity_dir")]
    pub gravity_dir: Vec3,
    /// Gravity acceleration in m/s² (9.81 is Earth's; `0` disables gravity). VRM's
    /// `gravityPower` is not in these units: scale on import.
    #[serde(default = "default_gravity_power")]
    pub gravity_power: f32,
    /// Radius of each simulated joint for collisions, metres (VRM `hitRadius`).
    #[serde(default = "default_hit_radius")]
    pub hit_radius: f32,
    /// Names of the [`SpringCollider`]s this chain collides with.
    #[serde(default)]
    pub colliders: Vec<String>,
    /// A disabled chain shows its animation.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional per-joint angle limits (format v2, ADR-15797). Empty by default (unconstrained).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joint_limits: Vec<SpringJointLimit>,
    /// Frequency and damping ratio. When set, it replaces `stiffness` and `damping`, which then
    /// have no effect; `None` runs the per-step fractions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuning: Option<SpringTuning>,
    /// Fraction `0..=`[`MAX_SPRING_STRETCH`] of its animated length each bone may lengthen or
    /// shorten by. `0` keeps bone lengths; above it the joints' translations are written too.
    #[serde(default)]
    pub stretch: f32,
    /// How far, in world metres, the chain's first joint may leave its animated position. `0`
    /// pins it; above it the first joint is a spring of its own that reacts to changes of the
    /// rig's velocity, to gravity and to impulses.
    #[serde(default)]
    pub root_travel: f32,
}

impl Default for SpringChain {
    fn default() -> Self {
        SpringChain {
            name: String::new(),
            joints: Vec::new(),
            stiffness: default_stiffness(),
            damping: default_damping(),
            gravity_dir: default_gravity_dir(),
            gravity_power: default_gravity_power(),
            hit_radius: default_hit_radius(),
            colliders: Vec::new(),
            enabled: true,
            joint_limits: Vec::new(),
            tuning: None,
            stretch: 0.0,
            root_travel: 0.0,
        }
    }
}

/// Distance tiers for a rig's spring bones (distance from the rig to [`crate::AnimLodCamera`];
/// no camera resource means full rate).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct SpringLod {
    /// Beyond this distance the step rate drops to `reduced_step_hz`. `0` disables the tier.
    #[serde(default)]
    pub reduced_distance: f32,
    /// Fixed step rate of the reduced tier.
    #[serde(default = "default_reduced_hz")]
    pub reduced_step_hz: f32,
    /// Beyond this distance the chains freeze (the animation shows). `0` disables the tier.
    #[serde(default)]
    pub freeze_distance: f32,
}

impl Default for SpringLod {
    fn default() -> Self {
        SpringLod {
            reduced_distance: 0.0,
            reduced_step_hz: default_reduced_hz(),
            freeze_distance: 0.0,
        }
    }
}

/// The `.spring.ron` document: chains, colliders and the shared step settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SpringBoneSetup {
    /// Format version of this file.
    #[serde(default)]
    pub format_version: u32,
    /// Fixed internal step rate in Hz.
    #[serde(default = "default_step_hz")]
    pub step_hz: f32,
    /// Distance tiers.
    #[serde(default)]
    pub lod: SpringLod,
    /// The chains.
    #[serde(default)]
    pub chains: Vec<SpringChain>,
    /// The colliders chains may refer to.
    #[serde(default)]
    pub colliders: Vec<SpringCollider>,
}

impl Default for SpringBoneSetup {
    fn default() -> Self {
        SpringBoneSetup {
            format_version: SPRING_FORMAT_VERSION,
            step_hz: default_step_hz(),
            lod: SpringLod::default(),
            chains: Vec::new(),
            colliders: Vec::new(),
        }
    }
}

/// Errors loading a `.spring.ron`.
#[derive(Debug, thiserror::Error)]
pub enum SpringError {
    /// RON syntax or shape error.
    #[error("spring RON: {0}")]
    Ron(#[from] ron::error::SpannedError),
    /// RON write error.
    #[error("spring RON write: {0}")]
    RonWrite(#[from] ron::Error),
    /// The file is newer than this engine.
    #[error("spring format version {0} is unknown (current is {SPRING_FORMAT_VERSION})")]
    UnknownVersion(u32),
    /// The document is malformed.
    #[error("invalid spring document: {0}")]
    Invalid(String),
}

/// `from` versions of the registered migrations (v1 → v2, ADR-15797 and ADR-16722).
#[must_use]
pub fn spring_migration_sources() -> Vec<u32> {
    vec![1]
}

/// Migrates `.spring.ron` text of any supported version to [`SPRING_FORMAT_VERSION`]
/// (`regia upgrade-project`). A v1 file has none of the fields that version 2 added, and their
/// defaults keep its motion.
///
/// # Errors
///
/// The errors of [`SpringBoneSetup::from_ron_str`] and [`SpringBoneSetup::to_ron_string`].
pub fn migrate_spring(text: &str) -> Result<String, SpringError> {
    SpringBoneSetup::from_ron_str(text)?.to_ron_string()
}

/// The serde field-list fingerprint of the format (for `cargo xtask check-formats`).
#[must_use]
pub fn spring_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names};
    join_field_lists(&[
        serde_field_names::<SpringBoneSetup>(),
        serde_field_names::<SpringChain>(),
        serde_field_names::<SpringJointLimit>(),
        serde_field_names::<SpringTuning>(),
        serde_field_names::<SpringCollider>(),
        serde_field_names::<SpringLod>(),
        serde_variant_names::<ColliderShape>(),
    ])
}

impl SpringBoneSetup {
    /// Parses `.spring.ron` text: peeks the version (newer or zero is rejected), checks v1
    /// documents do not carry v2 fields, migrates to [`SPRING_FORMAT_VERSION`], and validates.
    ///
    /// # Errors
    ///
    /// Syntax errors, unknown versions, fields newer than the document's version, structurally
    /// invalid chains, limits or colliders.
    pub fn from_ron_str(text: &str) -> Result<Self, SpringError> {
        let version = regia_core::version::peek_ron_version(text)
            .map_err(|e| SpringError::Invalid(format!("cannot read format_version: {e}")))?;
        if version == 0 || version > SPRING_FORMAT_VERSION {
            return Err(SpringError::UnknownVersion(version));
        }
        let mut setup: SpringBoneSetup = ron::from_str(text)?;
        if version < 2 && setup.chains.iter().any(|c| !c.joint_limits.is_empty()) {
            return Err(SpringError::Invalid(
                "a v1 spring document has `joint_limits`, which format version 2 added; \
                 fix its `format_version`"
                    .into(),
            ));
        }
        let has_extras = |c: &SpringChain| c.tuning.is_some() || c.stretch != 0.0 || c.root_travel != 0.0;
        if version < 2 && setup.chains.iter().any(has_extras) {
            return Err(SpringError::Invalid(
                "`tuning`, `stretch` and `root_travel` need format version 2; \
                 fix the document's `format_version`"
                    .into(),
            ));
        }
        setup.format_version = SPRING_FORMAT_VERSION;
        setup.validate()?;
        Ok(setup)
    }

    /// Serializes at the current version.
    ///
    /// # Errors
    ///
    /// Serialization failure.
    pub fn to_ron_string(&self) -> Result<String, SpringError> {
        let mut setup = self.clone();
        setup.format_version = SPRING_FORMAT_VERSION;
        let pretty = regia_core::ron_pretty();
        Ok(ron::ser::to_string_pretty(&setup, pretty)?)
    }

    /// Checks names, counts and ranges that do not need a skeleton.
    ///
    /// # Errors
    ///
    /// The first problem: a chain with fewer than two joints or no name, duplicate chain or
    /// collider names, a chain referring to a collider that is not defined, a non-finite or
    /// non-positive step rate, a tuning, stretch or root travel outside its range.
    pub fn validate(&self) -> Result<(), SpringError> {
        let bad = |m: String| Err(SpringError::Invalid(m));
        let positive = |hz: f32| hz.is_finite() && hz > 0.0;
        if !positive(self.step_hz) || !positive(self.lod.reduced_step_hz) {
            return bad("step rates must be finite and positive".into());
        }
        if !self.lod.reduced_distance.is_finite()
            || self.lod.reduced_distance < 0.0
            || !self.lod.freeze_distance.is_finite()
            || self.lod.freeze_distance < 0.0
        {
            return bad("lod distances must be finite and non-negative".into());
        }
        for (i, c) in self.colliders.iter().enumerate() {
            if c.name.is_empty() || self.colliders[..i].iter().any(|o| o.name == c.name) {
                return bad(format!("collider name {:?} is empty or duplicated", c.name));
            }
            if c.joint.is_empty() {
                return bad(format!("collider {:?} joint name must not be empty", c.name));
            }
            if !c.offset.is_finite() {
                return bad(format!("collider {:?} offset must be finite", c.name));
            }
            match c.shape {
                ColliderShape::Sphere { radius } => {
                    if !radius.is_finite() || radius < 0.0 {
                        return bad(format!(
                            "collider {:?} sphere radius {radius} must be finite and non-negative",
                            c.name
                        ));
                    }
                }
                ColliderShape::Capsule { radius, tail } => {
                    if !radius.is_finite() || radius < 0.0 {
                        return bad(format!(
                            "collider {:?} capsule radius {radius} must be finite and non-negative",
                            c.name
                        ));
                    }
                    if !tail.is_finite() {
                        return bad(format!("collider {:?} capsule tail must be finite", c.name));
                    }
                }
            }
        }
        for (i, chain) in self.chains.iter().enumerate() {
            if chain.name.is_empty() || self.chains[..i].iter().any(|o| o.name == chain.name) {
                return bad(format!("chain name {:?} is empty or duplicated", chain.name));
            }
            if !chain.stiffness.is_finite()
                || !(0.0..=1.0).contains(&chain.stiffness)
                || !chain.damping.is_finite()
                || !(0.0..=1.0).contains(&chain.damping)
            {
                return bad(format!(
                    "chain {:?} stiffness and damping must be finite and in 0..=1",
                    chain.name
                ));
            }
            if !chain.gravity_dir.is_finite() || !chain.gravity_power.is_finite() {
                return bad(format!(
                    "chain {:?} gravity_dir and gravity_power must be finite",
                    chain.name
                ));
            }
            if !chain.hit_radius.is_finite() || chain.hit_radius < 0.0 {
                return bad(format!(
                    "chain {:?} hit_radius {} must be finite and non-negative",
                    chain.name, chain.hit_radius
                ));
            }
            if let Some(t) = chain.tuning
                && !(positive(t.frequency_hz) && (0.0..=MAX_SPRING_DAMPING_RATIO).contains(&t.damping_ratio))
            {
                return bad(format!(
                    "chain {:?} tuning needs a positive frequency_hz and a damping_ratio in \
                     0..={MAX_SPRING_DAMPING_RATIO}",
                    chain.name
                ));
            }
            if !(0.0..=MAX_SPRING_STRETCH).contains(&chain.stretch) {
                return bad(format!(
                    "chain {:?} stretch must be in 0..={MAX_SPRING_STRETCH}",
                    chain.name
                ));
            }
            if !chain.root_travel.is_finite() || chain.root_travel < 0.0 {
                return bad(format!(
                    "chain {:?} root_travel must be finite and at least 0",
                    chain.name
                ));
            }
            if chain.joints.len() < 2 {
                return bad(format!("chain {:?} needs at least two joints", chain.name));
            }
            for (j, name) in chain.joints.iter().enumerate() {
                if name.is_empty() || chain.joints[..j].iter().any(|o| o == name) {
                    return bad(format!(
                        "chain {:?} joint name {name:?} is empty or duplicated",
                        chain.name
                    ));
                }
            }
            for name in &chain.colliders {
                if !self.colliders.iter().any(|c| &c.name == name) {
                    return bad(format!(
                        "chain {:?} refers to unknown collider {name:?}",
                        chain.name
                    ));
                }
            }
            for (k, limit) in chain.joint_limits.iter().enumerate() {
                if limit.joint.is_empty()
                    || chain.joint_limits[..k]
                        .iter()
                        .any(|other| other.joint == limit.joint)
                {
                    return bad(format!(
                        "chain {:?}: joint_limits joint {:?} is empty or duplicated",
                        chain.name, limit.joint
                    ));
                }
                if !chain.joints.iter().any(|j| j == &limit.joint) {
                    return bad(format!(
                        "chain {:?}: joint_limits refers to joint {:?}, which is not in chain joints",
                        chain.name, limit.joint
                    ));
                }
                if let Some(cone) = limit.cone_half_angle
                    && !(0.0..=std::f32::consts::PI).contains(&cone)
                {
                    return bad(format!(
                        "chain {:?} joint {:?}: cone_half_angle {cone} must be finite and in 0..=PI",
                        chain.name, limit.joint
                    ));
                }
                if let Some(min) = limit.twist_min
                    && !(-std::f32::consts::PI..=std::f32::consts::PI).contains(&min)
                {
                    return bad(format!(
                        "chain {:?} joint {:?}: twist_min {min} must be finite and in -PI..=PI",
                        chain.name, limit.joint
                    ));
                }
                if let Some(max) = limit.twist_max
                    && !(-std::f32::consts::PI..=std::f32::consts::PI).contains(&max)
                {
                    return bad(format!(
                        "chain {:?} joint {:?}: twist_max {max} must be finite and in -PI..=PI",
                        chain.name, limit.joint
                    ));
                }
                if let (Some(min), Some(max)) = (limit.twist_min, limit.twist_max)
                    && min > max
                {
                    return bad(format!(
                        "chain {:?} joint {:?}: twist_min ({min}) exceeds twist_max ({max})",
                        chain.name, limit.joint
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Sanitized per-joint angle limits resolved alongside [`ChainRuntime::joints`].
#[derive(Clone, Copy, Debug, Default)]
struct ResolvedJointLimit {
    cone_half_angle: Option<f32>,
    twist_min: Option<f32>,
    twist_max: Option<f32>,
}

impl ResolvedJointLimit {
    fn from_authored(limit: &SpringJointLimit) -> Self {
        let cone_half_angle = limit
            .cone_half_angle
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, std::f32::consts::PI));
        let mut twist_min = limit
            .twist_min
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(-std::f32::consts::PI, std::f32::consts::PI));
        let mut twist_max = limit
            .twist_max
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(-std::f32::consts::PI, std::f32::consts::PI));
        if let (Some(min), Some(max)) = (twist_min, twist_max)
            && min > max
        {
            twist_min = Some(max);
            twist_max = Some(min);
        }
        Self {
            cone_half_angle,
            twist_min,
            twist_max,
        }
    }

    fn has_twist(self) -> bool {
        self.twist_min.is_some() || self.twist_max.is_some()
    }

    fn is_active(self) -> bool {
        self.cone_half_angle.is_some() || self.has_twist()
    }
}

/// Runtime state of one chain.
#[derive(Clone, Debug, Default)]
struct ChainRuntime {
    /// Chains may share a joint path while receiving independent impulses.
    name: String,
    /// Resolved joint ids, root first (empty when the chain could not be bound).
    joints: Vec<u32>,
    /// Resolved collider indices into the setup.
    colliders: Vec<usize>,
    /// Resolved per-joint angle limits parallel to `joints` (empty when the chain has no limits).
    limits: Vec<ResolvedJointLimit>,
    /// Current and previous world positions of every chain joint (index 0 is the root and is
    /// overwritten each stepping frame by the animated position plus `root_offset`).
    cur: Vec<Vec3>,
    prev: Vec<Vec3>,
    seeded: bool,
    /// Velocity change waiting for the next fixed step, one per joint.
    kick: Vec<Vec3>,
    /// The root's animated world position when it was last simulated.
    anim_root: Vec3,
    /// Current and previous distance of the root from its animated position (`root_travel`).
    root_offset: Vec3,
    root_offset_prev: Vec3,
    /// Simulated frames since the last seed, up to 2. The first `root_velocity` after a seed may
    /// span the jump that caused it, so velocity changes count from the third frame.
    root_samples: u8,
    /// The root's world velocity between its last two simulated positions, m/s: a root moving
    /// fast but steadily is not a teleport.
    root_velocity: Vec3,
    /// Seconds since the root was last simulated (`cur[0]` written).
    since_root: f32,
}

impl ChainRuntime {
    /// Puts every point at rest on the animated pose. The root velocity is kept: it predicts a
    /// fast rig across the jump.
    fn seed(&mut self, world_pos: &[Vec3]) {
        self.cur.clear();
        self.cur
            .extend(self.joints.iter().map(|&j| world_pos[j as usize]));
        self.prev.clone_from(&self.cur);
        self.kick.clear();
        self.kick.resize(self.joints.len(), Vec3::ZERO);
        self.anim_root = self.cur[0];
        self.root_offset = Vec3::ZERO;
        self.root_offset_prev = Vec3::ZERO;
        self.root_samples = 0;
        self.seeded = true;
    }
}

/// A collider placed in world space for this frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WorldCollider {
    pub(crate) a: Vec3,
    pub(crate) b: Vec3,
    pub(crate) radius: f32,
}

/// Settings controlling seek-deterministic spring simulation and bounded checkpoint caching on
/// [`SpringBones`] (ADR-15347).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpringSeekConfig {
    /// Save a simulation checkpoint every `N` fixed substeps (`>= 1`).
    pub checkpoint_interval: u64,
    /// Hard upper bound on total memory occupied by cached checkpoints on this instance, in bytes.
    pub max_cache_bytes: usize,
    /// Maximum simulation step index allowed from `t = 0`; larger times clamp deterministically.
    pub max_sim_steps: u64,
}

impl Default for SpringSeekConfig {
    fn default() -> Self {
        Self {
            checkpoint_interval: DEFAULT_CHECKPOINT_INTERVAL,
            max_cache_bytes: DEFAULT_MAX_CACHE_BYTES,
            max_sim_steps: DEFAULT_MAX_SIM_STEPS,
        }
    }
}

/// Snapshot of a [`SpringBones`] instance's seek-deterministic checkpoint cache and latest seek
/// diagnostics (ADR-15347).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SpringBakeReport {
    /// Canonical fixed simulation step rate in Hz used by seek-deterministic evaluation.
    pub step_hz: f32,
    /// Effective checkpoint interval in fixed simulation steps (`>= 1`).
    pub checkpoint_interval: u64,
    /// Configured hard memory ceiling for cached checkpoints, in bytes.
    pub max_cache_bytes: usize,
    /// Current memory occupied by cached checkpoints, in bytes (always `<= max_cache_bytes`).
    pub cached_bytes: usize,
    /// Number of distinct cached timeline or clip keys currently retained.
    pub timeline_count: usize,
    /// Total number of cached checkpoints across all retained timelines.
    pub checkpoint_count: usize,
    /// Cumulative checkpoints evicted to honor `max_cache_bytes`.
    pub evictions: u64,
    /// Timeline key of the most recent seek-deterministic evaluation, if any.
    pub active_timeline: Option<u64>,
    /// Simulation step index reached by the most recent seek-deterministic evaluation.
    pub current_step: u64,
    /// Simulation time in seconds corresponding to `current_step` (`current_step / step_hz`).
    pub current_sim_time: f64,
    /// Nearest earlier checkpoint step restored on the most recent seek (`None` when already at
    /// target, continuing forward from live state, or seeded from step `0`).
    pub last_restored_step: Option<u64>,
    /// Fixed simulation substeps executed during the most recent seek-deterministic evaluation.
    pub last_resim_steps: u64,
    /// Cumulative seek-deterministic evaluations performed on this instance.
    pub total_evaluations: u64,
    /// Cumulative evaluations that continued from live state or restored a cached checkpoint.
    pub cache_hits: u64,
    /// Cumulative evaluations that seeded fresh from step `0`.
    pub cache_misses: u64,
    /// Deterministic FNV-1a digest of every chain's simulated state (`cur`, `prev`, `root_velocity`).
    pub state_digest: u64,
}

/// Canonical fixed simulation step rate in Hz (falls back to 60 Hz when non-finite or `<= 0`).
#[must_use]
pub fn canonical_step_hz(step_hz: f32) -> f32 {
    if step_hz.is_finite() && step_hz > 0.0 {
        step_hz
    } else {
        default_step_hz()
    }
}

/// Exact simulation step index for timeline time `time_secs` at `step_hz`, clamped to
/// `0..=max_sim_steps`.
///
/// Negative or non-finite timestamps map to step `0`. Values within `1e-5` steps of an integer
/// tick snap to that tick so 30, 60 and 144 fps accumulations agree at shared instants.
#[must_use]
pub fn step_index_at(time_secs: f64, step_hz: f32, max_sim_steps: u64) -> u64 {
    if !time_secs.is_finite() || time_secs <= 0.0 {
        return 0;
    }
    let hz = f64::from(canonical_step_hz(step_hz));
    let raw = time_secs * hz;
    if !raw.is_finite() || raw <= 0.0 {
        return 0;
    }
    let step = (raw + STEP_SNAP_EPSILON).floor();
    if step >= max_sim_steps as f64 {
        max_sim_steps
    } else {
        step as u64
    }
}

/// Snap `time_secs` to the exact step timestamp when it sits within [`STEP_SNAP_EPSILON`] steps of
/// `target_step`, clamped to `[0.0, max_sim_steps / hz]`.
fn snap_eval_time(time_secs: f64, target_step: u64, step_hz: f32, max_sim_steps: u64) -> f64 {
    if !time_secs.is_finite() || time_secs <= 0.0 {
        return 0.0;
    }
    let hz = f64::from(canonical_step_hz(step_hz));
    let max_time = max_sim_steps as f64 / hz;
    let clamped = time_secs.clamp(0.0, max_time);
    let step_time = target_step as f64 / hz;
    if (clamped * hz - target_step as f64).abs() <= STEP_SNAP_EPSILON {
        step_time
    } else {
        clamped
    }
}

/// Deterministic FNV-1a 64-bit offset basis.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// Deterministic FNV-1a 64-bit prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv_bytes(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

fn fnv_u64(hash: &mut u64, value: u64) {
    fnv_bytes(hash, &value.to_le_bytes());
}

fn fnv_f32(hash: &mut u64, value: f32) {
    let bits = if value == 0.0 {
        0.0_f32.to_bits()
    } else {
        value.to_bits()
    };
    fnv_bytes(hash, &bits.to_le_bytes());
}

fn fnv_vec3(hash: &mut u64, value: Vec3) {
    fnv_f32(hash, value.x);
    fnv_f32(hash, value.y);
    fnv_f32(hash, value.z);
}

fn fnv_str(hash: &mut u64, value: &str) {
    fnv_u64(hash, value.len() as u64);
    fnv_bytes(hash, value.as_bytes());
}

/// Deterministic content hash of every simulation-relevant field in `setup`.
fn setup_fingerprint(setup: &SpringBoneSetup) -> u64 {
    let mut hash = FNV_OFFSET;
    fnv_f32(&mut hash, canonical_step_hz(setup.step_hz));
    fnv_u64(&mut hash, setup.chains.len() as u64);
    for chain in &setup.chains {
        fnv_str(&mut hash, &chain.name);
        fnv_u64(&mut hash, chain.joints.len() as u64);
        for joint in &chain.joints {
            fnv_str(&mut hash, joint);
        }
        fnv_f32(&mut hash, chain.stiffness);
        fnv_f32(&mut hash, chain.damping);
        fnv_vec3(&mut hash, chain.gravity_dir);
        fnv_f32(&mut hash, chain.gravity_power);
        fnv_f32(&mut hash, chain.hit_radius);
        fnv_u64(&mut hash, chain.colliders.len() as u64);
        for collider in &chain.colliders {
            fnv_str(&mut hash, collider);
        }
        fnv_u64(&mut hash, u64::from(chain.enabled));
        fnv_u64(&mut hash, chain.joint_limits.len() as u64);
        for limit in &chain.joint_limits {
            fnv_str(&mut hash, &limit.joint);
            for angle in [limit.cone_half_angle, limit.twist_min, limit.twist_max] {
                fnv_u64(&mut hash, u64::from(angle.is_some()));
                fnv_f32(&mut hash, angle.unwrap_or(0.0));
            }
        }
        let tuning = chain.tuning.map(|t| [t.frequency_hz, t.damping_ratio]);
        fnv_u64(&mut hash, u64::from(tuning.is_some()));
        for value in tuning.unwrap_or_default() {
            fnv_f32(&mut hash, value);
        }
        fnv_f32(&mut hash, chain.stretch);
        fnv_f32(&mut hash, chain.root_travel);
    }
    fnv_u64(&mut hash, setup.colliders.len() as u64);
    for collider in &setup.colliders {
        fnv_str(&mut hash, &collider.name);
        fnv_str(&mut hash, &collider.joint);
        fnv_vec3(&mut hash, collider.offset);
        match collider.shape {
            ColliderShape::Sphere { radius } => {
                fnv_u64(&mut hash, 1);
                fnv_f32(&mut hash, radius);
            }
            ColliderShape::Capsule { radius, tail } => {
                fnv_u64(&mut hash, 2);
                fnv_f32(&mut hash, radius);
                fnv_vec3(&mut hash, tail);
            }
        }
    }
    hash
}

/// Captured state of one chain at a checkpoint step. Pending impulses are not part of it: a step
/// on the timeline path leaves none.
#[derive(Clone, Debug, PartialEq)]
struct ChainCheckpoint {
    cur: Vec<Vec3>,
    prev: Vec<Vec3>,
    seeded: bool,
    anim_root: Vec3,
    root_offset: Vec3,
    root_offset_prev: Vec3,
    root_samples: u8,
    root_velocity: Vec3,
}

impl ChainCheckpoint {
    fn byte_size(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.cur.capacity().saturating_mul(std::mem::size_of::<Vec3>()))
            .saturating_add(self.prev.capacity().saturating_mul(std::mem::size_of::<Vec3>()))
    }
}

/// Captured state of every chain on a [`SpringBones`] instance at an exact simulation step.
#[derive(Clone, Debug, PartialEq)]
struct SpringCheckpoint {
    step: u64,
    chains: Vec<ChainCheckpoint>,
    bytes: usize,
}

impl SpringCheckpoint {
    fn capture(step: u64, runtime: &[ChainRuntime]) -> Self {
        let mut chains = Vec::with_capacity(runtime.len());
        let mut bytes = std::mem::size_of::<Self>();
        for rt in runtime {
            let mut cur = Vec::with_capacity(rt.cur.len());
            cur.extend_from_slice(&rt.cur);
            let mut prev = Vec::with_capacity(rt.prev.len());
            prev.extend_from_slice(&rt.prev);
            let cp = ChainCheckpoint {
                cur,
                prev,
                seeded: rt.seeded,
                anim_root: rt.anim_root,
                root_offset: rt.root_offset,
                root_offset_prev: rt.root_offset_prev,
                root_samples: rt.root_samples,
                root_velocity: rt.root_velocity,
            };
            bytes = bytes.saturating_add(cp.byte_size());
            chains.push(cp);
        }
        Self { step, chains, bytes }
    }

    fn restore_into(&self, runtime: &mut [ChainRuntime]) -> bool {
        if self.chains.len() != runtime.len() {
            return false;
        }
        for (saved, rt) in self.chains.iter().zip(runtime.iter_mut()) {
            rt.cur.clear();
            rt.cur.extend_from_slice(&saved.cur);
            rt.prev.clear();
            rt.prev.extend_from_slice(&saved.prev);
            rt.kick.clear();
            rt.kick.resize(saved.cur.len(), Vec3::ZERO);
            rt.seeded = saved.seeded;
            rt.anim_root = saved.anim_root;
            rt.root_offset = saved.root_offset;
            rt.root_offset_prev = saved.root_offset_prev;
            rt.root_samples = saved.root_samples;
            rt.root_velocity = saved.root_velocity;
            rt.since_root = 0.0;
        }
        true
    }
}

/// Checkpoints cached for one timeline/clip key, ordered deterministically by step index.
#[derive(Clone, Debug, Default)]
struct TimelineCache {
    checkpoints: BTreeMap<u64, SpringCheckpoint>,
    last_access: u64,
}

/// Bounded, deterministic checkpoint cache owned by [`SpringBones`].
#[derive(Clone, Debug, Default)]
struct SeekCache {
    config: SpringSeekConfig,
    /// `(skeleton_fingerprint, setup_fingerprint)` that all cached checkpoints match.
    valid_for: Option<(u64, u64)>,
    timelines: BTreeMap<u64, TimelineCache>,
    access_clock: u64,
    cached_bytes: usize,
    checkpoint_count: usize,
    evictions: u64,
    active_timeline: Option<u64>,
    current_step: u64,
    live_valid: bool,
    last_restored_step: Option<u64>,
    last_resim_steps: u64,
    total_evaluations: u64,
    cache_hits: u64,
    cache_misses: u64,
}

impl SeekCache {
    fn clear_entries(&mut self) {
        self.timelines.clear();
        self.cached_bytes = 0;
        self.checkpoint_count = 0;
        self.live_valid = false;
        self.active_timeline = None;
        self.current_step = 0;
        self.last_restored_step = None;
        self.last_resim_steps = 0;
    }

    fn ensure_valid_for(&mut self, skel_fp: u64, setup_fp: u64) {
        if self.valid_for != Some((skel_fp, setup_fp)) {
            self.clear_entries();
            self.valid_for = Some((skel_fp, setup_fp));
        }
    }

    fn set_config(&mut self, mut config: SpringSeekConfig) {
        config.checkpoint_interval = config.checkpoint_interval.max(1);
        self.config = config;
        self.enforce_budget(None);
    }

    fn touch(&mut self, timeline_id: u64) {
        self.access_clock = self.access_clock.wrapping_add(1);
        if let Some(track) = self.timelines.get_mut(&timeline_id) {
            track.last_access = self.access_clock;
        }
    }

    fn nearest_step(&self, timeline_id: u64, target_step: u64) -> Option<u64> {
        self.timelines
            .get(&timeline_id)?
            .checkpoints
            .range(..=target_step)
            .next_back()
            .map(|(&step, _)| step)
    }

    fn restore(&self, timeline_id: u64, step: u64, runtime: &mut [ChainRuntime]) -> bool {
        self.timelines
            .get(&timeline_id)
            .and_then(|t| t.checkpoints.get(&step))
            .is_some_and(|cp| cp.restore_into(runtime))
    }

    fn insert(&mut self, timeline_id: u64, cp: SpringCheckpoint) {
        let budget = self.config.max_cache_bytes;
        if cp.bytes > budget {
            return;
        }
        if let Some(track) = self.timelines.get_mut(&timeline_id)
            && let Some(old) = track.checkpoints.remove(&cp.step)
        {
            self.cached_bytes = self.cached_bytes.saturating_sub(old.bytes);
            self.checkpoint_count = self.checkpoint_count.saturating_sub(1);
        }
        while self.cached_bytes.saturating_add(cp.bytes) > budget {
            if !self.evict_one(Some(timeline_id)) {
                return;
            }
        }
        self.access_clock = self.access_clock.wrapping_add(1);
        let bytes = cp.bytes;
        let track = self.timelines.entry(timeline_id).or_default();
        track.last_access = self.access_clock;
        track.checkpoints.insert(cp.step, cp);
        self.cached_bytes = self.cached_bytes.saturating_add(bytes);
        self.checkpoint_count = self.checkpoint_count.saturating_add(1);
    }

    fn enforce_budget(&mut self, keep_timeline: Option<u64>) {
        let budget = self.config.max_cache_bytes;
        while self.cached_bytes > budget {
            if !self.evict_one(keep_timeline) {
                break;
            }
        }
    }

    /// Deterministically evict one checkpoint: first from the least-recently-used other timeline,
    /// then by thinning the smallest neighbor gap on the protected timeline so remaining
    /// checkpoints stay evenly spread across time.
    fn evict_one(&mut self, prefer_keep: Option<u64>) -> bool {
        // 1. Prefer evicting from the least-recently-used non-active timeline.
        let other_victim = self
            .timelines
            .iter()
            .filter(|&(&id, track)| Some(id) != prefer_keep && !track.checkpoints.is_empty())
            .min_by_key(|&(&id, track)| (track.last_access, id))
            .map(|(&id, _)| id);

        if let Some(victim_id) = other_victim {
            let mut empty = false;
            if let Some(track) = self.timelines.get_mut(&victim_id)
                && let Some((_, removed)) = track.checkpoints.pop_first()
            {
                self.cached_bytes = self.cached_bytes.saturating_sub(removed.bytes);
                self.checkpoint_count = self.checkpoint_count.saturating_sub(1);
                self.evictions = self.evictions.saturating_add(1);
                empty = track.checkpoints.is_empty();
            }
            if empty {
                self.timelines.remove(&victim_id);
            }
            return true;
        }

        // 2. Evict from the remaining (active) timeline by thinning the tightest interior span.
        let target_id = prefer_keep
            .filter(|id| self.timelines.get(id).is_some_and(|t| !t.checkpoints.is_empty()))
            .or_else(|| {
                self.timelines
                    .iter()
                    .find(|(_, t)| !t.checkpoints.is_empty())
                    .map(|(&id, _)| id)
            });

        let Some(target_id) = target_id else {
            return false;
        };

        let mut empty = false;
        if let Some(track) = self.timelines.get_mut(&target_id) {
            let victim_step = select_thinning_victim(&track.checkpoints);
            if let Some(step) = victim_step
                && let Some(removed) = track.checkpoints.remove(&step)
            {
                self.cached_bytes = self.cached_bytes.saturating_sub(removed.bytes);
                self.checkpoint_count = self.checkpoint_count.saturating_sub(1);
                self.evictions = self.evictions.saturating_add(1);
                empty = track.checkpoints.is_empty();
            }
        }
        if empty {
            self.timelines.remove(&target_id);
        }
        true
    }
}

/// Pick which checkpoint step to evict from one timeline:
/// - With `>= 3` checkpoints, pick the interior checkpoint whose removal leaves the smallest
///   merged step gap `(next - prev)` (ties broken by smallest step index), keeping checkpoints
///   uniformly distributed across the timeline.
/// - With `1` or `2` checkpoints, evict the earliest step (step `0` costs zero physics steps to
///   reseed, while retaining the later checkpoint saves more resimulation work).
fn select_thinning_victim(checkpoints: &BTreeMap<u64, SpringCheckpoint>) -> Option<u64> {
    let len = checkpoints.len();
    if len == 0 {
        return None;
    }
    if len < 3 {
        return checkpoints.keys().next().copied();
    }
    let mut best: Option<(u64, u64)> = None; // (merged_gap, step)
    let mut iter = checkpoints.keys().copied();
    let mut prev = iter.next()?;
    let mut cur = iter.next()?;
    for next in iter {
        let gap = next.saturating_sub(prev);
        match best {
            None => best = Some((gap, cur)),
            Some((best_gap, best_step)) if (gap, cur) < (best_gap, best_step) => {
                best = Some((gap, cur));
            }
            _ => {}
        }
        prev = cur;
        cur = next;
    }
    best.map(|(_, step)| step)
}

/// Deterministic FNV-1a hash of the skeleton's joint names and parents, or `None` when `parents`
/// is shorter than the joint list or a parent is not an earlier joint (such a skeleton cannot be
/// simulated).
fn skeleton_fingerprint(skeleton: &Skeleton) -> Option<u64> {
    if skeleton.parents.len() != skeleton.joint_names.len() {
        return None;
    }
    let mut hash = FNV_OFFSET;
    fnv_u64(&mut hash, skeleton.joint_names.len() as u64);
    for (i, (name, parent)) in skeleton.joint_names.iter().zip(&skeleton.parents).enumerate() {
        if parent.is_some_and(|p| p as usize >= i) {
            return None;
        }
        fnv_str(&mut hash, name);
        match *parent {
            Some(p) => {
                fnv_u64(&mut hash, 1);
                fnv_u64(&mut hash, u64::from(p));
            }
            None => fnv_u64(&mut hash, 0),
        }
    }
    Some(hash)
}

/// Spring bones on a rig. Add it next to the rig's `SkinnedMesh` and `Animator`.
#[derive(Component, Clone, Debug)]
pub struct SpringBones {
    setup: SpringBoneSetup,
    /// Master switch; a disabled component shows the plain animation.
    pub enabled: bool,
    runtime: Vec<ChainRuntime>,
    problems: Vec<String>,
    resolved_for: Option<u64>,
    accumulator: f64,
    frozen: bool,
    reduced: bool,
    steps_last_frame: u32,
    /// Bounded checkpoint cache and cursor for seek-deterministic simulation (ADR-15347).
    seek_cache: SeekCache,
    /// True when an external timeline driver (sequencer or render-out) already evaluated the
    /// seek-deterministic state for the current frame; `apply_animation` applies the stored chain
    /// state without advancing the real-time accumulator.
    seek_override: bool,
    /// Scratch reused across frames. Not part of the setup.
    globals: Vec<Mat4>,
    world_pos: Vec<Vec3>,
    world_rot: Vec<Quat>,
    collider_world: Vec<Option<WorldCollider>>,
    /// Collider joint ids resolved with the chains. `None` when the joint name is missing.
    collider_joints: Vec<Option<u32>>,
    out_rot: Vec<(u32, Quat)>,
    out_trans: Vec<(u32, Vec3)>,
    deltas: Vec<Quat>,
    scratch_pose: Pose,
}

impl SpringBones {
    /// Spring bones running `setup`.
    pub fn new(setup: SpringBoneSetup) -> Self {
        SpringBones {
            setup,
            enabled: true,
            runtime: Vec::new(),
            problems: Vec::new(),
            resolved_for: None,
            accumulator: 0.0,
            frozen: false,
            reduced: false,
            steps_last_frame: 0,
            seek_cache: SeekCache::default(),
            seek_override: false,
            globals: Vec::new(),
            world_pos: Vec::new(),
            world_rot: Vec::new(),
            collider_world: Vec::new(),
            collider_joints: Vec::new(),
            out_rot: Vec::new(),
            out_trans: Vec::new(),
            deltas: Vec::new(),
            scratch_pose: Pose::default(),
        }
    }

    /// The setup.
    pub fn setup(&self) -> &SpringBoneSetup {
        &self.setup
    }

    /// The setup, mutably. Chains that keep their name and joints keep their simulation state.
    pub fn setup_mut(&mut self) -> &mut SpringBoneSetup {
        self.resolved_for = None;
        self.seek_cache.live_valid = false;
        &mut self.setup
    }

    /// Forget the simulation: every chain re-seeds from the animated pose on the next frame
    /// (use after a teleport or a cut). Also clears cached seek checkpoints.
    pub fn reset(&mut self) {
        for chain in &mut self.runtime {
            chain.seeded = false;
        }
        self.accumulator = 0.0;
        self.seek_cache.clear_entries();
        self.seek_override = false;
    }

    /// Seek-deterministic simulation and checkpoint cache configuration (ADR-15347).
    #[must_use]
    pub fn seek_config(&self) -> SpringSeekConfig {
        self.seek_cache.config
    }

    /// Update seek-deterministic simulation and checkpoint cache settings.
    ///
    /// `checkpoint_interval` is clamped to at least `1`. If `max_cache_bytes` is smaller than the
    /// current cached size, checkpoints are evicted deterministically until the budget is met.
    pub fn set_seek_config(&mut self, config: SpringSeekConfig) {
        self.seek_cache.set_config(config);
    }

    /// Discard all cached seek checkpoints while keeping the current live runtime state.
    pub fn clear_seek_cache(&mut self) {
        self.seek_cache.clear_entries();
    }

    /// Snapshot of checkpoint cache occupancy, hit/miss counters, eviction count, latest seek
    /// telemetry and deterministic [`Self::state_digest`].
    #[must_use]
    pub fn bake_report(&self) -> SpringBakeReport {
        let hz = canonical_step_hz(self.setup.step_hz);
        SpringBakeReport {
            step_hz: hz,
            checkpoint_interval: self.seek_cache.config.checkpoint_interval.max(1),
            max_cache_bytes: self.seek_cache.config.max_cache_bytes,
            cached_bytes: self.seek_cache.cached_bytes,
            timeline_count: self.seek_cache.timelines.len(),
            checkpoint_count: self.seek_cache.checkpoint_count,
            evictions: self.seek_cache.evictions,
            active_timeline: self.seek_cache.active_timeline,
            current_step: self.seek_cache.current_step,
            current_sim_time: self.seek_cache.current_step as f64 / f64::from(hz),
            last_restored_step: self.seek_cache.last_restored_step,
            last_resim_steps: self.seek_cache.last_resim_steps,
            total_evaluations: self.seek_cache.total_evaluations,
            cache_hits: self.seek_cache.cache_hits,
            cache_misses: self.seek_cache.cache_misses,
            state_digest: self.state_digest(),
        }
    }

    /// Deterministic FNV-1a digest of every chain's simulated positions and root velocity, in
    /// `SpringBoneSetup::chains` order.
    #[must_use]
    pub fn state_digest(&self) -> u64 {
        let mut hash = FNV_OFFSET;
        fnv_u64(&mut hash, self.runtime.len() as u64);
        for rt in &self.runtime {
            fnv_u64(&mut hash, u64::from(rt.seeded));
            fnv_u64(&mut hash, rt.cur.len() as u64);
            for &p in &rt.cur {
                fnv_vec3(&mut hash, p);
            }
            fnv_u64(&mut hash, rt.prev.len() as u64);
            for &p in &rt.prev {
                fnv_vec3(&mut hash, p);
            }
            fnv_vec3(&mut hash, rt.root_velocity);
        }
        hash
    }

    /// Compute a deterministic timeline cache key for a named clip or sequence target.
    #[must_use]
    pub fn timeline_key(tag: &str, instance_salt: u64) -> u64 {
        let mut hash = FNV_OFFSET;
        fnv_str(&mut hash, tag);
        fnv_u64(&mut hash, instance_salt);
        hash
    }

    /// Mark whether an external timeline driver already solved this rig's spring state for the
    /// current frame (consumed by `apply_animation` so it writes the solved rotations without
    /// stepping the real-time accumulator).
    pub fn set_seek_override(&mut self, active: bool) {
        self.seek_override = active;
    }

    /// True when a timeline driver solved this rig's spring state for the current frame.
    #[must_use]
    pub fn has_seek_override(&self) -> bool {
        self.seek_override
    }

    /// Consume and return the seek-override flag for this frame.
    pub fn take_seek_override(&mut self) -> bool {
        std::mem::replace(&mut self.seek_override, false)
    }

    /// Why chains could not be bound to the skeleton (missing joints, a joint that is not a
    /// child of the previous one, unknown colliders); empty when everything bound.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }

    /// True when the rig is beyond the freeze distance (the animation shows).
    pub fn frozen(&self) -> bool {
        self.frozen
    }

    /// True when the rig runs the reduced step rate.
    pub fn reduced(&self) -> bool {
        self.reduced
    }

    /// Substeps run by the last [`SpringBones::update`].
    pub fn steps_last_frame(&self) -> u32 {
        self.steps_last_frame
    }

    /// True when the named chain bound to the skeleton (false before the first update).
    pub fn chain_bound(&self, chain: &str) -> bool {
        self.setup
            .chains
            .iter()
            .position(|c| c.name == chain)
            .and_then(|i| self.runtime.get(i))
            .is_some_and(|rt| !rt.joints.is_empty())
    }

    /// The world-space positions of a chain's joints, root first (empty before the first
    /// update, while frozen, or for an unbound chain).
    pub fn chain_positions(&self, chain: &str) -> Vec<Vec3> {
        let Some(index) = self.setup.chains.iter().position(|c| c.name == chain) else {
            return Vec::new();
        };
        match self.runtime.get(index) {
            Some(rt) if rt.seeded => rt.cur.clone(),
            _ => Vec::new(),
        }
    }

    /// Adds `velocity` (world space, m/s) to the simulated joints of the chain named `chain`, or
    /// of every chain with `None`: a hit, a landing, a shot's recoil. The next fixed step applies
    /// it, so a paused rig keeps it; impulses before that step add up to at most
    /// [`MAX_SPRING_IMPULSE`] per joint. The first joint takes part only with
    /// [`SpringChain::root_travel`], and movement along a bone shows only with
    /// [`SpringChain::stretch`]. [`SpringBones::evaluate_at_time`] drops a waiting impulse, because
    /// its state depends on the timeline alone.
    ///
    /// Returns the number of joints it reached: 0 for an unknown, unbound or disabled chain, a
    /// disabled or frozen component, before the first [`SpringBones::update`] and for a zero or
    /// non-finite velocity.
    pub fn apply_impulse(&mut self, chain: Option<&str>, velocity: Vec3) -> usize {
        self.push_impulse(chain, velocity, |_| 1.0)
    }

    /// [`SpringBones::apply_impulse`] on the joints within `radius` metres of the world point
    /// `center`: full strength at the center, falling linearly to zero at `radius`. Returns 0 when
    /// `center` or `radius` is not finite or `radius` is not positive.
    pub fn apply_impulse_at(
        &mut self,
        chain: Option<&str>,
        center: Vec3,
        radius: f32,
        velocity: Vec3,
    ) -> usize {
        if !center.is_finite() || !radius.is_finite() || radius <= 0.0 {
            return 0;
        }
        self.push_impulse(chain, velocity, |p| 1.0 - (p - center).length() / radius)
    }

    fn push_impulse(&mut self, chain: Option<&str>, velocity: Vec3, weight: impl Fn(Vec3) -> f32) -> usize {
        if !self.enabled || self.frozen || !velocity.is_finite() || velocity == Vec3::ZERO {
            return 0;
        }
        let mut reached = 0;
        for (setup, rt) in self.setup.chains.iter().zip(&mut self.runtime) {
            if !setup.enabled || !rt.seeded || chain.is_some_and(|name| name != setup.name) {
                continue;
            }
            let first = usize::from(root_travel(setup) == 0.0);
            for (point, kick) in rt.cur.iter().zip(&mut rt.kick).skip(first) {
                let share = weight(*point);
                // False for a NaN share: a point of a chain whose simulation went non-finite.
                if share > 0.0 {
                    *kick = clamp_impulse(*kick + clamp_impulse(velocity) * share);
                    reached += 1;
                }
            }
        }
        reached
    }

    /// Whether `resolve` last ran for exactly this skeleton (test hook).
    #[cfg(test)]
    fn is_resolved_for(&self, skeleton: &Skeleton) -> bool {
        self.resolved_for.is_some() && self.resolved_for == skeleton_fingerprint(skeleton)
    }

    fn resolve(&mut self, skeleton: &Skeleton) {
        let old = std::mem::take(&mut self.runtime);
        self.problems.clear();
        for chain in &self.setup.chains {
            let mut rt = ChainRuntime {
                name: chain.name.clone(),
                ..ChainRuntime::default()
            };
            let mut ok = true;
            let mut joints = Vec::with_capacity(chain.joints.len());
            for name in &chain.joints {
                match skeleton.joint_index(name) {
                    Some(j) => joints.push(j),
                    None => {
                        self.problems.push(format!(
                            "chain {:?}: joint {name:?} is not in the skeleton",
                            chain.name
                        ));
                        ok = false;
                    }
                }
            }
            if ok {
                for pair in joints.windows(2) {
                    if skeleton.parents[pair[1] as usize] != Some(pair[0]) {
                        self.problems.push(format!(
                            "chain {:?}: {:?} is not a child of {:?}",
                            chain.name,
                            skeleton.joint_names[pair[1] as usize],
                            skeleton.joint_names[pair[0] as usize]
                        ));
                        ok = false;
                    }
                }
            }
            for name in &chain.colliders {
                match self.setup.colliders.iter().position(|c| &c.name == name) {
                    Some(i) if skeleton.joint_index(&self.setup.colliders[i].joint).is_some() => {
                        rt.colliders.push(i);
                    }
                    Some(i) => self.problems.push(format!(
                        "chain {:?}: collider {name:?} rides {:?}, which is not in the skeleton",
                        chain.name, self.setup.colliders[i].joint
                    )),
                    None => self
                        .problems
                        .push(format!("chain {:?}: unknown collider {name:?}", chain.name)),
                }
            }
            if ok {
                rt.joints = joints;
                if !chain.joint_limits.is_empty() {
                    let mut resolved = vec![ResolvedJointLimit::default(); rt.joints.len()];
                    let mut any_active = false;
                    for limit in &chain.joint_limits {
                        if let Some(pos) = chain.joints.iter().position(|name| name == &limit.joint) {
                            let r = ResolvedJointLimit::from_authored(limit);
                            if r.is_active() {
                                resolved[pos] = r;
                                any_active = true;
                            }
                        }
                    }
                    if any_active {
                        rt.limits = resolved;
                    }
                }
                // Match by name and path so reordering overlapping chains preserves their state.
                if let Some(previous) = old
                    .iter()
                    .find(|o| o.name == rt.name && o.joints == rt.joints && o.seeded)
                {
                    rt.cur.clone_from(&previous.cur);
                    rt.prev.clone_from(&previous.prev);
                    rt.seeded = true;
                    rt.root_velocity = previous.root_velocity;
                    rt.since_root = previous.since_root;
                    rt.kick.clone_from(&previous.kick);
                    rt.anim_root = previous.anim_root;
                    rt.root_offset = previous.root_offset;
                    rt.root_offset_prev = previous.root_offset_prev;
                    rt.root_samples = previous.root_samples;
                }
            }
            self.runtime.push(rt);
        }
        self.collider_joints.clear();
        self.collider_joints.extend(
            self.setup
                .colliders
                .iter()
                .map(|c| skeleton.joint_index(&c.joint)),
        );
        self.resolved_for = skeleton_fingerprint(skeleton);
        // `resolve` runs once per skeleton change, so this logs each binding problem once.
        for problem in &self.problems {
            tracing::warn!(target: "regia_animation", "spring bones: {problem}");
        }
    }

    /// Run the springs over the animated `pose` (local, in place): step the simulation by
    /// `delta_secs` and write the resulting joint rotations, and translations for chains with
    /// [`SpringChain::stretch`] or [`SpringChain::root_travel`]. `rig` is the rig's world
    /// transform; `camera_distance` the distance to the LOD camera, if there is one.
    pub fn update(
        &mut self,
        skeleton: &Skeleton,
        pose: &mut Pose,
        rig: &Transform,
        delta_secs: f32,
        camera_distance: Option<f32>,
    ) {
        let _span = tracing::debug_span!("spring_bones").entered();
        self.steps_last_frame = 0;
        self.seek_cache.live_valid = false;
        if !self.enabled || self.setup.chains.is_empty() || pose.len() != skeleton.len() {
            return;
        }
        let lod = self.setup.lod;
        let distance = camera_distance.unwrap_or(0.0);
        self.frozen = lod.freeze_distance > 0.0 && distance > lod.freeze_distance;
        self.reduced = !self.frozen && lod.reduced_distance > 0.0 && distance > lod.reduced_distance;
        if self.frozen {
            for chain in &mut self.runtime {
                chain.seeded = false;
            }
            self.accumulator = 0.0;
            return;
        }
        // A hand-built or mutated skeleton can have short or out-of-order `parents`; skip it.
        let Some(fingerprint) = skeleton_fingerprint(skeleton) else {
            return;
        };
        // Joint indices are resolved by name, so a different skeleton of the same joint
        // count must re-resolve too.
        if self.resolved_for != Some(fingerprint) {
            self.resolve(skeleton);
        }

        // The animated pose in world space. A zero or non-finite rig or pose rotation (a
        // defaulted buffer) normalizes to NaN; it stands in as identity / the parent's rotation
        // so one bad quaternion cannot NaN every spring joint.
        let rig_rotation = unit_or(rig.rotation, Quat::IDENTITY);
        let rig_matrix = Mat4::from_scale_rotation_translation(rig.scale, rig_rotation, rig.translation);
        let joint_count = skeleton.len();
        reserve_spring(&mut self.globals, joint_count);
        skeleton.globals_into(pose, None, &mut self.globals);
        reserve_spring(&mut self.world_pos, joint_count);
        self.world_pos.clear();
        self.world_pos.extend(
            self.globals
                .iter()
                .map(|g| rig_matrix.transform_point3(g.w_axis.truncate())),
        );
        reserve_spring(&mut self.world_rot, joint_count);
        self.world_rot.clear();
        for (parent_of, rotation) in skeleton.parents.iter().zip(&pose.rotations).take(joint_count) {
            let parent = match *parent_of {
                Some(p) => self.world_rot[p as usize],
                None => rig_rotation,
            };
            self.world_rot.push(unit_or(parent * *rotation, parent));
        }
        if self.collider_joints.len() != self.setup.colliders.len() {
            self.collider_joints.clear();
            self.collider_joints.extend(
                self.setup
                    .colliders
                    .iter()
                    .map(|c| skeleton.joint_index(&c.joint)),
            );
        }
        reserve_spring(&mut self.collider_world, self.setup.colliders.len());
        self.collider_world.clear();
        for (c, joint) in self.setup.colliders.iter().zip(&self.collider_joints) {
            let Some(joint) = joint.map(|j| j as usize) else {
                self.collider_world.push(None);
                continue;
            };
            let at = |p: Vec3| self.world_pos[joint] + self.world_rot[joint] * (p * rig.scale);
            let (b, radius) = match c.shape {
                ColliderShape::Sphere { radius } => (c.offset, radius),
                ColliderShape::Capsule { radius, tail } => (tail, radius),
            };
            self.collider_world.push(Some(WorldCollider {
                a: at(c.offset),
                b: at(b),
                radius: radius * rig.scale.abs().max_element(),
            }));
        }

        let hz = if self.reduced {
            lod.reduced_step_hz
        } else {
            self.setup.step_hz
        };
        // A zero or non-finite rate would poison the accumulator; fall back to the default.
        let hz = if hz.is_finite() && hz > 0.0 {
            hz
        } else {
            default_step_hz()
        };
        let dt = 1.0 / f64::from(hz);
        // A hitch is caught up in later steps, not dropped: the excess stays in the
        // accumulator and drains at MAX_SUBSTEPS per call, so one 0.25 s frame and fifteen
        // 1/60 s frames run the same total number of substeps and reach the same pose when the
        // animated target did not move over the window. Every substep in one
        // call integrates against that call's single animated pose, so a target that moved
        // during the hitch is fast-forwarded against its newest value — the substep count
        // matches never-hitched play, the exact pose need not. The backlog is
        // clamped so a sustained overload cannot grow it without bound; the clamp (one second
        // at any step rate) only bites under a multi-second stall, where dropping time is the
        // intended behavior. It is never below one step: a rate under 1 Hz (which `validate`
        // accepts) never reached a whole step under a flat one-second clamp and stopped
        // simulating.
        self.accumulator = (self.accumulator + f64::from(delta_secs.max(0.0))).min(dt.max(1.0));
        let mut steps = (self.accumulator / dt).floor() as u32;
        if steps > MAX_SUBSTEPS {
            steps = MAX_SUBSTEPS;
        }
        self.accumulator -= f64::from(steps) * dt;
        self.steps_last_frame = steps;
        let dt = dt as f32;

        let world_pos = std::mem::take(&mut self.world_pos);
        let world_rot = std::mem::take(&mut self.world_rot);
        let collider_world = std::mem::take(&mut self.collider_world);
        let mut deltas = std::mem::take(&mut self.deltas);
        let mut out_rot = std::mem::take(&mut self.out_rot);
        out_rot.clear();
        let mut out_trans = std::mem::take(&mut self.out_trans);
        out_trans.clear();
        for (index, chain) in self.setup.chains.iter().enumerate() {
            let rt = &mut self.runtime[index];
            if !chain.enabled || rt.joints.is_empty() {
                continue;
            }
            if !rt.seeded {
                rt.seed(&world_pos);
            }
            let root = world_pos[rt.joints[0] as usize];
            rt.since_root += delta_secs.max(0.0);
            // A root that lands further than the chain is long both from where it was and from
            // where its recent velocity puts it is a teleport or an animation cut: reseed every
            // point, or the correction would be integrated as velocity. A root that moves that
            // far every frame (a fast vehicle, a low frame rate), or stops dead, keeps its
            // simulation and its lag.
            let reach: f32 = rt
                .joints
                .windows(2)
                .map(|w| (world_pos[w[1] as usize] - world_pos[w[0] as usize]).length())
                .sum();
            let last_root = rt.anim_root;
            let predicted = last_root + rt.root_velocity * rt.since_root;
            let jump = (root - last_root).length().min((root - predicted).length());
            if !jump.is_finite() || jump > reach.max(1e-3) {
                rt.seed(&world_pos);
            }
            let travel = root_travel(chain);
            let ctx = ChainContext {
                chain,
                stretch: stretch(chain),
                joints: &rt.joints,
                world_pos: &world_pos,
                world_rot: &world_rot,
                bind_pose: &skeleton.bind_pose,
                pose_translations: &pose.translations,
                limits: &rt.limits,
                parent_world_rot: match skeleton.parents[rt.joints[0] as usize] {
                    Some(p) => world_rot[p as usize],
                    None => rig_rotation,
                },
                collider_index: &rt.colliders,
                colliders: &collider_world,
            };
            // The root follows the rig only on frames that simulate; a zero-substep frame aims
            // from the last simulated state, so the pose does not depend on the render rate.
            if steps > 0 {
                // Measured across a reseed too: a rig that starts moving fast reseeds once, then
                // its velocity predicts it.
                let velocity = (root - last_root) / rt.since_root;
                let old_velocity = rt.root_velocity;
                rt.root_velocity = if rt.since_root > 0.0 && velocity.is_finite() {
                    velocity
                } else {
                    Vec3::ZERO
                };
                rt.since_root = 0.0;
                rt.anim_root = root;
                rt.cur[0] = root;
                rt.prev[0] = root;
                if rt.root_samples < 2 {
                    rt.root_samples += 1;
                } else if travel > 0.0 {
                    // The root is simulated relative to its animation, where a change of the
                    // animation's velocity acts as the opposite change of its own.
                    rt.kick[0] = clamp_impulse(rt.kick[0] + (old_velocity - rt.root_velocity));
                }
                if travel == 0.0 {
                    rt.root_offset = Vec3::ZERO;
                    rt.root_offset_prev = Vec3::ZERO;
                }
                let gains = StepGains::new(chain, dt);
                for step in 0..steps {
                    let kick: &[Vec3] = if step == 0 { &rt.kick } else { &[] };
                    if travel > 0.0 {
                        let kick = kick.first().copied().unwrap_or(Vec3::ZERO);
                        gains.advance_root(&mut rt.root_offset, &mut rt.root_offset_prev, kick, travel);
                        rt.prev[0] = rt.cur[0];
                        rt.cur[0] = root + rt.root_offset;
                    }
                    ctx.step(&mut rt.cur, &mut rt.prev, Some((&gains, kick)), &mut deltas);
                }
                rt.kick.fill(Vec3::ZERO);
            }
            ctx.step(&mut rt.cur, &mut rt.prev, None, &mut deltas);
            ctx.write_rotations(&deltas, &mut out_rot);
            let parent = match skeleton.parents[rt.joints[0] as usize] {
                Some(p) => rig_matrix * self.globals[p as usize],
                None => rig_matrix,
            };
            ctx.write_translations(&rt.cur, rt.root_offset, parent, &mut out_trans);
        }
        self.world_pos = world_pos;
        self.world_rot = world_rot;
        self.collider_world = collider_world;
        self.deltas = deltas;
        // A chain whose simulation went non-finite (a NaN rig translation or scale) leaves its
        // joints at the animated pose rather than writing NaN into it (M3).
        for (joint, rotation) in &out_rot {
            if rotation.is_finite() {
                pose.rotations[*joint as usize] = *rotation;
            }
        }
        self.out_rot = out_rot;
        for (joint, translation) in &out_trans {
            if translation.is_finite() {
                pose.translations[*joint as usize] = *translation;
            }
        }
        self.out_trans = out_trans;
    }

    /// Populate `world_pos`, `world_rot` and `collider_world` for one animated pose and rig
    /// transform. Returns the sanitized `rig_rotation`.
    fn populate_world_frame(&mut self, skeleton: &Skeleton, pose: &Pose, rig: &Transform) -> Quat {
        let rig_rotation = unit_or(rig.rotation, Quat::IDENTITY);
        let rig_matrix = Mat4::from_scale_rotation_translation(rig.scale, rig_rotation, rig.translation);
        let joint_count = skeleton.len();
        reserve_spring(&mut self.globals, joint_count);
        skeleton.globals_into(pose, None, &mut self.globals);
        reserve_spring(&mut self.world_pos, joint_count);
        self.world_pos.clear();
        self.world_pos.extend(
            self.globals
                .iter()
                .map(|g| rig_matrix.transform_point3(g.w_axis.truncate())),
        );
        reserve_spring(&mut self.world_rot, joint_count);
        self.world_rot.clear();
        for (parent_of, rotation) in skeleton.parents.iter().zip(&pose.rotations).take(joint_count) {
            let parent = match *parent_of {
                Some(p) => self.world_rot[p as usize],
                None => rig_rotation,
            };
            self.world_rot.push(unit_or(parent * *rotation, parent));
        }
        if self.collider_joints.len() != self.setup.colliders.len() {
            self.collider_joints.clear();
            self.collider_joints.extend(
                self.setup
                    .colliders
                    .iter()
                    .map(|c| skeleton.joint_index(&c.joint)),
            );
        }
        reserve_spring(&mut self.collider_world, self.setup.colliders.len());
        self.collider_world.clear();
        for (c, joint) in self.setup.colliders.iter().zip(&self.collider_joints) {
            let Some(joint) = joint.map(|j| j as usize) else {
                self.collider_world.push(None);
                continue;
            };
            let at = |p: Vec3| self.world_pos[joint] + self.world_rot[joint] * (p * rig.scale);
            let (b, radius) = match c.shape {
                ColliderShape::Sphere { radius } => (c.offset, radius),
                ColliderShape::Capsule { radius, tail } => (tail, radius),
            };
            self.collider_world.push(Some(WorldCollider {
                a: at(c.offset),
                b: at(b),
                radius: radius * rig.scale.abs().max_element(),
            }));
        }
        rig_rotation
    }

    /// Seed every bound, enabled chain from the animated pose at `t = 0`.
    fn seed_at_origin<F>(&mut self, skeleton: &Skeleton, sample: &mut F)
    where
        F: FnMut(f64, &mut Pose) -> Transform,
    {
        let mut scratch_pose = std::mem::take(&mut self.scratch_pose);
        skeleton.bind_pose_into(&mut scratch_pose);
        let rig = sample(0.0, &mut scratch_pose);
        if scratch_pose.len() == skeleton.len() {
            let _ = self.populate_world_frame(skeleton, &scratch_pose, &rig);
            for (index, chain) in self.setup.chains.iter().enumerate() {
                let rt = &mut self.runtime[index];
                if !chain.enabled || rt.joints.is_empty() {
                    rt.seeded = false;
                    continue;
                }
                rt.seed(&self.world_pos);
                // The origin pose is the first root sample: no jump caused this seed, so the
                // velocity into the first step is a real one.
                rt.root_samples = 1;
                rt.root_velocity = Vec3::ZERO;
                rt.since_root = 0.0;
            }
        }
        self.scratch_pose = scratch_pose;
    }

    /// Advance every bound, enabled chain by one canonical fixed substep at `sim_time`.
    ///
    /// Depends only on `sim_time`, the fixed `dt`, the skeleton, the setup and the sampled
    /// animated pose and rig transform: never on frame delta or LOD distance.
    fn step_fixed_substep<F>(&mut self, skeleton: &Skeleton, sim_time: f64, dt: f32, sample: &mut F)
    where
        F: FnMut(f64, &mut Pose) -> Transform,
    {
        let mut scratch_pose = std::mem::take(&mut self.scratch_pose);
        skeleton.bind_pose_into(&mut scratch_pose);
        let rig = sample(sim_time, &mut scratch_pose);
        if scratch_pose.len() != skeleton.len() {
            self.scratch_pose = scratch_pose;
            return;
        }
        let rig_rotation = self.populate_world_frame(skeleton, &scratch_pose, &rig);
        self.scratch_pose = scratch_pose;

        let world_pos = std::mem::take(&mut self.world_pos);
        let world_rot = std::mem::take(&mut self.world_rot);
        let collider_world = std::mem::take(&mut self.collider_world);
        let mut deltas = std::mem::take(&mut self.deltas);
        for (index, chain) in self.setup.chains.iter().enumerate() {
            let rt = &mut self.runtime[index];
            if !chain.enabled || rt.joints.is_empty() {
                continue;
            }
            if !rt.seeded {
                rt.seed(&world_pos);
                rt.root_velocity = Vec3::ZERO;
                rt.since_root = 0.0;
            }
            let root = world_pos[rt.joints[0] as usize];
            let reach: f32 = rt
                .joints
                .windows(2)
                .map(|w| (world_pos[w[1] as usize] - world_pos[w[0] as usize]).length())
                .sum();
            let last_root = rt.anim_root;
            let predicted = last_root + rt.root_velocity * dt;
            let jump = (root - last_root).length().min((root - predicted).length());
            if !jump.is_finite() || jump > reach.max(1e-3) {
                rt.seed(&world_pos);
            }
            let travel = root_travel(chain);
            let velocity = (root - last_root) / dt;
            let old_velocity = rt.root_velocity;
            rt.root_velocity = if dt > 0.0 && velocity.is_finite() {
                velocity
            } else {
                Vec3::ZERO
            };
            rt.since_root = 0.0;
            rt.anim_root = root;
            let gains = StepGains::new(chain, dt);
            rt.cur[0] = root;
            rt.prev[0] = root;
            if rt.root_samples < 2 {
                rt.root_samples += 1;
            } else if travel > 0.0 {
                // As in `update`: the root is simulated relative to its animation.
                rt.kick[0] = clamp_impulse(rt.kick[0] + (old_velocity - rt.root_velocity));
            }
            if travel > 0.0 {
                gains.advance_root(&mut rt.root_offset, &mut rt.root_offset_prev, rt.kick[0], travel);
                rt.cur[0] = root + rt.root_offset;
            } else {
                rt.root_offset = Vec3::ZERO;
                rt.root_offset_prev = Vec3::ZERO;
            }
            let ctx = ChainContext {
                chain,
                stretch: stretch(chain),
                joints: &rt.joints,
                world_pos: &world_pos,
                world_rot: &world_rot,
                bind_pose: &skeleton.bind_pose,
                pose_translations: &self.scratch_pose.translations,
                limits: &rt.limits,
                parent_world_rot: match skeleton.parents[rt.joints[0] as usize] {
                    Some(p) => world_rot[p as usize],
                    None => rig_rotation,
                },
                collider_index: &rt.colliders,
                colliders: &collider_world,
            };
            ctx.step(&mut rt.cur, &mut rt.prev, Some((&gains, &rt.kick)), &mut deltas);
            rt.kick.fill(Vec3::ZERO);
        }
        self.world_pos = world_pos;
        self.world_rot = world_rot;
        self.collider_world = collider_world;
        self.deltas = deltas;
    }

    /// Write the current simulated chain rotations, and the translations of chains with
    /// [`SpringChain::stretch`] or [`SpringChain::root_travel`], onto `pose` without advancing the
    /// simulation.
    ///
    /// Used after [`Self::evaluate_at_time`] when `apply_animation` consumes a timeline-driven
    /// pose in the same frame.
    pub fn apply_current_state(&mut self, skeleton: &Skeleton, pose: &mut Pose, rig: &Transform) {
        let _span = tracing::debug_span!("spring_bones_apply_state").entered();
        if !self.enabled || self.setup.chains.is_empty() || pose.len() != skeleton.len() {
            return;
        }
        let Some(fingerprint) = skeleton_fingerprint(skeleton) else {
            return;
        };
        if self.resolved_for != Some(fingerprint) {
            self.resolve(skeleton);
        }
        let rig_rotation = self.populate_world_frame(skeleton, pose, rig);
        let rig_matrix = Mat4::from_scale_rotation_translation(rig.scale, rig_rotation, rig.translation);
        let world_pos = std::mem::take(&mut self.world_pos);
        let world_rot = std::mem::take(&mut self.world_rot);
        let collider_world = std::mem::take(&mut self.collider_world);
        let mut deltas = std::mem::take(&mut self.deltas);
        let mut out_rot = std::mem::take(&mut self.out_rot);
        out_rot.clear();
        let mut out_trans = std::mem::take(&mut self.out_trans);
        out_trans.clear();
        for (index, chain) in self.setup.chains.iter().enumerate() {
            let rt = &mut self.runtime[index];
            if !chain.enabled || rt.joints.is_empty() || !rt.seeded {
                continue;
            }
            let ctx = ChainContext {
                chain,
                stretch: stretch(chain),
                joints: &rt.joints,
                world_pos: &world_pos,
                world_rot: &world_rot,
                bind_pose: &skeleton.bind_pose,
                pose_translations: &pose.translations,
                limits: &rt.limits,
                parent_world_rot: match skeleton.parents[rt.joints[0] as usize] {
                    Some(p) => world_rot[p as usize],
                    None => rig_rotation,
                },
                collider_index: &rt.colliders,
                colliders: &collider_world,
            };
            ctx.step(&mut rt.cur, &mut rt.prev, None, &mut deltas);
            ctx.write_rotations(&deltas, &mut out_rot);
            let parent = match skeleton.parents[rt.joints[0] as usize] {
                Some(p) => rig_matrix * self.globals[p as usize],
                None => rig_matrix,
            };
            ctx.write_translations(&rt.cur, rt.root_offset, parent, &mut out_trans);
        }
        self.world_pos = world_pos;
        self.world_rot = world_rot;
        self.collider_world = collider_world;
        self.deltas = deltas;
        for (joint, rotation) in &out_rot {
            if rotation.is_finite() {
                pose.rotations[*joint as usize] = *rotation;
            }
        }
        self.out_rot = out_rot;
        for (joint, translation) in &out_trans {
            if translation.is_finite() {
                pose.translations[*joint as usize] = *translation;
            }
        }
        self.out_trans = out_trans;
    }

    /// Evaluate spring bones deterministically at `time_secs` on `timeline_id` (ADR-15347).
    ///
    /// Spring state at `time_secs` is a pure function of `(timeline_id, setup, skeleton, sampled
    /// animation over [0, time_secs])`: playing forward at any frame rate, seeking directly to
    /// `time_secs`, or scrubbing backwards and forwards produces bit-identical chain state and
    /// joint rotations on the same platform.
    ///
    /// State checkpoints are cached every [`SpringSeekConfig::checkpoint_interval`] fixed steps
    /// per `timeline_id` within [`SpringSeekConfig::max_cache_bytes`]. On a seek, the nearest
    /// earlier checkpoint is restored and the remaining fixed substeps are resimulated.
    ///
    /// Before each call to `sample(sim_time, out_pose)`, `out_pose` is reset to `skeleton`'s bind
    /// pose so `sample` only needs to write animated joints and return the rig's world
    /// [`Transform`] at `sim_time`. On return, `pose` holds the animated pose at `time_secs` with
    /// the simulated spring rotations (and the translations of chains with stretch or root travel)
    /// written onto all bound, enabled chains.
    ///
    /// Impulses waiting from [`Self::apply_impulse`] are dropped, not simulated: they are not part
    /// of the timeline, and the same instant must give the same state however it was reached.
    pub fn evaluate_at_time<F>(
        &mut self,
        skeleton: &Skeleton,
        timeline_id: u64,
        time_secs: f64,
        pose: &mut Pose,
        mut sample: F,
    ) where
        F: FnMut(f64, &mut Pose) -> Transform,
    {
        let _span = tracing::debug_span!("spring_bones_seek", timeline_id).entered();
        self.steps_last_frame = 0;
        let hz = canonical_step_hz(self.setup.step_hz);
        let max_sim_steps = self.seek_cache.config.max_sim_steps;
        let target_step = step_index_at(time_secs, hz, max_sim_steps);
        let eval_time = snap_eval_time(time_secs, target_step, hz, max_sim_steps);

        if !self.enabled || self.setup.chains.is_empty() {
            skeleton.bind_pose_into(pose);
            let _ = sample(eval_time, pose);
            return;
        }
        let Some(skel_fp) = skeleton_fingerprint(skeleton) else {
            skeleton.bind_pose_into(pose);
            let _ = sample(eval_time, pose);
            return;
        };
        if self.resolved_for != Some(skel_fp) {
            self.resolve(skeleton);
        }
        let setup_fp = setup_fingerprint(&self.setup);
        self.seek_cache.ensure_valid_for(skel_fp, setup_fp);
        self.frozen = false;
        self.reduced = false;
        self.accumulator = 0.0;
        for rt in &mut self.runtime {
            rt.kick.fill(Vec3::ZERO);
        }

        let dt = (1.0 / f64::from(hz)) as f32;
        let interval = self.seek_cache.config.checkpoint_interval.max(1);

        let live_step = (self.seek_cache.live_valid
            && self.seek_cache.active_timeline == Some(timeline_id)
            && self.seek_cache.current_step <= target_step)
            .then_some(self.seek_cache.current_step);
        let cached_step = self.seek_cache.nearest_step(timeline_id, target_step);

        let (mut cur_step, restored_step) = if live_step == Some(target_step) {
            self.seek_cache.cache_hits = self.seek_cache.cache_hits.saturating_add(1);
            (target_step, None)
        } else if let Some(cp_step) = cached_step
            && live_step.is_none_or(|live| cp_step > live)
            && self.seek_cache.restore(timeline_id, cp_step, &mut self.runtime)
        {
            self.seek_cache.cache_hits = self.seek_cache.cache_hits.saturating_add(1);
            (cp_step, Some(cp_step))
        } else if let Some(live) = live_step {
            self.seek_cache.cache_hits = self.seek_cache.cache_hits.saturating_add(1);
            (live, None)
        } else {
            self.seed_at_origin(skeleton, &mut sample);
            let cp = SpringCheckpoint::capture(0, &self.runtime);
            self.seek_cache.insert(timeline_id, cp);
            self.seek_cache.cache_misses = self.seek_cache.cache_misses.saturating_add(1);
            (0, None)
        };

        let mut resim_steps = 0_u64;
        while cur_step < target_step {
            cur_step += 1;
            let sim_time = (cur_step as f64) / f64::from(hz);
            self.step_fixed_substep(skeleton, sim_time, dt, &mut sample);
            resim_steps += 1;
            if cur_step.is_multiple_of(interval) {
                let cp = SpringCheckpoint::capture(cur_step, &self.runtime);
                self.seek_cache.insert(timeline_id, cp);
            }
        }

        self.seek_cache.active_timeline = Some(timeline_id);
        self.seek_cache.current_step = target_step;
        self.seek_cache.live_valid = true;
        self.seek_cache.last_restored_step = restored_step;
        self.seek_cache.last_resim_steps = resim_steps;
        self.seek_cache.total_evaluations = self.seek_cache.total_evaluations.saturating_add(1);
        self.seek_cache.touch(timeline_id);
        self.steps_last_frame = resim_steps.min(u64::from(u32::MAX)) as u32;

        skeleton.bind_pose_into(pose);
        let target_rig = sample(eval_time, pose);
        self.apply_current_state(skeleton, pose, &target_rig);
    }

    /// Convenience wrapper around [`Self::evaluate_at_time`] for a single [`AnimationClip`] and
    /// rig transform curve `rig_at(sim_time)`.
    ///
    /// Uses a deterministic timeline key derived from `clip.name` and `looping`. For custom
    /// timeline or instance cache keys, call [`Self::evaluate_at_time`] directly.
    pub fn evaluate_clip_at_time<R>(
        &mut self,
        skeleton: &Skeleton,
        clip: &AnimationClip,
        looping: bool,
        time_secs: f64,
        mut rig_at: R,
        pose: &mut Pose,
    ) where
        R: FnMut(f64) -> Transform,
    {
        let timeline_id = Self::timeline_key(&clip.name, u64::from(looping));
        let duration = f64::from(clip.duration.max(0.0));
        self.evaluate_at_time(skeleton, timeline_id, time_secs, pose, |sim_t, out_pose| {
            let clip_t = if duration <= 0.0 {
                0.0
            } else if looping {
                sim_t.rem_euclid(duration) as f32
            } else {
                sim_t.clamp(0.0, duration) as f32
            };
            clip.sample_pose(clip_t, out_pose);
            rig_at(sim_t)
        });
    }

    /// Pre-simulate from `0.0` to `duration_secs` on `timeline_id` to warm the bounded checkpoint
    /// cache, returning the resulting [`SpringBakeReport`].
    pub fn bake_range<F>(
        &mut self,
        skeleton: &Skeleton,
        timeline_id: u64,
        duration_secs: f64,
        sample: F,
    ) -> SpringBakeReport
    where
        F: FnMut(f64, &mut Pose) -> Transform,
    {
        let mut pose = Pose::default();
        self.evaluate_at_time(skeleton, timeline_id, duration_secs, &mut pose, sample);
        self.bake_report()
    }
}

/// Grow `buf` to hold `n` elements, counting only when the allocation is new.
fn reserve_spring<T>(buf: &mut Vec<T>, n: usize) {
    if buf.capacity() < n {
        crate::hot_count::count_spring_buffer();
        buf.reserve(n - buf.capacity());
    }
}

/// Push onto a reused buffer, counting the push when it has to grow the buffer.
fn push_counted<T>(buf: &mut Vec<T>, value: T) {
    if buf.len() == buf.capacity() {
        crate::hot_count::count_spring_buffer();
    }
    buf.push(value);
}

/// The chain's root travel, with `0` for a negative or NaN value set from code.
fn root_travel(chain: &SpringChain) -> f32 {
    crate::num::clamp_between(chain.root_travel, 0.0, f32::MAX)
}

/// The chain's stretch inside its range, with `0` for a non-finite value set from code.
fn stretch(chain: &SpringChain) -> f32 {
    crate::num::unit_weight(chain.stretch).min(MAX_SPRING_STRETCH)
}

/// `v` limited to [`MAX_SPRING_IMPULSE`], and zero when it is not finite.
fn clamp_impulse(v: Vec3) -> Vec3 {
    if !v.is_finite() {
        return Vec3::ZERO;
    }
    // Per axis first: the length of a very large vector overflows.
    let limit = Vec3::splat(MAX_SPRING_IMPULSE);
    v.clamp(-limit, limit).clamp_length_max(MAX_SPRING_IMPULSE)
}

/// `1 - e^-x` for `x >= 0`, keeping its relative precision near zero.
fn decay_loss(x: f32) -> f32 {
    if x < 0.1 {
        x * (1.0 - x / 2.0 * (1.0 - x / 3.0 * (1.0 - x / 4.0 * (1.0 - x / 5.0))))
    } else {
        1.0 - det::exp(-x)
    }
}

/// What one fixed step does to a free point, computed once per chain and frame.
#[derive(Clone, Copy, Debug)]
enum StepGains {
    /// [`SpringChain::stiffness`] and [`SpringChain::damping`]: fractions per step.
    Fractions {
        stiffness: f32,
        /// Share of the last step's movement that carries on.
        keep: f32,
        /// Gravity's displacement in one step.
        fall: Vec3,
        dt: f32,
    },
    /// [`SpringTuning`], sampled exactly at the step.
    Tuned {
        /// Share of the last step's movement that carries on: the product of the poles.
        carry: f32,
        /// Share of the distance to the target recovered.
        pull: f32,
        /// Gravity's displacement in one step.
        fall: Vec3,
        /// Displacement one step after a unit velocity change.
        kick: f32,
    },
}

impl StepGains {
    fn new(chain: &SpringChain, dt: f32) -> Self {
        let gravity = chain.gravity_dir.normalize_or_zero() * chain.gravity_power;
        let Some(tuning) = chain.tuning else {
            return StepGains::Fractions {
                stiffness: crate::num::unit_weight(chain.stiffness),
                keep: 1.0 - crate::num::unit_weight(chain.damping),
                fall: gravity * (dt * dt),
                dt,
            };
        };
        // `max` also replaces NaN. A quarter of the step rate keeps at least four steps
        // per swing.
        let hz = tuning.frequency_hz.max(MIN_SPRING_FREQUENCY_HZ).min(0.25 / dt);
        let ratio = crate::num::clamp_between(tuning.damping_ratio, 0.0, MAX_SPRING_DAMPING_RATIO);
        // Samples `dt` apart of any solution of x'' + 2ζω x' + ω² x = 0 satisfy
        // x₂ = (p + q) x₁ - p q x₀ with the poles p, q = e^((-ζ ± √(ζ² - 1)) ω dt). In terms of
        // the last movement and the distance to the target that is
        // x₂ = x₁ + p q (x₁ - x₀) - (1 - p)(1 - q) x₁, and the response to a unit velocity
        // change after one step is (p - q) / (2 ω √(ζ² - 1)).
        let omega = std::f32::consts::TAU * hz;
        let angle = omega * dt;
        let envelope = det::exp(-ratio * angle);
        let (carry, pull, kick) = if ratio < 1.0 {
            // Complex poles: envelope · e^(± i turn).
            let turn = angle * (1.0 - ratio * ratio).sqrt();
            let half = det::sin(0.5 * turn);
            let loss = decay_loss(ratio * angle);
            let sinc = if turn < 1e-3 { 1.0 } else { det::sin(turn) / turn };
            (
                envelope * envelope,
                loss * loss + 4.0 * envelope * half * half,
                dt * envelope * sinc,
            )
        } else {
            let root = (ratio * ratio - 1.0).sqrt();
            // ζ - √(ζ² - 1) = 1 / (ζ + √(ζ² - 1)), without the cancellation.
            let (slow, fast) = (angle / (ratio + root), angle * (ratio + root));
            let spread = angle * root;
            let kick = if spread < 1e-3 {
                dt * envelope
            } else {
                dt * (det::exp(-slow) - det::exp(-fast)) / (2.0 * spread)
            };
            (det::exp(-slow - fast), decay_loss(slow) * decay_loss(fast), kick)
        };
        StepGains::Tuned {
            carry,
            pull,
            // Moves the rest position by gravity / ω².
            fall: gravity * (pull / (omega * omega)),
            kick,
        }
    }

    /// The point one step later, before constraints. `impulse` is a velocity change at the start
    /// of the step.
    fn advance(&self, cur: Vec3, prev: Vec3, target: Vec3, impulse: Vec3) -> Vec3 {
        match *self {
            StepGains::Fractions {
                stiffness,
                keep,
                fall,
                dt,
            } => {
                let mut free = cur + (cur - prev) * keep + fall;
                if impulse != Vec3::ZERO {
                    free += impulse * dt;
                }
                free.lerp(target, stiffness)
            }
            StepGains::Tuned {
                carry,
                pull,
                fall,
                kick,
            } => cur + (cur - prev) * carry + (target - cur) * pull + fall + impulse * kick,
        }
    }

    /// Moves a travelling root's distance from its animated position one step on, at most
    /// `travel` away. `impulse` is a velocity change at the start of the step.
    fn advance_root(&self, offset: &mut Vec3, prev: &mut Vec3, impulse: Vec3, travel: f32) {
        let next = self
            .advance(*offset, *prev, Vec3::ZERO, impulse)
            .clamp_length_max(travel);
        *prev = *offset;
        *offset = next;
    }
}

/// `q` normalized, or `fallback` when that is not finite (a zero or non-finite quaternion).
fn unit_or(q: Quat, fallback: Quat) -> Quat {
    let unit = q.normalize();
    if unit.is_finite() { unit } else { fallback }
}

/// Everything one chain's solve reads from the animated frame.
struct ChainContext<'a> {
    chain: &'a SpringChain,
    /// [`SpringChain::stretch`] inside its range.
    stretch: f32,
    joints: &'a [u32],
    world_pos: &'a [Vec3],
    world_rot: &'a [Quat],
    bind_pose: &'a [LocalBind],
    pose_translations: &'a [Vec3],
    /// Resolved per-joint angle limits parallel to `joints` (empty when unconstrained).
    limits: &'a [ResolvedJointLimit],
    /// World rotation of the animated parent of the chain root.
    parent_world_rot: Quat,
    /// Indexes into `colliders` for this chain.
    collider_index: &'a [usize],
    colliders: &'a [Option<WorldCollider>],
}

impl ChainContext<'_> {
    /// Unit bone axis in joint `k`'s local frame: direction toward its child `k + 1` (or the
    /// incoming segment direction on the tip joint `k == n - 1`).
    fn bone_axis_local(&self, k: usize) -> Vec3 {
        let target_idx = if k + 1 < self.joints.len() {
            self.joints[k + 1] as usize
        } else {
            self.joints[k] as usize
        };
        let t = self
            .pose_translations
            .get(target_idx)
            .copied()
            .filter(|v| v.is_finite() && v.length_squared() > 1e-12)
            .or_else(|| {
                self.bind_pose
                    .get(target_idx)
                    .map(|b| b.translation)
                    .filter(|v| v.is_finite() && v.length_squared() > 1e-12)
            })
            .unwrap_or(Vec3::Y);
        t.normalize()
    }

    /// The length a bone from `head` to `tail` has now: its animated `length` unless the chain
    /// stretches.
    fn bone_length(&self, head: Vec3, tail: Vec3, length: f32) -> f32 {
        if self.stretch > 0.0 {
            (tail - head).length()
        } else {
            length
        }
    }

    /// One pass down the chain. With `drive` (the step's gains and the velocity change of each
    /// joint, which may be empty) it integrates every simulated point first; without it only
    /// measures. Writes the world swing `delta` of every joint into `deltas` (new world rotation =
    /// `delta * animated world rotation`).
    fn step(
        &self,
        cur: &mut [Vec3],
        prev: &mut [Vec3],
        drive: Option<(&StepGains, &[Vec3])>,
        deltas: &mut Vec<Quat>,
    ) {
        let n = self.joints.len();
        reserve_spring(deltas, n);
        deltas.clear();
        deltas.resize(n, Quat::IDENTITY);
        let has_limits = !self.limits.is_empty();
        let mut inherited = Quat::IDENTITY;
        let mut parent_new = self.parent_world_rot;
        for k in 0..n - 1 {
            let head = cur[k];
            let anim_head = self.world_pos[self.joints[k] as usize];
            let anim_tail = self.world_pos[self.joints[k + 1] as usize];
            let anim_offset = anim_tail - anim_head;
            let length = anim_offset.length();
            let anim_dir = if length > 1e-9 {
                anim_offset / length
            } else {
                Vec3::Y
            };
            let limit = if has_limits {
                self.limits.get(k).copied().unwrap_or_default()
            } else {
                ResolvedJointLimit::default()
            };
            if let Some((gains, impulses)) = drive {
                let target = head + inherited * anim_dir * length;
                let impulse = impulses.get(k + 1).copied().unwrap_or(Vec3::ZERO);
                let mut next = gains.advance(cur[k + 1], prev[k + 1], target, impulse);
                next = constrain(head, next, length, self.stretch, target);
                if let Some(half_angle) = limit.cone_half_angle {
                    let bone = self.bone_length(head, next, length);
                    next = clamp_cone(head, next, inherited * anim_dir, bone, half_angle);
                }
                for &index in self.collider_index {
                    if let Some(collider) = self.colliders.get(index).and_then(Option::as_ref) {
                        next = push_out(next, collider, self.chain.hit_radius);
                    }
                }
                next = constrain(head, next, length, self.stretch, target);
                if let Some(half_angle) = limit.cone_half_angle {
                    let bone = self.bone_length(head, next, length);
                    next = clamp_cone(head, next, inherited * anim_dir, bone, half_angle);
                }
                prev[k + 1] = cur[k + 1];
                cur[k + 1] = next;
            }
            let sim_offset = cur[k + 1] - cur[k];
            let sim_dir = if sim_offset.length_squared() > 1e-18 {
                sim_offset.normalize()
            } else {
                anim_dir
            };
            // Inherit the parent's swing, then swing the rest of the way to the simulated tail.
            let swing = Quat::from_rotation_arc(inherited * anim_dir, sim_dir);
            let mut delta = (swing * inherited).normalize();
            if limit.has_twist() {
                let joint_idx = self.joints[k] as usize;
                let anim_world = self.world_rot[joint_idx];
                let bind_local = self
                    .bind_pose
                    .get(joint_idx)
                    .map(|b| unit_or(b.rotation, Quat::IDENTITY))
                    .unwrap_or(Quat::IDENTITY);
                let bone_axis = self.bone_axis_local(k);
                delta = clamp_delta_twist(delta, anim_world, parent_new, bind_local, bone_axis, limit);
            }
            deltas[k] = delta;
            inherited = delta;
            if has_limits {
                parent_new = (delta * self.world_rot[self.joints[k] as usize]).normalize();
            }
        }
        let mut tip_delta = inherited;
        if has_limits
            && let Some(tip_limit) = self.limits.get(n - 1).copied()
            && tip_limit.has_twist()
        {
            let joint_idx = self.joints[n - 1] as usize;
            let anim_world = self.world_rot[joint_idx];
            let bind_local = self
                .bind_pose
                .get(joint_idx)
                .map(|b| unit_or(b.rotation, Quat::IDENTITY))
                .unwrap_or(Quat::IDENTITY);
            let bone_axis = self.bone_axis_local(n - 1);
            tip_delta = clamp_delta_twist(
                tip_delta, anim_world, parent_new, bind_local, bone_axis, tip_limit,
            );
        }
        deltas[n - 1] = tip_delta;
    }

    /// Appends the local rotation of every joint after the swings `deltas` of [`Self::step`]. The
    /// parent's new world rotation is the previous joint's.
    fn write_rotations(&self, deltas: &[Quat], out: &mut Vec<(u32, Quat)>) {
        let mut parent_new = self.parent_world_rot;
        for (&joint, &delta) in self.joints.iter().zip(deltas) {
            let new_world = (delta * self.world_rot[joint as usize]).normalize();
            let local = (parent_new.inverse() * new_world).normalize();
            push_counted(out, (joint, local));
            parent_new = new_world;
        }
    }

    /// Appends the local translations that put the joints on the simulated points `cur`: the
    /// root's with root travel, the others' with stretch. A chain with neither appends nothing.
    /// `parent` is the world matrix of the chain root's parent.
    fn write_translations(&self, cur: &[Vec3], root_offset: Vec3, parent: Mat4, out: &mut Vec<(u32, Vec3)>) {
        if root_travel(self.chain) > 0.0 {
            let joint = self.joints[0];
            let local = Mat3::from_mat4(parent).inverse() * root_offset;
            push_counted(out, (joint, self.pose_translations[joint as usize] + local));
        }
        if self.stretch > 0.0 {
            for (pair, points) in self.joints.windows(2).zip(cur.windows(2)) {
                let tail = pair[1] as usize;
                let animated = (self.world_pos[tail] - self.world_pos[pair[0] as usize]).length();
                if animated > 1e-9 {
                    let ratio = (points[1] - points[0]).length() / animated;
                    push_counted(out, (pair[1], self.pose_translations[tail] * ratio));
                }
            }
        }
    }
}

/// Clamp `p` (at distance `length` from `head`) into the cone around `rest_dir` with half-angle
/// `half_angle` radians (`0..=PI`). Keeps `p` at distance `length` from `head`.
fn clamp_cone(head: Vec3, p: Vec3, rest_dir: Vec3, length: f32, half_angle: f32) -> Vec3 {
    if !half_angle.is_finite() || half_angle >= std::f32::consts::PI || length <= 1e-9 {
        return p;
    }
    let rest = rest_dir.normalize_or_zero();
    if rest.length_squared() <= 1e-12 {
        return p;
    }
    if half_angle <= 0.0 {
        return head + rest * length;
    }
    let d = p - head;
    let l = d.length();
    let dir = if l > 1e-9 { d / l } else { rest };
    let cos_theta = dir.dot(rest).clamp(-1.0, 1.0);
    let cos_max = det::cos(half_angle);
    if cos_theta >= cos_max {
        return p;
    }
    let perp = dir - rest * cos_theta;
    let perp_len = perp.length();
    let tangent = if perp_len > 1e-6 {
        perp / perp_len
    } else {
        // Anti-parallel (180 deg): pick a deterministic unit vector orthogonal to `rest`.
        let fallback_axis = if rest.x.abs() < 0.9 { Vec3::X } else { Vec3::Y };
        rest.cross(fallback_axis).normalize()
    };
    let clamped_dir = (rest * cos_max + tangent * det::sin(half_angle)).normalize();
    head + clamped_dir * length
}

/// Clamp the twist component of joint `k`'s local rotation (relative to `bind_local`) about
/// `bone_axis` into `[limit.twist_min, limit.twist_max]`, returning the updated world-space
/// delta. Leaves `bone_axis` invariant so the child joint's world position is unchanged.
fn clamp_delta_twist(
    delta: Quat,
    anim_world: Quat,
    parent_new: Quat,
    bind_local: Quat,
    bone_axis: Vec3,
    limit: ResolvedJointLimit,
) -> Quat {
    let new_world = (delta * anim_world).normalize();
    let local = (parent_new.inverse() * new_world).normalize();
    let offset = (bind_local.inverse() * local).normalize();
    let (swing_local, twist_angle) = swing_twist(offset, bone_axis);
    let mut clamped = twist_angle;
    if let Some(min) = limit.twist_min {
        clamped = clamped.max(min);
    }
    if let Some(max) = limit.twist_max {
        clamped = clamped.min(max);
    }
    let local_clamped =
        (bind_local * swing_local * det::quat_from_axis_angle(bone_axis, clamped)).normalize();
    let new_world_clamped = (parent_new * local_clamped).normalize();
    unit_or(new_world_clamped * anim_world.inverse(), delta)
}

/// Place `p` at `length` from `head`, along `p - head` (or towards `fallback` when degenerate).
/// With `stretch` the distance may be anything within that fraction of `length`.
pub(crate) fn constrain(head: Vec3, p: Vec3, length: f32, stretch: f32, fallback: Vec3) -> Vec3 {
    let d = p - head;
    let l = d.length();
    let length = if stretch > 0.0 {
        let (shortest, longest) = (length * (1.0 - stretch), length * (1.0 + stretch));
        if (shortest..=longest).contains(&l) {
            return p;
        }
        if l < shortest { shortest } else { longest }
    } else {
        length
    };
    if l > 1e-9 {
        head + d * (length / l)
    } else {
        let f = (fallback - head).normalize_or_zero();
        head + f * length
    }
}

/// Push `p` (radius `hit`) out of a sphere/capsule collider.
pub(crate) fn push_out(p: Vec3, c: &WorldCollider, hit: f32) -> Vec3 {
    let axis = c.b - c.a;
    let len2 = axis.length_squared();
    let t = if len2 > 1e-12 {
        ((p - c.a).dot(axis) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let closest = c.a + axis * t;
    let d = p - closest;
    let dist = d.length();
    let min = c.radius + hit.max(0.0);
    if dist >= min {
        return p;
    }
    // Inside the core: push along +Y deterministically.
    let n = if dist > 1e-9 { d / dist } else { Vec3::Y };
    closest + n * min
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skeleton::LocalBind;

    /// root (the spring root's parent, at the origin) -> c0 -> c1 -> c2 -> c3, each 1 m along +X.
    fn rope() -> Skeleton {
        // The chain root c0 hangs from the anchor at x = 1; the rest runs along +X.
        let names: Vec<String> = ["anchor", "c0", "c1", "c2", "c3"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let parents = vec![None, Some(0), Some(1), Some(2), Some(3)];
        let binds = (0..5)
            .map(|i| LocalBind {
                translation: if i == 0 { Vec3::ZERO } else { Vec3::X },
                ..LocalBind::default()
            })
            .collect();
        Skeleton::from_local_bind(names, parents, binds).expect("valid skeleton")
    }

    fn chain(stiffness: f32, gravity: f32) -> SpringChain {
        SpringChain {
            name: "rope".into(),
            joints: ["c0", "c1", "c2", "c3"].iter().map(|s| s.to_string()).collect(),
            stiffness,
            damping: 0.15,
            gravity_power: gravity,
            ..SpringChain::default()
        }
    }

    fn setup(chain: SpringChain) -> SpringBoneSetup {
        SpringBoneSetup {
            chains: vec![chain],
            ..SpringBoneSetup::default()
        }
    }

    fn run(springs: &mut SpringBones, skeleton: &Skeleton, seconds: f32, fps: f32) -> Pose {
        let mut pose = Pose::default();
        let frames = (seconds * fps).round() as u32;
        for frame in 0..frames {
            pose = skeleton.bind_pose_pose();
            // Half a step of lead on the first frame keeps every frame rate on the same whole
            // number of substeps at the end (no floor() flapping at the boundary).
            let lead = if frame == 0 { 0.5 / 60.0 } else { 0.0 };
            springs.update(skeleton, &mut pose, &Transform::default(), 1.0 / fps + lead, None);
        }
        pose
    }

    fn tips(skeleton: &Skeleton, pose: &Pose) -> Vec<Vec3> {
        skeleton
            .globals(pose, None)
            .iter()
            .map(|g| g.w_axis.truncate())
            .collect()
    }

    #[test]
    fn a_malformed_skeleton_is_skipped_not_indexed() {
        let mut skeleton = rope();
        skeleton.parents.truncate(3);
        let mut springs = SpringBones::new(setup(chain(0.0, 9.81)));
        let n = skeleton.len();
        let mut p = Pose {
            translations: vec![Vec3::ZERO; n],
            rotations: vec![Quat::IDENTITY; n],
            scales: vec![Vec3::ONE; n],
        };
        springs.update(&skeleton, &mut p, &Transform::default(), 0.1, None);
        // A forward parent reference is rejected too.
        let mut skeleton = rope();
        skeleton.parents[1] = Some(3);
        let mut pose = skeleton.bind_pose_pose();
        springs.update(&skeleton, &mut pose, &Transform::default(), 0.1, None);
    }

    #[test]
    fn a_same_length_skeleton_swap_re_resolves() {
        let a = rope();
        let mut names = a.joint_names.clone();
        names.swap(1, 2);
        let b = Skeleton::from_local_bind(
            names,
            vec![None, Some(0), Some(1), Some(2), Some(3)],
            (0..5).map(|_| LocalBind::default()).collect(),
        )
        .expect("valid skeleton");
        let mut springs = SpringBones::new(setup(chain(0.0, 9.81)));
        let mut pose = a.bind_pose_pose();
        springs.update(&a, &mut pose, &Transform::default(), 0.1, None);
        assert!(springs.is_resolved_for(&a));
        let mut pose = b.bind_pose_pose();
        springs.update(&b, &mut pose, &Transform::default(), 0.1, None);
        assert!(springs.is_resolved_for(&b) && !springs.is_resolved_for(&a));
    }

    #[test]
    fn a_free_chain_settles_hanging_down() {
        let skeleton = rope();
        let mut springs = SpringBones::new(setup(chain(0.0, 9.81)));
        let pose = run(&mut springs, &skeleton, 8.0, 60.0);
        let p = tips(&skeleton, &pose);
        for (i, expected) in [(2, -1.0), (3, -2.0), (4, -3.0)] {
            assert!(
                (p[i].x - 1.0).abs() < 0.02 && (p[i].y - expected).abs() < 0.02,
                "joint {i} at {:?}",
                p[i]
            );
        }
        let sim = springs.chain_positions("rope");
        assert!((sim[3].y + 3.0).abs() < 0.02, "simulated tip {:?}", sim[3]);
    }

    #[test]
    fn stiffness_one_keeps_the_animated_pose() {
        let skeleton = rope();
        // Gravity and a moving rig would bend a soft chain; a stiff one must not move.
        let mut springs = SpringBones::new(setup(chain(1.0, 9.81)));
        let pose = run(&mut springs, &skeleton, 2.0, 60.0);
        let p = tips(&skeleton, &pose);
        for (i, v) in p.iter().enumerate() {
            assert!(
                (*v - Vec3::new(i as f32, 0.0, 0.0)).length() < 1e-4,
                "joint {i} at {v:?}"
            );
        }
    }

    #[test]
    fn a_collider_pushes_the_chain_out() {
        let skeleton = rope();
        // A sphere sits in the way of the hanging tip.
        let mut s = setup(chain(0.0, 9.81));
        s.chains[0].hit_radius = 0.05;
        s.chains[0].colliders = vec!["ball".into()];
        s.colliders.push(SpringCollider {
            name: "ball".into(),
            joint: "anchor".into(),
            offset: Vec3::new(0.0, -2.6, 0.0),
            shape: ColliderShape::Sphere { radius: 0.4 },
        });
        let mut springs = SpringBones::new(s);
        run(&mut springs, &skeleton, 6.0, 60.0);
        assert!(springs.problems().is_empty(), "{:?}", springs.problems());
        let sim = springs.chain_positions("rope");
        for p in &sim[1..] {
            let d = (*p - Vec3::new(0.0, -2.6, 0.0)).length();
            assert!(d >= 0.45 - 1e-3, "{p:?} is {d} from the ball centre");
        }
        // Bone lengths survive the push.
        for w in sim.windows(2) {
            assert!(((w[1] - w[0]).length() - 1.0).abs() < 1e-3);
        }
    }

    #[test]
    fn a_capsule_collider_pushes_out_along_its_axis() {
        let c = WorldCollider {
            a: Vec3::new(0.0, 0.0, 0.0),
            b: Vec3::new(0.0, 2.0, 0.0),
            radius: 0.5,
        };
        let out = push_out(Vec3::new(0.2, 1.0, 0.0), &c, 0.1);
        assert!((out - Vec3::new(0.6, 1.0, 0.0)).length() < 1e-5, "{out:?}");
        let untouched = Vec3::new(2.0, 1.0, 0.0);
        assert_eq!(push_out(untouched, &c, 0.1), untouched);
    }

    #[test]
    fn the_result_does_not_depend_on_the_frame_rate() {
        let skeleton = rope();
        let mut reference = Vec::new();
        for fps in [30.0, 60.0, 120.0, 240.0] {
            let mut springs = SpringBones::new(setup(chain(0.05, 9.81)));
            // Half a second: the chain is still swinging, so a missed step would show.
            reference.push(tips(&skeleton, &run(&mut springs, &skeleton, 0.5, fps)));
        }
        assert!(reference[0][4].y < -0.05, "the chain has started to fall");
        for other in &reference[1..] {
            for (a, b) in reference[0].iter().zip(other) {
                assert!((*a - *b).length() < 1e-5, "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn two_runs_are_bit_identical() {
        let skeleton = rope();
        let go = || {
            let mut springs = SpringBones::new(setup(chain(0.1, 9.81)));
            tips(&skeleton, &run(&mut springs, &skeleton, 1.5, 144.0))
        };
        assert_eq!(go(), go());
    }

    #[test]
    fn a_moving_rig_drags_the_chain() {
        let skeleton = rope();
        let mut springs = SpringBones::new(setup(chain(0.02, 0.0)));
        let mut rig = Transform::default();
        let mut pose = skeleton.bind_pose_pose();
        for _ in 0..120 {
            springs.update(&skeleton, &mut pose, &rig, 1.0 / 60.0, None);
            pose = skeleton.bind_pose_pose();
            rig.translation.z += 0.05;
        }
        let tip = springs.chain_positions("rope")[3];
        // The tip trails behind the rig (smaller z than the root).
        assert!(
            tip.z < rig.translation.z - 0.1,
            "tip z {} vs rig z {}",
            tip.z,
            rig.translation.z
        );
    }

    #[test]
    fn a_teleport_reseeds_the_whole_chain() {
        let skeleton = rope();
        let mut springs = SpringBones::new(setup(chain(0.0, 9.81)));
        let mut rig = Transform::default();
        for _ in 0..60 {
            let mut pose = skeleton.bind_pose_pose();
            springs.update(&skeleton, &mut pose, &rig, 1.0 / 60.0, None);
        }
        rig.translation = Vec3::new(50.0, 0.0, 0.0);
        let mut pose = skeleton.bind_pose_pose();
        springs.update(&skeleton, &mut pose, &rig, 1.0 / 60.0, None);
        for p in springs.chain_positions("rope") {
            assert!((p.x - 50.0).abs() < 5.0, "{p:?} was left behind by the teleport");
        }
    }

    /// Review w11 #8: a root moving further than the chain's length every frame (here 4 m a
    /// frame against a 3 m chain) is fast motion, not a teleport: the chain keeps simulating and
    /// trails behind (it used to reseed every frame and stand rigid). A jump off that motion is
    /// still a teleport.
    #[test]
    fn fast_steady_motion_keeps_the_simulation() {
        let skeleton = rope();
        let mut springs = SpringBones::new(setup(chain(0.02, 0.0)));
        let mut rig = Transform::default();
        for _ in 0..30 {
            let mut pose = skeleton.bind_pose_pose();
            springs.update(&skeleton, &mut pose, &rig, 1.0 / 60.0, None);
            rig.translation.z += 4.0;
        }
        let root_z = springs.chain_positions("rope")[0].z;
        let tip = springs.chain_positions("rope")[3];
        assert!(
            tip.z < root_z - 1.0,
            "the tip trails: tip z {} vs root z {root_z}",
            tip.z
        );
        // A 50 m jump sideways off the motion reseeds.
        rig.translation.x = 50.0;
        let mut pose = skeleton.bind_pose_pose();
        springs.update(&skeleton, &mut pose, &rig, 1.0 / 60.0, None);
        for p in springs.chain_positions("rope") {
            assert!((p.x - 50.0).abs() < 5.0, "{p:?} was left behind by the teleport");
        }
    }

    #[test]
    fn a_zero_substep_frame_keeps_the_last_simulated_aim() {
        let skeleton = rope();
        let mut springs = SpringBones::new(setup(chain(0.0, 0.0)));
        let mut rig = Transform::default();
        let mut pose = skeleton.bind_pose_pose();
        springs.update(&skeleton, &mut pose, &rig, 1.0 / 60.0, None);
        let aim = pose.rotations.clone();
        rig.translation.y = 0.2;
        pose = skeleton.bind_pose_pose();
        springs.update(&skeleton, &mut pose, &rig, 1.0 / 240.0, None);
        assert_eq!(springs.steps_last_frame(), 0);
        for (a, b) in aim.iter().zip(&pose.rotations) {
            assert!(a.angle_between(*b) < 1e-5);
        }
    }

    /// The one-second backlog clamp kept a 0.5 Hz chain below one step
    /// forever.
    #[test]
    fn a_step_rate_under_one_hertz_still_steps() {
        let skeleton = rope();
        let mut s = setup(chain(0.0, 9.81));
        s.step_hz = 0.5;
        let mut springs = SpringBones::new(s);
        let mut total = 0;
        for _ in 0..10 {
            let mut pose = skeleton.bind_pose_pose();
            springs.update(&skeleton, &mut pose, &Transform::default(), 1.0, None);
            total += springs.steps_last_frame();
        }
        assert_eq!(total, 5);
    }

    #[test]
    fn a_zero_step_rate_does_not_poison_the_accumulator() {
        let skeleton = rope();
        let mut s = setup(chain(0.0, 9.81));
        s.step_hz = 0.0;
        let mut springs = SpringBones::new(s);
        let mut pose = skeleton.bind_pose_pose();
        springs.update(&skeleton, &mut pose, &Transform::default(), 1.0 / 60.0, None);
        springs.setup_mut().step_hz = 60.0;
        for _ in 0..4 {
            pose = skeleton.bind_pose_pose();
            springs.update(&skeleton, &mut pose, &Transform::default(), 1.0 / 60.0, None);
        }
        assert!(springs.steps_last_frame() >= 1, "the accumulator is NaN");
    }

    #[test]
    fn a_negative_rig_scale_keeps_the_collider_radius() {
        let skeleton = rope();
        let mut s = setup(chain(0.0, 9.81));
        s.chains[0].colliders = vec!["ball".into()];
        s.colliders.push(SpringCollider {
            name: "ball".into(),
            joint: "anchor".into(),
            offset: Vec3::new(0.0, -2.6, 0.0),
            shape: ColliderShape::Sphere { radius: 0.4 },
        });
        let mut springs = SpringBones::new(s);
        let rig = Transform {
            scale: Vec3::splat(-1.0),
            ..Transform::default()
        };
        let mut pose = Pose::default();
        for _ in 0..360 {
            pose = skeleton.bind_pose_pose();
            springs.update(&skeleton, &mut pose, &rig, 1.0 / 60.0, None);
        }
        let ball = rig.translation + Vec3::new(0.0, 2.6, 0.0);
        let _ = pose;
        for p in &springs.chain_positions("rope")[1..] {
            assert!((*p - ball).length() >= 0.4 - 1e-3, "{p:?} is inside the collider");
        }
    }

    #[test]
    fn lod_freezes_and_reduces() {
        let skeleton = rope();
        let mut s = setup(chain(0.0, 9.81));
        s.lod = SpringLod {
            reduced_distance: 10.0,
            reduced_step_hz: 30.0,
            freeze_distance: 30.0,
        };
        let mut springs = SpringBones::new(s);
        let mut pose = skeleton.bind_pose_pose();
        springs.update(&skeleton, &mut pose, &Transform::default(), 0.034, Some(15.0));
        assert!(springs.reduced() && !springs.frozen());
        assert_eq!(springs.steps_last_frame(), 1);
        let mut pose = skeleton.bind_pose_pose();
        springs.update(&skeleton, &mut pose, &Transform::default(), 0.034, Some(50.0));
        assert!(springs.frozen());
        assert_eq!(pose, skeleton.bind_pose_pose(), "frozen shows the animation");
        assert!(springs.chain_positions("rope").is_empty());
    }

    #[test]
    fn unbound_chains_are_reported_not_fatal() {
        let skeleton = rope();
        let mut c = chain(0.0, 9.81);
        c.joints = vec!["c0".into(), "c2".into()];
        let mut other = chain(0.0, 9.81);
        other.name = "ghost".into();
        other.joints = vec!["nope".into(), "c1".into()];
        let mut springs = SpringBones::new(SpringBoneSetup {
            chains: vec![c, other],
            ..SpringBoneSetup::default()
        });
        let pose = run(&mut springs, &skeleton, 0.5, 60.0);
        assert_eq!(springs.problems().len(), 2, "{:?}", springs.problems());
        assert_eq!(pose, skeleton.bind_pose_pose());
    }

    #[test]
    fn ron_round_trips_and_validates() {
        let text = r#"(
            format_version: 1,
            chains: [(name: "hair", joints: ["a", "b"], stiffness: 0.5, colliders: ["head"])],
            colliders: [(name: "head", joint: "neck", shape: Sphere(radius: 0.1))],
        )"#;
        let setup = SpringBoneSetup::from_ron_str(text).expect("parses");
        assert!((setup.step_hz - 60.0).abs() < f32::EPSILON);
        assert_eq!(setup.chains[0].damping, 0.1);
        let again = SpringBoneSetup::from_ron_str(&setup.to_ron_string().expect("writes")).expect("reparses");
        assert_eq!(setup, again);
        assert!(
            SpringBoneSetup::from_ron_str(&format!("(format_version: {})", SPRING_FORMAT_VERSION + 1))
                .is_err()
        );
        let bad = r#"(format_version: 1, chains: [(name: "x", joints: ["a"])])"#;
        assert!(SpringBoneSetup::from_ron_str(bad).is_err());
        let unknown = r#"(format_version: 1, chains: [(name: "x", joints: ["a", "b"], colliders: ["z"])])"#;
        assert!(SpringBoneSetup::from_ron_str(unknown).is_err());
        let fp = spring_schema_fingerprint();
        for field in [
            "gravity_power",
            "hit_radius",
            "freeze_distance",
            "Capsule",
            "joint_limits",
            "cone_half_angle",
            "twist_min",
            "twist_max",
        ] {
            assert!(fp.contains(field), "{field} missing from {fp}");
        }
    }

    #[test]
    fn v1_document_migrates_to_the_current_version_without_limits() {
        assert_eq!(spring_migration_sources(), vec![1]);
        let v1 = r#"(
            format_version: 1,
            chains: [(name: "hair", joints: ["a", "b"], stiffness: 0.5)],
        )"#;
        let setup = SpringBoneSetup::from_ron_str(v1).expect("v1 loads");
        assert_eq!(setup.format_version, SPRING_FORMAT_VERSION);
        assert!(setup.chains[0].joint_limits.is_empty());
        let upgraded = migrate_spring(v1).expect("migrates");
        assert!(
            upgraded.contains(&format!("format_version: {SPRING_FORMAT_VERSION}")),
            "{upgraded}"
        );
        assert!(!upgraded.contains("joint_limits"), "{upgraded}");
        assert_eq!(SpringBoneSetup::from_ron_str(&upgraded).expect("reparses"), setup);
        // A mislabelled v1 file with v2 `joint_limits` is refused.
        let mislabelled = r#"(
            format_version: 1,
            chains: [(name: "hair", joints: ["a", "b"], joint_limits: [(joint: "a", cone_half_angle: Some(0.5))])],
        )"#;
        assert!(SpringBoneSetup::from_ron_str(mislabelled).is_err());
    }

    #[test]
    fn v2_joint_limits_round_trip_and_invalid_limits_are_rejected() {
        let v2 = r#"(
            format_version: 2,
            chains: [(
                name: "tail",
                joints: ["t0", "t1", "t2"],
                joint_limits: [
                    (joint: "t0", cone_half_angle: Some(0.5), twist_min: Some(-0.2), twist_max: Some(0.2)),
                    (joint: "t1", cone_half_angle: Some(1.0)),
                ],
            )],
        )"#;
        let setup = SpringBoneSetup::from_ron_str(v2).expect("v2 loads");
        assert_eq!(setup.chains[0].joint_limits.len(), 2);
        assert_eq!(setup.chains[0].joint_limits[0].cone_half_angle, Some(0.5));
        assert_eq!(setup.chains[0].joint_limits[0].twist_min, Some(-0.2));
        assert_eq!(setup.chains[0].joint_limits[0].twist_max, Some(0.2));
        assert_eq!(setup.chains[0].joint_limits[1].twist_min, None);
        let text = setup.to_ron_string().expect("writes");
        assert_eq!(SpringBoneSetup::from_ron_str(&text).expect("reloads"), setup);
        for bad in [
            // Unknown joint.
            r#"(format_version: 2, chains: [(name: "t", joints: ["a", "b"], joint_limits: [(joint: "nope", cone_half_angle: Some(0.5))])])"#,
            // Duplicate joint.
            r#"(format_version: 2, chains: [(name: "t", joints: ["a", "b"], joint_limits: [(joint: "a", cone_half_angle: Some(0.5)), (joint: "a", cone_half_angle: Some(0.6))])])"#,
            // Negative cone half-angle.
            r#"(format_version: 2, chains: [(name: "t", joints: ["a", "b"], joint_limits: [(joint: "a", cone_half_angle: Some(-0.1))])])"#,
            // Cone half-angle > PI.
            r#"(format_version: 2, chains: [(name: "t", joints: ["a", "b"], joint_limits: [(joint: "a", cone_half_angle: Some(4.0))])])"#,
            // Inverted twist range.
            r#"(format_version: 2, chains: [(name: "t", joints: ["a", "b"], joint_limits: [(joint: "a", twist_min: Some(0.4), twist_max: Some(-0.4))])])"#,
            // Twist out of -PI..=PI.
            r#"(format_version: 2, chains: [(name: "t", joints: ["a", "b"], joint_limits: [(joint: "a", twist_max: Some(4.0))])])"#,
        ] {
            assert!(SpringBoneSetup::from_ron_str(bad).is_err(), "must reject: {bad}");
        }
    }

    #[test]
    fn non_finite_stiffness_or_damping_is_rejected() {
        for (s, d) in [(f32::NAN, 0.1), (0.5, f32::INFINITY)] {
            let mut c = chain(0.5, 0.0);
            c.name = "hair".into();
            c.joints = vec!["a".into(), "b".into()];
            c.stiffness = s;
            c.damping = d;
            let setup = SpringBoneSetup {
                chains: vec![c],
                ..SpringBoneSetup::default()
            };
            assert!(setup.validate().is_err(), "{s} {d}");
        }
    }

    /// A zero rig rotation (a defaulted buffer)
    /// normalized to NaN and every spring joint's pose rotation became NaN that frame. It now
    /// stands in as identity: the chain simulates as under an identity rig.
    #[test]
    fn a_zero_rig_rotation_does_not_nan_the_chain() {
        let skeleton = rope();
        let mut springs = SpringBones::new(setup(chain(0.0, 9.81)));
        let rig = Transform {
            rotation: Quat::from_xyzw(0.0, 0.0, 0.0, 0.0),
            ..Transform::default()
        };
        for _ in 0..30 {
            let mut pose = skeleton.bind_pose_pose();
            springs.update(&skeleton, &mut pose, &rig, 1.0 / 60.0, None);
            assert!(
                pose.rotations.iter().all(|q| q.is_finite()),
                "{:?}",
                pose.rotations
            );
        }
    }

    /// M3: a zero rotation in the animated pose (one joint) no longer poisons the joints below
    /// it, and a NaN rig translation leaves the animated rotations in place instead of NaN.
    #[test]
    fn a_zero_pose_rotation_or_a_nan_rig_does_not_write_nan() {
        let skeleton = rope();
        let mut springs = SpringBones::new(setup(chain(0.0, 9.81)));
        for frame in 0..30 {
            let mut pose = skeleton.bind_pose_pose();
            pose.rotations[1] = Quat::from_xyzw(0.0, 0.0, 0.0, 0.0);
            let rig = if frame % 2 == 0 {
                Transform::default()
            } else {
                Transform::from_translation(Vec3::NAN)
            };
            springs.update(&skeleton, &mut pose, &rig, 1.0 / 60.0, None);
            for (i, q) in pose.rotations.iter().enumerate() {
                assert!(i == 1 || q.is_finite(), "frame {frame} joint {i}: {q:?}");
            }
        }
    }

    #[test]
    fn clamp_cone_handles_interior_boundary_zero_and_antiparallel() {
        let head = Vec3::new(1.0, 2.0, 3.0);
        let rest = Vec3::X;
        let len = 2.0;
        let half = 0.5_f32;
        // Interior point stays unchanged.
        let inside = head + Vec3::new(det::cos(0.2), det::sin(0.2), 0.0) * len;
        assert_eq!(clamp_cone(head, inside, rest, len, half), inside);
        // Outside point projects onto the cone boundary at exact length.
        let outside = head + Vec3::Y * len;
        let clamped = clamp_cone(head, outside, rest, len, half);
        let d = clamped - head;
        assert!((d.length() - len).abs() < 1e-5);
        let angle = det::acos((d / len).dot(rest).clamp(-1.0, 1.0));
        assert!((angle - half).abs() < 1e-5, "{angle} vs {half}");
        // Zero half-angle locks onto rest direction.
        let zero = clamp_cone(head, outside, rest, len, 0.0);
        assert!((zero - (head + rest * len)).length() < 1e-5);
        // Anti-parallel (180 deg) projects deterministically onto the cone rim.
        let opposite = head - rest * len;
        let anti = clamp_cone(head, opposite, rest, len, half);
        let ad = anti - head;
        assert!(ad.is_finite() && (ad.length() - len).abs() < 1e-5);
        let anti_angle = det::acos((ad / len).dot(rest).clamp(-1.0, 1.0));
        assert!((anti_angle - half).abs() < 1e-5, "{anti_angle} vs {half}");
        // Full sphere (PI) leaves any point untouched.
        assert_eq!(
            clamp_cone(head, opposite, rest, len, std::f32::consts::PI),
            opposite
        );
    }

    #[test]
    fn validate_rejects_malformed_external_fields() {
        for bad in [
            // Out-of-range stiffness.
            r#"(format_version: 2, chains: [(name: "c", joints: ["a", "b"], stiffness: 1.5)])"#,
            // Negative damping.
            r#"(format_version: 2, chains: [(name: "c", joints: ["a", "b"], damping: -0.1)])"#,
            // Negative hit_radius.
            r#"(format_version: 2, chains: [(name: "c", joints: ["a", "b"], hit_radius: -0.05)])"#,
            // Duplicate joint in one chain.
            r#"(format_version: 2, chains: [(name: "c", joints: ["a", "a"])])"#,
            // Empty joint name.
            r#"(format_version: 2, chains: [(name: "c", joints: ["a", ""])])"#,
            // Negative collider radius.
            r#"(format_version: 2, colliders: [(name: "h", joint: "head", shape: Sphere(radius: -0.2))])"#,
            // Empty collider joint.
            r#"(format_version: 2, colliders: [(name: "h", joint: "", shape: Sphere(radius: 0.2))])"#,
            // Negative LOD distance.
            r#"(format_version: 2, lod: (reduced_distance: -1.0, reduced_step_hz: 30.0, freeze_distance: 0.0))"#,
        ] {
            assert!(SpringBoneSetup::from_ron_str(bad).is_err(), "must reject: {bad}");
        }
    }
}
