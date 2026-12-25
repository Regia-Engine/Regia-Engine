// SPDX-License-Identifier: MPL-2.0
//! Game-agnostic navmesh player driver (spec 41 §§ 14.2 and 14.3, ADR-16452).
//!
//! Turns a navmesh corridor into action-level input values resolved from the project's
//! [`regia_input::InputConfig`]. Steering quantizes to eight compass directions in the active
//! camera-yaw basis using algebraic `tan(pi/8)` sector tests, so runs are cross-platform
//! deterministic and record cleanly to key track v1 via [`crate::play_detect::KeyTrackWriter`].

use std::collections::BTreeSet;
use std::f32::consts::FRAC_1_SQRT_2;

use regia_core::math::Vec3;
use regia_input::{ActionKind, InputConfig, InputSource, MENU_CONTEXT, Stick};
use regia_platform::GamepadButton;

use crate::detmath;
use crate::play_detect::KeyTrackWriter;

/// Default maximum fixed steps before a drive gives up with `drive_timeout` (60 s at 60 Hz).
pub const DEFAULT_TIMEOUT_FRAMES: u32 = 3600;
/// Horizontal distance from the active path corridor that counts as off-path, in meters.
pub const OFF_PATH_DISTANCE_M: f32 = 1.0;
/// Consecutive off-path fixed steps before the driver re-plans.
pub const OFF_PATH_FRAMES: u32 = 30;
/// Consecutive blocked fixed steps before the driver jumps once or re-plans.
pub const BLOCKED_FRAMES: u32 = 30;
/// Minimum horizontal progress from the anchor that resets the blocked counter, in meters.
pub const BLOCKED_PROGRESS_M: f32 = 0.15;
/// Failed re-plans before the driver gives up with `drive_stuck`.
pub const MAX_FAILED_REPLANS: u32 = 3;
/// Default horizontal arrival radius at the goal, in meters.
pub const ARRIVE_RADIUS_M: f32 = 0.6;
/// Default horizontal radius for advancing past an intermediate waypoint, in meters.
pub const WAYPOINT_RADIUS_M: f32 = 0.6;
/// Vertical tolerance when checking arrival at a goal, in meters.
pub const ARRIVE_VERTICAL_M: f32 = 2.5;
/// Horizontal speed below which the character counts as settled before a post-arrival action.
pub const SETTLE_SPEED_MPS: f32 = 0.05;
/// Maximum fixed steps spent waiting for residual velocity to settle before `then`.
pub const SETTLE_MAX_FRAMES: u32 = 30;
/// Consecutive stationary fixed steps required before firing a post-arrival `then` action so
/// residual braking does not mask a dead-control watch.
const SETTLE_QUIET_STEPS: u32 = 2;
/// `tan(pi / 8) = sqrt(2) - 1`, the half-sector boundary for eight compass directions.
const TAN_PI_OVER_8: f32 = 0.414_213_57;

/// Eight compass steering directions plus neutral idle, in local camera-relative input space
/// (`+X` right, `+Y` forward).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompassDir {
    /// No movement input.
    Idle,
    /// Pure forward (`0, +1`).
    North,
    /// Forward-right (`+s, +s`).
    NorthEast,
    /// Pure right (`+1, 0`).
    East,
    /// Back-right (`+s, -s`).
    SouthEast,
    /// Pure back (`0, -1`).
    South,
    /// Back-left (`-s, -s`).
    SouthWest,
    /// Pure left (`-1, 0`).
    West,
    /// Forward-left (`-s, +s`).
    NorthWest,
}

impl CompassDir {
    /// Quantizes a world-space horizontal vector into the nearest of the eight compass sectors
    /// relative to `camera_yaw` (radians about `+Y`; `0` faces `-Z`, matching
    /// [`crate::character_control::camera_relative_move`]).
    #[must_use]
    pub fn from_world_dir(world_dir: Vec3, camera_yaw: f32) -> Self {
        let horizontal = Vec3::new(world_dir.x, 0.0, world_dir.z);
        if horizontal.length_squared() <= 1e-8 || !horizontal.is_finite() {
            return Self::Idle;
        }
        let yaw = if camera_yaw.is_finite() { camera_yaw } else { 0.0 };
        let (sin, cos) = detmath::sin_cos(yaw);
        let forward = Vec3::new(-sin, 0.0, -cos);
        let right = Vec3::new(cos, 0.0, -sin);
        let lx = horizontal.dot(right);
        let ly = horizontal.dot(forward);
        Self::from_local_axes(lx, ly)
    }

    /// Quantizes local input axes (`lx` right, `ly` forward) to one of the eight compass sectors.
    #[must_use]
    pub fn from_local_axes(lx: f32, ly: f32) -> Self {
        if !lx.is_finite() || !ly.is_finite() || (lx * lx + ly * ly) <= 1e-8 {
            return Self::Idle;
        }
        let ax = lx.abs();
        let ay = ly.abs();
        let sx: i8 = if ax > ay * TAN_PI_OVER_8 {
            if lx >= 0.0 { 1 } else { -1 }
        } else {
            0
        };
        let sy: i8 = if ay > ax * TAN_PI_OVER_8 {
            if ly >= 0.0 { 1 } else { -1 }
        } else {
            0
        };
        match (sx, sy) {
            (0, 1) => Self::North,
            (1, 1) => Self::NorthEast,
            (1, 0) => Self::East,
            (1, -1) => Self::SouthEast,
            (0, -1) => Self::South,
            (-1, -1) => Self::SouthWest,
            (-1, 0) => Self::West,
            (-1, 1) => Self::NorthWest,
            _ => Self::Idle,
        }
    }

    /// Unit-length 2D axis value (`x` right, `y` forward, `z = 0`) for `Axis2D`/`Axis3D` actions.
    #[must_use]
    pub fn axis_value(self) -> Vec3 {
        match self {
            Self::Idle => Vec3::ZERO,
            Self::North => Vec3::new(0.0, 1.0, 0.0),
            Self::NorthEast => Vec3::new(FRAC_1_SQRT_2, FRAC_1_SQRT_2, 0.0),
            Self::East => Vec3::new(1.0, 0.0, 0.0),
            Self::SouthEast => Vec3::new(FRAC_1_SQRT_2, -FRAC_1_SQRT_2, 0.0),
            Self::South => Vec3::new(0.0, -1.0, 0.0),
            Self::SouthWest => Vec3::new(-FRAC_1_SQRT_2, -FRAC_1_SQRT_2, 0.0),
            Self::West => Vec3::new(-1.0, 0.0, 0.0),
            Self::NorthWest => Vec3::new(-FRAC_1_SQRT_2, FRAC_1_SQRT_2, 0.0),
        }
    }

    /// Cardinal digital flags `(forward, back, left, right)`.
    #[must_use]
    pub fn digital_flags(self) -> (bool, bool, bool, bool) {
        match self {
            Self::Idle => (false, false, false, false),
            Self::North => (true, false, false, false),
            Self::NorthEast => (true, false, false, true),
            Self::East => (false, false, false, true),
            Self::SouthEast => (false, true, false, true),
            Self::South => (false, true, false, false),
            Self::SouthWest => (false, true, true, false),
            Self::West => (false, false, true, false),
            Self::NorthWest => (true, false, true, false),
        }
    }
}

/// How the project's input map represents horizontal movement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveBinding {
    /// A single `Axis2D` or `Axis3D` action (`x` right, `y` forward).
    Axis2D {
        /// Declared action name in [`InputConfig`].
        action: String,
    },
    /// Four separate directional `Button` or `Axis1D` actions.
    Digital4 {
        /// Forward action (`+Y` local).
        forward: String,
        /// Backward action (`-Y` local).
        back: String,
        /// Strafe/move left action (`-X` local).
        left: String,
        /// Strafe/move right action (`+X` local).
        right: String,
    },
    /// Two signed `Axis1D` actions: one for forward/back (`+1`/`-1`) and one for right/left.
    SplitAxes1D {
        /// Forward/back `Axis1D` action (`+1` forward, `-1` back).
        forward_axis: String,
        /// Right/left `Axis1D` action (`+1` right, `-1` left).
        right_axis: String,
    },
}

/// Optional caller-supplied action names overriding auto-discovery from [`InputConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionOverrides {
    /// Single 2D/3D movement action name (e.g. `"Move"`).
    pub move_action: Option<String>,
    /// Forward action name.
    pub forward: Option<String>,
    /// Backward action name.
    pub back: Option<String>,
    /// Left action name.
    pub left: Option<String>,
    /// Right action name.
    pub right: Option<String>,
    /// Jump action name.
    pub jump: Option<String>,
    /// Interact action name.
    pub interact: Option<String>,
}

/// Why an input map could not be resolved into a [`DriverActionMap`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionMapError {
    /// An override named an action that is not declared in [`InputConfig::actions`].
    UndeclaredAction(String),
    /// An override named an action whose [`ActionKind`] cannot carry the required value.
    IncompatibleKind {
        /// The declared action name.
        action: String,
        /// Expected kind summary.
        expected: &'static str,
    },
    /// Only a subset of `{forward, back, left, right}` was supplied without a 2D move action.
    IncompleteDirectionalMove,
    /// Neither caller overrides nor [`InputConfig`] yielded a movement action.
    NoMovementAction,
}

impl std::fmt::Display for ActionMapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UndeclaredAction(name) => {
                write!(f, "action `{name}` is not declared in InputConfig")
            }
            Self::IncompatibleKind { action, expected } => {
                write!(f, "action `{action}` must be {expected}")
            }
            Self::IncompleteDirectionalMove => write!(
                f,
                "directional movement overrides require all four of forward, back, left, and right"
            ),
            Self::NoMovementAction => write!(
                f,
                "no movement action found in InputConfig; pass actions.move to name it"
            ),
        }
    }
}

/// Resolved movement, jump, and interact actions for one drive session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverActionMap {
    /// Horizontal movement action mapping.
    pub movement: MoveBinding,
    /// Optional jump button action.
    pub jump: Option<String>,
    /// Optional interact button action.
    pub interact: Option<String>,
}

/// One action-level value to schedule through `play.inject_input`.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionCommand {
    /// Declared action name in [`InputConfig`].
    pub action: String,
    /// Value to inject (`Vec3::ZERO` releases).
    pub value: Vec3,
}

impl DriverActionMap {
    /// Resolves movement, jump, and interact actions from `config` and optional caller `overrides`.
    ///
    /// # Errors
    ///
    /// Returns [`ActionMapError`] when an explicit override names an undeclared or wrong-kind
    /// action, when directional overrides are incomplete, or when no movement action can be
    /// discovered from `config`.
    pub fn resolve(config: &InputConfig, overrides: &ActionOverrides) -> Result<Self, ActionMapError> {
        let movement = resolve_movement(config, overrides)?;
        let jump = match &overrides.jump {
            Some(name) => {
                check_declared(config, name)?;
                Some(name.clone())
            }
            None => discover_jump(config),
        };
        let interact = match &overrides.interact {
            Some(name) => {
                check_declared(config, name)?;
                Some(name.clone())
            }
            None => discover_interact(config),
        };
        Ok(Self {
            movement,
            jump,
            interact,
        })
    }

    /// Action-level values to inject for one fixed step.
    #[must_use]
    pub fn commands_for(&self, dir: CompassDir, jump: bool, post_action: Option<&str>) -> Vec<ActionCommand> {
        let mut out = Vec::new();
        let (fwd, back, left, right) = dir.digital_flags();
        match &self.movement {
            MoveBinding::Axis2D { action } => {
                out.push(ActionCommand {
                    action: action.clone(),
                    value: dir.axis_value(),
                });
            }
            MoveBinding::Digital4 {
                forward,
                back: back_act,
                left: left_act,
                right: right_act,
            } => {
                let pairs = [
                    (forward.as_str(), fwd),
                    (back_act.as_str(), back),
                    (left_act.as_str(), left),
                    (right_act.as_str(), right),
                ];
                for (name, active) in pairs {
                    out.push(ActionCommand {
                        action: name.to_string(),
                        value: if active { Vec3::X } else { Vec3::ZERO },
                    });
                }
            }
            MoveBinding::SplitAxes1D {
                forward_axis,
                right_axis,
            } => {
                let axis = dir.axis_value();
                out.push(ActionCommand {
                    action: forward_axis.clone(),
                    value: Vec3::new(axis.y, 0.0, 0.0),
                });
                out.push(ActionCommand {
                    action: right_axis.clone(),
                    value: Vec3::new(axis.x, 0.0, 0.0),
                });
            }
        }
        if let Some(jump_action) = &self.jump {
            out.push(ActionCommand {
                action: jump_action.clone(),
                value: if jump { Vec3::X } else { Vec3::ZERO },
            });
        }
        if let Some(action) = post_action {
            out.push(ActionCommand {
                action: action.to_string(),
                value: Vec3::X,
            });
        }
        out
    }

    /// Zero-value release commands for every action this map can hold (plus `extra` if active).
    #[must_use]
    pub fn release_all(&self, extra: Option<&str>) -> Vec<ActionCommand> {
        let mut names = BTreeSet::new();
        match &self.movement {
            MoveBinding::Axis2D { action } => {
                names.insert(action.as_str());
            }
            MoveBinding::Digital4 {
                forward,
                back,
                left,
                right,
            } => {
                names.insert(forward.as_str());
                names.insert(back.as_str());
                names.insert(left.as_str());
                names.insert(right.as_str());
            }
            MoveBinding::SplitAxes1D {
                forward_axis,
                right_axis,
            } => {
                names.insert(forward_axis.as_str());
                names.insert(right_axis.as_str());
            }
        }
        if let Some(jump) = &self.jump {
            names.insert(jump.as_str());
        }
        if let Some(interact) = &self.interact {
            names.insert(interact.as_str());
        }
        if let Some(extra) = extra {
            names.insert(extra);
        }
        names
            .into_iter()
            .map(|action| ActionCommand {
                action: action.to_string(),
                value: Vec3::ZERO,
            })
            .collect()
    }

    /// Digital target names (without the `input.` prefix that [`KeyTrackWriter`] adds) held on
    /// this step.
    #[must_use]
    pub fn record_targets(&self, dir: CompassDir, jump: bool, post_action: Option<&str>) -> BTreeSet<String> {
        let mut held = BTreeSet::new();
        let (fwd, back, left, right) = dir.digital_flags();
        match &self.movement {
            MoveBinding::Axis2D { action } => {
                if fwd {
                    held.insert(format!("{action}.forward"));
                }
                if back {
                    held.insert(format!("{action}.back"));
                }
                if left {
                    held.insert(format!("{action}.left"));
                }
                if right {
                    held.insert(format!("{action}.right"));
                }
            }
            MoveBinding::Digital4 {
                forward,
                back: back_act,
                left: left_act,
                right: right_act,
            } => {
                if fwd {
                    held.insert(forward.clone());
                }
                if back {
                    held.insert(back_act.clone());
                }
                if left {
                    held.insert(left_act.clone());
                }
                if right {
                    held.insert(right_act.clone());
                }
            }
            MoveBinding::SplitAxes1D {
                forward_axis,
                right_axis,
            } => {
                if fwd {
                    held.insert(format!("{forward_axis}.positive"));
                }
                if back {
                    held.insert(format!("{forward_axis}.negative"));
                }
                if right {
                    held.insert(format!("{right_axis}.positive"));
                }
                if left {
                    held.insert(format!("{right_axis}.negative"));
                }
            }
        }
        if jump && let Some(jump_action) = &self.jump {
            held.insert(jump_action.clone());
        }
        if let Some(action) = post_action {
            held.insert(action.to_string());
        }
        held
    }
}

fn check_declared(config: &InputConfig, name: &str) -> Result<ActionKind, ActionMapError> {
    config
        .kind(name)
        .ok_or_else(|| ActionMapError::UndeclaredAction(name.to_string()))
}

fn resolve_movement(
    config: &InputConfig,
    overrides: &ActionOverrides,
) -> Result<MoveBinding, ActionMapError> {
    if let Some(name) = &overrides.move_action {
        let kind = check_declared(config, name)?;
        if !matches!(kind, ActionKind::Axis2D | ActionKind::Axis3D) {
            return Err(ActionMapError::IncompatibleKind {
                action: name.clone(),
                expected: "Axis2D or Axis3D",
            });
        }
        return Ok(MoveBinding::Axis2D { action: name.clone() });
    }

    let any_dir = overrides.forward.is_some()
        || overrides.back.is_some()
        || overrides.left.is_some()
        || overrides.right.is_some();
    if any_dir {
        let (Some(forward), Some(back), Some(left), Some(right)) = (
            &overrides.forward,
            &overrides.back,
            &overrides.left,
            &overrides.right,
        ) else {
            return Err(ActionMapError::IncompleteDirectionalMove);
        };
        let kf = check_declared(config, forward)?;
        let kb = check_declared(config, back)?;
        let kl = check_declared(config, left)?;
        let kr = check_declared(config, right)?;
        if forward == back && left == right {
            if kf != ActionKind::Axis1D {
                return Err(ActionMapError::IncompatibleKind {
                    action: forward.clone(),
                    expected: "Axis1D",
                });
            }
            if kl != ActionKind::Axis1D {
                return Err(ActionMapError::IncompatibleKind {
                    action: left.clone(),
                    expected: "Axis1D",
                });
            }
            return Ok(MoveBinding::SplitAxes1D {
                forward_axis: forward.clone(),
                right_axis: left.clone(),
            });
        }
        for (name, kind) in [(forward, kf), (back, kb), (left, kl), (right, kr)] {
            if !matches!(kind, ActionKind::Button | ActionKind::Axis1D) {
                return Err(ActionMapError::IncompatibleKind {
                    action: name.clone(),
                    expected: "Button or Axis1D",
                });
            }
        }
        return Ok(MoveBinding::Digital4 {
            forward: forward.clone(),
            back: back.clone(),
            left: left.clone(),
            right: right.clone(),
        });
    }

    if let Some(axis2d) = discover_axis2d_move(config) {
        return Ok(MoveBinding::Axis2D { action: axis2d });
    }
    if let Some(digital4) = discover_digital4_move(config) {
        return Ok(digital4);
    }
    if let Some(split) = discover_split_axes_move(config) {
        return Ok(split);
    }
    Err(ActionMapError::NoMovementAction)
}

fn is_menu_only(config: &InputConfig, action: &str) -> bool {
    let mut in_menu = false;
    let mut in_other = false;
    for (ctx_name, ctx) in &config.contexts {
        if ctx.bindings.iter().any(|b| b.action == action) {
            if ctx_name == MENU_CONTEXT {
                in_menu = true;
            } else {
                in_other = true;
            }
        }
    }
    in_menu && !in_other
}

fn is_look_action(config: &InputConfig, action: &str) -> bool {
    if config.look_actions.iter().any(|a| a == action) {
        return true;
    }
    let lower = action.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "look" | "aim" | "camera" | "camera_look" | "turn" | "view"
    ) {
        return true;
    }
    // An action whose only bindings are MouseDelta, Right stick, or Gyro is a look action.
    let mut saw_any = false;
    let mut only_look_sources = true;
    for ctx in config.contexts.values() {
        for binding in &ctx.bindings {
            if binding.action == action {
                saw_any = true;
                let look_src = matches!(
                    binding.input,
                    InputSource::MouseDelta
                        | InputSource::GamepadStick(Stick::Right)
                        | InputSource::GamepadGyro { .. }
                );
                if !look_src {
                    only_look_sources = false;
                }
            }
        }
    }
    saw_any && only_look_sources
}

fn discover_axis2d_move(config: &InputConfig) -> Option<String> {
    let candidates: Vec<&String> = config
        .actions
        .iter()
        .filter(|(name, kind)| {
            matches!(kind, ActionKind::Axis2D | ActionKind::Axis3D)
                && !is_menu_only(config, name)
                && !is_look_action(config, name)
        })
        .map(|(name, _)| name)
        .collect();

    // Priority 1: bound to Keys2D in a non-menu context.
    for name in &candidates {
        if has_non_menu_binding(config, name, |src| matches!(src, InputSource::Keys2D { .. })) {
            return Some((*name).clone());
        }
    }
    // Priority 2: bound to Left stick in a non-menu context.
    for name in &candidates {
        if has_non_menu_binding(config, name, |src| {
            matches!(src, InputSource::GamepadStick(Stick::Left))
        }) {
            return Some((*name).clone());
        }
    }
    // Priority 3: canonical movement name.
    for name in &candidates {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "move" | "movement" | "walk" | "locomotion" | "move_axis" | "move2d" | "move_2d"
        ) {
            return Some((*name).clone());
        }
    }
    None
}

fn discover_digital4_move(config: &InputConfig) -> Option<MoveBinding> {
    let forward = find_dir_action(
        config,
        &["KeyW", "ArrowUp"],
        &["forward", "move_forward", "moveforward", "walk_forward"],
    )?;
    let back = find_dir_action(
        config,
        &["KeyS", "ArrowDown"],
        &[
            "back",
            "backward",
            "move_back",
            "moveback",
            "move_backward",
            "movebackward",
            "walk_back",
        ],
    )?;
    let left = find_dir_action(
        config,
        &["KeyA", "ArrowLeft"],
        &[
            "left",
            "move_left",
            "moveleft",
            "strafe_left",
            "strafeleft",
            "walk_left",
        ],
    )?;
    let right = find_dir_action(
        config,
        &["KeyD", "ArrowRight"],
        &[
            "right",
            "move_right",
            "moveright",
            "strafe_right",
            "straferight",
            "walk_right",
        ],
    )?;
    if forward == back || left == right || forward == left {
        return None;
    }
    Some(MoveBinding::Digital4 {
        forward,
        back,
        left,
        right,
    })
}

fn discover_split_axes_move(config: &InputConfig) -> Option<MoveBinding> {
    let mut fwd = None;
    let mut right = None;
    for (name, kind) in &config.actions {
        if *kind != ActionKind::Axis1D || is_menu_only(config, name) {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if fwd.is_none()
            && matches!(
                lower.as_str(),
                "move_forward" | "moveforward" | "forward" | "throttle" | "move_y"
            )
        {
            fwd = Some(name.clone());
        } else if right.is_none()
            && matches!(
                lower.as_str(),
                "move_right" | "moveright" | "strafe" | "right" | "move_x"
            )
        {
            right = Some(name.clone());
        }
    }
    Some(MoveBinding::SplitAxes1D {
        forward_axis: fwd?,
        right_axis: right?,
    })
}

fn find_dir_action(config: &InputConfig, keys: &[&str], names: &[&str]) -> Option<String> {
    // Name match first on Button/Axis1D actions outside the Menu context.
    for (action, kind) in &config.actions {
        if !matches!(kind, ActionKind::Button | ActionKind::Axis1D) || is_menu_only(config, action) {
            continue;
        }
        let lower = action.to_ascii_lowercase();
        if names.contains(&lower.as_str()) {
            return Some(action.clone());
        }
    }
    // Key binding match fallback (WASD / arrows).
    for (action, kind) in &config.actions {
        if !matches!(kind, ActionKind::Button | ActionKind::Axis1D) || is_menu_only(config, action) {
            continue;
        }
        if has_non_menu_binding(config, action, |src| match src {
            InputSource::Key(code) => keys.contains(&code.as_str()),
            _ => false,
        }) {
            return Some(action.clone());
        }
    }
    None
}

fn discover_jump(config: &InputConfig) -> Option<String> {
    for (action, kind) in &config.actions {
        if *kind != ActionKind::Button || is_menu_only(config, action) {
            continue;
        }
        let lower = action.to_ascii_lowercase();
        if matches!(lower.as_str(), "jump" | "hop" | "leap") {
            return Some(action.clone());
        }
    }
    for (action, kind) in &config.actions {
        if *kind != ActionKind::Button || is_menu_only(config, action) {
            continue;
        }
        if has_non_menu_binding(config, action, |src| match src {
            InputSource::Key(code) => code.as_str() == "Space",
            InputSource::GamepadButton(GamepadButton::South) => true,
            _ => false,
        }) {
            return Some(action.clone());
        }
    }
    None
}

fn discover_interact(config: &InputConfig) -> Option<String> {
    for (action, kind) in &config.actions {
        if *kind != ActionKind::Button || is_menu_only(config, action) {
            continue;
        }
        let lower = action.to_ascii_lowercase();
        if matches!(lower.as_str(), "interact" | "use" | "activate") {
            return Some(action.clone());
        }
    }
    for (action, kind) in &config.actions {
        if *kind != ActionKind::Button || is_menu_only(config, action) {
            continue;
        }
        if has_non_menu_binding(config, action, |src| match src {
            InputSource::Key(code) => matches!(code.as_str(), "KeyE" | "KeyF"),
            _ => false,
        }) {
            return Some(action.clone());
        }
    }
    None
}

fn has_non_menu_binding(config: &InputConfig, action: &str, pred: impl Fn(&InputSource) -> bool) -> bool {
    for (ctx_name, ctx) in &config.contexts {
        if ctx_name == MENU_CONTEXT {
            continue;
        }
        for binding in &ctx.bindings {
            if binding.action == action && pred(&binding.input) {
                return true;
            }
        }
    }
    false
}

/// Configuration for one [`PlayDriver`] run.
#[derive(Debug, Clone, PartialEq)]
pub struct DriveConfig {
    /// Maximum fixed steps before failing with `drive_timeout`.
    pub timeout_frames: u32,
    /// Horizontal distance to the goal that counts as arrival, in meters.
    pub arrive_radius_m: f32,
    /// Horizontal distance to an intermediate waypoint that advances to the next one, in meters.
    pub waypoint_radius_m: f32,
    /// Horizontal distance from the path corridor that counts as off-path, in meters.
    pub off_path_distance_m: f32,
    /// Consecutive off-path fixed steps before re-planning.
    pub off_path_frames: u32,
    /// Consecutive blocked fixed steps before jumping once or re-planning.
    pub blocked_frames: u32,
    /// Failed re-plans before failing with `drive_stuck`.
    pub max_failed_replans: u32,
    /// Virtual milliseconds advanced per fixed step in recorded key tracks.
    pub step_ms: u64,
    /// Section name written at the start of a recorded key track.
    pub section_name: String,
    /// Whether to record input edges into a [`KeyTrackWriter`].
    pub record: bool,
    /// Optional declared action to press once after settling at the goal (e.g. `"Interact"`).
    pub then_action: Option<String>,
}

impl Default for DriveConfig {
    fn default() -> Self {
        Self {
            timeout_frames: DEFAULT_TIMEOUT_FRAMES,
            arrive_radius_m: ARRIVE_RADIUS_M,
            waypoint_radius_m: WAYPOINT_RADIUS_M,
            off_path_distance_m: OFF_PATH_DISTANCE_M,
            off_path_frames: OFF_PATH_FRAMES,
            blocked_frames: BLOCKED_FRAMES,
            max_failed_replans: MAX_FAILED_REPLANS,
            step_ms: 16,
            section_name: "drive".to_string(),
            record: false,
            then_action: None,
        }
    }
}

/// Per-step world snapshot fed into [`PlayDriver::step`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriveStepInput {
    /// Current player world position, in meters.
    pub position: Vec3,
    /// Current player linear velocity, in meters per second.
    pub velocity: Vec3,
    /// Active camera yaw in radians (0 faces `-Z`).
    pub camera_yaw: f32,
    /// Current goal world position, in meters.
    pub goal_position: Vec3,
}

/// Summary returned when a drive completes, times out, gets stuck, or is cancelled.
#[derive(Debug, Clone, PartialEq)]
pub struct DriveSummary {
    /// Fixed steps executed by this drive.
    pub frames: u32,
    /// Horizontal distance traveled during the drive, in meters.
    pub distance_m: f32,
    /// Number of successful re-plans executed during the drive.
    pub replans: u32,
    /// Number of blocked-recovery jumps triggered during the drive.
    pub jumps: u32,
    /// Last observed player world position.
    pub last_position: Vec3,
}

/// Terminal result of a drive.
#[derive(Debug, Clone, PartialEq)]
pub enum DriveOutcome {
    /// Player reached the goal (and fired `then_action` if requested).
    Arrived(DriveSummary),
    /// Fixed-step timeout was reached before arriving.
    Timeout(DriveSummary),
    /// Three failed re-plans occurred (unreachable or physically blocked goal).
    Stuck(DriveSummary),
    /// Cancelled explicitly by `playtest.drive_cancel`.
    Cancelled(DriveSummary),
}

/// Output of one [`PlayDriver::step`] call.
#[derive(Debug, Clone, PartialEq)]
pub struct DriveStepOutput {
    /// Action-level values to inject on this fixed step.
    pub commands: Vec<ActionCommand>,
    /// Virtual key-track clock in milliseconds when recording is enabled.
    pub recording_offset_ms: Option<u64>,
    /// Terminal outcome, if the drive ended on this step.
    pub outcome: Option<DriveOutcome>,
}

/// Live progress snapshot for `playtest.drive_status`.
#[derive(Debug, Clone, PartialEq)]
pub struct DriveStatus {
    /// Fixed steps elapsed so far.
    pub frames: u32,
    /// Distance traveled so far, in meters.
    pub distance_m: f32,
    /// Re-plans completed so far.
    pub replans: u32,
    /// Jumps triggered so far.
    pub jumps: u32,
    /// Last observed player position.
    pub position: Vec3,
    /// Current goal position.
    pub goal_position: Vec3,
    /// Horizontal distance remaining to the goal, in meters.
    pub remaining_m: f32,
    /// Remaining path waypoints.
    pub waypoints_left: usize,
    /// Whether a key track is being recorded.
    pub recording: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriverPhase {
    Navigating,
    Settling { steps: u32, quiet: u32 },
    PostAction,
    Finished,
}

/// Fixed-step navmesh player driver state machine.
#[derive(Debug, Clone)]
pub struct PlayDriver {
    config: DriveConfig,
    actions: DriverActionMap,
    waypoints: Vec<Vec3>,
    waypoint_index: usize,
    phase: DriverPhase,
    frames: u32,
    distance_m: f32,
    replans: u32,
    failed_replans: u32,
    jumps: u32,
    off_path_frames: u32,
    blocked_frames: u32,
    jumped_for_block: bool,
    last_position: Vec3,
    progress_anchor: Vec3,
    goal_position: Vec3,
    track: Option<KeyTrackWriter>,
    held_targets: BTreeSet<String>,
}

impl PlayDriver {
    /// Starts a new drive from `start_position` toward `goal_position` with an initial navmesh
    /// path (`None` when the initial query found no complete route).
    #[must_use]
    pub fn start(
        config: DriveConfig,
        actions: DriverActionMap,
        start_position: Vec3,
        goal_position: Vec3,
        initial_path: Option<Vec<Vec3>>,
    ) -> Self {
        let track = if config.record {
            let mut writer = KeyTrackWriter::new();
            writer.section(&config.section_name);
            Some(writer)
        } else {
            None
        };
        let (waypoints, failed_replans) = match initial_path {
            Some(points) if !points.is_empty() => (points, 0),
            _ => (Vec::new(), 1),
        };
        Self {
            config,
            actions,
            waypoints,
            waypoint_index: 0,
            phase: DriverPhase::Navigating,
            frames: 0,
            distance_m: 0.0,
            replans: 0,
            failed_replans,
            jumps: 0,
            off_path_frames: 0,
            blocked_frames: 0,
            jumped_for_block: false,
            last_position: start_position,
            progress_anchor: start_position,
            goal_position,
            track,
            held_targets: BTreeSet::new(),
        }
    }

    /// The resolved action map driving this run.
    #[must_use]
    pub fn action_map(&self) -> &DriverActionMap {
        &self.actions
    }

    /// Current live status snapshot.
    #[must_use]
    pub fn status(&self) -> DriveStatus {
        let remaining_m = horizontal_dist(self.last_position, self.goal_position);
        let waypoints_left = self.waypoints.len().saturating_sub(self.waypoint_index);
        DriveStatus {
            frames: self.frames,
            distance_m: self.distance_m,
            replans: self.replans,
            jumps: self.jumps,
            position: self.last_position,
            goal_position: self.goal_position,
            remaining_m,
            waypoints_left,
            recording: self.track.is_some(),
        }
    }

    /// Consumes the recorded key track, if recording was enabled.
    #[must_use]
    pub fn take_track(&mut self) -> Option<KeyTrackWriter> {
        self.track.take()
    }

    /// Cancels the drive, releasing all held actions and finalizing any open track edges.
    pub fn cancel(&mut self) -> DriveStepOutput {
        self.phase = DriverPhase::Finished;
        let offset = self.track.as_ref().map(KeyTrackWriter::offset_ms);
        self.release_recorded_targets();
        let commands = self.actions.release_all(self.config.then_action.as_deref());
        DriveStepOutput {
            commands,
            recording_offset_ms: offset,
            outcome: Some(DriveOutcome::Cancelled(self.summary())),
        }
    }

    /// Advances the driver by one fixed step. `replan` is called only when the driver has no
    /// active corridor, is off-path past the threshold, or remains blocked after jumping.
    pub fn step(
        &mut self,
        input: &DriveStepInput,
        mut replan: impl FnMut(Vec3, Vec3) -> Option<Vec<Vec3>>,
    ) -> DriveStepOutput {
        if self.phase == DriverPhase::Finished {
            return DriveStepOutput {
                commands: Vec::new(),
                recording_offset_ms: self.track.as_ref().map(KeyTrackWriter::offset_ms),
                outcome: None,
            };
        }

        let prev_position = self.last_position;
        let step_dist = horizontal_dist(prev_position, input.position);
        if step_dist.is_finite() {
            self.distance_m += step_dist;
        }
        self.last_position = input.position;
        self.goal_position = input.goal_position;

        let step_clock_ms = self.track.as_ref().map(KeyTrackWriter::offset_ms);

        match self.phase {
            DriverPhase::Settling { steps, quiet } => {
                self.frames = self.frames.saturating_add(1);
                let speed = input.velocity.length();
                let moved_sq = (input.position - prev_position).length_squared();
                let next_quiet = if speed <= SETTLE_SPEED_MPS && moved_sq <= 1e-10 {
                    quiet.saturating_add(1)
                } else {
                    0
                };
                if next_quiet >= SETTLE_QUIET_STEPS || steps >= SETTLE_MAX_FRAMES {
                    self.phase = DriverPhase::PostAction;
                    let post = self.config.then_action.clone();
                    let commands = self
                        .actions
                        .commands_for(CompassDir::Idle, false, post.as_deref());
                    self.record_step(CompassDir::Idle, false, post.as_deref());
                    return DriveStepOutput {
                        commands,
                        recording_offset_ms: step_clock_ms,
                        outcome: None,
                    };
                }
                self.phase = DriverPhase::Settling {
                    steps: steps.saturating_add(1),
                    quiet: next_quiet,
                };
                let commands = self.actions.release_all(self.config.then_action.as_deref());
                self.record_step(CompassDir::Idle, false, None);
                return DriveStepOutput {
                    commands,
                    recording_offset_ms: step_clock_ms,
                    outcome: None,
                };
            }
            DriverPhase::PostAction => {
                self.frames = self.frames.saturating_add(1);
                self.phase = DriverPhase::Finished;
                self.release_recorded_targets();
                let commands = self.actions.release_all(self.config.then_action.as_deref());
                return DriveStepOutput {
                    commands,
                    recording_offset_ms: step_clock_ms,
                    outcome: Some(DriveOutcome::Arrived(self.summary())),
                };
            }
            DriverPhase::Finished => unreachable!(),
            DriverPhase::Navigating => {}
        }

        // Check goal arrival first.
        if self.is_arrived(input.position, input.goal_position) {
            if self.config.then_action.is_some() {
                self.phase = DriverPhase::Settling { steps: 0, quiet: 0 };
                let commands = self.actions.release_all(self.config.then_action.as_deref());
                self.record_step(CompassDir::Idle, false, None);
                return DriveStepOutput {
                    commands,
                    recording_offset_ms: step_clock_ms,
                    outcome: None,
                };
            }
            self.phase = DriverPhase::Finished;
            self.release_recorded_targets();
            let commands = self.actions.release_all(None);
            return DriveStepOutput {
                commands,
                recording_offset_ms: step_clock_ms,
                outcome: Some(DriveOutcome::Arrived(self.summary())),
            };
        }

        // Timeout guard (fixed-step count, never wall time).
        if self.frames >= self.config.timeout_frames {
            self.phase = DriverPhase::Finished;
            self.release_recorded_targets();
            let commands = self.actions.release_all(self.config.then_action.as_deref());
            return DriveStepOutput {
                commands,
                recording_offset_ms: step_clock_ms,
                outcome: Some(DriveOutcome::Timeout(self.summary())),
            };
        }

        self.frames = self.frames.saturating_add(1);

        // If no corridor is active (e.g. walled-off goal at start), attempt re-plan immediately.
        if self.waypoints.is_empty() {
            match replan(input.position, input.goal_position) {
                Some(path) if !path.is_empty() => {
                    self.waypoints = path;
                    self.waypoint_index = 0;
                    self.replans = self.replans.saturating_add(1);
                }
                _ => {
                    self.failed_replans = self.failed_replans.saturating_add(1);
                    if self.failed_replans >= self.config.max_failed_replans {
                        self.phase = DriverPhase::Finished;
                        self.release_recorded_targets();
                        let commands = self.actions.release_all(self.config.then_action.as_deref());
                        return DriveStepOutput {
                            commands,
                            recording_offset_ms: step_clock_ms,
                            outcome: Some(DriveOutcome::Stuck(self.summary())),
                        };
                    }
                    let commands = self.actions.release_all(None);
                    self.record_step(CompassDir::Idle, false, None);
                    return DriveStepOutput {
                        commands,
                        recording_offset_ms: step_clock_ms,
                        outcome: None,
                    };
                }
            }
        }

        // Advance past waypoints already reached.
        self.advance_waypoints(input.position);

        // Progress and blocked tracking.
        let mut trigger_jump = false;
        if horizontal_dist(input.position, self.progress_anchor) >= BLOCKED_PROGRESS_M {
            self.progress_anchor = input.position;
            self.blocked_frames = 0;
            self.jumped_for_block = false;
            self.failed_replans = 0;
        } else {
            self.blocked_frames = self.blocked_frames.saturating_add(1);
            if self.blocked_frames >= self.config.blocked_frames {
                self.blocked_frames = 0;
                if !self.jumped_for_block && self.actions.jump.is_some() {
                    self.jumped_for_block = true;
                    self.jumps = self.jumps.saturating_add(1);
                    trigger_jump = true;
                } else {
                    match replan(input.position, input.goal_position) {
                        Some(path) if !path.is_empty() => {
                            self.waypoints = path;
                            self.waypoint_index = 0;
                            self.advance_waypoints(input.position);
                            self.replans = self.replans.saturating_add(1);
                            // Re-planning while physically blocked still counts toward the stuck
                            // cap until the player makes horizontal progress.
                            self.failed_replans = self.failed_replans.saturating_add(1);
                        }
                        _ => {
                            self.failed_replans = self.failed_replans.saturating_add(1);
                        }
                    }
                    if self.failed_replans >= self.config.max_failed_replans {
                        self.phase = DriverPhase::Finished;
                        self.release_recorded_targets();
                        let commands = self.actions.release_all(self.config.then_action.as_deref());
                        return DriveStepOutput {
                            commands,
                            recording_offset_ms: step_clock_ms,
                            outcome: Some(DriveOutcome::Stuck(self.summary())),
                        };
                    }
                }
            }
        }

        // Off-path check (> 1 m off corridor for 30 frames -> re-plan).
        let dist_to_corridor = distance_to_path_xz(input.position, &self.waypoints, self.waypoint_index);
        if dist_to_corridor > self.config.off_path_distance_m {
            self.off_path_frames = self.off_path_frames.saturating_add(1);
            if self.off_path_frames >= self.config.off_path_frames {
                self.off_path_frames = 0;
                match replan(input.position, input.goal_position) {
                    Some(path) if !path.is_empty() => {
                        self.waypoints = path;
                        self.waypoint_index = 0;
                        self.advance_waypoints(input.position);
                        self.replans = self.replans.saturating_add(1);
                    }
                    _ => {
                        self.failed_replans = self.failed_replans.saturating_add(1);
                        if self.failed_replans >= self.config.max_failed_replans {
                            self.phase = DriverPhase::Finished;
                            self.release_recorded_targets();
                            let commands = self.actions.release_all(self.config.then_action.as_deref());
                            return DriveStepOutput {
                                commands,
                                recording_offset_ms: step_clock_ms,
                                outcome: Some(DriveOutcome::Stuck(self.summary())),
                            };
                        }
                    }
                }
            }
        } else {
            self.off_path_frames = 0;
        }

        let target = self
            .waypoints
            .get(self.waypoint_index)
            .copied()
            .unwrap_or(input.goal_position);
        let dir = CompassDir::from_world_dir(target - input.position, input.camera_yaw);
        let commands = self.actions.commands_for(dir, trigger_jump, None);
        self.record_step(dir, trigger_jump, None);
        DriveStepOutput {
            commands,
            recording_offset_ms: step_clock_ms,
            outcome: None,
        }
    }

    fn is_arrived(&self, position: Vec3, goal: Vec3) -> bool {
        let horiz = horizontal_dist(position, goal);
        let vert = (position.y - goal.y).abs();
        horiz <= self.config.arrive_radius_m.max(0.0) && vert <= ARRIVE_VERTICAL_M
    }

    fn advance_waypoints(&mut self, position: Vec3) {
        let last = self.waypoints.len().saturating_sub(1);
        while self.waypoint_index < last {
            let wp = self.waypoints[self.waypoint_index];
            if horizontal_dist(position, wp) <= self.config.waypoint_radius_m {
                self.waypoint_index += 1;
            } else {
                break;
            }
        }
    }

    fn record_step(&mut self, dir: CompassDir, jump: bool, post_action: Option<&str>) {
        let Some(writer) = &mut self.track else {
            return;
        };
        let next = self.actions.record_targets(dir, jump, post_action);
        for old in self.held_targets.difference(&next) {
            let _ = writer.release_action(old);
        }
        for fresh in next.difference(&self.held_targets) {
            let _ = writer.press_action(fresh);
        }
        self.held_targets = next;
        writer.wait(self.config.step_ms);
    }

    fn release_recorded_targets(&mut self) {
        let Some(writer) = &mut self.track else {
            self.held_targets.clear();
            return;
        };
        for old in &self.held_targets {
            let _ = writer.release_action(old);
        }
        self.held_targets.clear();
    }

    fn summary(&self) -> DriveSummary {
        DriveSummary {
            frames: self.frames,
            distance_m: self.distance_m,
            replans: self.replans,
            jumps: self.jumps,
            last_position: self.last_position,
        }
    }
}

fn horizontal_dist(a: Vec3, b: Vec3) -> f32 {
    let dx = b.x - a.x;
    let dz = b.z - a.z;
    (dx * dx + dz * dz).sqrt()
}

fn distance_to_path_xz(point: Vec3, waypoints: &[Vec3], current_idx: usize) -> f32 {
    if waypoints.is_empty() {
        return 0.0;
    }
    if waypoints.len() == 1 {
        return horizontal_dist(point, waypoints[0]);
    }
    let start_seg = current_idx.saturating_sub(1);
    let mut best = f32::INFINITY;
    for pair in waypoints[start_seg..].windows(2) {
        let d = point_to_segment_xz(point, pair[0], pair[1]);
        if d < best {
            best = d;
        }
    }
    if best.is_finite() {
        best
    } else {
        horizontal_dist(point, *waypoints.last().unwrap_or(&point))
    }
}

fn point_to_segment_xz(p: Vec3, a: Vec3, b: Vec3) -> f32 {
    let abx = b.x - a.x;
    let abz = b.z - a.z;
    let len_sq = abx * abx + abz * abz;
    if len_sq <= 1e-8 {
        return horizontal_dist(p, a);
    }
    let apx = p.x - a.x;
    let apz = p.z - a.z;
    let t = ((apx * abx + apz * abz) / len_sq).clamp(0.0, 1.0);
    let cx = a.x + abx * t;
    let cz = a.z + abz * t;
    let dx = p.x - cx;
    let dz = p.z - cz;
    (dx * dx + dz * dz).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_input::Binding;

    fn third_person_config() -> InputConfig {
        InputConfig::new()
            .action("Move", ActionKind::Axis2D)
            .action("Look", ActionKind::Axis2D)
            .action("Jump", ActionKind::Button)
            .action("Interact", ActionKind::Button)
            .binding(Binding::new(
                "Move",
                InputSource::keys2d("KeyW", "KeyS", "KeyA", "KeyD"),
            ))
            .binding(Binding::new("Move", InputSource::gamepad_stick(Stick::Left)))
            .binding(Binding::new("Look", InputSource::MouseDelta))
            .binding(Binding::new("Jump", InputSource::key("Space")))
            .binding(Binding::new("Interact", InputSource::key("KeyE")))
    }

    fn digital4_config() -> InputConfig {
        InputConfig::new()
            .action("WalkFwd", ActionKind::Button)
            .action("WalkBack", ActionKind::Button)
            .action("StrafeLeft", ActionKind::Button)
            .action("StrafeRight", ActionKind::Button)
            .action("Hop", ActionKind::Button)
            .binding(Binding::new("WalkFwd", InputSource::key("KeyW")))
            .binding(Binding::new("WalkBack", InputSource::key("KeyS")))
            .binding(Binding::new("StrafeLeft", InputSource::key("KeyA")))
            .binding(Binding::new("StrafeRight", InputSource::key("KeyD")))
            .binding(Binding::new("Hop", InputSource::key("Space")))
    }

    #[test]
    fn resolves_third_person_input_map_without_overrides() {
        let config = third_person_config();
        let map = DriverActionMap::resolve(&config, &ActionOverrides::default()).expect("map");
        assert_eq!(
            map.movement,
            MoveBinding::Axis2D {
                action: "Move".into()
            }
        );
        assert_eq!(map.jump.as_deref(), Some("Jump"));
        assert_eq!(map.interact.as_deref(), Some("Interact"));
    }

    #[test]
    fn resolves_four_button_input_map_by_key_bindings() {
        let config = digital4_config();
        let map = DriverActionMap::resolve(&config, &ActionOverrides::default()).expect("map");
        assert_eq!(
            map.movement,
            MoveBinding::Digital4 {
                forward: "WalkFwd".into(),
                back: "WalkBack".into(),
                left: "StrafeLeft".into(),
                right: "StrafeRight".into(),
            }
        );
        assert_eq!(map.jump.as_deref(), Some("Hop"));
    }

    #[test]
    fn menu_context_actions_are_ignored_for_gameplay_discovery() {
        let config = InputConfig::new().with_menu_context();
        let err = DriverActionMap::resolve(&config, &ActionOverrides::default()).expect_err("no move");
        assert_eq!(err, ActionMapError::NoMovementAction);
    }

    #[test]
    fn explicit_overrides_support_custom_names_and_reject_undeclared() {
        let config = InputConfig::new()
            .action("Thrust", ActionKind::Axis2D)
            .action("Boost", ActionKind::Button)
            .action("Poke", ActionKind::Button);
        let overrides = ActionOverrides {
            move_action: Some("Thrust".into()),
            jump: Some("Boost".into()),
            interact: Some("Poke".into()),
            ..ActionOverrides::default()
        };
        let map = DriverActionMap::resolve(&config, &overrides).expect("override");
        assert_eq!(
            map.movement,
            MoveBinding::Axis2D {
                action: "Thrust".into()
            }
        );
        assert_eq!(map.jump.as_deref(), Some("Boost"));
        assert_eq!(map.interact.as_deref(), Some("Poke"));

        let bad = ActionOverrides {
            move_action: Some("Missing".into()),
            ..ActionOverrides::default()
        };
        assert_eq!(
            DriverActionMap::resolve(&config, &bad),
            Err(ActionMapError::UndeclaredAction("Missing".into()))
        );
    }

    #[test]
    fn compass_quantizes_all_eight_sectors_and_camera_yaw() {
        // Yaw 0 looks down -Z, right is +X.
        assert_eq!(
            CompassDir::from_world_dir(Vec3::new(0.0, 0.0, -1.0), 0.0),
            CompassDir::North
        );
        assert_eq!(
            CompassDir::from_world_dir(Vec3::new(1.0, 0.0, -1.0), 0.0),
            CompassDir::NorthEast
        );
        assert_eq!(
            CompassDir::from_world_dir(Vec3::new(1.0, 0.0, 0.0), 0.0),
            CompassDir::East
        );
        assert_eq!(
            CompassDir::from_world_dir(Vec3::new(1.0, 0.0, 1.0), 0.0),
            CompassDir::SouthEast
        );
        assert_eq!(
            CompassDir::from_world_dir(Vec3::new(0.0, 0.0, 1.0), 0.0),
            CompassDir::South
        );
        assert_eq!(
            CompassDir::from_world_dir(Vec3::new(-1.0, 0.0, 1.0), 0.0),
            CompassDir::SouthWest
        );
        assert_eq!(
            CompassDir::from_world_dir(Vec3::new(-1.0, 0.0, 0.0), 0.0),
            CompassDir::West
        );
        assert_eq!(
            CompassDir::from_world_dir(Vec3::new(-1.0, 0.0, -1.0), 0.0),
            CompassDir::NorthWest
        );

        // Yaw +pi/2 looks down -X; world -X is now North (forward).
        assert_eq!(
            CompassDir::from_world_dir(Vec3::new(-1.0, 0.0, 0.0), std::f32::consts::FRAC_PI_2),
            CompassDir::North
        );
        assert_eq!(
            CompassDir::from_world_dir(Vec3::new(0.0, 0.0, -1.0), std::f32::consts::FRAC_PI_2),
            CompassDir::East
        );
    }

    #[test]
    fn driver_walks_to_goal_records_v1_track_and_fires_then_action() {
        let config = third_person_config();
        let map = DriverActionMap::resolve(&config, &ActionOverrides::default()).expect("map");
        let goal = Vec3::new(0.0, 0.0, -4.0);
        let drive_cfg = DriveConfig {
            record: true,
            section_name: "goal_a".into(),
            then_action: Some("Interact".into()),
            ..DriveConfig::default()
        };
        let mut driver = PlayDriver::start(drive_cfg, map, Vec3::ZERO, goal, Some(vec![Vec3::ZERO, goal]));

        let mut pos = Vec3::ZERO;
        let mut vel = Vec3::ZERO;
        let mut interact_fired = false;
        let mut final_outcome = None;
        for _ in 0..200 {
            let out = driver.step(
                &DriveStepInput {
                    position: pos,
                    velocity: vel,
                    camera_yaw: 0.0,
                    goal_position: goal,
                },
                |from, to| Some(vec![from, to]),
            );
            let move_val = out
                .commands
                .iter()
                .find(|c| c.action == "Move")
                .map_or(Vec3::ZERO, |c| c.value);
            if out
                .commands
                .iter()
                .any(|c| c.action == "Interact" && c.value != Vec3::ZERO)
            {
                interact_fired = true;
            }
            vel = Vec3::new(move_val.x * 5.0, 0.0, -move_val.y * 5.0);
            pos += vel * 0.016;
            if let Some(outcome) = out.outcome {
                final_outcome = Some(outcome);
                break;
            }
        }
        assert!(interact_fired, "then_action should fire after settling");
        let Some(DriveOutcome::Arrived(summary)) = final_outcome else {
            panic!("expected Arrived, got {final_outcome:?}");
        };
        assert!(summary.frames > 10 && summary.distance_m > 3.0);
        let ron = driver.take_track().expect("track").to_ron();
        assert!(ron.contains("Section(name: \"goal_a\")"), "{ron}");
        assert!(ron.contains("Press(target: \"input.Move.forward\")"), "{ron}");
        assert!(ron.contains("Press(target: \"input.Interact\")"), "{ron}");
        assert!(ron.contains("Release(target: \"input.Interact\")"), "{ron}");
    }

    #[test]
    fn off_path_replans_and_blocked_jumps_then_goes_stuck() {
        let config = third_person_config();
        let map = DriverActionMap::resolve(&config, &ActionOverrides::default()).expect("map");
        let goal = Vec3::new(0.0, 0.0, -10.0);
        let mut driver = PlayDriver::start(
            DriveConfig::default(),
            map,
            Vec3::ZERO,
            goal,
            Some(vec![Vec3::ZERO, goal]),
        );

        // Push player 2 m off the corridor for 30 frames while moving slightly so not blocked.
        let mut replan_calls = 0u32;
        for i in 0..30 {
            let x = 2.5 + (i as f32) * 0.05;
            let out = driver.step(
                &DriveStepInput {
                    position: Vec3::new(x, 0.0, 0.0),
                    velocity: Vec3::ZERO,
                    camera_yaw: 0.0,
                    goal_position: goal,
                },
                |from, to| {
                    replan_calls += 1;
                    Some(vec![from, to])
                },
            );
            assert!(out.outcome.is_none());
        }
        assert_eq!(
            replan_calls, 1,
            "off-path > 1 m for 30 frames triggers one replan"
        );

        // Now freeze the player against a wall: jump at 30 blocked frames, then 3 failed replans -> Stuck.
        let frozen = Vec3::new(4.0, 0.0, 0.0);
        let mut saw_jump = false;
        let mut stuck = None;
        for _ in 0..200 {
            let out = driver.step(
                &DriveStepInput {
                    position: frozen,
                    velocity: Vec3::ZERO,
                    camera_yaw: 0.0,
                    goal_position: goal,
                },
                |_, _| None,
            );
            if out
                .commands
                .iter()
                .any(|c| c.action == "Jump" && c.value != Vec3::ZERO)
            {
                saw_jump = true;
            }
            if let Some(outcome) = out.outcome {
                stuck = Some(outcome);
                break;
            }
        }
        assert!(saw_jump, "blocked for 30 frames must trigger a jump");
        let Some(DriveOutcome::Stuck(summary)) = stuck else {
            panic!("expected Stuck, got {stuck:?}");
        };
        assert_eq!(summary.jumps, 1);
        assert_eq!(summary.last_position, frozen);
    }

    #[test]
    fn unreachable_initial_path_returns_stuck_after_three_failed_plans() {
        let config = third_person_config();
        let map = DriverActionMap::resolve(&config, &ActionOverrides::default()).expect("map");
        let goal = Vec3::new(20.0, 0.0, 0.0);
        let mut driver = PlayDriver::start(DriveConfig::default(), map, Vec3::ZERO, goal, None);
        let mut outcome = None;
        for _ in 0..10 {
            let out = driver.step(
                &DriveStepInput {
                    position: Vec3::ZERO,
                    velocity: Vec3::ZERO,
                    camera_yaw: 0.0,
                    goal_position: goal,
                },
                |_, _| None,
            );
            if out.outcome.is_some() {
                outcome = out.outcome;
                break;
            }
        }
        assert!(matches!(outcome, Some(DriveOutcome::Stuck(_))), "{outcome:?}");
    }

    #[test]
    fn timeout_stops_the_drive_at_timeout_frames() {
        let config = third_person_config();
        let map = DriverActionMap::resolve(&config, &ActionOverrides::default()).expect("map");
        let goal = Vec3::new(0.0, 0.0, -50.0);
        let drive_cfg = DriveConfig {
            timeout_frames: 10,
            ..DriveConfig::default()
        };
        let mut driver = PlayDriver::start(drive_cfg, map, Vec3::ZERO, goal, Some(vec![Vec3::ZERO, goal]));
        let mut outcome = None;
        for i in 0..20 {
            let out = driver.step(
                &DriveStepInput {
                    position: Vec3::new(0.0, 0.0, -(i as f32) * 0.2),
                    velocity: Vec3::new(0.0, 0.0, -1.0),
                    camera_yaw: 0.0,
                    goal_position: goal,
                },
                |from, to| Some(vec![from, to]),
            );
            if out.outcome.is_some() {
                outcome = out.outcome;
                break;
            }
        }
        let Some(DriveOutcome::Timeout(summary)) = outcome else {
            panic!("expected Timeout, got {outcome:?}");
        };
        assert_eq!(summary.frames, 10);
    }
}
