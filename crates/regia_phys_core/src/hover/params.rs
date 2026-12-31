// SPDX-License-Identifier: MPL-2.0
//! Hover class data and the independently tunable axis-spring family.

use super::policy::{HoverClassRange, HoverPolicy};
use crate::float::{det_clamp, det_min};
use crate::hash::Mix;
use crate::motion::TerrainWallParams;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::{Mode, StateHash};

/// Per-body movement settings. Neutral defaults describe a one-metre, slow generic controller.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HoverClass {
    /// Rest clearance above a floor, metres; must be positive for this law.
    pub altitude: f32,
    /// Forward speed limit, metres per second.
    pub veloc_forward: f32,
    /// Reverse speed magnitude limit, metres per second.
    pub veloc_reverse: f32,
    /// Sideways speed magnitude limit, metres per second.
    pub veloc_strafe: f32,
    /// Body-axis thrust acceleration, metres per second squared.
    pub accel_thrust: f32,
    /// Opposing-input braking acceleration, metres per second squared.
    pub accel_brake: f32,
    /// Reserved full-speed drag metadata; not used by the axis law.
    pub accel_drag_full: f32,
    /// Reserved stopped-drag metadata; not used by the axis law.
    pub accel_drag_stop: f32,
    /// Jump acceleration scale; zero disables the jet.
    pub accel_jump: f32,
    /// Yaw rate at full forward speed, radians per second.
    pub omega_turn: f32,
    /// Yaw rate at rest, radians per second.
    pub omega_spin: f32,
    /// Yaw-rate tracking coefficient while steering, per second.
    pub alpha_steer: f32,
    /// Yaw-rate tracking coefficient with centered steering, per second.
    pub alpha_damp: f32,
    /// Reserved attitude tracking metadata, per second.
    pub alpha_track: f32,
    /// Forward-input lean as an axis component.
    pub pitch_thrust: f32,
    /// Sideways-input lean as an axis component.
    pub roll_strafe: f32,
    /// Moving-turn lean as an axis component.
    pub roll_steer: f32,
    /// Reserved vertical-aim response metadata.
    pub pitch_pitch: f32,
}
impl Default for HoverClass {
    fn default() -> Self {
        Self {
            altitude: 1.0,
            veloc_forward: 8.0,
            veloc_reverse: 4.0,
            veloc_strafe: 4.0,
            accel_thrust: 4.0,
            accel_brake: 8.0,
            accel_drag_full: 0.0,
            accel_drag_stop: 0.0,
            accel_jump: 0.0,
            omega_turn: 1.0,
            omega_spin: 1.0,
            alpha_steer: 4.0,
            alpha_damp: 4.0,
            alpha_track: 0.0,
            pitch_thrust: 0.0,
            roll_strafe: 0.0,
            roll_steer: 0.0,
            pitch_pitch: 0.0,
        }
    }
}
impl HoverClass {
    /// The stable 18-float motion-settings order used by the raw snapshot block.
    pub fn to_array(self) -> [f32; 18] {
        [
            self.altitude,
            self.veloc_forward,
            self.veloc_reverse,
            self.veloc_strafe,
            self.accel_thrust,
            self.accel_brake,
            self.accel_drag_full,
            self.accel_drag_stop,
            self.accel_jump,
            self.omega_turn,
            self.omega_spin,
            self.alpha_steer,
            self.alpha_damp,
            self.alpha_track,
            self.pitch_thrust,
            self.roll_strafe,
            self.roll_steer,
            self.pitch_pitch,
        ]
    }
    /// Decode the stable motion-settings order without canonicalizing any bits.
    pub fn from_array(a: [f32; 18]) -> Self {
        Self {
            altitude: a[0],
            veloc_forward: a[1],
            veloc_reverse: a[2],
            veloc_strafe: a[3],
            accel_thrust: a[4],
            accel_brake: a[5],
            accel_drag_full: a[6],
            accel_drag_stop: a[7],
            accel_jump: a[8],
            omega_turn: a[9],
            omega_spin: a[10],
            alpha_steer: a[11],
            alpha_damp: a[12],
            alpha_track: a[13],
            pitch_thrust: a[14],
            roll_strafe: a[15],
            roll_steer: a[16],
            pitch_pitch: a[17],
        }
    }
    /// Yaw limit at speed: `f = min(speed / forward_limit, 1)`, then
    /// `spin + (turn - spin) * f`, rounding after each operation. A nonpositive limit uses `f=0`.
    pub fn omega_at(&self, speed: f32) -> f32 {
        let frac = if self.veloc_forward > 0.0 {
            det_min(speed / self.veloc_forward, 1.0)
        } else {
            0.0
        };
        self.omega_spin + (self.omega_turn - self.omega_spin) * frac
    }
    /// Yaw limit by input: `spin + (turn - spin) * clamp(drive, 0, 1)` in that order.
    pub fn omega_blend(&self, drive: f32) -> f32 {
        self.omega_spin + (self.omega_turn - self.omega_spin) * det_clamp(drive, 0.0, 1.0)
    }
    pub(super) fn valid(self, range: HoverClassRange) -> bool {
        let signs = range == HoverClassRange::AnyFinite
            || [
                self.veloc_forward,
                self.veloc_reverse,
                self.veloc_strafe,
                self.accel_thrust,
                self.accel_brake,
                self.accel_jump,
            ]
            .iter()
            .all(|v| *v >= 0.0);
        self.to_array().iter().all(|v| v.is_finite()) && self.altitude > 0.0 && signs
    }
}
impl StateHash for HoverClass {
    fn hash_into(&self, m: &mut Mix) {
        self.to_array().hash_into(m);
    }
}
impl DetState for HoverClass {
    const STATE_TAG: [u8; 8] = *b"hvclass\0";
    const STATE_VERSION: u32 = 1;
    fn save(&self, w: &mut DetWriter) {
        for v in self.to_array() {
            w.f32(v);
        }
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let mut a = [0.0; 18];
        for v in &mut a {
            *v = r.f32()?;
        }
        Ok(Self::from_array(a))
    }
}

/// Axis-spring law settings; every fitted coefficient and comparison threshold is data.
///
/// The step evaluates, in order: heading; floor and moving-ground sample; reach and control;
/// gentle slope acceleration; body-axis projection; turbo and wanted speeds; coast friction;
/// launch envelope; per-axis acceleration; shared thrust; diagonal cap; steep slope acceleration;
/// jump latch and burn; moving-floor throw; jet projection; ground lift; vertical drag; yaw;
/// semi-implicit position and bounds; terrain-wall slide; contact; attitude springs and basis;
/// final finite-velocity recovery and speed cap. Each `f32` operation rounds before the next.
///
/// Neutral defaults use unit multipliers, no lookahead or measured leans, gravity 10, 4 rad/s
/// critically damped springs, 60 Hz and the neutral terrain wall family. A game supplies its own
/// numbers. Switches are floats: values at least 0.5 enable their documented branch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HoverParams {
    /// Floating-point environment and execution mode.
    pub mode: Mode,
    /// Opt-in edge rules; the default keeps the behavior described above.
    pub policy: HoverPolicy,
    /// Terrain wall family used after position integration.
    pub wall: TerrainWallParams,
    /// Optional effective movement settings; the saved state keeps its original class block.
    pub class_override: Option<HoverClass>,
    /// Fixed tick frequency; the step computes `1.0 / tick_hz` once.
    pub tick_hz: f32,
    /// Forward speed multiplier while turbo is active.
    pub turbo_top_speed: f32,
    /// Multiplier applied to the class opposing-input brake.
    pub brake_factor: f32,
    /// Horizontal share of thrust-balanced quadratic drag.
    pub drag_fraction: f32,
    /// Multiplier on horizontal and vertical quadratic drag.
    pub quadratic_drag: f32,
    /// At least 0.5 selects air-coefficient drag for forward and vertical motion.
    pub universal_drag: f32,
    /// Coefficient of the universal quadratic drag.
    pub air_drag: f32,
    /// Coasting friction fades to zero at this fraction of the forward limit.
    pub coast_stop_edge_mult: f32,
    /// Forward low-speed friction, metres per second squared.
    pub coast_stop: f32,
    /// Reverse and sideways low-speed friction, metres per second squared.
    pub coast_stop_side: f32,
    /// Multiplier on sideways thrust.
    pub strafe_thrust: f32,
    /// Distance scale of the exponential jet fade.
    pub jump_jet_fade: f32,
    /// At least 0.5 multiplies the fade distance by rest clearance.
    pub jump_jet_fade_per_altitude: f32,
    /// Multiplier on the class jump acceleration.
    pub jump_jet_gain: f32,
    /// Downward acceleration, metres per second squared.
    pub gravity: f32,
    /// Rest-clearance multiplier defining the spring reach.
    pub hover_range_factor: f32,
    /// Horizontal control share beyond spring reach.
    pub air_control: f32,
    /// At least 0.5 fades ground thrust to air control across the spring reach.
    pub thrust_fade: f32,
    /// At least 0.5 multiplies thrust by the floor normal Y.
    pub slope_thrust: f32,
    /// Normal Y below which ground is sliding rather than rideable.
    pub slide_normal_y: f32,
    /// Gentle-ground downhill acceleration share while climbing.
    pub slope_climb_gravity: f32,
    /// Gentle-ground downhill acceleration share while descending.
    pub slope_descent_gravity: f32,
    /// Downhill acceleration share on sliding ground.
    pub slope_gravity: f32,
    /// Class brake multiplier for shedding excess speed and sideslip.
    pub shed_factor: f32,
    /// At least 0.5 scales a manual drive by input magnitude.
    pub input_scaled_thrust: f32,
    /// Initial share of forward thrust for a manual launch.
    pub normal_launch_start: f32,
    /// Forward-limit fraction at which manual launch thrust is full.
    pub normal_launch_full_speed: f32,
    /// At least 0.5 shares one acceleration budget across simultaneous manual axes.
    pub shared_thrust: f32,
    /// At least 0.5 caps combined horizontal speed at the larger axis limit.
    pub diagonal_speed_cap: f32,
    /// Minimum jet duration, rounded and clamped to a u8 tick count.
    pub jump_min_burn_ticks: f32,
    /// Upward speed added at an armed jump press.
    pub jump_impulse: f32,
    /// Floor rise speed above which support throws the body.
    pub throw_rise: f32,
    /// Horizontal lift share along a moving floor gradient.
    pub wave_push: f32,
    /// Ground-spring angular frequency, radians per second.
    pub hover_omega: f32,
    /// Ground-spring damping ratio for manual control.
    pub hover_zeta: f32,
    /// Ground-spring damping ratio for automatic control.
    pub ai_hover_zeta: f32,
    /// At least 0.5 damps clearance rate instead of vertical speed.
    pub hover_damp_clearance_rate: f32,
    /// Seconds of horizontal velocity used for the forward floor probe.
    pub ground_lookahead: f32,
    /// At least 0.5 prevents the spring from pulling downward.
    pub hover_lift_no_pull: f32,
    /// At least 0.5 blends the yaw-rate limit by drive input instead of speed.
    pub turn_blend_input: f32,
    /// Keyboard steering ramp multiplier.
    pub keyboard_yaw_ramp_factor: f32,
    /// Centered-keyboard steering damping multiplier.
    pub keyboard_yaw_damp_factor: f32,
    /// Manual yaw tracking share at zero drive.
    pub yaw_ramp_rest_factor: f32,
    /// Manual yaw tracking share at full drive.
    pub yaw_ramp_drive_factor: f32,
    /// At least 0.5 uses the floor tilt gradient instead of its contact gradient.
    pub footprint_tilt: f32,
    /// Passive attitude slope magnitude limit.
    pub max_tilt: f32,
    /// Forward lean multiplier while turbo is active.
    pub turbo_pitch_factor: f32,
    /// Vertical-aim slope at full airborne input.
    pub air_pitch_limit: f32,
    /// At least 0.5 banks by sideways speed instead of sideways input.
    pub roll_by_velocity: f32,
    /// Attitude-spring angular frequency, radians per second.
    pub tilt_omega: f32,
    /// Attitude-spring damping ratio.
    pub tilt_zeta: f32,
    /// Final three-dimensional speed magnitude limit.
    pub craft_max_speed: f32,
    /// Input magnitude below which a drive axis counts as centered.
    pub axis_epsilon: f32,
    /// Attitude error below which a slow spring settles exactly.
    pub tilt_position_epsilon: f32,
    /// Attitude rate below which a close spring settles exactly.
    pub tilt_rate_epsilon: f32,
    /// Magnitude clamp before converting an axis component to a slope.
    pub lean_component_limit: f32,
    /// Minimum divisor for sideways-speed banking.
    pub min_strafe_limit: f32,
    /// Minimum normal Y used to bound the forward probe grade.
    pub lookahead_min_normal_y: f32,
    /// Minimum forward-probe travel distance.
    pub lookahead_min_reach: f32,
    /// Additional grade allowed at forward probe samples.
    pub lookahead_slope_slack: f32,
    /// Half-width of each central-difference forward grade probe, metres.
    pub lookahead_probe: f32,
    /// Number of uniformly spaced forward grade samples, rounded to 1..=64.
    pub lookahead_samples: f32,
}
impl Default for HoverParams {
    fn default() -> Self {
        Self {
            mode: Mode::Strict,
            policy: HoverPolicy::default(),
            wall: TerrainWallParams::default(),
            class_override: None,
            tick_hz: 60.0,
            turbo_top_speed: 1.0,
            brake_factor: 1.0,
            drag_fraction: 1.0,
            quadratic_drag: 1.0,
            universal_drag: 0.0,
            air_drag: 0.0,
            coast_stop_edge_mult: 1.0,
            coast_stop: 2.0,
            coast_stop_side: 2.0,
            strafe_thrust: 1.0,
            jump_jet_fade: 1.0,
            jump_jet_fade_per_altitude: 0.0,
            jump_jet_gain: 1.0,
            gravity: 10.0,
            hover_range_factor: 2.0,
            air_control: 0.25,
            thrust_fade: 1.0,
            slope_thrust: 0.0,
            slide_normal_y: 0.5,
            slope_climb_gravity: 0.0,
            slope_descent_gravity: 0.0,
            slope_gravity: 1.0,
            shed_factor: 1.0,
            input_scaled_thrust: 1.0,
            normal_launch_start: 1.0,
            normal_launch_full_speed: 1.0,
            shared_thrust: 1.0,
            diagonal_speed_cap: 1.0,
            jump_min_burn_ticks: 1.0,
            jump_impulse: 0.0,
            throw_rise: 1.0,
            wave_push: 0.0,
            hover_omega: 4.0,
            hover_zeta: 1.0,
            ai_hover_zeta: 1.0,
            hover_damp_clearance_rate: 1.0,
            ground_lookahead: 0.0,
            hover_lift_no_pull: 0.0,
            turn_blend_input: 0.0,
            keyboard_yaw_ramp_factor: 1.0,
            keyboard_yaw_damp_factor: 1.0,
            yaw_ramp_rest_factor: 1.0,
            yaw_ramp_drive_factor: 1.0,
            footprint_tilt: 1.0,
            max_tilt: 1.0,
            turbo_pitch_factor: 1.0,
            air_pitch_limit: 1.0,
            roll_by_velocity: 0.0,
            tilt_omega: 4.0,
            tilt_zeta: 1.0,
            craft_max_speed: 100.0,
            axis_epsilon: 0.0001,
            tilt_position_epsilon: 0.0001,
            tilt_rate_epsilon: 0.0001,
            lean_component_limit: 0.875,
            min_strafe_limit: 0.125,
            lookahead_min_normal_y: 0.125,
            lookahead_min_reach: 0.0001,
            lookahead_slope_slack: 0.0001,
            lookahead_probe: 0.125,
            lookahead_samples: 4.0,
        }
    }
}
impl HoverParams {
    /// Fixed step duration, computed as one `f32` division.
    pub fn dt(&self) -> f32 {
        1.0 / self.tick_hz
    }
    pub(super) fn params(&self, base: HoverClass) -> HoverClass {
        let base = self.class_override.unwrap_or(base);
        HoverClass {
            accel_brake: base.accel_brake * self.brake_factor,
            ..base
        }
    }
    /// Whether settings have finite coefficients and bounded work with usable divisors.
    pub fn is_valid(&self) -> bool {
        let finite = [
            self.tick_hz,
            self.turbo_top_speed,
            self.brake_factor,
            self.drag_fraction,
            self.quadratic_drag,
            self.universal_drag,
            self.air_drag,
            self.coast_stop_edge_mult,
            self.coast_stop,
            self.coast_stop_side,
            self.strafe_thrust,
            self.jump_jet_fade,
            self.jump_jet_fade_per_altitude,
            self.jump_jet_gain,
            self.gravity,
            self.hover_range_factor,
            self.air_control,
            self.thrust_fade,
            self.slope_thrust,
            self.slide_normal_y,
            self.slope_climb_gravity,
            self.slope_descent_gravity,
            self.slope_gravity,
            self.shed_factor,
            self.input_scaled_thrust,
            self.normal_launch_start,
            self.normal_launch_full_speed,
            self.shared_thrust,
            self.diagonal_speed_cap,
            self.jump_min_burn_ticks,
            self.jump_impulse,
            self.throw_rise,
            self.wave_push,
            self.hover_omega,
            self.hover_zeta,
            self.ai_hover_zeta,
            self.hover_damp_clearance_rate,
            self.ground_lookahead,
            self.hover_lift_no_pull,
            self.turn_blend_input,
            self.keyboard_yaw_ramp_factor,
            self.keyboard_yaw_damp_factor,
            self.yaw_ramp_rest_factor,
            self.yaw_ramp_drive_factor,
            self.footprint_tilt,
            self.max_tilt,
            self.turbo_pitch_factor,
            self.air_pitch_limit,
            self.roll_by_velocity,
            self.tilt_omega,
            self.tilt_zeta,
            self.craft_max_speed,
            self.axis_epsilon,
            self.tilt_position_epsilon,
            self.tilt_rate_epsilon,
            self.lean_component_limit,
            self.min_strafe_limit,
            self.lookahead_min_normal_y,
            self.lookahead_min_reach,
            self.lookahead_slope_slack,
            self.lookahead_probe,
            self.lookahead_samples,
        ]
        .iter()
        .all(|x| x.is_finite());
        let wall = &self.wall;
        finite
            && self
                .class_override
                .is_none_or(|class| class.valid(self.policy.class_range))
            && self.tick_hz > 0.0
            && self.dt().is_finite()
            && self.craft_max_speed > 0.0
            && self.axis_epsilon >= 0.0
            && self.max_tilt >= 0.0
            && self.lookahead_min_reach >= 0.0
            && wall.min_travel >= 0.0
            && self.lean_component_limit > 0.0
            && self.lean_component_limit < 1.0
            && self.min_strafe_limit > 0.0
            && self.lookahead_probe > 0.0
            && self.lookahead_min_normal_y > 0.0
            && self.lookahead_min_normal_y <= 1.0
            && [
                wall.wall_normal_y,
                wall.slide_rise,
                wall.slide_turn,
                wall.along_face_loss,
                wall.limit_slack,
                wall.limit_rel,
                wall.min_travel,
            ]
            .iter()
            .all(|v| v.is_finite())
            && (0.0..=1.0).contains(&wall.wall_normal_y)
            && wall.bisect.iter().all(|v| *v <= 32)
    }
}
impl StateHash for HoverParams {
    fn hash_into(&self, m: &mut Mix) {
        self.policy.encode(self.mode).hash_into(m);
        self.wall.hash_into(m);
        self.class_override.hash_into(m);
        self.tick_hz.hash_into(m);
        self.turbo_top_speed.hash_into(m);
        self.brake_factor.hash_into(m);
        self.drag_fraction.hash_into(m);
        self.quadratic_drag.hash_into(m);
        self.universal_drag.hash_into(m);
        self.air_drag.hash_into(m);
        self.coast_stop_edge_mult.hash_into(m);
        self.coast_stop.hash_into(m);
        self.coast_stop_side.hash_into(m);
        self.strafe_thrust.hash_into(m);
        self.jump_jet_fade.hash_into(m);
        self.jump_jet_fade_per_altitude.hash_into(m);
        self.jump_jet_gain.hash_into(m);
        self.gravity.hash_into(m);
        self.hover_range_factor.hash_into(m);
        self.air_control.hash_into(m);
        self.thrust_fade.hash_into(m);
        self.slope_thrust.hash_into(m);
        self.slide_normal_y.hash_into(m);
        self.slope_climb_gravity.hash_into(m);
        self.slope_descent_gravity.hash_into(m);
        self.slope_gravity.hash_into(m);
        self.shed_factor.hash_into(m);
        self.input_scaled_thrust.hash_into(m);
        self.normal_launch_start.hash_into(m);
        self.normal_launch_full_speed.hash_into(m);
        self.shared_thrust.hash_into(m);
        self.diagonal_speed_cap.hash_into(m);
        self.jump_min_burn_ticks.hash_into(m);
        self.jump_impulse.hash_into(m);
        self.throw_rise.hash_into(m);
        self.wave_push.hash_into(m);
        self.hover_omega.hash_into(m);
        self.hover_zeta.hash_into(m);
        self.ai_hover_zeta.hash_into(m);
        self.hover_damp_clearance_rate.hash_into(m);
        self.ground_lookahead.hash_into(m);
        self.hover_lift_no_pull.hash_into(m);
        self.turn_blend_input.hash_into(m);
        self.keyboard_yaw_ramp_factor.hash_into(m);
        self.keyboard_yaw_damp_factor.hash_into(m);
        self.yaw_ramp_rest_factor.hash_into(m);
        self.yaw_ramp_drive_factor.hash_into(m);
        self.footprint_tilt.hash_into(m);
        self.max_tilt.hash_into(m);
        self.turbo_pitch_factor.hash_into(m);
        self.air_pitch_limit.hash_into(m);
        self.roll_by_velocity.hash_into(m);
        self.tilt_omega.hash_into(m);
        self.tilt_zeta.hash_into(m);
        self.craft_max_speed.hash_into(m);
        self.axis_epsilon.hash_into(m);
        self.tilt_position_epsilon.hash_into(m);
        self.tilt_rate_epsilon.hash_into(m);
        self.lean_component_limit.hash_into(m);
        self.min_strafe_limit.hash_into(m);
        self.lookahead_min_normal_y.hash_into(m);
        self.lookahead_min_reach.hash_into(m);
        self.lookahead_slope_slack.hash_into(m);
        self.lookahead_probe.hash_into(m);
        self.lookahead_samples.hash_into(m);
    }
}
impl DetState for HoverParams {
    const STATE_TAG: [u8; 8] = *b"hoverpar";
    const STATE_VERSION: u32 = 1;
    fn save(&self, w: &mut DetWriter) {
        w.u8(self.policy.encode(self.mode));
        self.wall.save(w);
        w.bool(self.class_override.is_some());
        if let Some(class) = self.class_override {
            class.save(w);
        }
        w.f32(self.tick_hz);
        w.f32(self.turbo_top_speed);
        w.f32(self.brake_factor);
        w.f32(self.drag_fraction);
        w.f32(self.quadratic_drag);
        w.f32(self.universal_drag);
        w.f32(self.air_drag);
        w.f32(self.coast_stop_edge_mult);
        w.f32(self.coast_stop);
        w.f32(self.coast_stop_side);
        w.f32(self.strafe_thrust);
        w.f32(self.jump_jet_fade);
        w.f32(self.jump_jet_fade_per_altitude);
        w.f32(self.jump_jet_gain);
        w.f32(self.gravity);
        w.f32(self.hover_range_factor);
        w.f32(self.air_control);
        w.f32(self.thrust_fade);
        w.f32(self.slope_thrust);
        w.f32(self.slide_normal_y);
        w.f32(self.slope_climb_gravity);
        w.f32(self.slope_descent_gravity);
        w.f32(self.slope_gravity);
        w.f32(self.shed_factor);
        w.f32(self.input_scaled_thrust);
        w.f32(self.normal_launch_start);
        w.f32(self.normal_launch_full_speed);
        w.f32(self.shared_thrust);
        w.f32(self.diagonal_speed_cap);
        w.f32(self.jump_min_burn_ticks);
        w.f32(self.jump_impulse);
        w.f32(self.throw_rise);
        w.f32(self.wave_push);
        w.f32(self.hover_omega);
        w.f32(self.hover_zeta);
        w.f32(self.ai_hover_zeta);
        w.f32(self.hover_damp_clearance_rate);
        w.f32(self.ground_lookahead);
        w.f32(self.hover_lift_no_pull);
        w.f32(self.turn_blend_input);
        w.f32(self.keyboard_yaw_ramp_factor);
        w.f32(self.keyboard_yaw_damp_factor);
        w.f32(self.yaw_ramp_rest_factor);
        w.f32(self.yaw_ramp_drive_factor);
        w.f32(self.footprint_tilt);
        w.f32(self.max_tilt);
        w.f32(self.turbo_pitch_factor);
        w.f32(self.air_pitch_limit);
        w.f32(self.roll_by_velocity);
        w.f32(self.tilt_omega);
        w.f32(self.tilt_zeta);
        w.f32(self.craft_max_speed);
        w.f32(self.axis_epsilon);
        w.f32(self.tilt_position_epsilon);
        w.f32(self.tilt_rate_epsilon);
        w.f32(self.lean_component_limit);
        w.f32(self.min_strafe_limit);
        w.f32(self.lookahead_min_normal_y);
        w.f32(self.lookahead_min_reach);
        w.f32(self.lookahead_slope_slack);
        w.f32(self.lookahead_probe);
        w.f32(self.lookahead_samples);
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let (mode, policy) = HoverPolicy::decode(r.u8()?)?;
        Ok(Self {
            mode,
            policy,
            wall: TerrainWallParams::load(r)?,
            class_override: if r.bool()? {
                Some(HoverClass::load(r)?)
            } else {
                None
            },
            tick_hz: r.f32()?,
            turbo_top_speed: r.f32()?,
            brake_factor: r.f32()?,
            drag_fraction: r.f32()?,
            quadratic_drag: r.f32()?,
            universal_drag: r.f32()?,
            air_drag: r.f32()?,
            coast_stop_edge_mult: r.f32()?,
            coast_stop: r.f32()?,
            coast_stop_side: r.f32()?,
            strafe_thrust: r.f32()?,
            jump_jet_fade: r.f32()?,
            jump_jet_fade_per_altitude: r.f32()?,
            jump_jet_gain: r.f32()?,
            gravity: r.f32()?,
            hover_range_factor: r.f32()?,
            air_control: r.f32()?,
            thrust_fade: r.f32()?,
            slope_thrust: r.f32()?,
            slide_normal_y: r.f32()?,
            slope_climb_gravity: r.f32()?,
            slope_descent_gravity: r.f32()?,
            slope_gravity: r.f32()?,
            shed_factor: r.f32()?,
            input_scaled_thrust: r.f32()?,
            normal_launch_start: r.f32()?,
            normal_launch_full_speed: r.f32()?,
            shared_thrust: r.f32()?,
            diagonal_speed_cap: r.f32()?,
            jump_min_burn_ticks: r.f32()?,
            jump_impulse: r.f32()?,
            throw_rise: r.f32()?,
            wave_push: r.f32()?,
            hover_omega: r.f32()?,
            hover_zeta: r.f32()?,
            ai_hover_zeta: r.f32()?,
            hover_damp_clearance_rate: r.f32()?,
            ground_lookahead: r.f32()?,
            hover_lift_no_pull: r.f32()?,
            turn_blend_input: r.f32()?,
            keyboard_yaw_ramp_factor: r.f32()?,
            keyboard_yaw_damp_factor: r.f32()?,
            yaw_ramp_rest_factor: r.f32()?,
            yaw_ramp_drive_factor: r.f32()?,
            footprint_tilt: r.f32()?,
            max_tilt: r.f32()?,
            turbo_pitch_factor: r.f32()?,
            air_pitch_limit: r.f32()?,
            roll_by_velocity: r.f32()?,
            tilt_omega: r.f32()?,
            tilt_zeta: r.f32()?,
            craft_max_speed: r.f32()?,
            axis_epsilon: r.f32()?,
            tilt_position_epsilon: r.f32()?,
            tilt_rate_epsilon: r.f32()?,
            lean_component_limit: r.f32()?,
            min_strafe_limit: r.f32()?,
            lookahead_min_normal_y: r.f32()?,
            lookahead_min_reach: r.f32()?,
            lookahead_slope_slack: r.f32()?,
            lookahead_probe: r.f32()?,
            lookahead_samples: r.f32()?,
        })
    }
}
