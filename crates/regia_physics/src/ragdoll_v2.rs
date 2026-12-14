// SPDX-License-Identifier: MPL-2.0
//! Physics v2 ragdoll bridge for `regia_animation` skeletons, editor-free `.ragdoll_v2.ron`
//! data assets, and animation blending (`regia_phys_core::ragdoll`, ADR-14307).
//!
//! Keeps all engine types (`regia_animation::Skeleton`, `regia_animation::Pose`, `glam` math,
//! `serde`/`ron`, ECS [`Resource`]) on the facade side (`regia_physics`), calling
//! `regia_phys_core::ragdoll` purely through plain arrays and core transforms.

use std::fmt;

use glam::{Quat as GlamQuat, Vec3 as GlamVec3};
use regia_animation::{Pose, Skeleton};
use regia_ecs::prelude::*;
use regia_phys_core::body::{BodyDef, BodyType, Material, ShapeDef};
use regia_phys_core::constants::PI;
use regia_phys_core::det_math::{Mode, PinnedLibm};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::hash::StateHash;
use regia_phys_core::joint::{JointProfile, MotorSettings, SpringSettings, SwingType};
use regia_phys_core::linalg::{Quaternion, Transform, Vec3};
use regia_phys_core::ragdoll::{
    CoreSkeleton, CoreSkeletonMapper, CoreSkeletonPose, Ragdoll, RagdollDriveMode, RagdollError,
    RagdollJointLimits, RagdollSettings,
};
use regia_phys_core::solver::schedule::{JointSchedule, ScheduleError, SubstepMultiplier};
use regia_phys_core::world::{World, WorldDef};
use serde::{Deserialize, Serialize};

/// Registry name of the authored `.ragdoll_v2.ron` format.
pub const RAGDOLL_V2_FORMAT: &str = "ragdoll-v2";

/// Format version of [`RagdollV2Asset`].
pub const RAGDOLL_V2_FORMAT_VERSION: u32 = 1;

/// Collision shape description in an editor-free [`RagdollV2Asset`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum RagdollV2ShapeAsset {
    /// Sphere centered at the part origin.
    Sphere {
        /// Radius in meters.
        radius: f32,
    },
    /// Capsule along `axis` with half segment length `half_length` and radius `radius`.
    Capsule {
        /// Half-length of the inner segment in meters.
        half_length: f32,
        /// Capsule radius in meters.
        radius: f32,
        /// Unit axis direction in part-local space.
        axis: [f32; 3],
    },
    /// Box centered at the part origin with half-extents `[hx, hy, hz]` in meters.
    Box {
        /// Half-extents along local X, Y, Z in meters.
        half_extents: [f32; 3],
    },
}

impl RagdollV2ShapeAsset {
    /// Convert to a `regia_phys_core` [`Shape`].
    #[must_use]
    pub fn to_core_shape(self) -> Shape {
        match self {
            Self::Sphere { radius } => Shape::sphere(Vec3::ZERO, radius.max(0.01)),
            Self::Capsule {
                half_length,
                radius,
                axis,
            } => {
                let dir = Vec3::new(axis[0], axis[1], axis[2]).normalize();
                let dir = if dir.length_squared() < 1e-6 { Vec3::Y } else { dir };
                let hl = half_length.max(0.005);
                Shape::capsule(dir.scale(-hl), dir.scale(hl), radius.max(0.01))
            }
            Self::Box { half_extents } => Shape::cuboid(
                half_extents[0].max(0.01),
                half_extents[1].max(0.01),
                half_extents[2].max(0.01),
            ),
        }
    }
}

/// Swing-twist joint limits and motor defaults in a [`RagdollV2Asset`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RagdollV2LimitsAsset {
    /// Twist axis (local X of joint frame) in rest-pose model space.
    pub twist_axis: [f32; 3],
    /// Plane axis (local Z of joint frame) in rest-pose model space.
    pub plane_axis: [f32; 3],
    /// Half-cone angle swinging toward the normal axis, degrees in `[0, 180]`.
    pub normal_half_cone_deg: f32,
    /// Half-cone angle swinging in the plane, degrees in `[0, 180]`.
    pub plane_half_cone_deg: f32,
    /// Minimum twist angle in degrees `[-180, 180]`.
    pub twist_min_deg: f32,
    /// Maximum twist angle in degrees `[-180, 180]`.
    pub twist_max_deg: f32,
    /// Passive joint friction torque (N*m) when unpowered.
    pub max_friction_torque: f32,
    /// Motor spring frequency (Hz) at strength 1.0.
    pub motor_frequency_hz: f32,
    /// Motor damping ratio at strength 1.0.
    pub motor_damping_ratio: f32,
    /// Motor maximum torque (N*m) at strength 1.0.
    pub max_motor_torque: f32,
}

impl Default for RagdollV2LimitsAsset {
    fn default() -> Self {
        Self {
            twist_axis: [0.0, 1.0, 0.0],
            plane_axis: [1.0, 0.0, 0.0],
            normal_half_cone_deg: 45.0,
            plane_half_cone_deg: 35.0,
            twist_min_deg: -25.0,
            twist_max_deg: 25.0,
            max_friction_torque: 6.0,
            motor_frequency_hz: 18.0,
            motor_damping_ratio: 1.0,
            max_motor_torque: 220.0,
        }
    }
}

/// One bone-to-part mapping entry in a [`RagdollV2Asset`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RagdollV2PartAsset {
    /// Joint name in the target [`Skeleton`].
    pub bone: String,
    /// Collision shape in part-local coordinates.
    pub shape: RagdollV2ShapeAsset,
    /// Part mass in kilograms (`<= 0.0` for static).
    pub mass: f32,
    /// Optional joint limits connecting this part to its nearest simulated ancestor (`None` for root).
    pub limits: Option<RagdollV2LimitsAsset>,
}

/// Editor-free ragdoll data asset mapping `regia_animation::Skeleton` bones to physics v2 ragdoll
/// parts, serializable to and from RON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RagdollV2Asset {
    /// Asset schema version (`1`).
    pub format_version: u32,
    /// Run Jolt-ported mass-ratio and inertia stabilization (`RagdollSettings::stabilize`).
    pub stabilize: bool,
    /// Whether non-adjacent parts of the same ragdoll collide with each other.
    pub self_collision: bool,
    /// Positive solver substeps per step (recommended: `8`); must match the shared World when spawning.
    pub substeps: u32,
    /// Hard joint row stiffness in Hz (recommended: `120.0`).
    pub constraint_hertz: f32,
    /// Hard joint row damping ratio (recommended: `1.5`).
    pub constraint_damping_ratio: f32,
    /// Simulated bone entries.
    pub parts: Vec<RagdollV2PartAsset>,
}

impl Default for RagdollV2Asset {
    fn default() -> Self {
        let p = RagdollSettings::RAGDOLL_PROFILE;
        Self {
            format_version: RAGDOLL_V2_FORMAT_VERSION,
            stabilize: true,
            self_collision: false,
            substeps: p.substeps,
            constraint_hertz: p.constraint_hertz,
            constraint_damping_ratio: p.constraint_damping_ratio,
            parts: Vec::new(),
        }
    }
}

impl RagdollV2Asset {
    /// Deserialize a [`RagdollV2Asset`] from RON text and check `format_version`.
    ///
    /// # Errors
    /// Returns [`RagdollV2Error`] on syntax error, unsupported version, or empty parts list.
    pub fn from_ron_str(src: &str) -> Result<Self, RagdollV2Error> {
        let asset: Self = ron::from_str(src).map_err(|e| RagdollV2Error::AssetParse(e.to_string()))?;
        if asset.format_version != RAGDOLL_V2_FORMAT_VERSION {
            return Err(RagdollV2Error::UnsupportedVersion(asset.format_version));
        }
        if asset.parts.is_empty() {
            return Err(RagdollV2Error::EmptyAsset);
        }
        Ok(asset)
    }

    /// Serialize this asset to pretty RON text.
    ///
    /// # Errors
    /// Returns [`RagdollV2Error::AssetParse`] if serialization fails.
    pub fn to_ron_string(&self) -> Result<String, RagdollV2Error> {
        ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| RagdollV2Error::AssetParse(e.to_string()))
    }

    /// Derive a sensible editor-free ragdoll asset directly from any [`Skeleton`]'s bone names,
    /// parent hierarchy, and bind pose.
    #[must_use]
    pub fn from_skeleton_defaults(skeleton: &Skeleton) -> Self {
        let n = skeleton.len();
        let model_poses = skeleton_bind_model_poses(skeleton);
        let mut parts = Vec::with_capacity(n);

        for i in 0..n {
            // Compute characteristic limb length from the first child (or parent offset).
            let mut seg_dir = Vec3::Y;
            let mut seg_len = 0.22_f32;
            if let Some(child_idx) = skeleton.parents.iter().position(|p| *p == Some(i as u32)) {
                let d = model_poses[child_idx].p - model_poses[i].p;
                let len = d.length();
                if len > 0.04 {
                    seg_len = len;
                    seg_dir = d.scale(1.0 / len);
                }
            } else if let Some(parent_idx) = skeleton.parent_of(i) {
                let d = model_poses[i].p - model_poses[parent_idx].p;
                let len = d.length();
                if len > 0.04 {
                    seg_len = len.min(0.35);
                    seg_dir = d.scale(1.0 / len);
                }
            }

            let radius = (seg_len * 0.22).clamp(0.04, 0.12);
            let half_length = (seg_len * 0.35).clamp(0.03, 0.20);
            let local_axis = model_poses[i].q.inv_rotate(seg_dir).normalize();
            let axis = [local_axis.x, local_axis.y, local_axis.z];

            let is_root = skeleton.parent_of(i).is_none();
            let mass = if is_root {
                10.0
            } else {
                (seg_len * 18.0).clamp(1.5, 10.0)
            };

            let limits = if is_root {
                None
            } else {
                let twist = seg_dir.normalize();
                let plane = twist.perp();
                Some(RagdollV2LimitsAsset {
                    twist_axis: [twist.x, twist.y, twist.z],
                    plane_axis: [plane.x, plane.y, plane.z],
                    ..RagdollV2LimitsAsset::default()
                })
            };

            parts.push(RagdollV2PartAsset {
                bone: skeleton.joint_names[i].clone(),
                shape: RagdollV2ShapeAsset::Capsule {
                    half_length,
                    radius,
                    axis,
                },
                mass,
                limits,
            });
        }

        Self {
            parts,
            ..Self::default()
        }
    }
}

/// Errors returned by the `regia_physics::ragdoll_v2` bridge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RagdollV2Error {
    /// Failed to parse or serialize a [`RagdollV2Asset`].
    AssetParse(String),
    /// Asset format version is unsupported.
    UnsupportedVersion(u32),
    /// Asset has no parts.
    EmptyAsset,
    /// Asset references a bone name not present in the [`Skeleton`].
    UnknownBone(String),
    /// Asset lists the same bone twice.
    DuplicateBone(String),
    /// Skeleton failed validation or is empty.
    InvalidSkeleton(String),
    /// Ragdoll id was not found in [`RagdollV2World`].
    NotFound(u64),
    /// Core physics ragdoll error.
    Core(RagdollError),
    /// Core solver scheduling rejected a body or joint handle.
    Schedule(ScheduleError),
}

impl fmt::Display for RagdollV2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AssetParse(msg) => write!(f, "ragdoll_v2 asset error: {msg}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported ragdoll_v2 asset version {v}"),
            Self::EmptyAsset => f.write_str("ragdoll_v2 asset has no parts"),
            Self::UnknownBone(b) => write!(f, "ragdoll_v2 asset references unknown bone {b:?}"),
            Self::DuplicateBone(b) => write!(f, "ragdoll_v2 asset duplicates bone {b:?}"),
            Self::InvalidSkeleton(msg) => write!(f, "invalid skeleton: {msg}"),
            Self::NotFound(id) => write!(f, "ragdoll_v2 id {id} not found"),
            Self::Core(e) => write!(f, "core ragdoll error: {e}"),
            Self::Schedule(e) => write!(f, "solver scheduling error: {e}"),
        }
    }
}

impl std::error::Error for RagdollV2Error {}

impl From<RagdollError> for RagdollV2Error {
    fn from(e: RagdollError) -> Self {
        Self::Core(e)
    }
}

/// Built bridge tying a `regia_animation::Skeleton` to a core [`RagdollSettings`] and
/// [`CoreSkeletonMapper`].
#[derive(Clone, Debug)]
pub struct RagdollV2Rig {
    /// Mirror of the full animation skeleton in core types.
    pub anim_skeleton: CoreSkeleton,
    /// Core ragdoll settings (with stabilization and collision filtering applied).
    pub ragdoll_settings: RagdollSettings,
    /// Bidirectional mapper between the low-detail ragdoll skeleton and full animation skeleton.
    pub mapper: CoreSkeletonMapper,
    /// Simulated bone names in ragdoll part order.
    pub part_names: Vec<String>,
    /// Model-space bind pose of the full animation skeleton.
    pub rest_anim_model: Vec<Transform>,
}

/// High-level drive mode for a ragdoll in [`RagdollV2World`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RagdollV2Mode {
    /// Full unpowered ragdoll (all motor strengths 0).
    Full,
    /// Powered ragdoll tracking animated pose with per-part strengths.
    Powered,
    /// Kinematic velocity-driven tracking.
    Kinematic,
    /// Smooth get-up blend back to the rest/animated pose.
    GetUp,
}

/// World-space snapshot of one ragdoll part for gameplay or agent inspection.
#[derive(Clone, Debug, PartialEq)]
pub struct RagdollV2PartPose {
    /// Skeleton bone name.
    pub name: String,
    /// Part index in the ragdoll.
    pub part_index: usize,
    /// Depth from skeleton root (`0` = root).
    pub depth: u32,
    /// World-space position (m).
    pub position: [f32; 3],
    /// World-space orientation quaternion `[x, y, z, w]`.
    pub rotation: [f32; 4],
    /// Linear velocity (m/s).
    pub linear_velocity: [f32; 3],
    /// Angular velocity (rad/s).
    pub angular_velocity: [f32; 3],
    /// Whether this body is currently awake.
    pub awake: bool,
    /// Current motor strength in `[0.0, 1.0]`.
    pub strength: f32,
}

#[inline]
fn to_core_vec3(v: GlamVec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

#[inline]
fn to_glam_vec3(v: Vec3) -> GlamVec3 {
    GlamVec3::new(v.x, v.y, v.z)
}

#[inline]
fn to_core_quat(q: GlamQuat) -> Quaternion {
    Quaternion::new(Vec3::new(q.x, q.y, q.z), q.w).normalize()
}

#[inline]
fn to_glam_quat(q: Quaternion) -> GlamQuat {
    GlamQuat::from_xyzw(q.v.x, q.v.y, q.v.z, q.s).normalize()
}

/// Convert a `regia_animation::Skeleton` into a core [`CoreSkeleton`].
#[must_use]
pub fn animation_to_core_skeleton(skeleton: &Skeleton) -> CoreSkeleton {
    let mut core = CoreSkeleton::default();
    for i in 0..skeleton.len() {
        let parent = skeleton.parent_of(i).map_or(-1, |p| p as i32);
        core.add_joint(skeleton.joint_names[i].clone(), parent);
    }
    core
}

/// Compute model-space rigid bind transforms of a `regia_animation::Skeleton`.
#[must_use]
pub fn skeleton_bind_model_poses(skeleton: &Skeleton) -> Vec<Transform> {
    let n = skeleton.len();
    let mut model = vec![Transform::IDENTITY; n];
    for i in 0..n {
        let local = skeleton.bind_pose.get(i).copied().unwrap_or_default();
        let local_xf = Transform::new(to_core_vec3(local.translation), to_core_quat(local.rotation));
        if let Some(p) = skeleton.parent_of(i)
            && p < i
        {
            let parent_xf = model[p];
            model[i] = Transform::new(
                parent_xf.apply(local_xf.p),
                parent_xf.q.mul_quat(local_xf.q).normalize(),
            );
        } else {
            model[i] = local_xf;
        }
    }
    model
}

/// Build a [`RagdollV2Rig`] from a `regia_animation::Skeleton` and an editor-free
/// [`RagdollV2Asset`].
///
/// Selected bones are sorted into topological (parent-first) order matching `skeleton`, each
/// connected to its nearest simulated ancestor in `skeleton.parents`. The low-detail ragdoll
/// skeleton is passed as plain arrays to [`RagdollSettings::from_arrays`].
///
/// # Errors
/// Returns [`RagdollV2Error`] if the skeleton or asset is invalid or references unknown/duplicate
/// bones.
pub fn build_ragdoll_from_skeleton(
    skeleton: &Skeleton,
    asset: &RagdollV2Asset,
    root_world_offset: GlamVec3,
) -> Result<RagdollV2Rig, RagdollV2Error> {
    let _span = tracing::trace_span!("physics.ragdoll_v2_build").entered();
    if skeleton.is_empty() {
        return Err(RagdollV2Error::InvalidSkeleton("skeleton has no joints".into()));
    }
    skeleton
        .validate()
        .map_err(|e| RagdollV2Error::InvalidSkeleton(e.to_string()))?;
    if asset.format_version != RAGDOLL_V2_FORMAT_VERSION {
        return Err(RagdollV2Error::UnsupportedVersion(asset.format_version));
    }
    if asset.parts.is_empty() {
        return Err(RagdollV2Error::EmptyAsset);
    }

    let anim_skeleton = animation_to_core_skeleton(skeleton);
    let rest_anim_model = skeleton_bind_model_poses(skeleton);

    // Resolve each asset part to its skeleton joint index, rejecting unknown or duplicate bones.
    let mut resolved: Vec<(usize, &RagdollV2PartAsset)> = Vec::with_capacity(asset.parts.len());
    for part in &asset.parts {
        let Some(joint_idx) = skeleton.joint_index(&part.bone) else {
            return Err(RagdollV2Error::UnknownBone(part.bone.clone()));
        };
        let ju = joint_idx as usize;
        if resolved.iter().any(|&(idx, _)| idx == ju) {
            return Err(RagdollV2Error::DuplicateBone(part.bone.clone()));
        }
        resolved.push((ju, part));
    }
    // Sort by skeleton index so parents always precede children (topological order).
    resolved.sort_by_key(|&(idx, _)| idx);

    let m = resolved.len();
    let mut skel_to_part = vec![-1_i32; skeleton.len()];
    for (part_idx, &(skel_idx, _)) in resolved.iter().enumerate() {
        skel_to_part[skel_idx] = part_idx as i32;
    }

    let offset = to_core_vec3(root_world_offset);
    let deg = PI / 180.0;
    let mut parents = Vec::with_capacity(m);
    let mut rest_poses_world = Vec::with_capacity(m);
    let mut rest_poses_model = Vec::with_capacity(m);
    let mut shapes = Vec::with_capacity(m);
    let mut masses = Vec::with_capacity(m);
    let mut limits = Vec::with_capacity(m);
    let mut part_names = Vec::with_capacity(m);

    for (part_idx, &(skel_idx, part_asset)) in resolved.iter().enumerate() {
        // Walk up `skeleton.parents` to find the nearest simulated ancestor.
        let mut parent_part = -1_i32;
        let mut cur = skeleton.parent_of(skel_idx);
        while let Some(p) = cur {
            if skel_to_part[p] >= 0 {
                parent_part = skel_to_part[p];
                break;
            }
            cur = skeleton.parent_of(p);
        }
        parents.push(parent_part);

        let model_xf = rest_anim_model[skel_idx];
        let world_xf = Transform::new(model_xf.p + offset, model_xf.q);
        rest_poses_model.push(model_xf);
        rest_poses_world.push(world_xf);
        shapes.push(part_asset.shape.to_core_shape());
        masses.push(part_asset.mass);
        part_names.push(part_asset.bone.clone());

        let core_lim = if parent_part >= 0 {
            let lim = part_asset.limits.unwrap_or_default();
            let motor = MotorSettings::with_limits(
                SpringSettings::frequency_and_damping(
                    lim.motor_frequency_hz.max(0.0),
                    lim.motor_damping_ratio.max(0.0),
                ),
                0.0,
                lim.max_motor_torque.max(0.0),
            );
            Some(RagdollJointLimits {
                anchor: world_xf.p,
                twist_axis: Vec3::new(lim.twist_axis[0], lim.twist_axis[1], lim.twist_axis[2]),
                plane_axis: Vec3::new(lim.plane_axis[0], lim.plane_axis[1], lim.plane_axis[2]),
                swing_type: SwingType::Cone,
                normal_half_cone_angle: (lim.normal_half_cone_deg * deg).clamp(0.0, PI),
                plane_half_cone_angle: (lim.plane_half_cone_deg * deg).clamp(0.0, PI),
                twist_min_angle: (lim.twist_min_deg * deg).clamp(-PI, PI),
                twist_max_angle: (lim.twist_max_deg * deg).clamp(-PI, PI),
                max_friction_torque: lim.max_friction_torque.max(0.0),
                swing_motor: motor,
                twist_motor: motor,
            })
        } else {
            let _ = part_idx;
            None
        };
        limits.push(core_lim);
    }

    let profile = JointProfile {
        substeps: asset.substeps.max(1),
        constraint_hertz: asset.constraint_hertz.max(1.0),
        constraint_damping_ratio: asset.constraint_damping_ratio.max(0.0),
    };
    let mut settings =
        RagdollSettings::from_arrays(&parents, &rest_poses_world, &shapes, &masses, &limits, profile)?;

    for (i, name) in part_names.iter().enumerate() {
        settings.skeleton.joints[i].name = name.clone();
        let p = parents[i];
        settings.skeleton.joints[i].parent_name = if p >= 0 {
            part_names[p as usize].clone()
        } else {
            String::new()
        };
    }

    if asset.stabilize && !settings.stabilize() {
        return Err(RagdollV2Error::Core(RagdollError::StabilizeFailed));
    }
    settings.disable_parent_child_collisions(Some(&rest_poses_world), 0.02);
    settings.self_collision = asset.self_collision;

    let mut mapper = CoreSkeletonMapper::default();
    mapper.initialize_by_name(
        &settings.skeleton,
        &rest_poses_model,
        &anim_skeleton,
        &rest_anim_model,
    );
    mapper.lock_all_translations(&anim_skeleton, &rest_anim_model);

    Ok(RagdollV2Rig {
        anim_skeleton,
        ragdoll_settings: settings,
        mapper,
        part_names,
        rest_anim_model,
    })
}

/// Map an animated [`Pose`] on `skeleton` into a target [`CoreSkeletonPose`] for driving the
/// ragdoll's joint motors or kinematics. Missing animation channels use the skeleton's bind pose.
/// The skeleton must be the one used to build `rig`.
#[must_use]
pub fn anim_pose_to_core_ragdoll_pose(
    rig: &RagdollV2Rig,
    skeleton: &Skeleton,
    anim_pose: &Pose,
    root_world_offset: GlamVec3,
) -> CoreSkeletonPose {
    let _span = tracing::trace_span!("physics.ragdoll_v2_animation_target").entered();
    let complete_pose = complete_animation_pose(skeleton, anim_pose);
    let n = skeleton.len();
    let mut anim_model = vec![Transform::IDENTITY; n];
    for i in 0..n {
        let local = Transform::new(
            to_core_vec3(complete_pose.translations[i]),
            to_core_quat(complete_pose.rotations[i]),
        );
        if let Some(p) = skeleton.parent_of(i)
            && p < i
        {
            anim_model[i] = Transform::new(
                anim_model[p].apply(local.p),
                anim_model[p].q.mul_quat(local.q).normalize(),
            );
        } else {
            anim_model[i] = local;
        }
    }

    let m = rig.ragdoll_settings.parts.len();
    let mut ragdoll_model = vec![Transform::IDENTITY; m];
    rig.mapper.map_reverse(&anim_model, &mut ragdoll_model);

    let offset = to_core_vec3(root_world_offset);
    let ragdoll_world: Vec<Transform> = ragdoll_model
        .into_iter()
        .map(|xf| Transform::new(xf.p + offset, xf.q))
        .collect();
    CoreSkeletonPose::from_world_poses(&rig.ragdoll_settings.skeleton, &ragdoll_world)
}

/// Read the live ragdoll pose from `world`, map it onto the full animation [`Skeleton`] through
/// `rig.mapper` (with locked bone translations to remove constraint stretch), and blend with
/// `anim_pose` by `blend_weight` (`0.0` = pure animation, `1.0` = pure physics). For a positive weight,
/// missing animation channels use the bind pose. Use the skeleton that was used to build `rig`.
#[must_use]
pub fn core_ragdoll_to_anim_pose(
    rig: &RagdollV2Rig,
    world: &World,
    ragdoll: &Ragdoll,
    skeleton: &Skeleton,
    anim_pose: &Pose,
    blend_weight: f32,
) -> Pose {
    let _span = tracing::trace_span!("physics.ragdoll_v2_animation_blend").entered();
    let w = blend_weight.clamp(0.0, 1.0);
    if w <= 0.0 || skeleton.is_empty() {
        return anim_pose.clone();
    }

    let m = ragdoll.body_count();
    let mut root_offset = Vec3::ZERO;
    let mut ragdoll_model = vec![Transform::IDENTITY; m];
    ragdoll.get_pose(world, &mut root_offset, &mut ragdoll_model);
    let ragdoll_world: Vec<Transform> = ragdoll_model
        .iter()
        .map(|xf| Transform::new(xf.p + root_offset, xf.q))
        .collect();

    let complete_pose = complete_animation_pose(skeleton, anim_pose);
    let n = skeleton.len();
    let anim_local: Vec<Transform> = (0..n)
        .map(|i| {
            Transform::new(
                to_core_vec3(complete_pose.translations[i]),
                to_core_quat(complete_pose.rotations[i]),
            )
        })
        .collect();

    let mut out_model = vec![Transform::IDENTITY; n];
    rig.mapper.map(&ragdoll_world, &anim_local, &mut out_model);

    // Convert model-space mapped transforms back into local Pose space.
    let mut phys_pose = Pose::from_identity(n);
    for i in 0..n {
        let local = if let Some(p) = skeleton.parent_of(i)
            && p < n
        {
            out_model[p].inv_mul(out_model[i])
        } else {
            out_model[i]
        };
        phys_pose.translations[i] = to_glam_vec3(local.p);
        phys_pose.rotations[i] = to_glam_quat(local.q);
        phys_pose.scales[i] = complete_pose.scales[i];
    }

    let mut blended = complete_pose;
    blended.blend_from(&phys_pose, w);
    blended
}

/// Fill independent missing animation channels from the bind pose so mapper indices remain valid.
fn complete_animation_pose(skeleton: &Skeleton, pose: &Pose) -> Pose {
    let mut complete = Pose::from_identity(skeleton.len());
    for i in 0..skeleton.len() {
        let bind = skeleton.bind_pose.get(i).copied().unwrap_or_default();
        complete.translations[i] = pose.translations.get(i).copied().unwrap_or(bind.translation);
        complete.rotations[i] = pose.rotations.get(i).copied().unwrap_or(bind.rotation);
        complete.scales[i] = pose.scales.get(i).copied().unwrap_or(bind.scale);
    }
    complete
}

/// Requested and effective solver scheduling for a live ragdoll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RagdollV2SolverState {
    /// Largest request on the parent joints or dynamic parts.
    pub substep_multiplier: SubstepMultiplier,
    /// Maximum effective request across the parts' islands, including other touching bodies.
    pub effective_multiplier: SubstepMultiplier,
    /// Parent-joint priorities in part order; roots have priority zero.
    pub joint_priorities: Vec<u8>,
    /// Awake graph records in serial overflow across the whole world.
    pub overflow_constraints: usize,
}

/// Live ragdoll entry stored inside [`RagdollV2World`].
struct RagdollV2Entry {
    id: u64,
    rig: RagdollV2Rig,
    ragdoll: Ragdoll,
    rest_pose: CoreSkeletonPose,
    get_up_duration: f32,
}

/// ECS [`Resource`] hosting physics v2 ragdolls on a deterministic `regia_phys_core::World`
/// (used by games and the `ragdoll.spawn_from_skeleton` / `ragdoll.set_strength` /
/// `ragdoll.part_poses` agent protocol methods).
#[derive(Resource)]
pub struct RagdollV2World {
    /// Underlying Soft Step physics world.
    pub world: World,
    entries: Vec<RagdollV2Entry>,
    next_id: u64,
}

impl Default for RagdollV2World {
    fn default() -> Self {
        let profile = RagdollSettings::RAGDOLL_PROFILE;
        let mut world = World::new(WorldDef {
            gravity: Vec3::new(0.0, -9.81, 0.0),
            substeps: profile.substeps as usize,
            mode: Mode::Strict,
            enable_sleep: true,
            ..WorldDef::default()
        });
        let mut ground = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
        ground.material = Material {
            friction: 0.8,
            restitution: 0.0,
            rolling_resistance: 0.0,
            tangent_velocity: Vec3::ZERO,
        };
        let _ = world.create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ground));
        Self {
            world,
            entries: Vec::new(),
            next_id: 1,
        }
    }
}

impl RagdollV2World {
    /// Spawn a ragdoll from a `regia_animation::Skeleton` and [`RagdollV2Asset`], returning its
    /// stable ragdoll id.
    ///
    /// # Errors
    /// Returns [`RagdollV2Error`] if the skeleton, asset, or body/joint creation fails, including
    /// an asset substep count that differs from the configured [`WorldDef::substeps`].
    pub fn spawn_from_skeleton(
        &mut self,
        skeleton: &Skeleton,
        asset: &RagdollV2Asset,
        root_offset: GlamVec3,
    ) -> Result<u64, RagdollV2Error> {
        if asset.substeps == 0 || asset.substeps as usize != self.world.def().substeps {
            return Err(RagdollV2Error::AssetParse(format!(
                "asset substeps {} must be positive and match world substeps {}",
                asset.substeps,
                self.world.def().substeps
            )));
        }
        let rig = build_ragdoll_from_skeleton(skeleton, asset, root_offset)?;
        let id = self.next_id;
        let group_id = u32::try_from(id).map_err(|_| {
            RagdollV2Error::Core(RagdollError::Body(
                regia_phys_core::world::BodyError::InvalidDefinition,
            ))
        })?;
        let ragdoll = rig.ragdoll_settings.create_ragdoll(&mut self.world, group_id)?;
        self.next_id += 1;
        let rest_world = ragdoll.world_poses(&self.world);
        let rest_pose = CoreSkeletonPose::from_world_poses(&rig.ragdoll_settings.skeleton, &rest_world);
        self.entries.push(RagdollV2Entry {
            id,
            rig,
            ragdoll,
            rest_pose,
            get_up_duration: 0.75,
        });
        Ok(id)
    }

    /// Update uniform and/or per-part motor strengths (`0.0..=1.0`) and optional drive mode.
    ///
    /// # Errors
    /// Returns [`RagdollV2Error::NotFound`] or [`RagdollV2Error::UnknownBone`].
    pub fn set_strength(
        &mut self,
        id: u64,
        uniform: Option<f32>,
        per_part: &[(String, f32)],
        mode: Option<RagdollV2Mode>,
    ) -> Result<(), RagdollV2Error> {
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.id == id)
            .ok_or(RagdollV2Error::NotFound(id))?;

        // Validate all named bones before mutating state.
        let mut resolved_parts = Vec::with_capacity(per_part.len());
        for (name, val) in per_part {
            let Some(idx) = entry.rig.part_names.iter().position(|n| n == name) else {
                return Err(RagdollV2Error::UnknownBone(name.clone()));
            };
            resolved_parts.push((idx, val.clamp(0.0, 1.0)));
        }

        if let Some(s) = uniform {
            entry.ragdoll.set_strength_all(&mut self.world, s);
        }
        for (idx, val) in resolved_parts {
            entry.ragdoll.set_part_strength(&mut self.world, idx, val);
        }
        if let Some(m) = mode {
            match m {
                RagdollV2Mode::Full => entry.ragdoll.set_full_ragdoll(&mut self.world),
                RagdollV2Mode::Powered => {
                    entry
                        .ragdoll
                        .drive_to_pose_using_motors(&mut self.world, &entry.rest_pose);
                }
                RagdollV2Mode::Kinematic => {
                    entry.ragdoll.set_kinematic(&mut self.world);
                }
                RagdollV2Mode::GetUp => {
                    entry.ragdoll.start_get_up(&self.world, entry.get_up_duration);
                }
            }
        }
        Ok(())
    }

    /// Change a ragdoll's substep request or enable its hierarchy priority classes.
    ///
    /// A `None` argument preserves that setting. Hierarchy priorities saturate the stored
    /// leaf-to-root key at class 3. Requests affect the whole connected island, including other
    /// bodies that touch it. No asset format changes and no position projection is enabled.
    ///
    /// # Errors
    /// Returns `NotFound` for an unknown ragdoll or `Schedule` for a stale core handle.
    pub fn set_solver_schedule(
        &mut self,
        id: u64,
        multiplier: Option<SubstepMultiplier>,
        priorities: Option<bool>,
    ) -> Result<(), RagdollV2Error> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.id == id)
            .ok_or(RagdollV2Error::NotFound(id))?;
        let mut dynamic_parts = Vec::new();
        for &body in entry.ragdoll.body_ids() {
            self.world
                .island_substep_multiplier(body)
                .map_err(RagdollV2Error::Schedule)?;
            if self.world.body_type(body) == regia_phys_core::BodyType::Dynamic {
                dynamic_parts.push(body);
            }
        }
        let mut changes = Vec::new();
        for (i, joint) in entry.ragdoll.joint_ids().iter().enumerate() {
            if let Some(joint) = joint {
                let old = self
                    .world
                    .joint_schedule(*joint)
                    .map_err(RagdollV2Error::Schedule)?;
                changes.push((
                    *joint,
                    JointSchedule {
                        priority: priorities.map_or(old.priority, |on| {
                            if on {
                                entry.ragdoll.constraint_priorities()[i].min(3) as u8
                            } else {
                                0
                            }
                        }),
                        multiplier: multiplier.unwrap_or(old.multiplier),
                    },
                ));
            }
        }
        // Parent joints and dynamic parts carry requests; collision-filter joints have no solver rows.
        for (joint, settings) in changes {
            self.world
                .set_joint_schedule(joint, settings)
                .map_err(RagdollV2Error::Schedule)?;
        }
        if let Some(m) = multiplier {
            for body in dynamic_parts {
                self.world
                    .set_body_substep_multiplier(body, m)
                    .map_err(RagdollV2Error::Schedule)?;
            }
        }
        Ok(())
    }

    /// Read a ragdoll's requests, current island multiplier and world overflow count.
    ///
    /// # Errors
    /// Returns `NotFound` for an unknown ragdoll or `Schedule` for a stale core handle.
    pub fn solver_schedule(&self, id: u64) -> Result<RagdollV2SolverState, RagdollV2Error> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.id == id)
            .ok_or(RagdollV2Error::NotFound(id))?;
        let mut substep_multiplier = SubstepMultiplier::One;
        let mut effective_multiplier = SubstepMultiplier::One;
        for &body in entry.ragdoll.body_ids() {
            effective_multiplier = effective_multiplier.max(
                self.world
                    .island_substep_multiplier(body)
                    .map_err(RagdollV2Error::Schedule)?,
            );
            if self.world.body_type(body) == regia_phys_core::BodyType::Dynamic {
                substep_multiplier = substep_multiplier.max(
                    self.world
                        .body_substep_multiplier(body)
                        .map_err(RagdollV2Error::Schedule)?,
                );
            }
        }
        let mut joint_priorities = Vec::with_capacity(entry.ragdoll.body_count());
        for joint in entry.ragdoll.joint_ids() {
            joint_priorities.push(match joint {
                Some(j) => {
                    let schedule = self.world.joint_schedule(*j).map_err(RagdollV2Error::Schedule)?;
                    substep_multiplier = substep_multiplier.max(schedule.multiplier);
                    schedule.priority
                }
                None => 0,
            });
        }
        Ok(RagdollV2SolverState {
            substep_multiplier,
            effective_multiplier,
            joint_priorities,
            overflow_constraints: self
                .world
                .solver_schedule_stats()
                .overflow_by_priority
                .iter()
                .sum(),
        })
    }

    /// Advance all active ragdolls and the underlying physics v2 world by `dt` seconds.
    pub fn step(&mut self, dt: f32) {
        let _span = tracing::trace_span!("physics.ragdoll_v2_step").entered();
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        for entry in &mut self.entries {
            match entry.ragdoll.drive_mode() {
                RagdollDriveMode::GetUp { .. } => {
                    let _ = entry.ragdoll.step_get_up(&mut self.world, &entry.rest_pose, dt);
                }
                RagdollDriveMode::Kinematic => {
                    entry.ragdoll.drive_to_pose_using_kinematics(
                        &mut self.world,
                        entry.rest_pose.root_offset,
                        &entry.rest_pose.model_poses,
                        dt,
                    );
                }
                _ => {}
            }
        }
        self.world.step_with_math(dt, &PinnedLibm);
    }

    /// Read world-space part poses for ragdoll `id`.
    ///
    /// # Errors
    /// Returns [`RagdollV2Error::NotFound`] if `id` does not exist.
    pub fn part_poses(&self, id: u64) -> Result<Vec<RagdollV2PartPose>, RagdollV2Error> {
        let _span = tracing::trace_span!("physics.ragdoll_v2_part_poses").entered();
        let entry = self
            .entries
            .iter()
            .find(|e| e.id == id)
            .ok_or(RagdollV2Error::NotFound(id))?;
        let n = entry.ragdoll.body_count();
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let bid = entry.ragdoll.body_id(i);
            let xf = self.world.transform(bid);
            let lv = self.world.linear_velocity(bid);
            let av = self.world.angular_velocity(bid);
            out.push(RagdollV2PartPose {
                name: entry.rig.part_names[i].clone(),
                part_index: i,
                depth: entry.ragdoll.joint_depths()[i],
                position: [xf.p.x, xf.p.y, xf.p.z],
                rotation: [xf.q.v.x, xf.q.v.y, xf.q.v.z, xf.q.s],
                linear_velocity: [lv.x, lv.y, lv.z],
                angular_velocity: [av.x, av.y, av.z],
                awake: self.world.is_awake(bid),
                strength: entry.ragdoll.strengths()[i],
            });
        }
        Ok(out)
    }

    /// Return the part names of ragdoll `id`.
    ///
    /// # Errors
    /// Returns [`RagdollV2Error::NotFound`].
    pub fn part_names(&self, id: u64) -> Result<&[String], RagdollV2Error> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.id == id)
            .ok_or(RagdollV2Error::NotFound(id))?;
        Ok(&entry.rig.part_names)
    }

    /// Return current per-part strengths of ragdoll `id`.
    ///
    /// # Errors
    /// Returns [`RagdollV2Error::NotFound`].
    pub fn strengths(&self, id: u64) -> Result<&[f32], RagdollV2Error> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.id == id)
            .ok_or(RagdollV2Error::NotFound(id))?;
        Ok(entry.ragdoll.strengths())
    }

    /// Return current mode name of ragdoll `id`.
    ///
    /// # Errors
    /// Returns [`RagdollV2Error::NotFound`].
    pub fn mode_name(&self, id: u64) -> Result<&'static str, RagdollV2Error> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.id == id)
            .ok_or(RagdollV2Error::NotFound(id))?;
        Ok(match entry.ragdoll.drive_mode() {
            RagdollDriveMode::FullRagdoll => "full",
            RagdollDriveMode::Powered => "powered",
            RagdollDriveMode::Kinematic => "kinematic",
            RagdollDriveMode::GetUp { .. } => "get_up",
        })
    }

    /// Combined deterministic state hash of the world and all live ragdolls.
    #[must_use]
    pub fn state_hash(&self) -> u64 {
        let mut h = self.world.state_hash();
        for entry in &self.entries {
            h ^= entry.ragdoll.state_hash().rotate_left(13);
        }
        h
    }
}

/// Ordered serde fields, shape variants, and variant payload fields of the versioned RON asset.
#[must_use]
pub fn ragdoll_v2_schema_fingerprint() -> String {
    use regia_core::schema::{
        join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes,
    };
    join_field_lists(&[
        serde_field_names::<RagdollV2Asset>(),
        serde_field_names::<RagdollV2PartAsset>(),
        serde_field_names::<RagdollV2LimitsAsset>(),
        serde_variant_names::<RagdollV2ShapeAsset>(),
        serde_variant_shapes::<RagdollV2ShapeAsset>(),
    ])
}

/// Earlier authored versions with a migration step; empty because version 1 is the initial layout.
#[must_use]
pub fn ragdoll_v2_migration_sources() -> Vec<u32> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::Mat4;
    use regia_animation::skeleton::LocalBind;

    #[test]
    fn disconnected_ragdoll_roots_each_receive_the_substep_request() {
        let skeleton = Skeleton {
            joint_names: (0..6).map(|i| format!("root_{i}")).collect(),
            parents: vec![None; 6],
            bind_pose: (0..6)
                .map(|i| LocalBind {
                    translation: GlamVec3::new(i as f32 * 5.0, 2.0, 0.0),
                    rotation: GlamQuat::IDENTITY,
                    scale: GlamVec3::ONE,
                })
                .collect(),
            inverse_bind_matrices: vec![Mat4::IDENTITY; 6],
            sockets: Vec::new(),
        };
        let asset = RagdollV2Asset::from_skeleton_defaults(&skeleton);
        let mut world = RagdollV2World::default();
        let id = world
            .spawn_from_skeleton(&skeleton, &asset, GlamVec3::ZERO)
            .expect("root forest");
        world
            .set_solver_schedule(id, Some(SubstepMultiplier::Four), None)
            .expect("all roots");
        let entry = world.entries.iter().find(|e| e.id == id).expect("entry");
        assert_eq!(entry.ragdoll.body_count(), 6);
        for &body in entry.ragdoll.body_ids() {
            assert_eq!(world.world.body_type(body), BodyType::Dynamic);
            assert_eq!(
                world.world.body_substep_multiplier(body).expect("body request"),
                SubstepMultiplier::Four
            );
            assert_eq!(
                world.world.island_substep_multiplier(body).expect("root island"),
                SubstepMultiplier::Four
            );
        }
    }
}
