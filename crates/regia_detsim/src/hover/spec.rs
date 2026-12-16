// SPDX-License-Identifier: MPL-2.0
//! A second lockstep hover: spring, air control, held jump, slide and a Taylor heading (ADR-15575).
//!
//! [`super::HoverParams`] cannot express this step. Its altitude pair is a PD gain with no engine
//! range, no lift clamp and no clearance-rate damper, and "airborne" is a jump flag rather than
//! clearance past a range. Nothing scales thrust, brake and drag together once the hull leaves that
//! range ([`super::HoverLimits::airborne_steer_authority`] scales yaw only). [`super::apply_jump`]
//! adds `jump_speed` once. [`super::HoverParams::slope_pull`] is one uphill share, with no normal-y
//! threshold that zeroes friction and no separate downhill share. Yaw is `yaw += yaw_rate * dt`
//! wrapped to ±π, not a heading rotated by the small-angle Taylor sine and cosine of `yaw_rate * dt`.
//! Adding those fields to [`super::HoverParams`] would change every existing struct literal and the
//! bits of the hover already shipped, so this module is a separate family. [`super::step`] is unchanged.
//!
//! Every coefficient is a field. [`SpecFeel::REGIA`] is an engine-authored set of round numbers, not
//! a fit to any game. A game that already has a vehicle definition fills a [`SpecOdf`] and calls
//! [`from_odf`]; the multipliers live on [`SpecFeel`]. The step does not read a file and does not
//! sample a heightfield: the caller passes a [`SpecGround`] (or a [`SpecGroundSample`]) each tick,
//! which is the hook for a floor, a lookahead and a clearance rate the step cannot see.
//!
//! # Operation order
//!
//! One call of [`step_spec`] does the following, in this order. Products associate left to right.
//! `det_min`, `det_max` and `det_clamp` replace `f32` min, max and clamp, so a zero result is `+0`.
//!
//! 1. A non-finite position returns without writing. A non-finite or non-positive `dt` returns
//!    without writing. Each non-finite velocity component is read as 0.
//! 2. The heading `(heading_x, heading_z)` is normalised, or replaced with `(0, 1)` when its length
//!    is 0. The right axis is `(heading_z, -heading_x)`.
//! 3. Throttle, strafe and turn are read as 0 when non-finite, then clamped to `[-1, 1]`. When
//!    [`SpecFeel::input_ramp`] is set they move toward that command (build at `throttle_ramp` /
//!    `turn_ramp` per second, drop at once when the command shrinks or changes sign, snap a turn
//!    that is within `rate * dt + 1e-6`). The ramp memory is `state.throttle`, `state.strafe` and
//!    `state.turn`. A manual turbo then forces the throttle used below to `+1` without writing the
//!    ramp memory.
//! 4. Clearance is `position.y - ground.height`. With `ride > 0`, range is `ride * range_factor`
//!    and the hull is in range when `clearance <= range`. Support drops when a jump burn is already
//!    active and `normal.y` is below `slide_normal_y`. Control is `air_control` when unsupported.
//!    Otherwise, when `thrust_fade` is set, `range > ride` and `normal.y >= slide_normal_y`,
//!    `above = clamp((clearance - ride) / (range - ride), 0, 1)` and
//!    `control = 1 - (1 - air_control) * above`. Otherwise control is 1.
//! 5. When `slope_thrust` is set and the hull is in range, thrust (and the quadratic drag that uses
//!    thrust) is multiplied by `max(normal.y, 0)` for this tick only.
//! 6. On supported open ground that is not a slide and not `slope_thrust`, before the axes,
//!    `velocity.xz += gravity * share * normal.xz * dt`. `share` is `climb_gravity` when
//!    `velocity.xz · normal.xz < 0`, otherwise `descent_gravity`. `normal.xz` points downhill.
//! 7. Axes, in the heading frame. Forward limit is `forward_speed`, times `turbo_top_speed` while
//!    turbo is on (the input flag for a manual driver, `state.unit_turbo` otherwise). Wanted forward
//!    speed is `throttle * limit` when `throttle >= 0`, else `throttle * reverse_speed`. Wanted
//!    strafe is `strafe * strafe_speed`. Coast friction is
//!    `stop * control * max(0, 1 - speed / (forward_speed * coast_stop_edge_mult))`, or 0 when the
//!    edge is `<= 0` or the hull is sliding (`in range` and `normal.y < slide_normal_y`). The forward
//!    axis uses `coast_stop` when its speed is `>= 0` and `coast_stop_side` otherwise; strafe always
//!    uses `coast_stop_side`. An input counts as held when its absolute value exceeds
//!    `input_deadzone`. When exactly one of throttle and strafe is held, the other axis's friction
//!    is at least `shed_accel * control`. Drive is 1, or the absolute input clamped to 1 when
//!    `input_scaled_thrust` is set and the driver is manual. The launch envelope, when that flag is
//!    set, scales forward drive from `launch_start` at speed 0 to 1 at
//!    `launch_full_speed * attainable`, and only for a manual non-turbo push that is still below the
//!    wanted forward speed and not sliding. Attainable is `forward_speed`, or the minimum of that
//!    and `sqrt(thrust / (air_drag * quadratic_drag))` when universal drag is on and that product is
//!    positive. Progress uses the horizontal speed, not the forward component alone.
//! 8. [`axis_speed`](#axis-speed) runs on each axis. When `shared_thrust` is set for a manual driver
//!    holding both axes and both axes gained toward a wanted speed they had not reached, the combined
//!    change is limited to `thrust * max(drive) * control * dt`. When `diagonal_speed_cap` is set and
//!    both axes are held, the pair is limited to the larger of the active forward limit and the
//!    strafe limit.
//! 9. World `velocity.xz` is rebuilt from the axes. Then, if the hull is in range and either sliding
//!    or `slope_thrust`, `velocity.xz += gravity * slope_gravity * normal.xz * dt`.
//! 10. A jump press while armed, with `jump_accel > 0` and a positive ride, stores
//!     `round(jump_min_burn_ticks)` burn ticks (half up, clamped to `0..=255`) and adds
//!     `jump_impulse` to vertical speed. `jump_armed` becomes the inverse of the key. Airborne is
//!     the key or a remaining burn. The burn then loses one tick. `jumping` stays set until a tick
//!     that is not airborne and (`jump_accel == 0` or clearance is at or below the ride and vertical
//!     speed is `<= 0`). A ride of `0` or less takes no burn and no held jet: one press adds
//!     `jump_accel * impulse_time` once.
//! 11. While airborne and the ride is positive, the jet acceleration is
//!     `jump_gain * jump_accel * exp_neg_taylor((clearance - ride) / fade)`. Fade is `jump_fade_m`,
//!     or `jump_fade_m * ride` when `jump_fade_per_ride` is set. A fade of `<= 0` yields no jet.
//!     The jet is applied along the normalised `input.up` (default `(0, 1, 0)`): the horizontal
//!     part is added to `velocity.xz` and the vertical part joins the spring.
//! 12. In range, `k = omega²` and `c = 2 * zeta * omega`, with `zeta_ai` in place of `zeta` when the
//!     driver is not manual. The damped rate is vertical speed, minus `slope_x * vx + slope_z * vz`
//!     when `damp_clearance` is set and the hull is not sliding, then minus `rise_rate`. The lift
//!     floor is `min(ahead, height + ride)` when `ahead_rideable` is set, the hull is not jumping
//!     and not sliding, and `ahead > height`; otherwise it is `height`.
//!     `lift = gravity + k * (ride - (position.y - lift_floor)) - c * rate`. While jumping, or when
//!     `no_pull` is set, `lift = max(lift, 0)`. Vertical acceleration is `lift - gravity + jet`.
//!     Out of range it is `jet - gravity`. A ride of `0` or less uses `-gravity` and no spring.
//! 13. Vertical speed gains that acceleration times `dt`. Universal drag then subtracts
//!     `clamp(air_drag * vy * |vy| * quadratic_drag * dt, -|vy|, |vy|)`. Without it, the subtraction
//!     is the thrust-balanced quadratic drag of the vertical speed against the forward limit, times
//!     `quadratic_drag * dt` (no `drag_fraction`, no control).
//! 14. The yaw limit is [`SpecMotion::yaw_at_rest`] at rest and [`SpecMotion::yaw_at_speed`] at
//!     `forward_speed`, blended by horizontal speed, or by `max(|throttle|, |strafe|)` clamped to 1
//!     when `turn_blend_by_input` is set. The target rate is `yaw_command` when `Some`, else
//!     `turn * limit`. The tracking rate is [`SpecMotion::yaw_response`] while a turn is commanded
//!     and [`SpecMotion::yaw_decay`] otherwise, times the keyboard
//!     factor (`keyboard_yaw_ramp` / `keyboard_yaw_damp`, or 1 when `yaw_command` is `Some`) and the
//!     rest-to-drive factor (1 when `yaw_command` is `Some` or the driver is not manual; otherwise
//!     the lerp of `yaw_ramp_rest` and `yaw_ramp_drive` by the same movement fraction). The rate
//!     moves by `alpha * dt` clamped to 1. A frozen input then zeroes the yaw rate and the
//!     horizontal velocity.
//! 15. The heading rotates by [`DetMath::sin_cos_taylor_small`] of `yaw_rate * dt`:
//!     `(hx, hz) = (hx * c + hz * s, hz * c - hx * s)`, then normalised again. The jet fade uses
//!     [`DetMath::exp_neg_taylor`]. Both are the portable polynomials on every provider, not
//!     [`DetMath::sin_cos`] or [`DetMath::exp`].
//! 16. Position gains the new velocity times `dt` (semi-implicit). When `hold_floor` is set and
//!     `position.y` is below `ground.height`, `position.y` becomes that height and a downward
//!     vertical speed becomes 0.
//!
//! # Axis speed
//!
//! For one axis speed `u`, wanted speed `want`, and a drag delta computed first:
//!
//! * universal drag on the forward axis when `u >= 0`:
//!   `min(air_drag * u² * quadratic_drag * control * dt, u)` (one tick never reverses that axis);
//! * otherwise `drag_fraction * (thrust * u * |u| / limit²) * quadratic_drag * control * dt`,
//!   or 0 when the limit (the positive limit when `u >= 0`, else the negative one) is `<= 0`.
//!
//! Then:
//!
//! * `want == 0`: move `u - drag_delta` toward 0 by `friction * dt`, never crossing 0.
//! * `u` and `want` have opposite signs: the budget is `|drag_delta| + brake_accel * control * dt + friction * dt`.
//!   When `|u|` covers the budget, move `u` toward 0 by the budget. Otherwise the leftover fraction
//!   `1 - |u| / budget` thrusts the wanted way by `share * drive * thrust * control * dt * leftover`
//!   (`share` is `strafe_share` on the strafe axis and 1 on the forward axis), capped at `want`.
//! * `|u|` already at or past `want`: `want` plus the excess moved toward 0 by `shed_accel * control * dt`.
//! * strafe still below `want`: `u + sign(want) * strafe_share * drive * thrust * control * dt`, capped at `want`. No drag.
//! * forward still below `want`: `u + sign(want) * drive * thrust * control * dt - drag_delta`, capped at `want`.

use regia_phys_core::DetMath;

use crate::float::{det_clamp, det_max, det_min};
use crate::math;

/// Why [`SpecParams::validate`] or [`from_odf`] refused a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpecError {
    /// The field that failed.
    pub field: &'static str,
    /// `not_finite`, `negative` or `out_of_range`.
    pub reason: &'static str,
}

/// Numbers a game copied out of its own vehicle definition.
///
/// The step never parses text. `drag_full`, `drag_stop` and the four lean fields are stored so a
/// definition can round-trip, and [`from_odf`] does not feed them to the step (the motion uses
/// [`SpecFeel::air_drag`] and the axis law instead, and this step does not lean a visual mesh).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields, default))]
pub struct SpecOdf {
    /// Rest height above the floor, metres. `0` selects the impulse jump instead of the spring.
    pub ride: f32,
    /// Forward speed limit, m/s. Valid `0..=10_000`.
    pub forward_speed: f32,
    /// Reverse speed limit, m/s. Valid `0..=10_000`.
    pub reverse_speed: f32,
    /// Strafe speed limit, m/s. Valid `0..=10_000`.
    pub strafe_speed: f32,
    /// Thrust acceleration, m/s². Valid `0..=10_000`.
    pub thrust_accel: f32,
    /// Brake acceleration, m/s². Valid `0..=10_000`.
    pub brake_accel: f32,
    /// Unused by the step. A definition may still carry it. Finite, `0..=10_000`.
    pub drag_full: f32,
    /// Unused by the step. Finite, `0..=10_000`.
    pub drag_stop: f32,
    /// Jump acceleration, m/s². Valid `0..=10_000`.
    pub jump_accel: f32,
    /// Yaw rate at the forward speed limit, rad/s. Valid `0..=100`.
    pub yaw_at_speed: f32,
    /// Yaw rate at rest, rad/s. Valid `0..=100`.
    pub yaw_at_rest: f32,
    /// Yaw-rate rise while a turn is held, 1/s. Valid `0..=1_000`.
    pub yaw_response: f32,
    /// Yaw-rate fall with the stick centred, 1/s. Valid `0..=1_000`.
    pub yaw_decay: f32,
    /// Unused by the step. Finite, `0..=1_000`.
    pub track_response: f32,
    /// Unused by the step. Finite, `-10..=10`.
    pub pitch_per_thrust: f32,
    /// Unused by the step. Finite, `-10..=10`.
    pub roll_per_strafe: f32,
    /// Unused by the step. Finite, `-10..=10`.
    pub roll_per_steer: f32,
    /// Unused by the step. Finite, `-10..=10`.
    pub pitch_per_pitch: f32,
}

impl Default for SpecOdf {
    fn default() -> Self {
        Self::REGIA
    }
}

impl SpecOdf {
    /// Round engine definition: 30 m/s forward, 10 reverse, 15 strafe, 15 m/s² thrust, 25 m/s²
    /// brake, 10 m/s² jump, 3 rad/s yaw at rest and 1.5 at speed, response 8/s, 1 m ride.
    pub const REGIA: Self = Self {
        ride: 1.0,
        forward_speed: 30.0,
        reverse_speed: 10.0,
        strafe_speed: 15.0,
        thrust_accel: 15.0,
        brake_accel: 25.0,
        drag_full: 0.0,
        drag_stop: 0.0,
        jump_accel: 10.0,
        yaw_at_speed: 1.5,
        yaw_at_rest: 3.0,
        yaw_response: 8.0,
        yaw_decay: 8.0,
        track_response: 0.0,
        pitch_per_thrust: 0.0,
        roll_per_strafe: 0.0,
        roll_per_steer: 0.0,
        pitch_per_pitch: 0.0,
    };
}

/// The coefficients around the definition. [`Self::REGIA`] is the engine's own round set.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields, default))]
pub struct SpecFeel {
    /// Spring natural frequency, rad/s. `k = omega²`. Valid `0..=100`.
    pub omega: f32,
    /// Damping ratio for a manual driver. `c = 2 * zeta * omega`. Valid `0..=10`.
    pub zeta: f32,
    /// Damping ratio when [`SpecInput::manual`] is false. Valid `0..=10`.
    pub zeta_ai: f32,
    /// Clamp the spring lift at 0, so it never adds a downward force.
    pub no_pull: bool,
    /// Damp `vy - slope · velocity.xz` instead of `vy` alone, except while sliding.
    pub damp_clearance: bool,
    /// Engine range in rides (`range = ride * range_factor`). Valid `0..=100`.
    pub range_factor: f32,
    /// Scale on thrust, brake and drag when the hull is unsupported, and the top of the fade.
    /// Valid `0..=1`.
    pub air_control: f32,
    /// Fade control from 1 at the ride to `air_control` at the engine range.
    pub thrust_fade: bool,
    /// `normal.y` below which friction is 0 and the steep slope share applies. Valid `0..=1`.
    pub slide_normal_y: f32,
    /// Share of `gravity * normal.xz` while climbing a gentle slope. Valid `0..=100`.
    pub climb_gravity: f32,
    /// Share of `gravity * normal.xz` while resting or descending on a gentle slope. Valid `0..=100`.
    pub descent_gravity: f32,
    /// Share of `gravity * normal.xz` on a slide, or on every in-range slope when `slope_thrust`.
    /// Valid `0..=100`.
    pub slope_gravity: f32,
    /// Scale thrust by `max(normal.y, 0)` while in range, and apply `slope_gravity` on every slope.
    pub slope_thrust: bool,
    /// Jet gain at or below the ride. Valid `0..=100`.
    pub jump_gain: f32,
    /// Jet fade distance. Valid `0..=1_000`. `0` disables the jet.
    pub jump_fade_m: f32,
    /// Read the fade as `jump_fade_m * ride` instead of metres.
    pub jump_fade_per_ride: bool,
    /// Extra burn ticks after the key is released, before rounding. Valid `0..=255`.
    pub jump_min_burn_ticks: f32,
    /// Vertical speed added on the press, m/s. Valid `0..=1_000`.
    pub jump_impulse: f32,
    /// Seconds of `jump_accel` added once, on a press, when `ride <= 0`. Valid `0..=10`.
    pub impulse_time: f32,
    /// Gravity, m/s². Valid `-100..=100`.
    pub gravity: f32,
    /// Universal drag coefficient, 1/m. Valid `0..=10`.
    pub air_drag: f32,
    /// Use `air_drag` on the forward axis (when speed is `>= 0`) and on the vertical.
    pub universal_drag: bool,
    /// Scale on the thrust-balanced quadratic drag. Valid `0..=100`.
    pub quadratic_drag: f32,
    /// Fraction of that drag on the horizontal axes when universal drag does not apply. Valid `0..=100`.
    pub drag_fraction: f32,
    /// Low-speed forward coast deceleration, m/s². Valid `0..=1_000`.
    pub coast_stop: f32,
    /// Low-speed reverse and strafe coast deceleration, m/s². Valid `0..=1_000`.
    pub coast_stop_side: f32,
    /// Coast friction reaches 0 at `forward_speed * coast_stop_edge_mult`. Valid `0..=100`.
    pub coast_stop_edge_mult: f32,
    /// Strafe thrust as a fraction of `thrust_accel`. Valid `0..=100`.
    pub strafe_share: f32,
    /// Multiply the definition's ride. Valid `0..=100`.
    pub rest_height: f32,
    /// Multiply thrust. Valid `0..=100`.
    pub thrust_factor: f32,
    /// Multiply brake when the mapped ride is positive. Valid `0..=100`.
    pub brake_factor: f32,
    /// Multiply the definition brake into [`SpecMotion::shed_accel`], when the ride is positive.
    /// Valid `0..=100`.
    pub shed_factor: f32,
    /// Multiply reverse speed. Valid `0..=100`.
    pub reverse_factor: f32,
    /// Multiply strafe speed. Valid `0..=100`.
    pub strafe_factor: f32,
    /// Multiply both yaw limits. Valid `0..=100`.
    pub yaw_rate_factor: f32,
    /// Multiply the yaw rise. Valid `0..=100`.
    pub yaw_ramp_factor: f32,
    /// Multiply the yaw fall. Valid `0..=100`.
    pub yaw_damp_factor: f32,
    /// Multiply jump acceleration. Valid `0..=100`.
    pub jump_factor: f32,
    /// Forward-limit multiplier while turbo is on. Valid `0..=100`.
    pub turbo_top_speed: f32,
    /// Cap a combined thrust and strafe at the larger limit.
    pub diagonal_speed_cap: bool,
    /// Blend the yaw limit by input instead of by speed.
    pub turn_blend_by_input: bool,
    /// Scale on the yaw rise for a stick turn (`yaw_command` absent). Valid `0..=100`.
    pub keyboard_yaw_ramp: f32,
    /// Scale on the yaw fall for a stick turn. Valid `0..=100`.
    pub keyboard_yaw_damp: f32,
    /// Yaw-tracking scale with no movement input, manual driver, stick turn. Valid `0..=100`.
    pub yaw_ramp_rest: f32,
    /// The same scale at full movement input. Valid `0..=100`.
    pub yaw_ramp_drive: f32,
    /// One thrust budget for a manual driver holding both axes.
    pub shared_thrust: bool,
    /// Scale thrust by the absolute input, manual driver only.
    pub input_scaled_thrust: bool,
    /// Apply the launch envelope on a manual scaled forward push.
    pub launch_envelope: bool,
    /// Launch thrust fraction at rest. Valid `0..=1`. `1` is full thrust from the first tick.
    pub launch_start: f32,
    /// Fraction of the attainable forward top at which the launch fraction reaches 1. Valid `0..=10`.
    pub launch_full_speed: f32,
    /// Ramp the stored stick before the axes.
    pub input_ramp: bool,
    /// Throttle and strafe build rate, per second. Valid `0..=1_000`.
    pub throttle_ramp: f32,
    /// Turn build rate, per second, both directions. Valid `0..=1_000`.
    pub turn_ramp: f32,
    /// An axis input counts as held above this absolute value. Valid `0..=1`.
    pub input_deadzone: f32,
    /// After the step, pin `position.y` to the floor when it is below it and cancel a downward speed.
    pub hold_floor: bool,
}

impl Default for SpecFeel {
    fn default() -> Self {
        Self::REGIA
    }
}

impl SpecFeel {
    /// Engine feel: a 5 rad/s critically damped spring, range three rides, air control a quarter,
    /// slide below normal y of 0.75, gravity 9.81, universal drag 0.01 per metre, coast 5 m/s²
    /// out to the forward limit, strafe at full thrust. Launch, shared thrust, input scaling and
    /// the stick ramp are off. Turbo doubles the forward limit when a caller turns turbo on.
    pub const REGIA: Self = Self {
        omega: 5.0,
        zeta: 1.0,
        zeta_ai: 1.0,
        no_pull: true,
        damp_clearance: true,
        range_factor: 3.0,
        air_control: 0.25,
        thrust_fade: true,
        slide_normal_y: 0.75,
        climb_gravity: 1.0,
        descent_gravity: 1.0,
        slope_gravity: 1.0,
        slope_thrust: false,
        jump_gain: 1.0,
        jump_fade_m: 4.0,
        jump_fade_per_ride: false,
        jump_min_burn_ticks: 0.0,
        jump_impulse: 0.0,
        impulse_time: 0.1,
        gravity: 9.81,
        air_drag: 0.01,
        universal_drag: true,
        quadratic_drag: 1.0,
        drag_fraction: 1.0,
        coast_stop: 5.0,
        coast_stop_side: 5.0,
        coast_stop_edge_mult: 1.0,
        strafe_share: 1.0,
        rest_height: 1.0,
        thrust_factor: 1.0,
        brake_factor: 1.0,
        shed_factor: 1.0,
        reverse_factor: 1.0,
        strafe_factor: 1.0,
        yaw_rate_factor: 1.0,
        yaw_ramp_factor: 1.0,
        yaw_damp_factor: 1.0,
        jump_factor: 1.0,
        turbo_top_speed: 2.0,
        diagonal_speed_cap: false,
        turn_blend_by_input: false,
        keyboard_yaw_ramp: 1.0,
        keyboard_yaw_damp: 1.0,
        yaw_ramp_rest: 1.0,
        yaw_ramp_drive: 1.0,
        shared_thrust: false,
        input_scaled_thrust: false,
        launch_envelope: false,
        launch_start: 1.0,
        launch_full_speed: 1.0,
        input_ramp: false,
        throttle_ramp: 0.0,
        turn_ramp: 0.0,
        input_deadzone: 1.0e-6,
        hold_floor: false,
    };
}

/// The definition after [`from_odf`] has applied the feel multipliers.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields, default))]
pub struct SpecMotion {
    /// Rest height, metres.
    pub ride: f32,
    /// Forward speed limit, m/s.
    pub forward_speed: f32,
    /// Reverse speed limit, m/s.
    pub reverse_speed: f32,
    /// Strafe speed limit, m/s.
    pub strafe_speed: f32,
    /// Thrust acceleration, m/s².
    pub thrust_accel: f32,
    /// Brake acceleration used when the stick opposes the motion, m/s².
    pub brake_accel: f32,
    /// Deceleration cap on excess speed and on a sideslip hold, m/s².
    ///
    /// From the definition's brake times [`SpecFeel::shed_factor`], not times
    /// [`SpecFeel::brake_factor`]. A zero ride keeps the definition brake for both.
    pub shed_accel: f32,
    /// Jump acceleration, m/s².
    pub jump_accel: f32,
    /// Yaw rate at the forward limit, rad/s.
    pub yaw_at_speed: f32,
    /// Yaw rate at rest, rad/s.
    pub yaw_at_rest: f32,
    /// Yaw-rate rise, 1/s.
    pub yaw_response: f32,
    /// Yaw-rate fall, 1/s.
    pub yaw_decay: f32,
}

impl Default for SpecMotion {
    fn default() -> Self {
        Self::REGIA
    }
}

impl SpecMotion {
    /// [`SpecOdf::REGIA`] through [`SpecFeel::REGIA`] (every multiplier is 1).
    pub const REGIA: Self = Self {
        ride: 1.0,
        forward_speed: 30.0,
        reverse_speed: 10.0,
        strafe_speed: 15.0,
        thrust_accel: 15.0,
        brake_accel: 25.0,
        shed_accel: 25.0,
        jump_accel: 10.0,
        yaw_at_speed: 1.5,
        yaw_at_rest: 3.0,
        yaw_response: 8.0,
        yaw_decay: 8.0,
    };
}

/// One hull's motion and feel for [`step_spec`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields, default))]
pub struct SpecParams {
    /// Speed, thrust, brake and yaw after the definition map.
    pub motion: SpecMotion,
    /// Spring, air, jump, slide and the switches.
    pub feel: SpecFeel,
}

impl Default for SpecParams {
    fn default() -> Self {
        Self::REGIA
    }
}

impl SpecParams {
    /// [`SpecMotion::REGIA`] and [`SpecFeel::REGIA`].
    pub const REGIA: Self = Self {
        motion: SpecMotion::REGIA,
        feel: SpecFeel::REGIA,
    };

    /// Refuse a non-finite or out-of-range field. The step itself does not call this.
    pub fn validate(&self) -> Result<(), SpecError> {
        validate_motion(&self.motion)?;
        validate_feel(&self.feel)
    }
}

/// The stick for one tick.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields, default))]
pub struct SpecInput {
    /// Forward `+1` to reverse `-1`.
    pub throttle: f32,
    /// Right `+1` to left `-1`.
    pub strafe: f32,
    /// Turn right `+1` to left `-1`. Ignored when `yaw_command` is `Some`.
    pub turn: f32,
    /// Jump key held.
    pub jump: bool,
    /// Turbo key. With [`Self::manual`], this forces the throttle used by the axes to `+1` and
    /// selects the turbo forward limit. Without `manual`, the limit follows [`SpecState::unit_turbo`].
    pub turbo: bool,
    /// Apply the manual-driver rules (scaled thrust, shared thrust, launch envelope, yaw ramp by
    /// movement, `zeta` rather than `zeta_ai`, turbo from this input).
    pub manual: bool,
    /// Ignore the stick, zero the horizontal velocity and zero the yaw rate.
    pub frozen: bool,
    /// A yaw rate in rad/s that replaces `turn * yaw_limit`. `None` uses the stick.
    pub yaw_command: Option<f32>,
    /// Unit axis the jet pushes along. `(0, 1, 0)` is straight up. A zero vector is read as up.
    pub up: [f32; 3],
}

impl Default for SpecInput {
    fn default() -> Self {
        Self {
            throttle: 0.0,
            strafe: 0.0,
            turn: 0.0,
            jump: false,
            turbo: false,
            manual: false,
            frozen: false,
            yaw_command: None,
            up: [0.0, 1.0, 0.0],
        }
    }
}

/// The floor under the hull for one tick, already sampled by the caller.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields, default))]
pub struct SpecGround {
    /// Floor height under the hull, metres.
    pub height: f32,
    /// Floor height ahead of the hull, metres. Used only when [`Self::ahead_rideable`] is set.
    pub ahead: f32,
    /// The caller has decided the ahead sample is open ground the hull can ride, within its
    /// lookahead, and not a wall. The step then lifts the spring target up to one ride above
    /// `height`.
    pub ahead_rideable: bool,
    /// Ground normal. `y` is the cosine of the slope. `xz` points downhill; its length is the
    /// sine when the normal is a unit vector. A non-unit `xz` scales the slope acceleration.
    pub normal: [f32; 3],
    /// Extra clearance-rate term, metres per second, subtracted after the slope term. A rising
    /// floor is positive. The caller may put the whole clearance rate here and leave the slope at 0.
    pub rise_rate: f32,
    /// `dh/dx` of the floor, used only when clearance-rate damping is on.
    pub slope_x: f32,
    /// `dh/dz` of the floor, used only when clearance-rate damping is on.
    pub slope_z: f32,
    /// Gentle slope acceleration applies only on open ground. Built floors stay put when this is false.
    pub open_terrain: bool,
}

impl Default for SpecGround {
    fn default() -> Self {
        Self::LEVEL
    }
}

impl SpecGround {
    /// Flat open ground at height 0, normal up, nothing ahead.
    pub const LEVEL: Self = Self {
        height: 0.0,
        ahead: 0.0,
        ahead_rideable: false,
        normal: [0.0, 1.0, 0.0],
        rise_rate: 0.0,
        slope_x: 0.0,
        slope_z: 0.0,
        open_terrain: true,
    };
}

/// Supplies the floor at the start of a tick. [`SpecGround`] returns itself.
///
/// `position` and `velocity` are the values before this tick's integration. A game that needs a
/// probe the step does not have (a heightfield, a roof, a wave) implements this and passes it to
/// [`step_spec_sampled`].
pub trait SpecGroundSample {
    /// The floor the step should use for this tick.
    fn sample(&self, position: [f32; 3], velocity: [f32; 3]) -> SpecGround;
}

impl SpecGroundSample for SpecGround {
    fn sample(&self, _position: [f32; 3], _velocity: [f32; 3]) -> SpecGround {
        *self
    }
}

/// Motion state between ticks.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields, default))]
pub struct SpecState {
    /// World position, metres. `y` is up.
    pub position: [f32; 3],
    /// World velocity, m/s.
    pub velocity: [f32; 3],
    /// Heading x in the ground plane. `(0, 1)` faces `+z`.
    pub heading_x: f32,
    /// Heading z in the ground plane.
    pub heading_z: f32,
    /// Yaw rate, rad/s. Positive turns toward `+x` from a `+z` heading.
    pub yaw_rate: f32,
    /// Ramp memory for the throttle, `-1..=1`.
    pub throttle: f32,
    /// Ramp memory for the strafe.
    pub strafe: f32,
    /// Ramp memory for the turn.
    pub turn: f32,
    /// Turbo selected by something other than a manual key.
    pub unit_turbo: bool,
    /// A jump press is accepted. Set false while the key is held, so one press is one impulse.
    pub jump_armed: bool,
    /// Burn ticks still to run after the key comes up.
    pub burn_ticks: u8,
    /// The spring must not pull: a jump has not yet returned to the ride with `vy <= 0`.
    pub jumping: bool,
    /// The jet is on this tick. Written by the step.
    pub airborne: bool,
}

impl Default for SpecState {
    fn default() -> Self {
        Self {
            position: [0.0, 0.0, 0.0],
            velocity: [0.0, 0.0, 0.0],
            heading_x: 0.0,
            heading_z: 1.0,
            yaw_rate: 0.0,
            throttle: 0.0,
            strafe: 0.0,
            turn: 0.0,
            unit_turbo: false,
            jump_armed: true,
            burn_ticks: 0,
            jumping: false,
            airborne: false,
        }
    }
}

/// Map a vehicle definition through the feel multipliers.
///
/// `ride = odf.ride * rest_height`. Thrust, reverse speed, strafe speed, both yaw limits, the yaw
/// rise, the yaw fall and the jump acceleration take their matching factors. When the mapped ride
/// is positive, brake takes `brake_factor` and [`SpecMotion::shed_accel`] takes `shed_factor` times
/// the definition brake (not times `brake_factor`). A ride of 0 or less keeps the definition brake
/// for both. `drag_full`, `drag_stop` and the lean fields are checked and then dropped.
pub fn from_odf(odf: &SpecOdf, feel: &SpecFeel) -> Result<SpecParams, SpecError> {
    validate_odf(odf)?;
    validate_feel(feel)?;
    let ride = odf.ride * feel.rest_height;
    let brake = odf.brake_accel;
    let (brake_accel, shed_accel) = if ride > 0.0 {
        (brake * feel.brake_factor, brake * feel.shed_factor)
    } else {
        (brake, brake)
    };
    let motion = SpecMotion {
        ride,
        forward_speed: odf.forward_speed,
        reverse_speed: odf.reverse_speed * feel.reverse_factor,
        strafe_speed: odf.strafe_speed * feel.strafe_factor,
        thrust_accel: odf.thrust_accel * feel.thrust_factor,
        brake_accel,
        shed_accel,
        jump_accel: odf.jump_accel * feel.jump_factor,
        yaw_at_speed: odf.yaw_at_speed * feel.yaw_rate_factor,
        yaw_at_rest: odf.yaw_at_rest * feel.yaw_rate_factor,
        yaw_response: odf.yaw_response * feel.yaw_ramp_factor,
        yaw_decay: odf.yaw_decay * feel.yaw_damp_factor,
    };
    let params = SpecParams { motion, feel: *feel };
    params.validate()?;
    Ok(params)
}

struct Stick {
    throttle: f32,
    strafe: f32,
    turn: f32,
}

/// Horizontal product of one tick, plus the support flags the spring and the jump still read.
struct Plane {
    vx: f32,
    vz: f32,
    uf: f32,
    ur: f32,
    thrust: f32,
    control: f32,
    in_range: bool,
    sliding: bool,
    clearance: f32,
    ride: f32,
    craft: bool,
    jump_held: bool,
    limit_f: f32,
    nx: f32,
    nz: f32,
    wall: bool,
    supported: bool,
}

struct AxisCmd {
    want_f: f32,
    want_r: f32,
    fric_f: f32,
    fric_r: f32,
    drive_f: f32,
    drive_r: f32,
    limit_f: f32,
    throttle_on: bool,
    strafe_on: bool,
    uf: f32,
    ur: f32,
}

fn read_stick(state: &mut SpecState, input: &SpecInput, feel: &SpecFeel, dt: f32) -> Stick {
    let (throttle, strafe, turn) = if input.frozen {
        (0.0, 0.0, 0.0)
    } else {
        ramp_input(state, input, feel, dt)
    };
    let throttle = if input.manual && input.turbo && !input.frozen {
        1.0
    } else {
        throttle
    };
    Stick {
        throttle,
        strafe,
        turn,
    }
}

fn classify(params: &SpecParams, state: &SpecState, input: &SpecInput, ground: &SpecGround) -> Plane {
    let ride = params.motion.ride;
    let craft = ride > 0.0;
    let clearance = state.position[1] - finite_or_zero(ground.height);
    let range = if craft {
        ride * params.feel.range_factor
    } else {
        0.0
    };
    let in_range = craft && clearance <= range;
    let ny = ground.normal[1];
    let (nx, nz) = (ground.normal[0], ground.normal[2]);
    let jump_held = input.jump && !input.frozen;
    let wall = ny < params.feel.slide_normal_y;
    let wall_flight = wall
        && craft
        && params.motion.jump_accel > 0.0
        && (jump_held || state.jumping || state.burn_ticks > 0);
    let supported = in_range && !wall_flight;
    let control = control_scale(supported, clearance, ride, range, ny, &params.feel);
    let sliding = in_range && wall;
    let mut thrust = params.motion.thrust_accel;
    if in_range && params.feel.slope_thrust {
        thrust *= det_max(ny, 0.0);
    }
    Plane {
        vx: finite_or_zero(state.velocity[0]),
        vz: finite_or_zero(state.velocity[2]),
        uf: 0.0,
        ur: 0.0,
        thrust,
        control,
        in_range,
        sliding,
        clearance,
        ride,
        craft,
        jump_held,
        limit_f: params.motion.forward_speed,
        nx,
        nz,
        wall,
        supported,
    }
}

/// Advance one tick. See the module docs for the operation order.
///
/// `math` supplies [`DetMath::sin_cos_taylor_small`] and [`DetMath::exp_neg_taylor`]. The provider's
/// own sine and exponential are not used.
pub fn step_spec<M: DetMath>(
    math: &M,
    params: &SpecParams,
    state: &mut SpecState,
    input: &SpecInput,
    ground: &SpecGround,
    dt: f32,
) {
    if !dt.is_finite() || dt <= 0.0 {
        return;
    }
    if !state.position.iter().all(|c| c.is_finite()) {
        return;
    }
    let (hx0, hz0) = normalize_xz(state.heading_x, state.heading_z);
    state.heading_x = hx0;
    state.heading_z = hz0;
    let stick = read_stick(state, input, &params.feel, dt);
    let frame = Frame {
        params,
        input,
        ground,
        stick: &stick,
        dt,
        hx0,
        hz0,
    };
    let mut plane = classify(params, state, input, ground);
    drive_plane(&frame, state, &mut plane);
    let vy = vertical_speed(math, &frame, state, &mut plane);
    yaw_and_move(math, &frame, state, &plane, vy);
}

#[derive(Clone, Copy)]
struct Frame<'a> {
    params: &'a SpecParams,
    input: &'a SpecInput,
    ground: &'a SpecGround,
    stick: &'a Stick,
    dt: f32,
    hx0: f32,
    hz0: f32,
}

fn drive_plane(frame: &Frame<'_>, state: &SpecState, plane: &mut Plane) {
    let Frame {
        params,
        input,
        ground,
        dt,
        hx0,
        hz0,
        ..
    } = *frame;
    if plane.supported && ground.open_terrain && !input.frozen && !params.feel.slope_thrust && !plane.wall {
        let climbing = plane.vx * plane.nx + plane.vz * plane.nz < 0.0;
        let share = if climbing {
            params.feel.climb_gravity
        } else {
            params.feel.descent_gravity
        };
        let add = params.feel.gravity * share * dt;
        plane.vx += add * plane.nx;
        plane.vz += add * plane.nz;
    }
    let cmd = axis_command(frame, state, plane);
    let (uf, ur) = axis_integrate(frame, plane, &cmd);
    let (rx, rz) = (hz0, -hx0);
    plane.uf = uf;
    plane.ur = ur;
    plane.limit_f = cmd.limit_f;
    plane.vx = hx0 * uf + rx * ur;
    plane.vz = hz0 * uf + rz * ur;
    if plane.in_range && (plane.wall || params.feel.slope_thrust) {
        let add = params.feel.gravity * params.feel.slope_gravity * dt;
        plane.vx += add * plane.nx;
        plane.vz += add * plane.nz;
    }
}

fn axis_command(frame: &Frame<'_>, state: &SpecState, plane: &Plane) -> AxisCmd {
    let Frame {
        params,
        input,
        stick,
        hx0,
        hz0,
        ..
    } = *frame;
    let (rx, rz) = (hz0, -hx0);
    let uf = plane.vx * hx0 + plane.vz * hz0;
    let ur = plane.vx * rx + plane.vz * rz;
    let turbo_on = if input.manual {
        input.turbo && !input.frozen
    } else {
        state.unit_turbo
    };
    let limit_f = params.motion.forward_speed
        * if turbo_on {
            params.feel.turbo_top_speed
        } else {
            1.0
        };
    let want_f = if stick.throttle >= 0.0 {
        stick.throttle * limit_f
    } else {
        stick.throttle * params.motion.reverse_speed
    };
    let want_r = stick.strafe * params.motion.strafe_speed;
    let speed = math::sqrt(uf * uf + ur * ur);
    let dead = params.feel.input_deadzone;
    let throttle_on = stick.throttle.abs() > dead;
    let strafe_on = stick.strafe.abs() > dead;
    let fric_forward = if uf >= 0.0 {
        params.feel.coast_stop
    } else {
        params.feel.coast_stop_side
    };
    let fric = coast_friction(
        &params.motion,
        &params.feel,
        speed,
        plane.control,
        fric_forward,
        plane.sliding,
    );
    let fric_side = coast_friction(
        &params.motion,
        &params.feel,
        speed,
        plane.control,
        params.feel.coast_stop_side,
        plane.sliding,
    );
    let slip = |f: f32| {
        if plane.sliding || throttle_on == strafe_on {
            f
        } else {
            det_max(f, params.motion.shed_accel * plane.control)
        }
    };
    let fric_f = if strafe_on { slip(fric) } else { fric };
    let fric_r = if throttle_on { slip(fric_side) } else { fric_side };
    let scaled = input.manual && params.feel.input_scaled_thrust;
    let mut drive_f = if scaled {
        det_min(stick.throttle.abs(), 1.0)
    } else {
        1.0
    };
    let drive_r = if scaled {
        det_min(stick.strafe.abs(), 1.0)
    } else {
        1.0
    };
    if params.feel.launch_envelope
        && scaled
        && !turbo_on
        && !plane.sliding
        && stick.throttle > 0.0
        && uf >= 0.0
        && uf < want_f
    {
        drive_f *= launch_progress(params, plane.thrust, speed);
    }
    AxisCmd {
        want_f,
        want_r,
        fric_f,
        fric_r,
        drive_f,
        drive_r,
        limit_f,
        throttle_on,
        strafe_on,
        uf,
        ur,
    }
}

fn launch_progress(params: &SpecParams, thrust: f32, speed: f32) -> f32 {
    let drag_rate = params.feel.air_drag * params.feel.quadratic_drag;
    let top = if params.feel.universal_drag && drag_rate > 0.0 {
        let ratio = thrust / drag_rate;
        let capped = if ratio >= 0.0 { math::sqrt(ratio) } else { 0.0 };
        det_min(params.motion.forward_speed, capped)
    } else {
        params.motion.forward_speed
    };
    let full = top * params.feel.launch_full_speed;
    let progress = if full > 0.0 {
        det_min(speed / full, 1.0)
    } else {
        1.0
    };
    params.feel.launch_start + (1.0 - params.feel.launch_start) * progress
}

fn axis_integrate(frame: &Frame<'_>, plane: &Plane, cmd: &AxisCmd) -> (f32, f32) {
    let Frame {
        params,
        input,
        stick,
        dt,
        ..
    } = *frame;
    let law = AxisLaw {
        feel: &params.feel,
        thrust: plane.thrust,
        brake: params.motion.brake_accel,
        shed: params.motion.shed_accel,
        control: plane.control,
        dt,
    };
    let mut uf = axis_speed(
        &law,
        AxisRequest {
            u: cmd.uf,
            want: cmd.want_f,
            limit_pos: cmd.limit_f,
            limit_neg: params.motion.reverse_speed,
            fric: cmd.fric_f,
            strafe_axis: false,
            drive: cmd.drive_f,
        },
    );
    let mut ur = axis_speed(
        &law,
        AxisRequest {
            u: cmd.ur,
            want: cmd.want_r,
            limit_pos: params.motion.strafe_speed,
            limit_neg: params.motion.strafe_speed,
            fric: cmd.fric_r,
            strafe_axis: true,
            drive: cmd.drive_r,
        },
    );
    if input.manual && params.feel.shared_thrust && cmd.throttle_on && cmd.strafe_on {
        let (df, dr) = (uf - cmd.uf, ur - cmd.ur);
        let gaining =
            |d: f32, u0: f32, want: f32| d * want > 0.0 && u0 * want >= 0.0 && u0.abs() < want.abs();
        if gaining(df, cmd.uf, cmd.want_f) && gaining(dr, cmd.ur, cmd.want_r) {
            let budget = plane.thrust * det_max(cmd.drive_f, cmd.drive_r) * plane.control * dt;
            let len = math::sqrt(df * df + dr * dr);
            if len > budget && len > 0.0 {
                let k = budget / len;
                uf = cmd.uf + df * k;
                ur = cmd.ur + dr * k;
            }
        }
    }
    if params.feel.diagonal_speed_cap && cmd.throttle_on && cmd.strafe_on {
        let along = if stick.throttle > 0.0 {
            cmd.limit_f
        } else {
            params.motion.reverse_speed
        };
        let cap = det_max(along, params.motion.strafe_speed);
        let sp2 = uf * uf + ur * ur;
        if cap > 0.0 && sp2 > cap * cap {
            let k = cap / math::sqrt(sp2);
            uf *= k;
            ur *= k;
        }
    }
    (uf, ur)
}

fn vertical_speed<M: DetMath>(math: &M, frame: &Frame<'_>, state: &mut SpecState, plane: &mut Plane) -> f32 {
    let Frame {
        params,
        input,
        ground,
        dt,
        ..
    } = *frame;
    let mut vy = finite_or_zero(state.velocity[1]);
    let can_jump = params.motion.jump_accel > 0.0 && !input.frozen;
    if plane.craft {
        if plane.jump_held && state.jump_armed && can_jump {
            state.burn_ticks = burn_ticks(params.feel.jump_min_burn_ticks);
            vy += params.feel.jump_impulse;
        }
        if !can_jump {
            state.burn_ticks = 0;
        }
        state.jump_armed = !plane.jump_held;
        state.airborne = can_jump && (plane.jump_held || state.burn_ticks > 0);
        state.burn_ticks = state.burn_ticks.saturating_sub(1);
        if state.airborne {
            state.jumping = true;
        } else if !can_jump || (plane.clearance <= plane.ride && vy <= 0.0) {
            state.jumping = false;
        }
    } else {
        if plane.jump_held && state.jump_armed && can_jump {
            vy += params.motion.jump_accel * params.feel.impulse_time;
        }
        state.jump_armed = !plane.jump_held;
        state.airborne = false;
        state.jumping = false;
        state.burn_ticks = 0;
    }
    let jet = if plane.craft && state.airborne {
        jet_accel(math, &params.motion, &params.feel, plane.clearance)
    } else {
        0.0
    };
    let (ux, uy, uz) = normalize_up(input.up);
    plane.vx += jet * ux * dt;
    plane.vz += jet * uz * dt;
    let ay = spring_accel(params, input, state, ground, plane, vy, jet * uy);
    vy += ay * dt;
    vy - vertical_drag(params, plane, vy, dt)
}

fn spring_accel(
    params: &SpecParams,
    input: &SpecInput,
    state: &SpecState,
    ground: &SpecGround,
    plane: &Plane,
    vy: f32,
    jet_y: f32,
) -> f32 {
    if !plane.in_range {
        return jet_y - params.feel.gravity;
    }
    let k = params.feel.omega * params.feel.omega;
    let zeta = if input.manual {
        params.feel.zeta
    } else {
        params.feel.zeta_ai
    };
    let c = 2.0 * zeta * params.feel.omega;
    let mut rate = vy;
    if params.feel.damp_clearance && !plane.sliding {
        rate -= ground.slope_x * plane.vx + ground.slope_z * plane.vz;
    }
    rate -= ground.rise_rate;
    let lift_floor =
        if ground.ahead_rideable && !state.jumping && !plane.sliding && ground.ahead > ground.height {
            det_min(ground.ahead, ground.height + plane.ride)
        } else {
            ground.height
        };
    let error = plane.ride - (state.position[1] - lift_floor);
    let mut lift = params.feel.gravity + k * error - c * rate;
    if state.jumping || params.feel.no_pull {
        lift = det_max(lift, 0.0);
    }
    lift - params.feel.gravity + jet_y
}

fn vertical_drag(params: &SpecParams, plane: &Plane, vy: f32, dt: f32) -> f32 {
    if params.feel.universal_drag {
        let raw = params.feel.air_drag * vy * vy.abs() * params.feel.quadratic_drag * dt;
        det_clamp(raw, -vy.abs(), vy.abs())
    } else {
        quad_drag(vy, plane.limit_f, plane.thrust) * params.feel.quadratic_drag * dt
    }
}

fn yaw_and_move<M: DetMath>(math: &M, frame: &Frame<'_>, state: &mut SpecState, plane: &Plane, mut vy: f32) {
    let Frame {
        params,
        input,
        ground,
        stick,
        dt,
        hx0,
        hz0,
    } = *frame;
    let mut vx = plane.vx;
    let mut vz = plane.vz;
    let drive_amt = det_min(det_max(stick.throttle.abs(), stick.strafe.abs()), 1.0);
    let omega = if params.feel.turn_blend_by_input {
        omega_blend(&params.motion, drive_amt)
    } else {
        omega_at(
            &params.motion,
            math::sqrt(plane.uf * plane.uf + plane.ur * plane.ur),
        )
    };
    let (target_yaw, steering, from_stick) = match input.yaw_command {
        Some(cmd) if !input.frozen => (finite_or_zero(cmd), finite_or_zero(cmd) != 0.0, false),
        _ => (stick.turn * omega, stick.turn != 0.0, true),
    };
    let key = if !from_stick {
        1.0
    } else if steering {
        params.feel.keyboard_yaw_ramp
    } else {
        params.feel.keyboard_yaw_damp
    };
    let ramp = if !from_stick || !input.manual {
        1.0
    } else {
        params.feel.yaw_ramp_rest + (params.feel.yaw_ramp_drive - params.feel.yaw_ramp_rest) * drive_amt
    };
    let alpha = key
        * ramp
        * if steering {
            params.motion.yaw_response
        } else {
            params.motion.yaw_decay
        };
    state.yaw_rate = finite_or_zero(state.yaw_rate);
    state.yaw_rate += (target_yaw - state.yaw_rate) * det_min(alpha * dt, 1.0);
    if input.frozen {
        state.yaw_rate = 0.0;
        vx = 0.0;
        vz = 0.0;
    }
    let (s, c) = math.sin_cos_taylor_small(state.yaw_rate * dt);
    let (hx, hz) = normalize_xz(hx0 * c + hz0 * s, hz0 * c - hx0 * s);
    state.heading_x = hx;
    state.heading_z = hz;
    vx = finite_or_zero(vx);
    vy = finite_or_zero(vy);
    vz = finite_or_zero(vz);
    state.velocity = [vx, vy, vz];
    state.position[0] += vx * dt;
    state.position[1] += vy * dt;
    state.position[2] += vz * dt;
    if params.feel.hold_floor && state.position[1] < ground.height {
        state.position[1] = ground.height;
        if state.velocity[1] < 0.0 {
            state.velocity[1] = 0.0;
        }
    }
}

/// [`step_spec`] after [`SpecGroundSample::sample`] at the pre-step position and velocity.
pub fn step_spec_sampled<M: DetMath, G: SpecGroundSample>(
    math: &M,
    params: &SpecParams,
    state: &mut SpecState,
    input: &SpecInput,
    ground: &G,
    dt: f32,
) {
    let sample = ground.sample(state.position, state.velocity);
    step_spec(math, params, state, input, &sample, dt);
}

fn validate_odf(odf: &SpecOdf) -> Result<(), SpecError> {
    nonneg("ride", odf.ride, 10_000.0)?;
    nonneg("forward_speed", odf.forward_speed, 10_000.0)?;
    nonneg("reverse_speed", odf.reverse_speed, 10_000.0)?;
    nonneg("strafe_speed", odf.strafe_speed, 10_000.0)?;
    nonneg("thrust_accel", odf.thrust_accel, 10_000.0)?;
    nonneg("brake_accel", odf.brake_accel, 10_000.0)?;
    nonneg("drag_full", odf.drag_full, 10_000.0)?;
    nonneg("drag_stop", odf.drag_stop, 10_000.0)?;
    nonneg("jump_accel", odf.jump_accel, 10_000.0)?;
    nonneg("yaw_at_speed", odf.yaw_at_speed, 100.0)?;
    nonneg("yaw_at_rest", odf.yaw_at_rest, 100.0)?;
    nonneg("yaw_response", odf.yaw_response, 1_000.0)?;
    nonneg("yaw_decay", odf.yaw_decay, 1_000.0)?;
    nonneg("track_response", odf.track_response, 1_000.0)?;
    finite_range("pitch_per_thrust", odf.pitch_per_thrust, -10.0, 10.0)?;
    finite_range("roll_per_strafe", odf.roll_per_strafe, -10.0, 10.0)?;
    finite_range("roll_per_steer", odf.roll_per_steer, -10.0, 10.0)?;
    finite_range("pitch_per_pitch", odf.pitch_per_pitch, -10.0, 10.0)
}

fn validate_motion(m: &SpecMotion) -> Result<(), SpecError> {
    nonneg("ride", m.ride, 1_000_000.0)?;
    nonneg("forward_speed", m.forward_speed, 1_000_000.0)?;
    nonneg("reverse_speed", m.reverse_speed, 1_000_000.0)?;
    nonneg("strafe_speed", m.strafe_speed, 1_000_000.0)?;
    nonneg("thrust_accel", m.thrust_accel, 1_000_000.0)?;
    nonneg("brake_accel", m.brake_accel, 1_000_000.0)?;
    nonneg("shed_accel", m.shed_accel, 1_000_000.0)?;
    nonneg("jump_accel", m.jump_accel, 1_000_000.0)?;
    nonneg("yaw_at_speed", m.yaw_at_speed, 10_000.0)?;
    nonneg("yaw_at_rest", m.yaw_at_rest, 10_000.0)?;
    nonneg("yaw_response", m.yaw_response, 100_000.0)?;
    nonneg("yaw_decay", m.yaw_decay, 100_000.0)
}

fn validate_feel(f: &SpecFeel) -> Result<(), SpecError> {
    nonneg("omega", f.omega, 100.0)?;
    nonneg("zeta", f.zeta, 10.0)?;
    nonneg("zeta_ai", f.zeta_ai, 10.0)?;
    nonneg("range_factor", f.range_factor, 100.0)?;
    unit("air_control", f.air_control)?;
    unit("slide_normal_y", f.slide_normal_y)?;
    nonneg("climb_gravity", f.climb_gravity, 100.0)?;
    nonneg("descent_gravity", f.descent_gravity, 100.0)?;
    nonneg("slope_gravity", f.slope_gravity, 100.0)?;
    nonneg("jump_gain", f.jump_gain, 100.0)?;
    nonneg("jump_fade_m", f.jump_fade_m, 1_000.0)?;
    nonneg("jump_min_burn_ticks", f.jump_min_burn_ticks, 255.0)?;
    nonneg("jump_impulse", f.jump_impulse, 1_000.0)?;
    nonneg("impulse_time", f.impulse_time, 10.0)?;
    finite_range("gravity", f.gravity, -100.0, 100.0)?;
    nonneg("air_drag", f.air_drag, 10.0)?;
    nonneg("quadratic_drag", f.quadratic_drag, 100.0)?;
    nonneg("drag_fraction", f.drag_fraction, 100.0)?;
    nonneg("coast_stop", f.coast_stop, 1_000.0)?;
    nonneg("coast_stop_side", f.coast_stop_side, 1_000.0)?;
    nonneg("coast_stop_edge_mult", f.coast_stop_edge_mult, 100.0)?;
    nonneg("strafe_share", f.strafe_share, 100.0)?;
    nonneg("rest_height", f.rest_height, 100.0)?;
    nonneg("thrust_factor", f.thrust_factor, 100.0)?;
    nonneg("brake_factor", f.brake_factor, 100.0)?;
    nonneg("shed_factor", f.shed_factor, 100.0)?;
    nonneg("reverse_factor", f.reverse_factor, 100.0)?;
    nonneg("strafe_factor", f.strafe_factor, 100.0)?;
    nonneg("yaw_rate_factor", f.yaw_rate_factor, 100.0)?;
    nonneg("yaw_ramp_factor", f.yaw_ramp_factor, 100.0)?;
    nonneg("yaw_damp_factor", f.yaw_damp_factor, 100.0)?;
    nonneg("jump_factor", f.jump_factor, 100.0)?;
    nonneg("turbo_top_speed", f.turbo_top_speed, 100.0)?;
    nonneg("keyboard_yaw_ramp", f.keyboard_yaw_ramp, 100.0)?;
    nonneg("keyboard_yaw_damp", f.keyboard_yaw_damp, 100.0)?;
    nonneg("yaw_ramp_rest", f.yaw_ramp_rest, 100.0)?;
    nonneg("yaw_ramp_drive", f.yaw_ramp_drive, 100.0)?;
    unit("launch_start", f.launch_start)?;
    nonneg("launch_full_speed", f.launch_full_speed, 10.0)?;
    nonneg("throttle_ramp", f.throttle_ramp, 1_000.0)?;
    nonneg("turn_ramp", f.turn_ramp, 1_000.0)?;
    unit("input_deadzone", f.input_deadzone)
}

fn nonneg(field: &'static str, v: f32, max: f32) -> Result<(), SpecError> {
    finite_range(field, v, 0.0, max)
}

fn unit(field: &'static str, v: f32) -> Result<(), SpecError> {
    finite_range(field, v, 0.0, 1.0)
}

fn finite_range(field: &'static str, v: f32, lo: f32, hi: f32) -> Result<(), SpecError> {
    if !v.is_finite() {
        return Err(SpecError {
            field,
            reason: "not_finite",
        });
    }
    if v < lo {
        return Err(SpecError {
            field,
            reason: if lo == 0.0 { "negative" } else { "out_of_range" },
        });
    }
    if v > hi {
        return Err(SpecError {
            field,
            reason: "out_of_range",
        });
    }
    Ok(())
}

fn finite_or_zero(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

fn normalize_xz(x: f32, z: f32) -> (f32, f32) {
    let x = finite_or_zero(x);
    let z = finite_or_zero(z);
    let len = math::sqrt(x * x + z * z);
    if len > 0.0 { (x / len, z / len) } else { (0.0, 1.0) }
}

fn normalize_up(up: [f32; 3]) -> (f32, f32, f32) {
    let (x, y, z) = (
        finite_or_zero(up[0]),
        finite_or_zero(up[1]),
        finite_or_zero(up[2]),
    );
    let len = math::sqrt(x * x + y * y + z * z);
    if len > 0.0 {
        (x / len, y / len, z / len)
    } else {
        (0.0, 1.0, 0.0)
    }
}

fn sign_or_zero(v: f32) -> f32 {
    if v > 0.0 {
        1.0
    } else if v < 0.0 {
        -1.0
    } else {
        0.0
    }
}

fn toward_zero(value: f32, amount: f32) -> f32 {
    if value > 0.0 {
        det_max(value - amount, 0.0)
    } else {
        det_min(value + amount, 0.0)
    }
}

fn ramp_input(state: &mut SpecState, input: &SpecInput, feel: &SpecFeel, dt: f32) -> (f32, f32, f32) {
    if !feel.input_ramp {
        state.throttle = det_clamp(finite_or_zero(input.throttle), -1.0, 1.0);
        state.strafe = det_clamp(finite_or_zero(input.strafe), -1.0, 1.0);
        state.turn = det_clamp(finite_or_zero(input.turn), -1.0, 1.0);
        return (state.throttle, state.strafe, state.turn);
    }
    state.throttle = ramp_build(state.throttle, input.throttle, feel.throttle_ramp, dt);
    state.strafe = ramp_build(state.strafe, input.strafe, feel.throttle_ramp, dt);
    state.turn = ramp_turn(state.turn, input.turn, feel.turn_ramp, dt);
    (state.throttle, state.strafe, state.turn)
}

fn ramp_build(now: f32, want: f32, rate: f32, dt: f32) -> f32 {
    let want = det_clamp(finite_or_zero(want), -1.0, 1.0);
    let now = if now * want < 0.0 { 0.0 } else { now };
    if want.abs() <= now.abs() {
        return want;
    }
    let next = now + rate * dt * sign_or_zero(want);
    if next.abs() > want.abs() { want } else { next }
}

fn ramp_turn(now: f32, want: f32, rate: f32, dt: f32) -> f32 {
    let want = det_clamp(finite_or_zero(want), -1.0, 1.0);
    let step = rate * dt;
    if (want - now).abs() <= step + 1.0e-6 {
        want
    } else {
        now + step * sign_or_zero(want - now)
    }
}

fn control_scale(supported: bool, clearance: f32, ride: f32, range: f32, ny: f32, feel: &SpecFeel) -> f32 {
    if !supported {
        feel.air_control
    } else if feel.thrust_fade && range > ride && ny >= feel.slide_normal_y {
        let above = det_clamp((clearance - ride) / (range - ride), 0.0, 1.0);
        1.0 - (1.0 - feel.air_control) * above
    } else {
        1.0
    }
}

fn coast_friction(
    motion: &SpecMotion,
    feel: &SpecFeel,
    speed: f32,
    control: f32,
    stop: f32,
    sliding: bool,
) -> f32 {
    if sliding {
        return 0.0;
    }
    let edge = motion.forward_speed * feel.coast_stop_edge_mult;
    if edge <= 0.0 {
        return 0.0;
    }
    stop * control * det_max(1.0 - speed / edge, 0.0)
}

struct AxisLaw<'a> {
    feel: &'a SpecFeel,
    thrust: f32,
    brake: f32,
    shed: f32,
    control: f32,
    dt: f32,
}

struct AxisRequest {
    u: f32,
    want: f32,
    limit_pos: f32,
    limit_neg: f32,
    fric: f32,
    strafe_axis: bool,
    drive: f32,
}

fn axis_speed(law: &AxisLaw<'_>, req: AxisRequest) -> f32 {
    let limit = if req.u >= 0.0 {
        req.limit_pos
    } else {
        req.limit_neg
    };
    let drag = if law.feel.universal_drag && !req.strafe_axis && req.u >= 0.0 {
        let raw = law.feel.air_drag * req.u * req.u * law.feel.quadratic_drag * law.control * law.dt;
        det_min(raw, req.u)
    } else {
        law.feel.drag_fraction
            * quad_drag(req.u, limit, law.thrust)
            * law.feel.quadratic_drag
            * law.control
            * law.dt
    };
    if req.want == 0.0 {
        return toward_zero(req.u - drag, req.fric * law.dt);
    }
    let sign = sign_or_zero(req.want);
    if req.u != 0.0 && (req.u > 0.0) != (req.want > 0.0) {
        let budget = drag.abs() + law.brake * law.control * law.dt + req.fric * law.dt;
        if req.u.abs() >= budget {
            return toward_zero(req.u, budget);
        }
        let rest = if budget > 0.0 {
            1.0 - req.u.abs() / budget
        } else {
            1.0
        };
        let share = if req.strafe_axis {
            law.feel.strafe_share
        } else {
            1.0
        };
        let pushed = sign * share * req.drive * law.thrust * law.control * law.dt * rest;
        return if pushed * sign > req.want * sign {
            req.want
        } else {
            pushed
        };
    }
    if req.u * sign >= req.want * sign {
        return req.want + toward_zero(req.u - req.want, law.shed * law.control * law.dt);
    }
    if req.strafe_axis {
        let pushed = req.u + sign * law.feel.strafe_share * req.drive * law.thrust * law.control * law.dt;
        return if pushed * sign > req.want * sign {
            req.want
        } else {
            pushed
        };
    }
    let pushed = req.u + sign * req.drive * law.thrust * law.control * law.dt - drag;
    if pushed * sign > req.want * sign {
        req.want
    } else {
        pushed
    }
}

fn quad_drag(u: f32, limit: f32, thrust: f32) -> f32 {
    if limit > 0.0 {
        thrust * u * u.abs() / (limit * limit)
    } else {
        0.0
    }
}

fn omega_at(motion: &SpecMotion, speed: f32) -> f32 {
    let frac = if motion.forward_speed > 0.0 {
        det_min(speed / motion.forward_speed, 1.0)
    } else {
        0.0
    };
    motion.yaw_at_rest + (motion.yaw_at_speed - motion.yaw_at_rest) * frac
}

fn omega_blend(motion: &SpecMotion, frac: f32) -> f32 {
    let frac = det_clamp(frac, 0.0, 1.0);
    motion.yaw_at_rest + (motion.yaw_at_speed - motion.yaw_at_rest) * frac
}

fn jet_accel<M: DetMath>(math: &M, motion: &SpecMotion, feel: &SpecFeel, clearance: f32) -> f32 {
    let fade = if feel.jump_fade_per_ride {
        feel.jump_fade_m * motion.ride
    } else {
        feel.jump_fade_m
    };
    if fade <= 0.0 {
        return 0.0;
    }
    feel.jump_gain * motion.jump_accel * math.exp_neg_taylor((clearance - motion.ride) / fade)
}

fn burn_ticks(n: f32) -> u8 {
    let n = det_clamp(n + 0.5, 0.0, 255.0);
    n as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_phys_core::{PinnedLibm, PortableTrig};

    use crate::tick::tick_dt;

    fn at_ride() -> SpecState {
        let mut s = SpecState::default();
        s.position[1] = SpecMotion::REGIA.ride;
        s
    }

    fn flat_full_throttle() -> (SpecParams, SpecState, SpecInput, SpecGround) {
        let params = SpecParams::REGIA;
        let state = at_ride();
        let input = SpecInput {
            throttle: 1.0,
            ..SpecInput::default()
        };
        (params, state, input, SpecGround::LEVEL)
    }

    #[test]
    fn one_tick_of_thrust_matches_the_closed_form() {
        let (params, mut state, input, ground) = flat_full_throttle();
        let dt = tick_dt();
        step_spec(&PinnedLibm, &params, &mut state, &input, &ground, dt);
        let thrust = params.motion.thrust_accel;
        let uf = thrust * dt;
        assert_eq!(state.velocity[2].to_bits(), uf.to_bits());
        assert_eq!(state.position[2].to_bits(), (uf * dt).to_bits());
        assert_eq!(state.velocity[0].to_bits(), 0.0_f32.to_bits());
        assert_eq!(state.velocity[1].to_bits(), 0.0_f32.to_bits());
        assert_eq!(state.position[1].to_bits(), params.motion.ride.to_bits());
        assert_eq!(state.heading_x.to_bits(), 0.0_f32.to_bits());
        assert_eq!(state.heading_z.to_bits(), 1.0_f32.to_bits());
    }

    #[test]
    fn providers_agree_because_the_taylor_hooks_ignore_sin_and_exp() {
        let (params, state, mut input, ground) = flat_full_throttle();
        input.turn = 1.0;
        input.jump = true;
        let mut a = state;
        let mut b = state;
        let dt = tick_dt();
        for _ in 0..30 {
            step_spec(&PinnedLibm, &params, &mut a, &input, &ground, dt);
            step_spec(&PortableTrig, &params, &mut b, &input, &ground, dt);
        }
        assert_eq!(a.position.map(f32::to_bits), b.position.map(f32::to_bits));
        assert_eq!(a.velocity.map(f32::to_bits), b.velocity.map(f32::to_bits));
        assert_eq!(a.heading_x.to_bits(), b.heading_x.to_bits());
        assert_eq!(a.heading_z.to_bits(), b.heading_z.to_bits());
        assert_eq!(a.yaw_rate.to_bits(), b.yaw_rate.to_bits());
    }

    #[test]
    fn two_runs_match_bit_for_bit() {
        let (params, state, input, ground) = flat_full_throttle();
        let mut a = state;
        let mut b = state;
        let dt = tick_dt();
        for _ in 0..40 {
            step_spec(&PortableTrig, &params, &mut a, &input, &ground, dt);
            step_spec(&PortableTrig, &params, &mut b, &input, &ground, dt);
        }
        assert_eq!(a.velocity[2].to_bits(), b.velocity[2].to_bits());
        assert_eq!(a.position[2].to_bits(), b.position[2].to_bits());
    }

    #[test]
    fn held_jump_adds_the_jet_every_tick_and_the_old_impulse_does_not() {
        let (mut params, mut state, mut input, ground) = flat_full_throttle();
        // Vertical drag of the new speed is a separate term. Zero it so the first tick is the jet.
        params.feel.quadratic_drag = 0.0;
        input.throttle = 0.0;
        input.jump = true;
        let dt = tick_dt();
        step_spec(&PinnedLibm, &params, &mut state, &input, &ground, dt);
        let once = params.motion.jump_accel * dt;
        assert_eq!(state.velocity[1].to_bits(), once.to_bits());
        assert!(state.airborne && state.jumping && !state.jump_armed);
        step_spec(&PinnedLibm, &params, &mut state, &input, &ground, dt);
        assert!(state.velocity[1] > once);

        let mut hull = super::super::HoverState::default();
        super::super::apply_jump(&mut hull, &super::super::HoverParams::DEFAULT_HULL);
        let impulse = hull.vertical_vel;
        super::super::apply_jump(&mut hull, &super::super::HoverParams::DEFAULT_HULL);
        assert_eq!(hull.vertical_vel.to_bits(), impulse.to_bits());
        assert!(impulse > 1.0);
    }

    #[test]
    fn out_of_range_falls_at_gravity_and_scales_thrust_by_air_control() {
        let (mut params, mut state, input, ground) = flat_full_throttle();
        params.feel.quadratic_drag = 0.0;
        state.position[1] = params.motion.ride * params.feel.range_factor + 1.0;
        let dt = tick_dt();
        step_spec(&PinnedLibm, &params, &mut state, &input, &ground, dt);
        let scaled = params.feel.air_control * params.motion.thrust_accel * dt;
        assert_eq!(state.velocity[2].to_bits(), scaled.to_bits());
        assert_eq!(state.velocity[1].to_bits(), (-params.feel.gravity * dt).to_bits());

        let mut hull = super::super::HoverState {
            altitude: 20.0,
            ..super::super::HoverState::default()
        };
        super::super::step(
            &super::super::HoverParams::DEFAULT_HULL,
            &mut hull,
            &[1.0, 0.0, 0.0],
            0.0,
            dt,
        );
        assert!(
            hull.velocity[2] > scaled * 3.0,
            "the existing step has no air-control scale: {} vs {scaled}",
            hull.velocity[2]
        );
    }

    #[test]
    fn no_pull_false_pulls_harder_than_gravity_and_clearance_rate_damps() {
        let (mut params, mut state, mut input, mut ground) = flat_full_throttle();
        params.feel.no_pull = false;
        params.feel.quadratic_drag = 0.0;
        state.position[1] = params.motion.ride + 0.5;
        input.throttle = 0.0;
        let dt = tick_dt();
        step_spec(&PinnedLibm, &params, &mut state, &input, &ground, dt);
        let k_err = params.feel.omega * params.feel.omega * (params.motion.ride - (params.motion.ride + 0.5));
        assert_eq!(state.velocity[1].to_bits(), (k_err * dt).to_bits());
        assert!(k_err < -params.feel.gravity);

        let (mut params, mut state, _, _) = flat_full_throttle();
        params.feel.quadratic_drag = 0.0;
        params.feel.coast_stop = 0.0;
        params.feel.coast_stop_side = 0.0;
        ground.slope_x = 1.0;
        state.velocity[0] = 2.0;
        let coast = SpecInput::default();
        step_spec(&PinnedLibm, &params, &mut state, &coast, &ground, dt);
        // c = 2 * zeta * omega = 10. rate = vy - slope_x * vx = -2, so -c * rate = 20.
        let expected = 20.0 * dt;
        assert_eq!(state.velocity[1].to_bits(), expected.to_bits());
    }

    #[test]
    fn a_steep_slope_slides_and_a_gentle_one_is_held_by_coast_friction() {
        let (params, state, _, mut ground) = flat_full_throttle();
        ground.normal = [0.8, 0.6, 0.0];
        let mut steep = state;
        let dt = tick_dt();
        let coast = SpecInput::default();
        step_spec(&PinnedLibm, &params, &mut steep, &coast, &ground, dt);
        let gain = params.feel.gravity * params.feel.slope_gravity * 0.8 * dt;
        assert_eq!(steep.velocity[0].to_bits(), gain.to_bits());

        ground.normal = [0.28, 0.96, 0.0];
        let mut gentle = state;
        step_spec(&PinnedLibm, &params, &mut gentle, &coast, &ground, dt);
        assert_eq!(gentle.velocity[0].to_bits(), 0.0_f32.to_bits());
        assert_eq!(gentle.velocity[2].to_bits(), 0.0_f32.to_bits());
    }

    #[test]
    fn heading_rotates_by_the_small_angle_polynomial() {
        let (mut params, mut state, input, ground) = flat_full_throttle();
        params.motion.yaw_response = 0.0;
        params.motion.yaw_decay = 0.0;
        state.yaw_rate = 0.2;
        let mut coast = input;
        coast.throttle = 0.0;
        let dt = tick_dt();
        step_spec(&PinnedLibm, &params, &mut state, &coast, &ground, dt);
        let (s, c) = regia_phys_core::portable::sin_cos_small(0.2 * dt);
        let (hx, hz) = normalize_xz(c * 0.0 + s * 1.0, c * 1.0 - s * 0.0);
        assert_eq!(state.heading_x.to_bits(), hx.to_bits());
        assert_eq!(state.heading_z.to_bits(), hz.to_bits());
        assert_eq!(state.yaw_rate.to_bits(), 0.2_f32.to_bits());
        assert_ne!(s.to_bits(), (0.2 * dt).to_bits());
    }

    #[test]
    fn from_odf_applies_factors_and_drops_the_unused_drag_keys() {
        let mut odf = SpecOdf::REGIA;
        odf.thrust_accel = 10.0;
        odf.brake_accel = 8.0;
        odf.drag_full = 99.0;
        odf.ride = 2.0;
        let mut feel = SpecFeel::REGIA;
        feel.thrust_factor = 2.0;
        feel.brake_factor = 3.0;
        feel.shed_factor = 0.5;
        feel.rest_height = 1.5;
        let params = from_odf(&odf, &feel).expect("valid");
        assert_eq!(params.motion.thrust_accel.to_bits(), 20.0_f32.to_bits());
        assert_eq!(params.motion.brake_accel.to_bits(), 24.0_f32.to_bits());
        assert_eq!(params.motion.shed_accel.to_bits(), 4.0_f32.to_bits());
        assert_eq!(params.motion.ride.to_bits(), 3.0_f32.to_bits());
        odf.ride = 0.0;
        feel.rest_height = 1.0;
        let stopped = from_odf(&odf, &feel).expect("zero ride");
        assert_eq!(stopped.motion.brake_accel.to_bits(), 8.0_f32.to_bits());
        assert_eq!(stopped.motion.shed_accel.to_bits(), 8.0_f32.to_bits());
        odf.forward_speed = -1.0;
        assert_eq!(
            from_odf(&odf, &feel).expect_err("negative forward speed").reason,
            "negative"
        );
    }

    #[test]
    fn a_zero_ride_jump_is_one_impulse() {
        let (mut params, mut state, mut input, ground) = flat_full_throttle();
        params.feel.quadratic_drag = 0.0;
        params.motion.ride = 0.0;
        input.throttle = 0.0;
        input.jump = true;
        let dt = tick_dt();
        step_spec(&PinnedLibm, &params, &mut state, &input, &ground, dt);
        let kick = params.motion.jump_accel * params.feel.impulse_time;
        // Gravity still acts on the same tick.
        let vy = kick - params.feel.gravity * dt;
        assert_eq!(state.velocity[1].to_bits(), vy.to_bits());
        step_spec(&PinnedLibm, &params, &mut state, &input, &ground, dt);
        assert!(!state.airborne);
        assert!(state.velocity[1] < vy);
    }

    #[test]
    fn a_bad_dt_and_a_non_finite_position_do_not_write() {
        let (params, state, input, ground) = flat_full_throttle();
        let mut held = state;
        step_spec(&PinnedLibm, &params, &mut held, &input, &ground, 0.0);
        assert_eq!(held.position, state.position);
        held.position[0] = f32::NAN;
        step_spec(&PinnedLibm, &params, &mut held, &input, &ground, tick_dt());
        assert!(held.position[0].is_nan());
    }

    #[test]
    fn feel_script_stays_inside_the_limits() {
        let params = SpecParams::REGIA;
        let mut state = at_ride();
        let ground = SpecGround::LEVEL;
        let dt = tick_dt();
        let throttle = SpecInput {
            throttle: 1.0,
            ..SpecInput::default()
        };
        for _ in 0..120 {
            step_spec(&PinnedLibm, &params, &mut state, &throttle, &ground, dt);
        }
        let top = state.velocity[2];
        assert!(top > 5.0 && top < params.motion.forward_speed, "{top}");
        let coast = SpecInput::default();
        for _ in 0..120 {
            step_spec(&PinnedLibm, &params, &mut state, &coast, &ground, dt);
        }
        assert!(state.velocity[2] < top);
        let mut jump = at_ride();
        let held = SpecInput {
            jump: true,
            ..SpecInput::default()
        };
        for _ in 0..20 {
            step_spec(&PinnedLibm, &params, &mut jump, &held, &ground, dt);
        }
        assert!(jump.position[1] > params.motion.ride);
        let mut turn = at_ride();
        turn.velocity[2] = 10.0;
        let steer = SpecInput {
            throttle: 1.0,
            turn: 1.0,
            ..SpecInput::default()
        };
        // Thirty ticks is still short of a quarter turn at the rest yaw limit, so heading x is the
        // sine of the accumulated angle and is still climbing.
        for _ in 0..30 {
            step_spec(&PinnedLibm, &params, &mut turn, &steer, &ground, dt);
        }
        assert!(turn.heading_x > 0.5, "{}", turn.heading_x);
        assert!(turn.heading_z > 0.0, "{}", turn.heading_z);
        assert!(
            turn.yaw_rate > 1.0 && turn.yaw_rate <= params.motion.yaw_at_rest,
            "{}",
            turn.yaw_rate
        );
    }
}
