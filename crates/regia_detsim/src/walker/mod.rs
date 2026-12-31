// SPDX-License-Identifier: MPL-2.0
//! The lockstep walking and flying character step.
//!
//! [`step`] is one fixed tick of a walking character: walk, run, crouch, braking, air control, the
//! coyote and jump-buffer windows, extra jumps, suit (jet) flight with a fuel tank, and the landing
//! speed of the last landing for the game's fall damage. It is a pure function of the parameters,
//! the world, the state, the input and `dt`; collision goes through a [`DetMover`], so the same step
//! runs on a flat floor ([`FlatMover`]), a height function ([`HeightfieldMover`]) or the world
//! geometry's capsule mover (`regia_world_geom`'s `walker_mover::GeomMover`, feature `stage_b`).
//!
//! Its rules are the framework character's (`regia_framework::character::step_character`), moved
//! onto the lockstep rules (ADR-8012 A-4): IEEE `f32` `+ - * /` in source order, `sqrt` and trig
//! through [`crate::math`], sign-sensitive min/max/clamp through [`crate::float`], arrays instead of
//! vector types, nothing allocated. A lockstep game's character runs it through the framework's
//! opt-in path (`regia_framework::character::step_character_lockstep`); a game without the
//! framework calls it directly.
//!
//! ```
//! use regia_detsim::site_physics::WorldPhysics;
//! use regia_detsim::walker::{self, FlatMover, WalkerInput, WalkerParams, WalkerState};
//!
//! let params = WalkerParams::default();
//! let world = WorldPhysics::EARTH;
//! let mover = FlatMover::new(0.0);
//! let mut state = WalkerState::standing(&params, [0.0, 0.0]);
//! let forward = WalkerInput { move_z: -1.0, ..WalkerInput::default() };
//! for _ in 0..60 {
//!     walker::step(&params, &world, &mover, &mut state, &forward, 1.0 / 60.0);
//! }
//! assert!(state.pos[2] < -4.0 && state.grounded);
//! ```

mod mover;
mod scenario;

#[cfg(test)]
mod tests;

pub use mover::{DetMover, FlatMover, HeightfieldMover, MoveOutcome};
pub use scenario::{WALKER_MIX_LOW_G, WalkerMix, WalkerRateModel, hash_walker, walker_mix_field};

use core::f32::consts::PI;
use core::fmt;

use crate::ballistic::map_g;
use crate::float::{det_clamp, det_max, det_min};
use crate::hover::jump_gravity;
use crate::lowg;
use crate::math;
use crate::site_physics::WorldPhysics;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use regia_phys_core::character::CharacterStep as CoreCharacterStep;
use regia_phys_core::hash::Mix;

/// Below this input length the stick counts as released (the framework character's 1e-3).
pub const INPUT_DEADZONE: f32 = 1.0e-3;

/// How a jump's launch speed is set.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum JumpRule {
    /// A fixed launch speed, m/s (the framework character's `jump_velocity`); the arc flies under
    /// the world's gravity times `gravity_scale`.
    Velocity(f32),
    /// The suit jump of [`crate::lowg`]: the launch speed is [`lowg::jump_velocity`] for this Earth
    /// apex (metres) on the world's gravity and low-g mode, and the arc flies under
    /// [`crate::hover::jump_gravity`] times `gravity_scale`, so mode A keeps the Earth apex on every
    /// world and mode B flies the true arc (`lowg::arc_row_for` gives the same apex and hang time).
    Apex {
        /// The jump's apex on Earth, metres.
        earth_apex_m: f32,
    },
}

/// How the walker's facing (yaw) follows the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Facing {
    /// Turn towards the movement direction at `turn_rate` (the framework's `OrientToMovement`).
    #[default]
    Movement,
    /// Face [`WalkerInput::yaw`] (the controller's look yaw).
    Controller,
}

/// Suit (jet) flight: thrust while [`WalkerInput::fly_held`], from a tank that refills on the
/// ground. Original to Regia.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SuitFlight {
    /// Upward thrust, m/s² (gravity still pulls; the climb is `thrust - g`).
    /// Valid: 0 to 1000.
    pub thrust_m_s2: f32,
    /// Fastest climb under thrust, m/s.
    /// Valid: 0 to 1000.
    pub max_climb_m_s: f32,
    /// Seconds of thrust in a full tank.
    /// Valid: 0 to 3600.
    pub fuel_s: f32,
    /// Seconds a tank takes to refill from empty while standing on the ground (0: refills at once).
    /// Valid: 0 to 3600.
    pub recharge_s: f32,
    /// Scale the thrust by the air ([`lowg::air_thrust_scale`] of the world's air density and vacuum
    /// flag): fans or wings that need air. `false`: a rocket, the same thrust everywhere.
    pub atmosphere_driven: bool,
}

impl SuitFlight {
    /// A rocket pack: 15 m/s² of thrust, 5 m/s climb, 3 s of fuel, 4 s to refill, not air-driven.
    pub const ROCKET: SuitFlight = SuitFlight {
        thrust_m_s2: 15.0,
        max_climb_m_s: 5.0,
        fuel_s: 3.0,
        recharge_s: 4.0,
        atmosphere_driven: false,
    };
}

/// A walking character's settings, field for field the framework's `CharacterMovement` (the
/// mapping is on the book page "Lockstep walker"), plus the jump rule and suit flight.
///
/// The step never validates: call [`WalkerParams::validate`] when settings are loaded (a map, a
/// mod, a lobby message) and step [`WalkerParams::sanitized`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WalkerParams {
    /// Capsule radius, metres. Valid: above 0, at most 100.
    pub radius: f32,
    /// Half the capsule's cylinder, metres; tip to tip is `2 * (half_height + radius)` and a body at
    /// rest has its centre at `ground + radius + half_height`. Valid: 0 to 100.
    pub half_height: f32,
    /// Walk speed, m/s. Valid: 0 to 1000.
    pub max_walk_speed: f32,
    /// Run speed as a multiple of the walk speed. Valid: 0 to 100.
    pub sprint_speed_multiplier: f32,
    /// Ground acceleration, m/s². Valid: 0 to 10000.
    pub acceleration: f32,
    /// Braking with no input on the ground, m/s². Valid: 0 to 10000.
    pub braking_deceleration: f32,
    /// Share of the acceleration in the air (0 to 1 usual). Valid: 0 to 100.
    pub air_control: f32,
    /// The jump's launch speed rule.
    pub jump: JumpRule,
    /// Jumps before landing again (1 single, 2 double, 0 none).
    pub max_jumps: u8,
    /// Seconds after leaving the ground a ground jump is still accepted. Valid: 0 to 60.
    pub coyote_time: f32,
    /// Seconds a jump press waits for the ground. Valid: 0 to 60.
    pub jump_buffer_time: f32,
    /// Multiplier on the world's gravity (can be negative). Valid: -100 to 100.
    pub gravity_scale: f32,
    /// Steepest walkable ground, radians. Valid: 0 to π/2.
    pub max_slope_angle: f32,
    /// Highest rise stepped up without a jump, metres. Valid: 0 to 100.
    pub step_height: f32,
    /// Snap-down distance that keeps a walker on the ground downhill, metres. Valid: 0 to 100.
    pub snap_to_ground: f32,
    /// Half height while crouched, metres (at most `half_height`). Valid: 0 to 100.
    pub crouch_half_height: f32,
    /// Speed multiple while crouched. Valid: 0 to 100.
    pub crouch_speed_multiplier: f32,
    /// Fastest turn, rad/s. Valid: 0 to 10000.
    pub turn_rate: f32,
    /// What the facing follows.
    pub facing: Facing,
    /// Suit flight, or `None` for a walker that cannot fly.
    pub suit: Option<SuitFlight>,
}

impl WalkerParams {
    /// The framework character's defaults (`CharacterMovement::default()`): 0.3 m radius, 0.9 m half
    /// height, 6 m/s walk, 1.6x run, 20 m/s² acceleration, 30 m/s² braking, 0.3 air control, an
    /// 8 m/s jump, one jump, 0.15 s coyote and buffer windows, 45° slopes, 0.3 m steps, 0.5 m snap,
    /// 0.5 m crouch half height at half speed, 720°/s turns, no suit.
    pub const DEFAULT: WalkerParams = WalkerParams {
        radius: 0.3,
        half_height: 0.9,
        max_walk_speed: 6.0,
        sprint_speed_multiplier: 1.6,
        acceleration: 20.0,
        braking_deceleration: 30.0,
        air_control: 0.3,
        jump: JumpRule::Velocity(8.0),
        max_jumps: 1,
        coyote_time: 0.15,
        jump_buffer_time: 0.15,
        gravity_scale: 1.0,
        max_slope_angle: 0.785,
        step_height: 0.3,
        snap_to_ground: 0.5,
        crouch_half_height: 0.5,
        crouch_speed_multiplier: 0.5,
        turn_rate: 4.0 * PI,
        facing: Facing::Movement,
        suit: None,
    };

    /// `Ok` when every number is finite, not `-0.0` where the range starts at 0, and inside its
    /// documented range; otherwise the first bad field in declaration order.
    pub fn validate(&self) -> Result<(), WalkerParamsError> {
        for (field, value, lo, hi, lo_open) in self.ranges() {
            check(field, value, lo, hi, lo_open)?;
        }
        if self.crouch_half_height > self.half_height {
            return Err(WalkerParamsError {
                field: "crouch_half_height",
                kind: WalkerParamsErrorKind::OutOfRange,
                bits: self.crouch_half_height.to_bits(),
            });
        }
        Ok(())
    }

    /// The settings a step should run on: a NaN or infinite field takes the default's value (the
    /// suit's from [`SuitFlight::ROCKET`]), an out-of-range one the nearer bound (an open lower bound
    /// `0.001`), `-0.0` becomes `+0.0`, and the crouch half height is at most the half height. Valid
    /// settings come back bit for bit.
    #[must_use]
    pub fn sanitized(&self) -> WalkerParams {
        let d = WalkerParams::DEFAULT;
        let fix = |v: f32, fallback: f32, lo: f32, hi: f32, lo_open: bool| -> f32 {
            let v = if v.is_finite() { v } else { fallback };
            let lo = if lo_open { 0.001 } else { lo };
            det_clamp(v, lo, hi)
        };
        let jump = match self.jump {
            JumpRule::Velocity(v) => JumpRule::Velocity(fix(v, 8.0, -1000.0, 1000.0, false)),
            JumpRule::Apex { earth_apex_m } => JumpRule::Apex {
                earth_apex_m: fix(earth_apex_m, lowg::EARTH_JUMP_APEX_M, 0.0, 1000.0, false),
            },
        };
        let suit = self.suit.map(|s| {
            let r = SuitFlight::ROCKET;
            SuitFlight {
                thrust_m_s2: fix(s.thrust_m_s2, r.thrust_m_s2, 0.0, 1000.0, false),
                max_climb_m_s: fix(s.max_climb_m_s, r.max_climb_m_s, 0.0, 1000.0, false),
                fuel_s: fix(s.fuel_s, r.fuel_s, 0.0, 3600.0, false),
                recharge_s: fix(s.recharge_s, r.recharge_s, 0.0, 3600.0, false),
                atmosphere_driven: s.atmosphere_driven,
            }
        });
        let half_height = fix(self.half_height, d.half_height, 0.0, 100.0, false);
        WalkerParams {
            radius: fix(self.radius, d.radius, 0.0, 100.0, true),
            half_height,
            max_walk_speed: fix(self.max_walk_speed, d.max_walk_speed, 0.0, 1000.0, false),
            sprint_speed_multiplier: fix(
                self.sprint_speed_multiplier,
                d.sprint_speed_multiplier,
                0.0,
                100.0,
                false,
            ),
            acceleration: fix(self.acceleration, d.acceleration, 0.0, 10000.0, false),
            braking_deceleration: fix(
                self.braking_deceleration,
                d.braking_deceleration,
                0.0,
                10000.0,
                false,
            ),
            air_control: fix(self.air_control, d.air_control, 0.0, 100.0, false),
            jump,
            max_jumps: self.max_jumps,
            coyote_time: fix(self.coyote_time, d.coyote_time, 0.0, 60.0, false),
            jump_buffer_time: fix(self.jump_buffer_time, d.jump_buffer_time, 0.0, 60.0, false),
            gravity_scale: fix(self.gravity_scale, d.gravity_scale, -100.0, 100.0, false),
            max_slope_angle: fix(self.max_slope_angle, d.max_slope_angle, 0.0, PI / 2.0, false),
            step_height: fix(self.step_height, d.step_height, 0.0, 100.0, false),
            snap_to_ground: fix(self.snap_to_ground, d.snap_to_ground, 0.0, 100.0, false),
            crouch_half_height: det_min(
                fix(self.crouch_half_height, d.crouch_half_height, 0.0, 100.0, false),
                half_height,
            ),
            crouch_speed_multiplier: fix(
                self.crouch_speed_multiplier,
                d.crouch_speed_multiplier,
                0.0,
                100.0,
                false,
            ),
            turn_rate: fix(self.turn_rate, d.turn_rate, 0.0, 10000.0, false),
            facing: self.facing,
            suit,
        }
    }

    /// Every numeric field with its range: `(name, value, lo, hi, lo_open)`.
    fn ranges(&self) -> impl Iterator<Item = (&'static str, f32, f32, f32, bool)> {
        let (jump_name, jump_value, jump_lo) = match self.jump {
            JumpRule::Velocity(v) => ("jump.velocity", v, -1000.0),
            JumpRule::Apex { earth_apex_m } => ("jump.earth_apex_m", earth_apex_m, 0.0),
        };
        let base = [
            ("radius", self.radius, 0.0, 100.0, true),
            ("half_height", self.half_height, 0.0, 100.0, false),
            ("max_walk_speed", self.max_walk_speed, 0.0, 1000.0, false),
            (
                "sprint_speed_multiplier",
                self.sprint_speed_multiplier,
                0.0,
                100.0,
                false,
            ),
            ("acceleration", self.acceleration, 0.0, 10000.0, false),
            (
                "braking_deceleration",
                self.braking_deceleration,
                0.0,
                10000.0,
                false,
            ),
            ("air_control", self.air_control, 0.0, 100.0, false),
            (jump_name, jump_value, jump_lo, 1000.0, false),
            ("coyote_time", self.coyote_time, 0.0, 60.0, false),
            ("jump_buffer_time", self.jump_buffer_time, 0.0, 60.0, false),
            ("gravity_scale", self.gravity_scale, -100.0, 100.0, false),
            ("max_slope_angle", self.max_slope_angle, 0.0, PI / 2.0, false),
            ("step_height", self.step_height, 0.0, 100.0, false),
            ("snap_to_ground", self.snap_to_ground, 0.0, 100.0, false),
            ("crouch_half_height", self.crouch_half_height, 0.0, 100.0, false),
            (
                "crouch_speed_multiplier",
                self.crouch_speed_multiplier,
                0.0,
                100.0,
                false,
            ),
            ("turn_rate", self.turn_rate, 0.0, 10000.0, false),
        ];
        let suit = self.suit.map(|s| {
            [
                ("suit.thrust_m_s2", s.thrust_m_s2, 0.0, 1000.0, false),
                ("suit.max_climb_m_s", s.max_climb_m_s, 0.0, 1000.0, false),
                ("suit.fuel_s", s.fuel_s, 0.0, 3600.0, false),
                ("suit.recharge_s", s.recharge_s, 0.0, 3600.0, false),
            ]
        });
        base.into_iter().chain(suit.into_iter().flatten())
    }

    /// The launch speed of a jump on `world` (m/s).
    pub fn launch_speed(&self, world: &WorldPhysics) -> f32 {
        match self.jump {
            JumpRule::Velocity(v) => v,
            JumpRule::Apex { earth_apex_m } => lowg::jump_velocity_in(world, earth_apex_m),
        }
    }
}

impl Default for WalkerParams {
    fn default() -> Self {
        WalkerParams::DEFAULT
    }
}

/// Why a [`WalkerParams`] is invalid. [`WalkerParamsErrorKind::code`] is the protocol code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WalkerParamsErrorKind {
    /// NaN or infinite (`not_finite`).
    NotFinite,
    /// `-0.0` where the range starts at 0 (`negative_zero`).
    NegativeZero,
    /// Outside the field's documented range, or a crouch half height above the half height
    /// (`out_of_range`).
    OutOfRange,
}

impl WalkerParamsErrorKind {
    /// The error code: lowercase ascii, documented in `book/agents/det-walker.md`.
    pub const fn code(self) -> &'static str {
        match self {
            WalkerParamsErrorKind::NotFinite => "not_finite",
            WalkerParamsErrorKind::NegativeZero => "negative_zero",
            WalkerParamsErrorKind::OutOfRange => "out_of_range",
        }
    }
}

/// The first invalid field of a [`WalkerParams`], in declaration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkerParamsError {
    /// The field's name (`"radius"`, `"jump.velocity"`, `"suit.fuel_s"`, ...).
    pub field: &'static str,
    /// What is wrong with it.
    pub kind: WalkerParamsErrorKind,
    /// The value's raw bits (`f32::to_bits`).
    pub bits: u32,
}

impl fmt::Display for WalkerParamsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: walker field `{}` = {} (bits {:#010x})",
            self.kind.code(),
            self.field,
            f32::from_bits(self.bits),
            self.bits
        )
    }
}

impl std::error::Error for WalkerParamsError {}

fn check(field: &'static str, v: f32, lo: f32, hi: f32, lo_open: bool) -> Result<(), WalkerParamsError> {
    let kind = if !v.is_finite() {
        Some(WalkerParamsErrorKind::NotFinite)
    } else if lo == 0.0 && v.to_bits() == (-0.0_f32).to_bits() {
        Some(WalkerParamsErrorKind::NegativeZero)
    } else if v < lo || v > hi || (lo_open && v <= lo) {
        Some(WalkerParamsErrorKind::OutOfRange)
    } else {
        None
    };
    match kind {
        Some(kind) => Err(WalkerParamsError {
            field,
            kind,
            bits: v.to_bits(),
        }),
        None => Ok(()),
    }
}

/// The walker's movement mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum WalkerMode {
    /// On walkable ground.
    #[default]
    Walking,
    /// In the air (a jump, a fall, a slide down ground too steep to stand on).
    Falling,
    /// In the air under suit thrust this tick.
    Flying,
}

impl WalkerMode {
    /// The mode's name: `"walking"`, `"falling"` or `"flying"`.
    pub const fn name(self) -> &'static str {
        match self {
            WalkerMode::Walking => "walking",
            WalkerMode::Falling => "falling",
            WalkerMode::Flying => "flying",
        }
    }
}

/// A walker's state between ticks. Every word is part of the sim: hash all of them (the golden
/// `walker_mix` does), and keep them in snapshots.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WalkerState {
    /// Capsule centre, world metres (the standing capsule's, also while crouched).
    pub pos: [f32; 3],
    /// Velocity, m/s, relative to the ground it stands on.
    pub vel: [f32; 3],
    /// Facing, radians in `(-π, π]`; 0 faces -Z, `π/2` faces -X.
    pub yaw: f32,
    /// On walkable ground after the last tick.
    pub grounded: bool,
    /// The ground's unit normal after the last tick (`[0, 1, 0]` in the air).
    pub ground_normal: [f32; 3],
    /// The ground's own velocity under the walker (a moving platform), m/s; zero in the air.
    pub ground_velocity: [f32; 3],
    /// The capsule is crouched (stays so while a roof leaves no room to stand).
    pub crouched: bool,
    /// Jumps used since the last landing.
    pub jumps_used: u8,
    /// Seconds of the coyote window left.
    pub coyote_left: f32,
    /// Seconds a buffered jump press still waits.
    pub buffer_left: f32,
    /// Seconds of suit fuel left.
    pub fuel_left: f32,
    /// The downward speed of the last landing, m/s (0 until the first landing): what a game's fall
    /// damage reads.
    pub landed_speed: f32,
    /// In a jump's arc (from launch to landing or thrust): a [`JumpRule::Apex`] arc flies under the
    /// jump gravity.
    pub jumping: bool,
    /// The movement mode after the last tick.
    pub mode: WalkerMode,
}

impl Default for WalkerState {
    fn default() -> Self {
        WalkerState {
            pos: [0.0; 3],
            vel: [0.0; 3],
            yaw: 0.0,
            grounded: false,
            ground_normal: [0.0, 1.0, 0.0],
            ground_velocity: [0.0; 3],
            crouched: false,
            jumps_used: 0,
            coyote_left: 0.0,
            buffer_left: 0.0,
            fuel_left: 0.0,
            landed_speed: 0.0,
            jumping: false,
            mode: WalkerMode::Falling,
        }
    }
}

impl WalkerState {
    /// A walker at rest with its feet at `y = 0` over `xz`, grounded, a full suit tank.
    pub fn standing(params: &WalkerParams, xz: [f32; 2]) -> WalkerState {
        WalkerState::at(params, [xz[0], params.radius + params.half_height, xz[1]], true)
    }

    /// A walker at rest with its capsule centre at `pos`, `grounded` as given, a full suit tank.
    pub fn at(params: &WalkerParams, pos: [f32; 3], grounded: bool) -> WalkerState {
        WalkerState {
            pos,
            grounded,
            fuel_left: params.suit.map_or(0.0, |s| s.fuel_s),
            mode: if grounded {
                WalkerMode::Walking
            } else {
                WalkerMode::Falling
            },
            ..WalkerState::default()
        }
    }

    /// True when every float word is finite.
    pub fn is_finite(&self) -> bool {
        self.pos.iter().all(|v| v.is_finite())
            && self.vel.iter().all(|v| v.is_finite())
            && self.ground_normal.iter().all(|v| v.is_finite())
            && self.ground_velocity.iter().all(|v| v.is_finite())
            && self.yaw.is_finite()
            && self.coyote_left.is_finite()
            && self.buffer_left.is_finite()
            && self.fuel_left.is_finite()
            && self.landed_speed.is_finite()
    }
}

/// One tick's input. A NaN or infinite axis reads as 0, a NaN or infinite yaw as the current one.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WalkerInput {
    /// Desired move along world X, -1 to 1 (the stick is clamped to length 1).
    pub move_x: f32,
    /// Desired move along world Z, -1 to 1 (-1 is "forward" at yaw 0).
    pub move_z: f32,
    /// The controller's look yaw, radians (read when [`WalkerParams::facing`] is
    /// [`Facing::Controller`]).
    pub yaw: f32,
    /// Run.
    pub sprint: bool,
    /// Crouch (held).
    pub crouch: bool,
    /// The jump button went down this tick (an edge, not a hold).
    pub jump_pressed: bool,
    /// The suit's thrust button is held.
    pub fly_held: bool,
}

/// What one [`step`] did, for the game's events (sounds, fall damage, effects).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WalkerReport {
    /// `dt` was not finite and positive: nothing moved.
    pub skipped: bool,
    /// The state held a NaN or infinite word on entry: its velocities and timers were reset to rest
    /// (the position too, to the origin, if it was not finite) before the step.
    pub recovered: bool,
    /// A jump launched this tick.
    pub jumped: bool,
    /// The walker landed this tick; [`WalkerState::landed_speed`] holds the impact speed.
    pub landed: bool,
    /// The suit thrust this tick.
    pub thrusting: bool,
    /// The capsule's top hit a ceiling.
    pub ceiling_hit: bool,
}

/// One fixed tick of a walker (see the module docs). `params` should be [`WalkerParams::sanitized`];
/// `world` is the match's world. The mover owns collision, the step owns everything else.
///
/// Guards: a `dt` that is not finite and positive changes nothing (`skipped`); a NaN or infinite
/// input axis reads 0; a state with a NaN or infinite word is reset to rest first (`recovered`); a
/// move that comes out non-finite keeps the previous position and stops the walker.
pub fn step<M: DetMover + ?Sized>(
    params: &WalkerParams,
    world: &WorldPhysics,
    mover: &M,
    state: &mut WalkerState,
    input: &WalkerInput,
    dt: f32,
) -> WalkerReport {
    let mut report = WalkerReport::default();
    if !(dt.is_finite() && dt > 0.0) {
        report.skipped = true;
        return report;
    }
    if !state.is_finite() {
        recover(params, state);
        report.recovered = true;
    }
    let finite_or = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
    let move_x = finite_or(input.move_x, 0.0);
    let move_z = finite_or(input.move_z, 0.0);
    let look_yaw = finite_or(input.yaw, state.yaw);

    let pos = state.pos;
    let mut vel = state.vel;
    let was_grounded = state.grounded;
    let previous_ground_velocity = state.ground_velocity;
    let mut mode = state.mode;

    // --- Crouch: a shorter capsule with its bottom where the standing one's is ---------------
    let crouch_drop = det_max(params.half_height - det_max(params.crouch_half_height, 0.0), 0.0);
    if input.crouch && crouch_drop > 0.0 {
        state.crouched = true;
    } else if state.crouched {
        let crouched_center = [pos[0], pos[1] - crouch_drop, pos[2]];
        state.crouched = crouch_drop > 0.0
            && !mover.has_headroom(
                crouched_center,
                params.radius,
                params.crouch_half_height,
                2.0 * crouch_drop,
            );
    }
    let (sweep_half_height, sweep_drop) = if state.crouched {
        (det_max(params.crouch_half_height, 0.0), crouch_drop)
    } else {
        (params.half_height, 0.0)
    };

    // --- Timers -------------------------------------------------------------------------------
    state.coyote_left = det_max(state.coyote_left - dt, 0.0);
    state.buffer_left = det_max(state.buffer_left - dt, 0.0);
    if was_grounded {
        state.coyote_left = params.coyote_time;
        state.jumps_used = 0;
    }
    if input.jump_pressed {
        state.buffer_left = params.jump_buffer_time;
    }

    // --- Jump (coyote window, buffer window, extra jumps) ---------------------------------------
    let grounded_or_coyote = was_grounded || state.coyote_left > 0.0;
    if !grounded_or_coyote && state.jumps_used == 0 {
        // Walked off a ledge and the coyote window closed: only the air jumps remain.
        state.jumps_used = 1;
    }
    let has_extra_jumps = state.jumps_used > 0 && state.jumps_used < params.max_jumps;
    let wants_jump = input.jump_pressed || state.buffer_left > 0.0;
    if params.max_jumps > 0 && wants_jump && (grounded_or_coyote || has_extra_jumps) {
        vel[1] = params.launch_speed(world);
        state.buffer_left = 0.0;
        state.jumps_used = state.jumps_used.saturating_add(1);
        state.grounded = false;
        state.coyote_left = 0.0;
        state.jumping = true;
        mode = WalkerMode::Falling;
        report.jumped = true;
    }

    // --- Horizontal velocity --------------------------------------------------------------------
    let max_speed = if state.crouched || input.crouch {
        params.max_walk_speed * params.crouch_speed_multiplier
    } else if input.sprint {
        params.max_walk_speed * params.sprint_speed_multiplier
    } else {
        params.max_walk_speed
    };
    let stick_len = math::sqrt(move_x * move_x + move_z * move_z);
    let (dir_x, dir_z) = if stick_len > 1.0 {
        (move_x / stick_len, move_z / stick_len)
    } else {
        (move_x, move_z)
    };
    let input_mag = det_min(stick_len, 1.0);
    let airborne = !state.grounded;
    let accel = if airborne {
        params.acceleration * params.air_control
    } else {
        params.acceleration
    };
    let (hx, hz) = (vel[0], vel[2]);
    let (nhx, nhz) = if input_mag > INPUT_DEADZONE {
        let (desired_x, desired_z) = (dir_x * max_speed, dir_z * max_speed);
        let (dvx, dvz) = (desired_x - hx, desired_z - hz);
        let dv_len = math::sqrt(dvx * dvx + dvz * dvz);
        if dv_len < accel * dt {
            (desired_x, desired_z)
        } else {
            (hx + dvx / dv_len * accel * dt, hz + dvz / dv_len * accel * dt)
        }
    } else {
        let brake = if airborne {
            0.0
        } else {
            params.braking_deceleration
        };
        let h_len = math::sqrt(hx * hx + hz * hz);
        if h_len < brake * dt {
            (0.0, 0.0)
        } else if h_len > 0.0 {
            (hx - hx / h_len * brake * dt, hz - hz / h_len * brake * dt)
        } else {
            (hx, hz)
        }
    };
    vel[0] = nhx;
    vel[2] = nhz;

    // --- Vertical: suit thrust, then gravity ------------------------------------------------------
    let g = map_g(world.gravity_m_s2);
    let fall_g = if state.jumping && matches!(params.jump, JumpRule::Apex { .. }) {
        jump_gravity(g) * params.gravity_scale
    } else {
        g * params.gravity_scale
    };
    let thrust = match params.suit {
        Some(suit) if input.fly_held && state.fuel_left > 0.0 => {
            let scale = if suit.atmosphere_driven {
                lowg::air_thrust_scale(world.air_density_kg_m3, world.vacuum)
            } else {
                1.0
            };
            suit.thrust_m_s2 * scale
        }
        _ => 0.0,
    };
    if thrust > 0.0 {
        let max_climb = params.suit.map_or(0.0, |s| s.max_climb_m_s);
        vel[1] += (thrust - g * params.gravity_scale) * dt;
        if vel[1] > max_climb {
            vel[1] = max_climb;
        }
        state.fuel_left = det_max(state.fuel_left - dt, 0.0);
        state.jumping = false;
        state.grounded = false;
        mode = WalkerMode::Flying;
        report.thrusting = true;
    } else {
        vel[1] -= fall_g * dt;
        if state.grounded && vel[1] < 0.0 {
            vel[1] = 0.0;
        }
        if mode == WalkerMode::Flying {
            mode = WalkerMode::Falling;
        }
    }

    // --- Move through the mover -------------------------------------------------------------------
    let delta = [vel[0] * dt, vel[1] * dt, vel[2] * dt];
    let out = mover.move_capsule(
        [pos[0], pos[1] - sweep_drop, pos[2]],
        params.radius,
        sweep_half_height,
        delta,
        params.max_slope_angle,
        params.step_height,
        params.snap_to_ground,
    );
    let mut new_pos = [out.pos[0], out.pos[1] + sweep_drop, out.pos[2]];
    report.ceiling_hit = out.ceiling_hit;

    // --- Achieved velocity, ceiling, moving ground ---------------------------------------------
    let carried = [
        out.ground_velocity[0] * dt,
        out.ground_velocity[1] * dt,
        out.ground_velocity[2] * dt,
    ];
    let achieved = [
        new_pos[0] - pos[0] - carried[0],
        new_pos[1] - pos[1] - carried[1],
        new_pos[2] - pos[2] - carried[2],
    ];
    let intended_len2 = delta[0] * delta[0] + delta[2] * delta[2];
    let n = out.ground_normal;
    let n_len = math::sqrt(n[0] * n[0] + n[1] * n[1] + n[2] * n[2]);
    let slope_cos = if n_len > 0.0 {
        det_clamp(n[1] / n_len, 0.0, 1.0)
    } else {
        0.0
    };
    let achieved_h = math::sqrt(achieved[0] * achieved[0] + achieved[2] * achieved[2]);
    if was_grounded
        && out.grounded
        && intended_len2 > 1.0e-10
        && achieved_h < 0.9 * slope_cos * slope_cos * math::sqrt(intended_len2)
    {
        // A wall: the speed is what the move achieved.
        vel[0] = achieved[0] / dt;
        vel[2] = achieved[2] / dt;
    } else if !out.grounded && delta[1] < 0.0 && achieved[1] > delta[1] + 1.0e-6 {
        // Ground too steep to stand on held the fall: the walker slides at the speed it achieved.
        vel = [achieved[0] / dt, achieved[1] / dt, achieved[2] / dt];
    }
    if out.ceiling_hit && vel[1] > 0.0 {
        vel[1] = 0.0;
    }
    let ground_velocity = if out.grounded {
        out.ground_velocity
    } else {
        [0.0; 3]
    };
    if was_grounded && !out.grounded {
        // Left the ground: keep the platform's motion.
        vel[0] += previous_ground_velocity[0];
        vel[1] += previous_ground_velocity[1];
        vel[2] += previous_ground_velocity[2];
    } else if !was_grounded && out.grounded {
        vel[0] -= ground_velocity[0];
        vel[2] -= ground_velocity[2];
    }

    // --- Landing and mode ---------------------------------------------------------------------------
    let landed = !was_grounded && out.grounded;
    if landed {
        state.landed_speed = det_max(-vel[1], 0.0);
        report.landed = true;
    }
    if out.grounded {
        if vel[1] < 0.0 {
            vel[1] = 0.0;
        }
        mode = WalkerMode::Walking;
        state.jumping = false;
        if let Some(suit) = params.suit
            && !report.thrusting
        {
            state.fuel_left = if suit.recharge_s > 0.0 {
                det_min(state.fuel_left + dt * suit.fuel_s / suit.recharge_s, suit.fuel_s)
            } else {
                suit.fuel_s
            };
        }
    } else if mode == WalkerMode::Walking {
        mode = WalkerMode::Falling;
    }

    if !(vel.iter().all(|v| v.is_finite()) && new_pos.iter().all(|v| v.is_finite())) {
        vel = [0.0; 3];
        new_pos = pos;
    }

    // --- Facing -------------------------------------------------------------------------------------
    state.yaw = match params.facing {
        Facing::Movement if input_mag > INPUT_DEADZONE => {
            let target = math::atan2(-dir_x, -dir_z);
            let diff = wrap_angle(target - state.yaw);
            let max_turn = params.turn_rate * dt;
            wrap_angle(state.yaw + det_clamp(diff, -max_turn, max_turn))
        }
        Facing::Movement => state.yaw,
        Facing::Controller => wrap_angle(look_yaw),
    };

    state.pos = new_pos;
    state.vel = vel;
    state.grounded = out.grounded;
    state.ground_normal = if out.grounded {
        out.ground_normal
    } else {
        [0.0, 1.0, 0.0]
    };
    state.ground_velocity = ground_velocity;
    state.mode = mode;
    report
}

/// Puts a poisoned state back to rest: zero velocities and timers, the ground flags cleared, the
/// position kept when it is finite (the origin otherwise), a full tank.
fn recover(params: &WalkerParams, state: &mut WalkerState) {
    let pos = if state.pos.iter().all(|v| v.is_finite()) {
        state.pos
    } else {
        [0.0; 3]
    };
    let yaw = if state.yaw.is_finite() {
        wrap_angle(state.yaw)
    } else {
        0.0
    };
    *state = WalkerState {
        yaw,
        crouched: state.crouched,
        ..WalkerState::at(params, pos, false)
    };
}

/// Angle magnitude from which [`wrap_angle`] answers 0: `2^26` radians (about ten million turns).
/// From here neighbouring `f32`s are 8 rad apart, more than a turn, so no phase is left; higher up
/// one turn is below the ulp and subtracting it changes nothing.
const WRAP_ANGLE_LIMIT: f32 = 67_108_864.0;

/// `a` wrapped into `(-π, π]`. A non-finite `a` comes back as is; a finite one of `2^26` radians or
/// more, either sign, has no phase left and reads 0.
pub fn wrap_angle(a: f32) -> f32 {
    if !a.is_finite() {
        return a;
    }
    if a.abs() >= WRAP_ANGLE_LIMIT {
        return 0.0;
    }
    let mut a = a;
    if a > PI || a <= -PI {
        let turns = (a / (2.0 * PI)) as i64 as f32;
        a -= turns * 2.0 * PI;
    }
    while a > PI {
        a -= 2.0 * PI;
    }
    while a <= -PI {
        a += 2.0 * PI;
    }
    a
}

impl StateHash for WalkerState {
    /// Every word, in field order (the order [`hash_walker`] reads them).
    fn hash_into(&self, mix: &mut Mix) {
        self.pos.hash_into(mix);
        self.vel.hash_into(mix);
        self.yaw.hash_into(mix);
        self.grounded.hash_into(mix);
        self.ground_normal.hash_into(mix);
        self.ground_velocity.hash_into(mix);
        self.crouched.hash_into(mix);
        self.jumps_used.hash_into(mix);
        self.coyote_left.hash_into(mix);
        self.buffer_left.hash_into(mix);
        self.fuel_left.hash_into(mix);
        self.landed_speed.hash_into(mix);
        self.jumping.hash_into(mix);
        (self.mode as u8).hash_into(mix);
    }
}

fn save_f3(w: &mut DetWriter, v: [f32; 3]) {
    for x in v {
        w.f32(x);
    }
}

fn load_f3(r: &mut DetReader<'_>) -> Result<[f32; 3], DetStateError> {
    Ok([r.f32()?, r.f32()?, r.f32()?])
}

impl DetState for WalkerState {
    const STATE_TAG: [u8; 8] = *b"dswalkst";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        save_f3(w, self.pos);
        save_f3(w, self.vel);
        w.f32(self.yaw);
        w.bool(self.grounded);
        save_f3(w, self.ground_normal);
        save_f3(w, self.ground_velocity);
        w.bool(self.crouched);
        w.u8(self.jumps_used);
        w.f32(self.coyote_left);
        w.f32(self.buffer_left);
        w.f32(self.fuel_left);
        w.f32(self.landed_speed);
        w.bool(self.jumping);
        w.u8(self.mode as u8);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(WalkerState {
            pos: load_f3(r)?,
            vel: load_f3(r)?,
            yaw: r.f32()?,
            grounded: r.bool()?,
            ground_normal: load_f3(r)?,
            ground_velocity: load_f3(r)?,
            crouched: r.bool()?,
            jumps_used: r.u8()?,
            coyote_left: r.f32()?,
            buffer_left: r.f32()?,
            fuel_left: r.f32()?,
            landed_speed: r.f32()?,
            jumping: r.bool()?,
            mode: match r.u8()? {
                0 => WalkerMode::Walking,
                1 => WalkerMode::Falling,
                2 => WalkerMode::Flying,
                t => return Err(DetStateError::bad_value(format_args!("walker mode {t}"))),
            },
        })
    }
}

/// The world a [`WalkerStep`] reads: the match's site physics and the collision mover.
pub struct WalkerWorld<'a, M: DetMover + ?Sized> {
    /// The match's world (gravity, air, vacuum, low-g mode).
    pub physics: &'a WorldPhysics,
    /// The collision mover.
    pub mover: &'a M,
}

impl<M: DetMover + ?Sized> Clone for WalkerWorld<'_, M> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M: DetMover + ?Sized> Copy for WalkerWorld<'_, M> {}

impl<M: DetMover + ?Sized> fmt::Debug for WalkerWorld<'_, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalkerWorld")
            .field("physics", self.physics)
            .finish_non_exhaustive()
    }
}

/// The walker as a member of the character controller family
/// ([`regia_phys_core::character::CharacterStep`]): [`step`] behind the family's trait, the same
/// arithmetic and so the same bits as calling [`step`] directly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WalkerStep;

impl<M: DetMover + ?Sized> CoreCharacterStep<WalkerWorld<'_, M>> for WalkerStep {
    type Params = WalkerParams;
    type State = WalkerState;
    type Input = WalkerInput;
    type Report = WalkerReport;

    fn step(
        &mut self,
        params: &WalkerParams,
        world: &WalkerWorld<'_, M>,
        state: &mut WalkerState,
        input: &WalkerInput,
        dt: f32,
    ) -> WalkerReport {
        step(params, world.physics, world.mover, state, input, dt)
    }
}

mod character_step;
pub use character_step::{
    CharacterPolicy, CharacterStep, Mode, PinnedLibm, StateHash, StepTick, WalkerContext,
};
