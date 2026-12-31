// SPDX-License-Identifier: MPL-2.0
//! Playable multirotor drone controller, stabilized first-person gimbal camera, third-person chase
//! camera toggle with visible model synchronization, and gamepad / keyboard+mouse input bindings
//! (ADR-15927).
//!
//! Add [`DronePlugin`] after `regia_physics::PhysicsPlugin`. Spawn a flight body with
//! `regia_physics::multirotor::spawn_multirotor` (or, with the `client` feature, a complete
//! playable drone with camera and procedural 3D model via `model::spawn_playable_drone`).
//! `rig_model::attach_drone_rig` puts an authored model on it, bound by the node names in [`rig`].
//!
//! | Schedule | System | Purpose |
//! |---|---|---|
//! | `FixedUpdate` (in `PhysicsStep`, before `step_physics`) | [`map_drone_input`] → `drive_multirotors` | Read actions, step flight controller & rotors |
//! | `PostUpdate` (before `propagate_transforms`) | [`update_drone_cameras`] → [`sync_drone_visual_visibility`] → [`spin_drone_rotors`] | Gimbal/chase camera pose, model visibility, visual rotor spin |

#[cfg(feature = "client")]
pub mod model;
pub mod rig;
#[cfg(feature = "client")]
pub mod rig_model;

use std::f32::consts::{FRAC_PI_2, TAU};

use regia_app::prelude::*;
use regia_core::math::{
    Quat, Vec3, det_atan2, det_exp, det_nlerp, det_quat_from_axis_angle, det_quat_from_yaw_pitch_roll,
};
use regia_input::{ActionKind, Actions, Binding, DeadZone, InputConfig, InputSource, Modifier, Stick};
use regia_physics::aero::AeroEnvironment;
use regia_physics::multirotor::{
    FlightMode, FlightPhase, MultirotorCommand, MultirotorController, MultirotorTelemetry, drive_multirotors,
};
use regia_physics::{PhysicsStep, step_physics, sync_velocity_and_forces};
use regia_platform::GamepadButton;
use regia_scene::Transform;
use regia_scene::components::Visibility;
use regia_scene::propagate::propagate_transforms;
use serde::{Deserialize, Serialize};
use tracing::debug_span;

/// Default 2D cyclic action name (`x` = roll right `+1`, `y` = forward/pitch `+1`).
pub const CYCLIC_ACTION: &str = "drone_cyclic";
/// Default 2D throttle/yaw action name (`x` = yaw right `+1`, `y` = climb/collective `+1`).
pub const THROTTLE_YAW_ACTION: &str = "drone_throttle_yaw";
/// Default 2D mouse/look action name (`x` = pan/yaw delta, `y` = gimbal pitch delta).
pub const LOOK_ACTION: &str = "drone_look";
/// Default 1D rear boost thruster action name (`0..=1`).
pub const BOOST_ACTION: &str = "drone_boost";
/// Default button action triggering a 180-degree flip-and-burn maneuver.
pub const FLIP_BURN_ACTION: &str = "drone_flip_burn";
/// Default button action toggling first-person gimbal and third-person chase cameras.
pub const CAMERA_TOGGLE_ACTION: &str = "drone_camera_toggle";
/// Default button action toggling Stabilized and Acro flight modes.
pub const MODE_TOGGLE_ACTION: &str = "drone_mode_toggle";

/// Builds a standalone [`InputConfig`] with complete keyboard/mouse and gamepad bindings for a
/// playable drone.
///
/// Keyboard + mouse:
/// - `W`/`S`/`A`/`D`: pitch / roll cyclic
/// - `Space`/`LeftControl`/`Q`/`E`: climb / descend and yaw
/// - `MouseDelta`: gimbal pitch and yaw look
/// - `LeftShift`: rear boost thruster
/// - `F`: trigger flip-and-burn
/// - `V`: toggle first-person gimbal and third-person chase camera
/// - `M`: toggle Stabilized and Acro flight modes
///
/// Gamepad (Mode-2 twin-stick):
/// - Right stick: pitch / roll cyclic
/// - Left stick: climb / yaw
/// - Right trigger: analog rear boost thruster
/// - `North` (Y / Triangle): trigger flip-and-burn
/// - `West` (X / Square): toggle first-person / third-person camera
/// - `LeftShoulder` (LB / L1): toggle Stabilized / Acro mode
#[must_use]
pub fn drone_input_config() -> InputConfig {
    add_drone_bindings(InputConfig::new())
}

/// Appends the default drone actions and keyboard/mouse + gamepad bindings onto an existing
/// [`InputConfig`].
#[must_use]
pub fn add_drone_bindings(config: InputConfig) -> InputConfig {
    config
        .action(CYCLIC_ACTION, ActionKind::Axis2D)
        .action(THROTTLE_YAW_ACTION, ActionKind::Axis2D)
        .action(LOOK_ACTION, ActionKind::Axis2D)
        .action(BOOST_ACTION, ActionKind::Axis1D)
        .action(FLIP_BURN_ACTION, ActionKind::Button)
        .action(CAMERA_TOGGLE_ACTION, ActionKind::Button)
        .action(MODE_TOGGLE_ACTION, ActionKind::Button)
        // Keyboard + mouse bindings.
        .binding(Binding::new(
            CYCLIC_ACTION,
            InputSource::keys2d("KeyW", "KeyS", "KeyA", "KeyD"),
        ))
        .binding(Binding::new(
            THROTTLE_YAW_ACTION,
            InputSource::keys2d("Space", "ControlLeft", "KeyQ", "KeyE"),
        ))
        .binding(Binding::new(LOOK_ACTION, InputSource::MouseDelta))
        .binding(Binding::new(BOOST_ACTION, InputSource::key("ShiftLeft")))
        .binding(Binding::new(FLIP_BURN_ACTION, InputSource::key("KeyF")))
        .binding(Binding::new(CAMERA_TOGGLE_ACTION, InputSource::key("KeyV")))
        .binding(Binding::new(MODE_TOGGLE_ACTION, InputSource::key("KeyM")))
        // Gamepad bindings (Mode-2 twin-stick layout).
        .binding(
            Binding::new(CYCLIC_ACTION, InputSource::gamepad_stick(Stick::Right))
                .with_modifier(Modifier::DeadZone(DeadZone::radial(0.10, 0.98))),
        )
        .binding(
            Binding::new(THROTTLE_YAW_ACTION, InputSource::gamepad_stick(Stick::Left))
                .with_modifier(Modifier::DeadZone(DeadZone::radial(0.10, 0.98))),
        )
        .binding(Binding::new(
            BOOST_ACTION,
            InputSource::gamepad_button(GamepadButton::RightTrigger),
        ))
        .binding(Binding::new(
            FLIP_BURN_ACTION,
            InputSource::gamepad_button(GamepadButton::North),
        ))
        .binding(Binding::new(
            CAMERA_TOGGLE_ACTION,
            InputSource::gamepad_button(GamepadButton::West),
        ))
        .binding(Binding::new(
            MODE_TOGGLE_ACTION,
            InputSource::gamepad_button(GamepadButton::LeftShoulder),
        ))
}

/// Maps player input actions onto a drone's [`MultirotorCommand`] and any linked
/// [`DroneCameraController`].
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct DroneBindings {
    /// Player slot index read from [`Actions`].
    pub player: u8,
    /// When `false`, input polling is skipped so agent or scripted setpoints own the command.
    pub enabled: bool,
    /// 2D cyclic action (`x` roll right, `y` pitch forward).
    pub cyclic: String,
    /// 2D throttle/yaw action (`x` yaw right, `y` climb/collective).
    pub throttle_yaw: String,
    /// 2D look delta action (`x` yaw/pan, `y` gimbal pitch).
    pub look: String,
    /// 1D rear boost action (`0..=1`).
    pub boost: String,
    /// Flip-and-burn trigger button action.
    pub flip_and_burn: String,
    /// First-person / third-person camera toggle button action.
    pub camera_toggle: String,
    /// Stabilized / Acro mode toggle button action.
    pub mode_toggle: String,
    /// When `true`, pushing forward (`+y` / `W`) pitches nose down (`-pitch`) to fly forward.
    pub forward_pitches_nose_down: bool,
    /// Mouse horizontal sensitivity contributing to yaw input (`-1..=1`).
    pub mouse_yaw_sensitivity: f32,
    /// Mouse vertical sensitivity adjusting gimbal pitch in radians per pixel.
    pub mouse_gimbal_pitch_sensitivity: f32,
    /// Previous step edge latch for flip-and-burn button.
    #[reflect(ignore)]
    prev_flip: bool,
    /// Previous step edge latch for camera toggle button.
    #[reflect(ignore)]
    prev_camera_toggle: bool,
    /// Previous step edge latch for flight mode toggle button.
    #[reflect(ignore)]
    prev_mode_toggle: bool,
}

impl Default for DroneBindings {
    fn default() -> Self {
        Self {
            player: 0,
            enabled: true,
            cyclic: CYCLIC_ACTION.into(),
            throttle_yaw: THROTTLE_YAW_ACTION.into(),
            look: LOOK_ACTION.into(),
            boost: BOOST_ACTION.into(),
            flip_and_burn: FLIP_BURN_ACTION.into(),
            camera_toggle: CAMERA_TOGGLE_ACTION.into(),
            mode_toggle: MODE_TOGGLE_ACTION.into(),
            forward_pitches_nose_down: true,
            mouse_yaw_sensitivity: 0.04,
            mouse_gimbal_pitch_sensitivity: 0.003,
            prev_flip: false,
            prev_camera_toggle: false,
            prev_mode_toggle: false,
        }
    }
}

/// Active camera perspective for a playable drone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Reflect, Serialize, Deserialize)]
pub enum DroneViewMode {
    /// Nose-mounted 3-axis stabilized gimbal view; the drone visual model is hidden.
    #[default]
    FirstPersonGimbal,
    /// Trailing third-person chase camera; the drone visual model is visible in frame.
    ThirdPersonChase,
}

impl DroneViewMode {
    /// Returns the opposite view mode.
    #[must_use]
    pub fn toggled(self) -> Self {
        match self {
            Self::FirstPersonGimbal => Self::ThirdPersonChase,
            Self::ThirdPersonChase => Self::FirstPersonGimbal,
        }
    }

    /// Stable lowercase name (`"first_person"` or `"third_person"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::FirstPersonGimbal => "first_person",
            Self::ThirdPersonChase => "third_person",
        }
    }

    /// Parses `"first_person"` / `"gimbal"` or `"third_person"` / `"chase"`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "first_person" | "gimbal" | "fpv" => Some(Self::FirstPersonGimbal),
            "third_person" | "chase" => Some(Self::ThirdPersonChase),
            _ => None,
        }
    }
}

/// First-person 3-axis stabilized gimbal camera parameters and runtime smoothing state.
#[derive(Debug, Clone, Copy, PartialEq, Reflect, Serialize, Deserialize)]
pub struct DroneGimbal {
    /// Mount offset in drone body-local meters (default just below the nose).
    pub mount_offset: Vec3,
    /// Desired world-horizon pitch angle in radians (`+` looking up, `-` looking down).
    pub pitch_rad: f32,
    /// Desired yaw offset relative to drone heading in radians (`+` looking right).
    pub yaw_offset_rad: f32,
    /// Lower clamp on [`pitch_rad`](Self::pitch_rad), radians.
    pub min_pitch_rad: f32,
    /// Upper clamp on [`pitch_rad`](Self::pitch_rad), radians.
    pub max_pitch_rad: f32,
    /// Keep camera horizon level (zero world roll) during normal flight.
    pub stabilize_roll: bool,
    /// Isolate camera pitch from body pitch tilt during normal flight.
    pub stabilize_pitch: bool,
    /// Exponential gimbal orientation tracking rate, `1/s`.
    pub follow_speed: f32,
    /// Blend (`0..=1`) toward body orientation during flip-and-burn or shock tumble.
    pub tumble_coupling: f32,
    /// Last smoothed world yaw used as gimbal fallback when the nose points straight up/down.
    pub last_heading_rad: f32,
    /// Smoothed world rotation of the gimbal head.
    pub current_rotation: Quat,
    /// Whether `current_rotation` has been initialized.
    pub initialized: bool,
}

impl Default for DroneGimbal {
    fn default() -> Self {
        Self {
            mount_offset: Vec3::new(0.0, -0.08, -0.24),
            pitch_rad: 0.0,
            yaw_offset_rad: 0.0,
            min_pitch_rad: -85.0_f32.to_radians(),
            max_pitch_rad: 45.0_f32.to_radians(),
            stabilize_roll: true,
            stabilize_pitch: true,
            follow_speed: 22.0,
            tumble_coupling: 0.85,
            last_heading_rad: 0.0,
            current_rotation: Quat::IDENTITY,
            initialized: false,
        }
    }
}

impl DroneGimbal {
    /// Computes the gimbal camera's world `(position, rotation)` for one frame step `dt`.
    #[must_use]
    pub fn step_pose(
        &mut self,
        drone_pos: Vec3,
        drone_rot: Quat,
        phase: FlightPhase,
        dt: f32,
    ) -> (Vec3, Quat) {
        self.pitch_rad = self.pitch_rad.clamp(self.min_pitch_rad, self.max_pitch_rad);
        let position = drone_pos + drone_rot * self.mount_offset;

        let fwd = drone_rot * Vec3::NEG_Z;
        let horiz_sq = fwd.x * fwd.x + fwd.z * fwd.z;
        if horiz_sq > 0.01 {
            self.last_heading_rad = det_atan2(fwd.x, -fwd.z);
        }

        let stabilized_yaw = -(self.last_heading_rad + self.yaw_offset_rad);
        let q_horizon = det_quat_from_yaw_pitch_roll(stabilized_yaw, self.pitch_rad, 0.0);

        let body_mounted = (drone_rot
            * det_quat_from_axis_angle(Vec3::Y, -self.yaw_offset_rad)
            * det_quat_from_axis_angle(Vec3::X, self.pitch_rad))
        .normalize();

        let desired = if matches!(
            phase,
            FlightPhase::Tumbling | FlightPhase::FlipPitching | FlightPhase::FlipBurning
        ) {
            det_nlerp(q_horizon, body_mounted, self.tumble_coupling.clamp(0.0, 1.0))
        } else if self.stabilize_roll && self.stabilize_pitch {
            q_horizon
        } else if self.stabilize_roll {
            let body_pitch = regia_core::math::det_asin(fwd.y.clamp(-1.0, 1.0));
            det_quat_from_yaw_pitch_roll(
                stabilized_yaw,
                (body_pitch + self.pitch_rad).clamp(-FRAC_PI_2 + 0.05, FRAC_PI_2 - 0.05),
                0.0,
            )
        } else {
            body_mounted
        };

        if !self.initialized || dt <= 0.0 || self.follow_speed <= 0.0 {
            self.current_rotation = desired;
            self.initialized = true;
        } else {
            let alpha = (1.0 - det_exp(-self.follow_speed * dt)).clamp(0.0, 1.0);
            self.current_rotation = det_nlerp(self.current_rotation, desired, alpha);
        }
        (position, self.current_rotation)
    }
}

/// Third-person trailing chase camera parameters and runtime smoothing state.
#[derive(Debug, Clone, Copy, PartialEq, Reflect, Serialize, Deserialize)]
pub struct DroneChaseSettings {
    /// Trailing distance behind the drone, meters.
    pub distance: f32,
    /// Height above the drone, meters.
    pub height: f32,
    /// Target look-at vertical offset in world meters.
    pub look_offset_y: f32,
    /// Exponential position follow rate, `1/s`.
    pub position_lag: f32,
    /// Exponential rotation follow rate, `1/s`.
    pub rotation_lag: f32,
    /// Horizontal orbit offset around the chase anchor, radians.
    pub yaw_offset_rad: f32,
    /// Vertical orbit pitch offset, radians.
    pub pitch_offset_rad: f32,
    /// Last stable horizontal chase direction (unit XZ vector pointing forward).
    pub last_forward: Vec3,
    /// Smoothed chase camera world position.
    pub current_position: Vec3,
    /// Smoothed chase camera world rotation.
    pub current_rotation: Quat,
    /// Whether smoothed pose has been initialized.
    pub initialized: bool,
}

impl Default for DroneChaseSettings {
    fn default() -> Self {
        Self {
            distance: 3.2,
            height: 0.9,
            look_offset_y: 0.05,
            position_lag: 12.0,
            rotation_lag: 14.0,
            yaw_offset_rad: 0.0,
            pitch_offset_rad: 0.0,
            last_forward: Vec3::NEG_Z,
            current_position: Vec3::ZERO,
            current_rotation: Quat::IDENTITY,
            initialized: false,
        }
    }
}

impl DroneChaseSettings {
    /// Computes the chase camera's world `(position, rotation)` looking at `drone_pos`.
    #[must_use]
    pub fn step_pose(&mut self, drone_pos: Vec3, drone_rot: Quat, drone_vel: Vec3, dt: f32) -> (Vec3, Quat) {
        let vel_horiz = Vec3::new(drone_vel.x, 0.0, drone_vel.z);
        let fwd_body = drone_rot * Vec3::NEG_Z;
        let fwd_horiz = Vec3::new(fwd_body.x, 0.0, fwd_body.z);
        if vel_horiz.length_squared() > 25.0 {
            self.last_forward = vel_horiz.normalize();
        } else if fwd_horiz.length_squared() > 0.01 {
            self.last_forward = fwd_horiz.normalize();
        }

        let heading = det_atan2(self.last_forward.x, -self.last_forward.z) + self.yaw_offset_rad;
        let orbit_rot = det_quat_from_yaw_pitch_roll(-heading, self.pitch_offset_rad, 0.0);
        let back_dir = orbit_rot * Vec3::Z;
        let desired_pos = drone_pos + back_dir * self.distance.max(0.5) + Vec3::Y * self.height;
        let aim_point = drone_pos + Vec3::Y * self.look_offset_y;
        let desired_rot = look_at_rotation(desired_pos, aim_point);

        if !self.initialized || dt <= 0.0 {
            self.current_position = desired_pos;
            self.current_rotation = desired_rot;
            self.initialized = true;
        } else {
            let pos_alpha = if self.position_lag > 0.0 {
                (1.0 - det_exp(-self.position_lag * dt)).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let rot_alpha = if self.rotation_lag > 0.0 {
                (1.0 - det_exp(-self.rotation_lag * dt)).clamp(0.0, 1.0)
            } else {
                1.0
            };
            self.current_position = self.current_position.lerp(desired_pos, pos_alpha);
            self.current_rotation = det_nlerp(self.current_rotation, desired_rot, rot_alpha);
        }
        (self.current_position, self.current_rotation)
    }
}

/// Deterministic look-at rotation facing from `eye` to `target` with world `+Y` up (`-Z` forward).
#[must_use]
fn look_at_rotation(eye: Vec3, target: Vec3) -> Quat {
    let forward = (target - eye).normalize_or(Vec3::NEG_Z);
    let yaw = -det_atan2(forward.x, -forward.z);
    let pitch = regia_core::math::det_asin(forward.y.clamp(-1.0, 1.0));
    det_quat_from_yaw_pitch_roll(yaw, pitch, 0.0)
}

/// Camera controller component attached to a camera entity that follows a drone entity in either
/// stabilized first-person gimbal mode or third-person chase mode.
#[derive(Component, Reflect, Debug, Clone, Copy, PartialEq)]
#[reflect(Component)]
pub struct DroneCameraController {
    /// Target drone entity (`MultirotorController` + `Transform`).
    pub target: Entity,
    /// Active camera perspective.
    pub view_mode: DroneViewMode,
    /// Stabilized first-person gimbal settings and state.
    pub gimbal: DroneGimbal,
    /// Trailing third-person chase settings and state.
    pub chase: DroneChaseSettings,
}

impl DroneCameraController {
    /// Creates a new camera controller targeting `drone` in `view_mode`.
    #[must_use]
    pub fn new(target: Entity, view_mode: DroneViewMode) -> Self {
        Self {
            target,
            view_mode,
            gimbal: DroneGimbal::default(),
            chase: DroneChaseSettings::default(),
        }
    }

    /// Switches to `mode` and resets the target view's smoothing so the view cut is clean.
    pub fn set_view_mode(&mut self, mode: DroneViewMode) {
        if self.view_mode != mode {
            self.view_mode = mode;
            match mode {
                DroneViewMode::FirstPersonGimbal => self.gimbal.initialized = false,
                DroneViewMode::ThirdPersonChase => self.chase.initialized = false,
            }
        }
    }

    /// Toggles between first-person gimbal and third-person chase views, returning the new mode.
    pub fn toggle(&mut self) -> DroneViewMode {
        let next = self.view_mode.toggled();
        self.set_view_mode(next);
        next
    }
}

/// Marks the visual 3D model root of a drone so [`sync_drone_visual_visibility`] hides it in
/// first-person gimbal view and shows it in third-person chase view.
#[derive(Component, Reflect, Debug, Clone, Copy, PartialEq, Eq)]
#[reflect(Component)]
pub struct DroneVisualModel {
    /// The drone entity whose active camera controls this visual model's visibility.
    pub drone: Entity,
}

/// Marks a visual rotor mesh child so [`spin_drone_rotors`] spins it at its real simulated RPM.
#[derive(Component, Reflect, Debug, Clone, Copy, PartialEq)]
#[reflect(Component)]
pub struct DroneRotorVisual {
    /// Owning drone entity (`MultirotorTelemetry`).
    pub drone: Entity,
    /// Rotor index into [`MultirotorTelemetry::rotors`].
    pub rotor_index: usize,
    /// Integrated visual rotation angle about local `+Y`, radians.
    pub angle_rad: f32,
}

/// Fixed-step system mapping [`Actions`] through [`DroneBindings`] onto [`MultirotorCommand`] and
/// linked [`DroneCameraController`]s.
#[tracing::instrument(skip_all, target = "regia_framework")]
pub fn map_drone_input(
    actions: Option<Res<Actions>>,
    fixed: Option<Res<FixedTime>>,
    mut bound: Query<(Entity, &mut DroneBindings, &mut MultirotorCommand)>,
    mut cameras: Query<&mut DroneCameraController>,
) {
    let Some(actions) = actions else {
        return;
    };
    let _span = debug_span!("map_drone_input").entered();
    let dt = fixed.map_or(1.0 / 60.0, |f| f.step().as_secs_f32());

    for (drone_entity, mut bindings, mut cmd) in &mut bound {
        if !bindings.enabled {
            continue;
        }
        let player = actions.player(bindings.player);
        let read_vec = |name: &str| player.states.get(name).map_or(Vec3::ZERO, |s| s.value);
        let is_pressed = |name: &str| player.states.get(name).is_some_and(|s| s.actuated());

        let cyclic = read_vec(&bindings.cyclic);
        let throttle_yaw = read_vec(&bindings.throttle_yaw);
        let look = read_vec(&bindings.look);
        let boost = read_vec(&bindings.boost).x.clamp(0.0, 1.0);

        let flip_down = is_pressed(&bindings.flip_and_burn);
        let flip_edge = flip_down && !bindings.prev_flip;
        bindings.prev_flip = flip_down;

        let cam_down = is_pressed(&bindings.camera_toggle);
        let cam_edge = cam_down && !bindings.prev_camera_toggle;
        bindings.prev_camera_toggle = cam_down;

        let mode_down = is_pressed(&bindings.mode_toggle);
        let mode_edge = mode_down && !bindings.prev_mode_toggle;
        bindings.prev_mode_toggle = mode_down;

        if mode_edge {
            cmd.mode = match cmd.mode {
                FlightMode::Stabilized => FlightMode::Acro,
                FlightMode::Acro => FlightMode::Stabilized,
            };
            cmd.altitude_hold = cmd.mode == FlightMode::Stabilized;
        }

        if cam_edge {
            for mut cam in &mut cameras {
                if cam.target == drone_entity {
                    cam.toggle();
                }
            }
        }

        if look.y.abs() > 1.0e-5 {
            for mut cam in &mut cameras {
                if cam.target == drone_entity {
                    let delta = -look.y * bindings.mouse_gimbal_pitch_sensitivity;
                    cam.gimbal.pitch_rad = (cam.gimbal.pitch_rad + delta)
                        .clamp(cam.gimbal.min_pitch_rad, cam.gimbal.max_pitch_rad);
                }
            }
        }

        let pitch_sign = if bindings.forward_pitches_nose_down {
            -1.0
        } else {
            1.0
        };
        let yaw_from_mouse = (look.x * bindings.mouse_yaw_sensitivity).clamp(-1.0, 1.0);
        let yaw = (throttle_yaw.x + yaw_from_mouse).clamp(-1.0, 1.0);
        let pitch = (cyclic.y * pitch_sign).clamp(-1.0, 1.0);
        let roll = cyclic.x.clamp(-1.0, 1.0);

        cmd.pitch = pitch;
        cmd.roll = roll;
        cmd.yaw = yaw;
        cmd.boost = boost;

        if cmd.mode == FlightMode::Stabilized {
            cmd.climb = throttle_yaw.y.clamp(-1.0, 1.0);
            if cmd.climb.abs() > 1.0e-3 {
                cmd.target_altitude = None;
            }
        } else {
            // In Acro mode map stick (-1..=1) or increment smoothly onto collective 0..=1.
            let target_col = (0.5 * (throttle_yaw.y + 1.0)).clamp(0.0, 1.0);
            let blend = (1.0 - det_exp(-15.0 * dt)).clamp(0.0, 1.0);
            cmd.collective += (target_col - cmd.collective) * blend;
            cmd.altitude_hold = false;
        }

        if flip_edge {
            cmd.trigger_flip_and_burn = true;
        }
    }
}

/// Updates every [`DroneCameraController`]'s [`Transform`] from its target drone's live pose and
/// flight telemetry.
#[tracing::instrument(skip_all, target = "regia_framework")]
pub fn update_drone_cameras(
    time: Option<Res<Time>>,
    drones: Query<(&Transform, Option<&MultirotorTelemetry>), Without<DroneCameraController>>,
    mut cameras: Query<(&mut DroneCameraController, &mut Transform)>,
) {
    let _span = debug_span!("update_drone_cameras").entered();
    let dt = time.map_or(1.0 / 60.0, |t| t.delta_secs());

    for (mut cam, mut cam_transform) in &mut cameras {
        let Ok((drone_tf, telemetry)) = drones.get(cam.target) else {
            continue;
        };
        let phase = telemetry.map_or(FlightPhase::Normal, |t| t.phase);
        let vel = telemetry.map_or(Vec3::ZERO, |t| t.linear_velocity);
        let view_mode = cam.view_mode;
        let (pos, rot) = match view_mode {
            DroneViewMode::FirstPersonGimbal => {
                cam.gimbal
                    .step_pose(drone_tf.translation, drone_tf.rotation, phase, dt)
            }
            DroneViewMode::ThirdPersonChase => {
                cam.chase
                    .step_pose(drone_tf.translation, drone_tf.rotation, vel, dt)
            }
        };
        if pos.is_finite() && rot.is_finite() {
            cam_transform.translation = pos;
            cam_transform.rotation = rot;
        }
    }
}

/// Synchronizes each [`DroneVisualModel`]'s [`Visibility`] with its drone's active camera view:
/// hidden in [`DroneViewMode::FirstPersonGimbal`], visible in [`DroneViewMode::ThirdPersonChase`].
#[tracing::instrument(skip_all, target = "regia_framework")]
pub fn sync_drone_visual_visibility(
    cameras: Query<&DroneCameraController>,
    mut models: Query<(&DroneVisualModel, &mut Visibility)>,
) {
    let _span = debug_span!("sync_drone_visual_visibility").entered();
    for (visual, mut visibility) in &mut models {
        let show_model = cameras
            .iter()
            .filter(|c| c.target == visual.drone)
            .any(|c| c.view_mode == DroneViewMode::ThirdPersonChase);
        let desired = if show_model {
            Visibility::Visible
        } else {
            Visibility::Hidden
        };
        if *visibility != desired {
            *visibility = desired;
        }
    }
}

/// Rotates every [`DroneRotorVisual`] child mesh using the live RPM from [`MultirotorTelemetry`].
#[tracing::instrument(skip_all, target = "regia_framework")]
pub fn spin_drone_rotors(
    time: Option<Res<Time>>,
    drones: Query<&MultirotorTelemetry>,
    mut visuals: Query<(&mut DroneRotorVisual, &mut Transform)>,
) {
    let _span = debug_span!("spin_drone_rotors").entered();
    let dt = time.map_or(1.0 / 60.0, |t| t.delta_secs());
    for (mut visual, mut transform) in &mut visuals {
        let Ok(telemetry) = drones.get(visual.drone) else {
            continue;
        };
        let Some(rotor) = telemetry.rotors.get(visual.rotor_index) else {
            continue;
        };
        let omega = rotor.spin.sign() * (rotor.rpm / 60.0) * TAU;
        visual.angle_rad = (visual.angle_rad + omega * dt).rem_euclid(TAU);
        transform.rotation = det_quat_from_axis_angle(Vec3::Y, visual.angle_rad);
    }
}

/// Plugin installing multirotor flight physics, drone input mapping, gimbal/chase camera updates,
/// visual model visibility synchronization and rotor animation. Add after `PhysicsPlugin`.
pub struct DronePlugin;

impl Plugin for DronePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<AeroEnvironment>()
            .register_type::<MultirotorCommand>()
            .register_type::<MultirotorTelemetry>()
            .register_type::<DroneBindings>()
            .register_type::<DroneViewMode>()
            .register_type::<DroneCameraController>()
            .register_type::<DroneVisualModel>()
            .register_type::<DroneRotorVisual>()
            .add_systems(
                FixedUpdate,
                (map_drone_input, drive_multirotors)
                    .chain()
                    .after(regia_input::InputSet::Evaluation)
                    .after(sync_velocity_and_forces)
                    .before(step_physics)
                    .in_set(PhysicsStep),
            )
            .add_systems(
                PostUpdate,
                (
                    update_drone_cameras,
                    sync_drone_visual_visibility,
                    spin_drone_rotors,
                )
                    .chain()
                    .before(propagate_transforms),
            );
        must_track_spawn_order::<MultirotorController>(app.world_mut());
    }
}

fn must_track_spawn_order<C: Component>(world: &mut World) {
    if let Err(error) = regia_ecs::spawn_order::try_track_spawn_order::<C>(world) {
        panic!(
            "spawn-order tracking of `{}` failed ({error:?}): add DronePlugin before spawning `{}`",
            std::any::type_name::<C>(),
            std::any::type_name::<C>()
        );
    }
}
