// SPDX-License-Identifier: MPL-2.0
//! Data types for animation dynamics layers, rigid bodies, articulations, joints, wind fields,
//! viewport gizmos, and bake/flatten options (ADR-14316).

use serde::{Deserialize, Serialize};

/// Error codes returned by dynamics layer operations (lowercase ASCII, digits, and `_`).
pub const DYNAMICS_LAYER_ERROR_CODES: [&str; 10] = [
    "unknown_layer",
    "unknown_body",
    "unknown_joint",
    "unknown_wind",
    "unknown_articulation",
    "bad_setting",
    "bad_chain",
    "bad_range",
    "not_dynamics_layer",
    "cannot_flatten",
];

/// Error returned when creating, editing, simulating, or baking a dynamics layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicsLayerError {
    /// Machine-readable reason code from [`DYNAMICS_LAYER_ERROR_CODES`].
    pub code: &'static str,
    /// Human-readable description of what failed.
    pub message: String,
}

impl DynamicsLayerError {
    /// Construct a new error with `code` and `message`.
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for DynamicsLayerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for DynamicsLayerError {}

/// How a layer combines its output with the pose produced by the layers below it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LayerBlendMode {
    /// Interpolates from the lower pose (`weight = 0`) to this layer (`weight = 1`).
    #[default]
    Blend,
    /// Adds `weight * delta_from_bind` on top of the lower pose.
    Additive,
    /// Subtracts `weight * delta_from_bind` from the lower pose.
    Subtractive,
}

/// Solver settings for a single dynamics layer.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DynamicsLayerSettings {
    /// Whether gravity acts on dynamic bodies in this layer (true by default).
    pub gravity_enabled: bool,
    /// Gravity acceleration vector in meters per second squared (default `[0.0, -9.81, 0.0]`).
    pub gravity: [f32; 3],
    /// Solver substeps per fixed simulation step (default `4`, valid range `1..=32`).
    pub substeps: u32,
    /// Global linear scale applied when mapping rig space into the layer's physics world
    /// (default `1.0`; must be finite and strictly positive).
    pub scale: f32,
    /// Fixed simulation step rate in hertz (default `60.0`; bake and runtime both step at `1 / step_hz`).
    pub step_hz: f32,
    /// Whether viewport gizmos (shapes, wind arrows, joint frames) are visible (true by default).
    pub show_gizmos: bool,
    /// Deterministic seed mixed into wind turbulence permutation tables.
    pub seed: u64,
}

impl Default for DynamicsLayerSettings {
    fn default() -> Self {
        Self {
            gravity_enabled: true,
            gravity: [0.0, -9.81, 0.0],
            substeps: 4,
            scale: 1.0,
            step_hz: 60.0,
            show_gizmos: true,
            seed: 1,
        }
    }
}

impl DynamicsLayerSettings {
    /// Validate that all numeric settings are finite and in range.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        if !self.gravity.iter().all(|v| v.is_finite()) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "gravity components must be finite",
            ));
        }
        if self.substeps == 0 || self.substeps > 32 {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                format!("substeps {} must be in 1..=32", self.substeps),
            ));
        }
        if !(self.scale.is_finite() && self.scale > 0.0) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                format!("scale {} must be finite and > 0", self.scale),
            ));
        }
        if !(self.step_hz.is_finite()
            && self.step_hz > 0.0
            && self.step_hz <= 480.0
            && self.fixed_dt().is_finite())
        {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                format!(
                    "step_hz {} must be in (0, 480] with a finite reciprocal",
                    self.step_hz
                ),
            ));
        }
        Ok(())
    }

    /// Fixed simulation time step `1.0 / step_hz` in seconds.
    #[must_use]
    pub fn fixed_dt(&self) -> f32 {
        1.0 / self.step_hz
    }
}

/// Collision volume shape of a dynamics rigid body or articulation link.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum DynamicsShape {
    /// Sphere centered on the body shape frame.
    Sphere {
        /// Sphere radius in meters (`> 0`).
        radius: f32,
    },
    /// Axis-aligned box in the body shape frame.
    Box {
        /// Half extent along local X (`> 0`).
        half_width: f32,
        /// Half extent along local Y (`> 0`).
        half_height: f32,
        /// Half extent along local Z (`> 0`).
        half_depth: f32,
    },
    /// Capsule centered on the body shape frame with its segment along local Y.
    Capsule {
        /// Hemisphere radius in meters (`> 0`).
        radius: f32,
        /// Half length of the cylindrical segment along local Y (`>= 0`).
        half_height: f32,
    },
}

impl Default for DynamicsShape {
    fn default() -> Self {
        Self::Sphere { radius: 0.1 }
    }
}

impl DynamicsShape {
    /// Validate that shape dimensions are finite and positive.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        match *self {
            Self::Sphere { radius } => {
                if !(radius.is_finite() && radius > 0.0) {
                    return Err(DynamicsLayerError::new(
                        "bad_setting",
                        format!("sphere radius {radius} must be finite and > 0"),
                    ));
                }
            }
            Self::Box {
                half_width,
                half_height,
                half_depth,
            } => {
                if !(half_width.is_finite()
                    && half_width > 0.0
                    && half_height.is_finite()
                    && half_height > 0.0
                    && half_depth.is_finite()
                    && half_depth > 0.0)
                {
                    return Err(DynamicsLayerError::new(
                        "bad_setting",
                        "box half extents must be finite and > 0",
                    ));
                }
            }
            Self::Capsule { radius, half_height } => {
                if !(radius.is_finite() && radius > 0.0 && half_height.is_finite() && half_height >= 0.0) {
                    return Err(DynamicsLayerError::new(
                        "bad_setting",
                        "capsule radius must be > 0 and half_height >= 0",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Local rigid offset (translation + unit quaternion `[x, y, z, w]`) used for shape offsets,
/// joint anchor frames, and wind transforms.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LocalFrame {
    /// Local position in meters.
    pub position: [f32; 3],
    /// Local unit quaternion as `[x, y, z, w]`.
    pub rotation: [f32; 4],
}

impl Default for LocalFrame {
    fn default() -> Self {
        Self {
            position: [0.0, 0.0, 0.0],
            rotation: [0.0, 0.0, 0.0, 1.0],
        }
    }
}

impl LocalFrame {
    /// Frame at `position` with identity rotation.
    #[must_use]
    pub const fn from_position(position: [f32; 3]) -> Self {
        Self {
            position,
            rotation: [0.0, 0.0, 0.0, 1.0],
        }
    }

    /// Validate that all components are finite and rotation has non-zero length.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        if !self.position.iter().all(|v| v.is_finite()) || !self.rotation.iter().all(|v| v.is_finite()) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "local frame components must be finite",
            ));
        }
        let len_sq = self.rotation[0] * self.rotation[0]
            + self.rotation[1] * self.rotation[1]
            + self.rotation[2] * self.rotation[2]
            + self.rotation[3] * self.rotation[3];
        if len_sq <= 1e-12 {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "local frame rotation quaternion must be non-zero",
            ));
        }
        Ok(())
    }
}

/// Physical material and motion properties shared by dynamic bodies and articulation links.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DynamicsBodyProps {
    /// Density in kg per cubic meter (multiplied by shape volume to determine mass).
    pub density: f32,
    /// Linear damping rate (1/s).
    pub linear_damping: f32,
    /// Angular damping rate (1/s).
    pub angular_damping: f32,
    /// Maximum linear speed in m/s (`<= 0` disables the per-body cap).
    pub max_linear_velocity: f32,
    /// Maximum angular speed in rad/s (`<= 0` disables the per-body cap).
    pub max_angular_velocity: f32,
    /// Restitution (bounciness) in `[0, 1]`.
    pub restitution: f32,
    /// Coulomb friction coefficient (`>= 0`).
    pub friction: f32,
    /// Whether this body collides with other bodies in the layer.
    pub enable_collisions: bool,
    /// Exempts this body from layer gravity when true (gravity is enabled by default).
    pub disable_gravity: bool,
}

impl Default for DynamicsBodyProps {
    fn default() -> Self {
        Self {
            density: 100.0,
            linear_damping: 0.1,
            angular_damping: 0.2,
            max_linear_velocity: 50.0,
            max_angular_velocity: 50.0,
            restitution: 0.2,
            friction: 0.5,
            enable_collisions: true,
            disable_gravity: false,
        }
    }
}

impl DynamicsBodyProps {
    /// Validate that all fields are finite and in physical bounds.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        if !(self.density.is_finite() && self.density > 0.0) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                format!("density {} must be finite and > 0", self.density),
            ));
        }
        if !(self.linear_damping.is_finite() && self.linear_damping >= 0.0) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "linear_damping must be finite and >= 0",
            ));
        }
        if !(self.angular_damping.is_finite() && self.angular_damping >= 0.0) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "angular_damping must be finite and >= 0",
            ));
        }
        if !(self.max_linear_velocity.is_finite() && self.max_linear_velocity >= 0.0) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "max_linear_velocity must be finite and >= 0",
            ));
        }
        if !(self.max_angular_velocity.is_finite() && self.max_angular_velocity >= 0.0) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "max_angular_velocity must be finite and >= 0",
            ));
        }
        if !(self.restitution.is_finite() && (0.0..=1.0).contains(&self.restitution)) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "restitution must be in [0, 1]",
            ));
        }
        if !(self.friction.is_finite() && self.friction >= 0.0) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "friction must be finite and >= 0",
            ));
        }
        Ok(())
    }
}

/// Per-axis motion mode for a six-degree-of-freedom joint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum AxisMotion {
    /// No motion allowed on this axis (locked at zero).
    #[default]
    Locked,
    /// Motion constrained between `low` and `high` (meters for translation, radians for rotation).
    Limited {
        /// Lower bound (`<= high`).
        low: f32,
        /// Upper bound (`>= low`).
        high: f32,
    },
    /// Unconstrained motion on this axis.
    Free,
}

impl AxisMotion {
    /// Validate that limits are finite and ordered (`low <= high`).
    pub fn validate(&self, rotational: bool) -> Result<(), DynamicsLayerError> {
        if let Self::Limited { low, high } = *self {
            if !(low.is_finite() && high.is_finite() && low <= high) {
                return Err(DynamicsLayerError::new(
                    "bad_setting",
                    format!("axis limit [{low}, {high}] must be finite with low <= high"),
                ));
            }
            if rotational && (low < -std::f32::consts::PI - 1e-4 || high > std::f32::consts::PI + 1e-4) {
                return Err(DynamicsLayerError::new(
                    "bad_setting",
                    format!("rotational axis limit [{low}, {high}] must lie within [-pi, pi]"),
                ));
            }
        }
        Ok(())
    }
}

/// Spring-damper drive settings for linear or angular joint axes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct JointDriveConfig {
    /// Spring stiffness (`N/m` for linear, `N*m/rad` for angular; `0` disables spring pull).
    pub stiffness: f32,
    /// Velocity damping (`N*s/m` for linear, `N*s*m/rad` for angular; `0` disables drive damping).
    pub damping: f32,
    /// Upper bound on drive force (`N`) or torque (`N*m`).
    pub max_force: f32,
}

impl Default for JointDriveConfig {
    fn default() -> Self {
        Self {
            stiffness: 0.0,
            damping: 0.0,
            max_force: 1_000.0,
        }
    }
}

impl JointDriveConfig {
    /// Construct a drive with `stiffness`, `damping`, and `max_force`.
    #[must_use]
    pub const fn new(stiffness: f32, damping: f32, max_force: f32) -> Self {
        Self {
            stiffness,
            damping,
            max_force,
        }
    }

    /// True when either stiffness or damping is strictly positive.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.stiffness > 0.0 || self.damping > 0.0
    }

    /// Validate that all values are finite and non-negative.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        if !(self.stiffness.is_finite()
            && self.stiffness >= 0.0
            && self.damping.is_finite()
            && self.damping >= 0.0
            && self.max_force.is_finite()
            && self.max_force >= 0.0)
        {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "joint drive stiffness, damping and max_force must be finite and >= 0",
            ));
        }
        Ok(())
    }
}

/// Swing boundary shape for rotational limits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DynamicsSwingType {
    /// Elliptical cone boundary on swing1/swing2.
    #[default]
    Cone,
    /// Independent rectangular pyramid boundary on swing1/swing2.
    Pyramid,
}

/// Per-axis motion modes and drives of a six-degree-of-freedom joint.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct JointAxisLimits {
    /// Translation motion along local X.
    pub translate_x: AxisMotion,
    /// Translation motion along local Y.
    pub translate_y: AxisMotion,
    /// Translation motion along local Z.
    pub translate_z: AxisMotion,
    /// Rotation (twist) motion about local X.
    pub twist: AxisMotion,
    /// Rotation (swing 1) motion about local Y.
    pub swing1: AxisMotion,
    /// Rotation (swing 2) motion about local Z.
    pub swing2: AxisMotion,
    /// Swing limit geometry (cone or pyramid).
    pub swing_type: DynamicsSwingType,
    /// Linear spring/damper drive applied to non-locked translation axes.
    pub linear_drive: JointDriveConfig,
    /// Angular spring/damper drive applied to non-locked rotation axes.
    pub angular_drive: JointDriveConfig,
    /// Target relative position in frame A space (meters).
    pub drive_target_position: [f32; 3],
    /// Target relative orientation `[x, y, z, w]` in frame A space.
    pub drive_target_rotation: [f32; 4],
}

impl Default for JointAxisLimits {
    /// All six axes start [`AxisMotion::Locked`] so callers explicitly free needed axes.
    fn default() -> Self {
        Self::all_locked()
    }
}

impl JointAxisLimits {
    /// Every translation and rotation axis locked, drives off.
    #[must_use]
    pub const fn all_locked() -> Self {
        Self {
            translate_x: AxisMotion::Locked,
            translate_y: AxisMotion::Locked,
            translate_z: AxisMotion::Locked,
            twist: AxisMotion::Locked,
            swing1: AxisMotion::Locked,
            swing2: AxisMotion::Locked,
            swing_type: DynamicsSwingType::Cone,
            linear_drive: JointDriveConfig {
                stiffness: 0.0,
                damping: 0.0,
                max_force: 1_000.0,
            },
            angular_drive: JointDriveConfig {
                stiffness: 0.0,
                damping: 0.0,
                max_force: 1_000.0,
            },
            drive_target_position: [0.0, 0.0, 0.0],
            drive_target_rotation: [0.0, 0.0, 0.0, 1.0],
        }
    }

    /// Ball-and-socket preset: translations locked, rotations free, optional angular drive.
    #[must_use]
    pub const fn spherical(angular_drive: JointDriveConfig) -> Self {
        Self {
            translate_x: AxisMotion::Locked,
            translate_y: AxisMotion::Locked,
            translate_z: AxisMotion::Locked,
            twist: AxisMotion::Free,
            swing1: AxisMotion::Free,
            swing2: AxisMotion::Free,
            swing_type: DynamicsSwingType::Cone,
            linear_drive: JointDriveConfig {
                stiffness: 0.0,
                damping: 0.0,
                max_force: 1_000.0,
            },
            angular_drive,
            drive_target_position: [0.0, 0.0, 0.0],
            drive_target_rotation: [0.0, 0.0, 0.0, 1.0],
        }
    }

    /// Free-6DOF attractor preset: all six axes free with linear and angular drives.
    #[must_use]
    pub const fn attractor(linear_drive: JointDriveConfig, angular_drive: JointDriveConfig) -> Self {
        Self {
            translate_x: AxisMotion::Free,
            translate_y: AxisMotion::Free,
            translate_z: AxisMotion::Free,
            twist: AxisMotion::Free,
            swing1: AxisMotion::Free,
            swing2: AxisMotion::Free,
            swing_type: DynamicsSwingType::Cone,
            linear_drive,
            angular_drive,
            drive_target_position: [0.0, 0.0, 0.0],
            drive_target_rotation: [0.0, 0.0, 0.0, 1.0],
        }
    }

    /// Validate every axis limit, drive, and target transform.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        self.translate_x.validate(false)?;
        self.translate_y.validate(false)?;
        self.translate_z.validate(false)?;
        self.twist.validate(true)?;
        self.swing1.validate(true)?;
        self.swing2.validate(true)?;
        if self.swing_type == DynamicsSwingType::Cone {
            for swing in [self.swing1, self.swing2] {
                if let AxisMotion::Limited { low, high } = swing
                    && low != -high
                {
                    return Err(DynamicsLayerError::new(
                        "bad_setting",
                        "cone swing limits must be symmetric about zero; use Pyramid for asymmetric swing limits",
                    ));
                }
            }
        }
        self.linear_drive.validate()?;
        self.angular_drive.validate()?;
        if !self.drive_target_position.iter().all(|v| v.is_finite())
            || !self.drive_target_rotation.iter().all(|v| v.is_finite())
        {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "joint drive target must be finite",
            ));
        }
        let len_sq = self.drive_target_rotation[0] * self.drive_target_rotation[0]
            + self.drive_target_rotation[1] * self.drive_target_rotation[1]
            + self.drive_target_rotation[2] * self.drive_target_rotation[2]
            + self.drive_target_rotation[3] * self.drive_target_rotation[3];
        if len_sq <= 1e-12 {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "joint drive target rotation must be non-zero",
            ));
        }
        Ok(())
    }
}

/// Rigid body role in a dynamics layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DynamicsBodyKind {
    /// Free rigid body subject to gravity, wind, contacts, and joints.
    #[default]
    Dynamic,
    /// Kinematic body that follows its controller exactly and pushes dynamic bodies.
    Kinematic,
    /// Dynamic rigid body attached to its controller's kinematic anchor through a driven D6 joint.
    Anchored,
}

/// One authored rigid body (dynamic, kinematic, or anchored) attached to a skeleton joint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DynamicsBodySpec {
    /// Stable name inside the layer (used by joints, editor UI, and agent methods).
    pub name: String,
    /// Skeleton joint name this body represents.
    pub joint: String,
    /// Body role (`Dynamic`, `Kinematic`, or `Anchored`).
    pub kind: DynamicsBodyKind,
    /// Collision volume.
    pub shape: DynamicsShape,
    /// Shape and body offset relative to the joint frame.
    pub shape_offset: LocalFrame,
    /// Rigid body physical properties.
    pub props: DynamicsBodyProps,
    /// Optional center-of-mass offset in body space (useful for pendulums and hinged doors).
    pub center_of_mass_offset: Option<[f32; 3]>,
    /// Joint configuration used when `kind == DynamicsBodyKind::Anchored`.
    /// All six axes start locked by default.
    pub anchor_joint: JointAxisLimits,
    /// Joint local pivot frame on the controller anchor (`LocalPose0`) for `Anchored` bodies.
    pub anchor_local_pose0: LocalFrame,
    /// Joint local pivot frame on the dynamic body (`LocalPose1`) for `Anchored` bodies.
    pub anchor_local_pose1: LocalFrame,
}

impl DynamicsBodySpec {
    /// Create a dynamic body spec for `joint` with default shape and properties.
    #[must_use]
    pub fn dynamic(name: impl Into<String>, joint: impl Into<String>, shape: DynamicsShape) -> Self {
        Self {
            name: name.into(),
            joint: joint.into(),
            kind: DynamicsBodyKind::Dynamic,
            shape,
            shape_offset: LocalFrame::default(),
            props: DynamicsBodyProps::default(),
            center_of_mass_offset: None,
            anchor_joint: JointAxisLimits::all_locked(),
            anchor_local_pose0: LocalFrame::default(),
            anchor_local_pose1: LocalFrame::default(),
        }
    }

    /// Create a kinematic body spec for `joint`.
    #[must_use]
    pub fn kinematic(name: impl Into<String>, joint: impl Into<String>, shape: DynamicsShape) -> Self {
        let mut spec = Self::dynamic(name, joint, shape);
        spec.kind = DynamicsBodyKind::Kinematic;
        spec
    }

    /// Create an anchored body spec for `joint` (all six anchor joint axes start locked).
    #[must_use]
    pub fn anchored(name: impl Into<String>, joint: impl Into<String>, shape: DynamicsShape) -> Self {
        let mut spec = Self::dynamic(name, joint, shape);
        spec.kind = DynamicsBodyKind::Anchored;
        spec
    }

    /// Validate body name, shape, offsets, properties, and anchor joint settings.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        if self.name.trim().is_empty() {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "body name must not be empty",
            ));
        }
        if self.joint.trim().is_empty() {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "body joint name must not be empty",
            ));
        }
        self.shape.validate()?;
        self.shape_offset.validate()?;
        self.props.validate()?;
        if let Some(com) = self.center_of_mass_offset
            && !com.iter().all(|v| v.is_finite())
        {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "center_of_mass_offset must be finite",
            ));
        }
        self.anchor_joint.validate()?;
        self.anchor_local_pose0.validate()?;
        self.anchor_local_pose1.validate()?;
        Ok(())
    }
}

/// One link in an FK-chain articulation (ropes, chains, tails, antennas).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArticulationLinkSpec {
    /// Skeleton joint name for this link.
    pub joint: String,
    /// Collision shape (auto-guessed from the chain, editable by the user).
    pub shape: DynamicsShape,
    /// Local transform placing the shape along the bone segment relative to the joint frame.
    pub shape_offset: LocalFrame,
    /// Per-link rigid body properties.
    pub props: DynamicsBodyProps,
    /// Twist limit (radians, rotation about bone X axis) relative to the parent link.
    pub twist: AxisMotion,
    /// Symmetric swing 1 limit (radians, rotation about bone Y axis) relative to the parent link.
    pub swing1: AxisMotion,
    /// Symmetric swing 2 limit (radians, rotation about bone Z axis) relative to the parent link.
    pub swing2: AxisMotion,
}

impl ArticulationLinkSpec {
    /// Validate link shape, offset, properties, and angular limits.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        if self.joint.trim().is_empty() {
            return Err(DynamicsLayerError::new(
                "bad_chain",
                "articulation link joint name must not be empty",
            ));
        }
        self.shape.validate()?;
        self.shape_offset.validate()?;
        self.props.validate()?;
        self.twist.validate(true)?;
        self.swing1.validate(true)?;
        self.swing2.validate(true)?;
        for swing in [self.swing1, self.swing2] {
            if let AxisMotion::Limited { low, high } = swing
                && low != -high
            {
                return Err(DynamicsLayerError::new(
                    "bad_setting",
                    "articulation swing limits must be symmetric about zero; use a six-DOF body joint for asymmetric limits",
                ));
            }
        }
        Ok(())
    }
}

/// An articulation chain of rigid bodies joined by driven joints built from an ordered FK chain.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArticulationSpec {
    /// Stable name of this articulation inside the layer.
    pub name: String,
    /// Ordered links from chain root (`links[0]`) to chain tip (`links[len - 1]`).
    pub links: Vec<ArticulationLinkSpec>,
    /// Angular drive pulling each link toward the animated FK chain's relative orientation.
    pub angular_drive: JointDriveConfig,
    /// Swing limit geometry (`Cone` or `Pyramid`).
    pub swing_type: DynamicsSwingType,
    /// Whether the first link (`links[0]`) is pinned to the animated parent pose with a kinematic
    /// anchor (true by default) or has a free root.
    pub pin_root: bool,
    /// Whether inertia conditioning (raising parent principal moments relative to children) is
    /// applied to stabilize long or thin chains (true by default).
    pub stabilize_inertia: bool,
}

impl ArticulationSpec {
    /// Validate the articulation name, links, and angular drive.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        if self.name.trim().is_empty() {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "articulation name must not be empty",
            ));
        }
        if self.links.is_empty() {
            return Err(DynamicsLayerError::new(
                "bad_chain",
                "articulation must have at least one link",
            ));
        }
        self.angular_drive.validate()?;
        for link in &self.links {
            link.validate()?;
        }
        Ok(())
    }
}

/// A directional wind field with deterministic gradient-noise turbulence.
///
/// The wind blows along the local `+Z` axis of [`Self::frame`]; rotating the frame aims the wind.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DynamicsWindSpec {
    /// Stable name of this wind field inside the layer.
    pub name: String,
    /// Whether this wind field is active.
    pub enabled: bool,
    /// World/rig transform of the wind gizmo; wind blows along its local `+Z` axis.
    pub frame: LocalFrame,
    /// Base wind force magnitude in newtons (or force scaled by cross-section).
    pub strength: f32,
    /// Amplitude of the turbulent gust vector in newtons.
    pub turbulence_strength: f32,
    /// Spatial and temporal frequency of the gradient-noise turbulence (cycles per meter / second).
    pub turbulence_frequency: f32,
    /// Advection speed of the turbulence field along the wind axis (m/s).
    pub turbulence_speed: f32,
    /// Seed mixed with the layer seed to build the deterministic noise permutation table.
    pub seed: u64,
}

impl Default for DynamicsWindSpec {
    fn default() -> Self {
        Self {
            name: "Wind".into(),
            enabled: true,
            frame: LocalFrame::default(),
            strength: 5.0,
            turbulence_strength: 1.5,
            turbulence_frequency: 0.75,
            turbulence_speed: 2.0,
            seed: 1,
        }
    }
}

impl DynamicsWindSpec {
    /// Validate wind parameters.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        if self.name.trim().is_empty() {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "wind name must not be empty",
            ));
        }
        self.frame.validate()?;
        if !(self.strength.is_finite()
            && self.turbulence_strength.is_finite()
            && self.turbulence_strength >= 0.0
            && self.turbulence_frequency.is_finite()
            && self.turbulence_frequency >= 0.0
            && self.turbulence_speed.is_finite())
        {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "wind strength and turbulence parameters must be finite (turbulence >= 0)",
            ));
        }
        Ok(())
    }
}

/// Identifier of a body participating in an explicit [`DynamicsJointSpec`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DynamicsBodyRef {
    /// A standalone dynamic, kinematic, or anchored body by name.
    Body(String),
    /// A link inside a named articulation (`link_index` in `0..links.len()`).
    ArticulationLink {
        /// Articulation name.
        articulation: String,
        /// Zero-based link index in the articulation.
        link_index: usize,
    },
}

/// An explicit D6 joint between two bodies (`actor0` and `actor1`), or between `actor1` and a
/// world-space attractor when `actor0` is `None`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DynamicsJointSpec {
    /// Stable name of the joint inside the layer.
    pub name: String,
    /// First body, or `None` to make `local_pose0` a world-space attractor anchor.
    pub actor0: Option<DynamicsBodyRef>,
    /// Second body (always required).
    pub actor1: DynamicsBodyRef,
    /// Anchor frame in `actor0` space (or rig/world space when `actor0` is `None`).
    pub local_pose0: LocalFrame,
    /// Anchor frame in `actor1` space.
    pub local_pose1: LocalFrame,
    /// Per-axis motion modes and linear/angular drives.
    pub limits: JointAxisLimits,
    /// Whether the two connected bodies collide with each other (false by default).
    pub collide_connected: bool,
}

impl DynamicsJointSpec {
    /// Create a world-space attractor joint pulling `actor1` toward `world_target`.
    #[must_use]
    pub fn world_attractor(
        name: impl Into<String>,
        actor1: DynamicsBodyRef,
        world_target: LocalFrame,
        linear_drive: JointDriveConfig,
        angular_drive: JointDriveConfig,
    ) -> Self {
        Self {
            name: name.into(),
            actor0: None,
            actor1,
            local_pose0: world_target,
            local_pose1: LocalFrame::default(),
            limits: JointAxisLimits::attractor(linear_drive, angular_drive),
            collide_connected: false,
        }
    }

    /// Create a body-to-body D6 joint with all axes locked by default.
    #[must_use]
    pub fn between(name: impl Into<String>, actor0: DynamicsBodyRef, actor1: DynamicsBodyRef) -> Self {
        Self {
            name: name.into(),
            actor0: Some(actor0),
            actor1,
            local_pose0: LocalFrame::default(),
            local_pose1: LocalFrame::default(),
            limits: JointAxisLimits::all_locked(),
            collide_connected: false,
        }
    }

    /// Validate joint name, frames, and limits.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        if self.name.trim().is_empty() {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "joint name must not be empty",
            ));
        }
        if self.actor0.as_ref() == Some(&self.actor1) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "joint actor0 and actor1 must be distinct bodies",
            ));
        }
        self.local_pose0.validate()?;
        self.local_pose1.validate()?;
        self.limits.validate()?;
        Ok(())
    }
}

/// Complete authored specification of one dynamics animation layer.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DynamicsLayerSpec {
    /// Solver and display settings.
    pub settings: DynamicsLayerSettings,
    /// Standalone dynamic, kinematic, and anchored bodies.
    pub bodies: Vec<DynamicsBodySpec>,
    /// FK-chain articulations (ropes, chains, tails, antennas).
    pub articulations: Vec<ArticulationSpec>,
    /// Directional wind fields with deterministic turbulence.
    pub winds: Vec<DynamicsWindSpec>,
    /// Explicit D6 joints between bodies or world-space attractors.
    pub joints: Vec<DynamicsJointSpec>,
}

impl DynamicsLayerSpec {
    /// Validate all fields and unique names within each body, articulation, wind, and joint namespace.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        self.settings.validate()?;
        for body in &self.bodies {
            body.validate()?;
        }
        for art in &self.articulations {
            art.validate()?;
        }
        for wind in &self.winds {
            wind.validate()?;
        }
        for joint in &self.joints {
            joint.validate()?;
        }
        unique_names("body", self.bodies.iter().map(|body| body.name.as_str()))?;
        unique_names(
            "articulation",
            self.articulations.iter().map(|art| art.name.as_str()),
        )?;
        unique_names("wind", self.winds.iter().map(|wind| wind.name.as_str()))?;
        unique_names("joint", self.joints.iter().map(|joint| joint.name.as_str()))?;
        Ok(())
    }
}

fn unique_names<'a>(kind: &str, names: impl Iterator<Item = &'a str>) -> Result<(), DynamicsLayerError> {
    let mut seen = std::collections::BTreeSet::new();
    for name in names {
        if !seen.insert(name) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                format!("duplicate {kind} name {name:?}"),
            ));
        }
    }
    Ok(())
}

/// Render-agnostic viewport gizmo generated from an active dynamics layer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DynamicsGizmo {
    /// Collision volume gizmo for a body or articulation link.
    Shape {
        /// Stable identifier (`body:<name>` or `articulation:<name>:<link>`).
        id: String,
        /// Display label.
        label: String,
        /// Joint name the body tracks.
        joint: String,
        /// Role of the body (`Dynamic`, `Kinematic`, or `Anchored`).
        kind: DynamicsBodyKind,
        /// Collision volume dimensions.
        shape: DynamicsShape,
        /// Rig-space position of the shape center.
        position: [f32; 3],
        /// Rig-space orientation `[x, y, z, w]` of the shape.
        rotation: [f32; 4],
    },
    /// Directional arrow gizmo for a wind field.
    Wind {
        /// Stable identifier (`wind:<name>`).
        id: String,
        /// Display label.
        label: String,
        /// Gizmo origin in rig space.
        origin: [f32; 3],
        /// Unit direction vector (local `+Z` transformed by the wind frame).
        direction: [f32; 3],
        /// Base wind force strength.
        strength: f32,
        /// Turbulence amplitude.
        turbulence_strength: f32,
    },
    /// Constraint frame gizmo for a joint or world attractor.
    Joint {
        /// Stable identifier (`joint:<name>` or `anchor:<body_name>`).
        id: String,
        /// Display label.
        label: String,
        /// Anchor A world/rig position.
        position_a: [f32; 3],
        /// Anchor B world/rig position.
        position_b: [f32; 3],
        /// True when `actor0` is absent (world-space attractor).
        is_attractor: bool,
    },
}

/// Key-timing policy when baking or flattening layers into ordinary keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FlattenMode {
    /// Write a key on every frame matching `(frame - start) % interval == offset % interval`.
    AllFrames {
        /// Frame step (`>= 1`; `1` = every frame, `2` = on twos).
        interval: u32,
        /// Phase offset (`0..interval`).
        offset: u32,
    },
    /// Keep only the key times already present in the destination (lower) layer.
    InDestKeys,
    /// Keep the union of key times present across all merged layers (for dynamics layers, falls
    /// back to every frame on affected joints if no source keys exist).
    #[default]
    UnionKeys,
}

impl FlattenMode {
    /// Every frame (`interval = 1, offset = 0`).
    #[must_use]
    pub const fn every_frame() -> Self {
        Self::AllFrames {
            interval: 1,
            offset: 0,
        }
    }

    /// Every second frame (`interval = 2`), with `offset` (`0` or `1`).
    #[must_use]
    pub const fn on_twos(offset: u32) -> Self {
        Self::AllFrames {
            interval: 2,
            offset: offset % 2,
        }
    }
}

/// Options controlling deterministic baking of a dynamics layer or animation layer stack.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BakeOptions {
    /// First frame index (inclusive).
    pub start_frame: u32,
    /// Last frame index (inclusive, `>= start_frame`).
    pub end_frame: u32,
    /// Keyframe sample rate of the baked clip in frames per second (default `60.0`).
    /// Note: the physics solver itself always steps at the dynamics layer's `settings.step_hz`.
    pub clip_fps: f32,
    /// Key timing rule for the resulting clip.
    pub mode: FlattenMode,
    /// Name of the baked [`crate::AnimationClip`].
    pub clip_name: String,
}

impl Default for BakeOptions {
    fn default() -> Self {
        Self {
            start_frame: 0,
            end_frame: 60,
            clip_fps: 60.0,
            mode: FlattenMode::every_frame(),
            clip_name: "baked_dynamics".into(),
        }
    }
}

impl BakeOptions {
    /// Validate frame range, clip fps, and flatten mode.
    pub fn validate(&self) -> Result<(), DynamicsLayerError> {
        if self.start_frame > self.end_frame {
            return Err(DynamicsLayerError::new(
                "bad_range",
                format!(
                    "start_frame {} is after end_frame {}",
                    self.start_frame, self.end_frame
                ),
            ));
        }
        let frames = u64::from(self.end_frame - self.start_frame) + 1;
        if frames > 36_000 {
            return Err(DynamicsLayerError::new(
                "bad_range",
                format!("bake range {frames} frames exceeds the 36000-frame limit"),
            ));
        }
        if !(self.clip_fps.is_finite() && self.clip_fps > 0.0 && self.clip_fps <= 480.0) {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                format!("clip_fps {} must be in (0, 480]", self.clip_fps),
            ));
        }
        let start = f64::from(self.start_frame) / f64::from(self.clip_fps);
        let end = f64::from(self.end_frame) / f64::from(self.clip_fps);
        if end > f64::from(f32::MAX) || end - start > 1_000_000.0 {
            return Err(DynamicsLayerError::new(
                "bad_range",
                "bake times must be finite and span at most 1000000 seconds",
            ));
        }
        if let FlattenMode::AllFrames { interval, .. } = self.mode
            && interval == 0
        {
            return Err(DynamicsLayerError::new(
                "bad_setting",
                "AllFrames interval must be >= 1",
            ));
        }
        Ok(())
    }
}
